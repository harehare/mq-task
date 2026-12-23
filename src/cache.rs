//! Up-to-date checks for tasks that declare `sources` (and optionally
//! `outputs`), plus change snapshots used by `--watch`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use crate::section::Section;
use crate::util::Fnv;

const CACHE_DIR: &str = ".mq-task";
const CACHE_FILE: &str = "cache.json";

/// Serializes read-modify-write cycles when tasks finish concurrently.
static CACHE_LOCK: Mutex<()> = Mutex::new(());

fn resolve(base: Option<&Path>, pattern: &str) -> String {
    match base {
        Some(dir) if !Path::new(pattern).is_absolute() => {
            dir.join(pattern).to_string_lossy().into_owned()
        }
        _ => pattern.to_string(),
    }
}

/// Drop a leading `./` so `./target/x` and `target/x` compare equal.
fn normalized(path: &Path) -> PathBuf {
    path.components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect()
}

/// Expand glob patterns (relative to `dir`) into a sorted list of files.
/// A pattern starting with `!` removes the files it matches from the result,
/// whatever its position (`["src/**/*.rs", "!src/generated/**"]`).
pub fn expand(patterns: &[String], dir: Option<&Path>) -> Vec<PathBuf> {
    let options = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    };
    let mut files = Vec::new();
    let mut excluded = Vec::new();
    for pattern in patterns {
        if let Some(negated) = pattern.strip_prefix('!') {
            let resolved = resolve(dir, negated.trim_start());
            let resolved = resolved.strip_prefix("./").unwrap_or(&resolved);
            if let Ok(pattern) = glob::Pattern::new(resolved) {
                excluded.push(pattern);
            }
        } else if let Ok(paths) = glob::glob(&resolve(dir, pattern)) {
            files.extend(paths.flatten().filter(|p| p.is_file()));
        }
    }
    if !excluded.is_empty() {
        files.retain(|file| {
            let file = normalized(file);
            !excluded.iter().any(|p| p.matches_path_with(&file, options))
        });
    }
    files.sort();
    files.dedup();
    files
}

/// A file modified this recently is always read again: a second write within
/// the filesystem's timestamp granularity would leave its metadata unchanged.
const RACY_WINDOW: Duration = Duration::from_secs(2);

/// Fingerprint of everything that should invalidate a task's cached result:
/// source contents, the code itself, arguments and environment.
pub fn fingerprint(
    section: &Section,
    env: &[(String, String)],
    args: &[String],
    dir: Option<&Path>,
) -> String {
    hash_contents(
        hash_definition(section, env, args),
        &expand(&section.sources, dir),
    )
}

/// Everything in a fingerprint except the sources.
fn hash_definition(section: &Section, env: &[(String, String)], args: &[String]) -> Fnv {
    let mut h = Fnv::default();
    for block in &section.codes {
        h.field(block.lang.as_bytes());
        h.field(block.code.as_bytes());
    }
    for arg in args {
        h.field(arg.as_bytes());
    }
    let mut env: Vec<_> = env.iter().collect();
    env.sort();
    for (k, v) in env {
        h.field(k.as_bytes());
        h.field(v.as_bytes());
    }
    h
}

fn hash_contents(mut h: Fnv, files: &[PathBuf]) -> String {
    for path in files {
        h.field(path.to_string_lossy().as_bytes());
        if hash_file(&mut h, path).is_err() {
            h.field(b"<unreadable>");
        }
    }
    h.finish()
}

/// Add a file's contents as one field, without loading it into memory.
fn hash_file(h: &mut Fnv, path: &Path) -> io::Result<()> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    h.write(&len.to_le_bytes());
    let read = io::copy(&mut BufReader::with_capacity(64 * 1024, file), h)?;
    // The file changed size while being read: keep the length prefix honest.
    if read != len {
        h.field(&read.to_le_bytes());
    }
    Ok(())
}

/// Like the fingerprint, but built from file metadata instead of contents.
/// `None` when the metadata cannot vouch for the contents.
fn hash_metadata(mut h: Fnv, files: &[PathBuf], now: SystemTime) -> Option<String> {
    for path in files {
        let md = fs::metadata(path).ok()?;
        let modified = md.modified().ok()?;
        if now.duration_since(modified).ok()? < RACY_WINDOW {
            return None;
        }
        let since_epoch = modified.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        h.field(path.to_string_lossy().as_bytes());
        h.field(&md.len().to_le_bytes());
        h.field(&since_epoch.as_nanos().to_le_bytes());
        // Tools such as `cp -p` preserve the mtime, but not these.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            h.field(&md.ino().to_le_bytes());
            h.field(&md.ctime().to_le_bytes());
            h.field(&md.ctime_nsec().to_le_bytes());
        }
    }
    Some(h.finish())
}

/// A cache entry: the fingerprint, optionally followed by the metadata hash of
/// the sources it was computed from.
#[derive(Debug, Clone)]
pub struct Fingerprint {
    content: String,
    metadata: Option<String>,
}

impl Fingerprint {
    fn parse(entry: &str) -> Self {
        let (content, metadata) = match entry.split_once(' ') {
            Some((content, metadata)) => (content, Some(metadata.to_string())),
            None => (entry, None),
        };
        Fingerprint {
            content: content.to_string(),
            metadata,
        }
    }

    fn entry(&self) -> String {
        match &self.metadata {
            Some(metadata) => format!("{} {}", self.content, metadata),
            None => self.content.clone(),
        }
    }

    /// [`fingerprint`] of the task, reusing the one recorded for `name` when
    /// no source's metadata changed since, so that nothing has to be read.
    pub fn of(
        scope: &str,
        name: &str,
        section: &Section,
        env: &[(String, String)],
        args: &[String],
        dir: Option<&Path>,
    ) -> Self {
        let files = expand(&section.sources, dir);
        let definition = hash_definition(section, env, args);
        // Taken before reading, so a write during the hash shows up next time.
        let metadata = hash_metadata(definition.clone(), &files, SystemTime::now());
        let content = recorded(scope, name)
            .filter(|last| metadata.is_some() && last.metadata == metadata)
            .map(|last| last.content)
            .unwrap_or_else(|| hash_contents(definition, &files));
        Fingerprint { content, metadata }
    }

    /// True when `name` last succeeded with this fingerprint and all declared
    /// `outputs` exist.
    pub fn is_fresh(&self, scope: &str, name: &str, section: &Section, dir: Option<&Path>) -> bool {
        is_fresh_named(scope, name, section, &self.content, dir)
    }

    /// Record a successful run.
    pub fn record(&self, scope: &str, name: &str) {
        record(scope, name, &self.entry());
    }

    /// For an up-to-date task: remember the current metadata if it differs
    /// (the file was only touched, or was too new last time).
    pub fn refresh(&self, scope: &str, name: &str) {
        if self.metadata.is_some()
            && recorded(scope, name).is_some_and(|last| last.metadata != self.metadata)
        {
            self.record(scope, name);
        }
    }
}

fn cache_path() -> PathBuf {
    Path::new(CACHE_DIR).join(CACHE_FILE)
}

fn load() -> BTreeMap<String, String> {
    fs::read_to_string(cache_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn key(scope: &str, title: &str) -> String {
    format!("{}::{}", scope, title)
}

fn recorded(scope: &str, name: &str) -> Option<Fingerprint> {
    let _guard = CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load()
        .get(&key(scope, name))
        .map(|entry| Fingerprint::parse(entry))
}

/// True when the stored fingerprint matches and all declared `outputs` exist.
pub fn is_fresh(scope: &str, section: &Section, fingerprint: &str, dir: Option<&Path>) -> bool {
    is_fresh_named(scope, &section.title, section, fingerprint, dir)
}

/// [`is_fresh`] keyed by `name`, so loop items and calls with arguments get
/// their own entry.
pub fn is_fresh_named(
    scope: &str,
    name: &str,
    section: &Section,
    fingerprint: &str,
    dir: Option<&Path>,
) -> bool {
    if recorded(scope, name).is_none_or(|last| last.content != fingerprint) {
        return false;
    }
    section
        .outputs
        .iter()
        .all(|pattern| !expand(std::slice::from_ref(pattern), dir).is_empty())
}

/// Record a successful run. Failures to write the cache are ignored: caching
/// is an optimization and must never fail a task.
pub fn record(scope: &str, title: &str, fingerprint: &str) {
    let _guard = CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut map = load();
    map.insert(key(scope, title), fingerprint.to_string());
    if fs::create_dir_all(CACHE_DIR).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_string_pretty(&map) {
        let tmp = Path::new(CACHE_DIR).join(format!("{}.{}.tmp", CACHE_FILE, std::process::id()));
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, cache_path());
        }
    }
}

/// Modification time and size of a watched file.
pub type FileStamp = (std::time::SystemTime, u64);

fn stamp(path: &Path) -> Option<FileStamp> {
    let md = fs::metadata(path).ok()?;
    Some((md.modified().ok()?, md.len()))
}

/// Cheap change detector for `--watch`: path + mtime + size of every match.
pub fn snapshot(patterns: &[String], dir: Option<&Path>) -> HashMap<PathBuf, FileStamp> {
    expand(patterns, dir)
        .into_iter()
        .filter_map(|p| Some((p.clone(), stamp(&p)?)))
        .collect()
}

/// Like [`snapshot`] for exact file names, which are never read as globs.
/// A file that does not exist yet is absent, so creating it changes the
/// snapshot.
pub fn snapshot_files(files: &[String], dir: Option<&Path>) -> HashMap<PathBuf, FileStamp> {
    files
        .iter()
        .filter_map(|f| {
            let path = match dir {
                Some(d) if !Path::new(f).is_absolute() => d.join(f),
                _ => PathBuf::from(f),
            };
            Some((path.clone(), stamp(&path)?))
        })
        .collect()
}
