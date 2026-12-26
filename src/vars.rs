//! `vars`: named values for tasks, optionally computed by a shell command.
//!
//! ```toml
//! vars = { NAME = "app", VERSION = { sh = "git describe --tags" }, IMAGE = "${NAME}:${VERSION}" }
//! ```
//!
//! Values reach the task as environment variables. `${NAME}` inside a value
//! (or an `sh` command) refers to another variable; `$${` writes a literal
//! `${`. Shell commands run once per run for the same command and directory.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::exec::{ProcTree, TaskIo, wait_for};

/// The value of a variable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum VarValue {
    /// A fixed string; `${NAME}` references are expanded.
    Literal(String),
    /// The output of a shell command, with trailing newlines removed.
    Shell(String),
    /// The result of an mq query over a file, one line per result.
    Mq { query: String, from: String },
}

impl VarValue {
    /// The text that may refer to other vars with `${NAME}`.
    fn text(&self) -> String {
        match self {
            VarValue::Literal(s) | VarValue::Shell(s) => s.clone(),
            VarValue::Mq { query, from } => format!("{}\n{}", query, from),
        }
    }
}

/// A variable declared in a `vars` table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VarDef {
    pub name: String,
    pub value: VarValue,
}

/// What decides a shell variable's value: where it runs, the command and the
/// environment it sees (sorted, the last definition of a name winning).
type ShellKey = (Option<PathBuf>, String, Vec<(String, String)>);

/// Results of shell variables for this run, so a command used by several
/// tasks with the same environment runs once. Each entry is its own lock so
/// that a slow command does not hold up unrelated ones; it stays empty until
/// the command succeeds.
pub type ShellCache = Mutex<HashMap<ShellKey, Arc<Mutex<Option<String>>>>>;

/// Which of the declared vars `resolve` evaluates, by name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Select<'a> {
    All,
    /// Every var except these.
    Except(&'a [String]),
    /// Only these; the rest are taken from `ResolveContext::base`.
    Only(&'a [String]),
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Read a `vars` table from a `meta` block.
pub fn parse_table(context: &str, table: &toml::Table) -> Result<Vec<VarDef>> {
    table
        .iter()
        .map(|(name, value)| {
            let invalid =
                |why: &str| Error::Invalid(format!("{}: var `{}` {}", context, name, why));
            if !is_ident(name) {
                return Err(invalid("is not a valid name (letters, digits and `_`)"));
            }
            let value = match value {
                toml::Value::String(s) => VarValue::Literal(s.clone()),
                toml::Value::Integer(i) => VarValue::Literal(i.to_string()),
                toml::Value::Float(f) => VarValue::Literal(f.to_string()),
                toml::Value::Boolean(b) => VarValue::Literal(b.to_string()),
                toml::Value::Table(t) => {
                    let text = |key: &str| match t.get(key) {
                        Some(toml::Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
                        _ => None,
                    };
                    match (t.len(), text("sh"), text("mq"), text("from")) {
                        (1, Some(cmd), _, _) => VarValue::Shell(cmd),
                        (2, _, Some(query), Some(from)) => VarValue::Mq { query, from },
                        _ => {
                            return Err(invalid(
                                "must be `{ sh = \"command\" }` or `{ mq = \"query\", from = \"file\" }` when it is a table",
                            ));
                        }
                    }
                }
                _ => {
                    return Err(invalid(
                        "must be a string, number, boolean, `{ sh = \"command\" }` or `{ mq = \"query\", from = \"file\" }`",
                    ));
                }
            };
            Ok(VarDef {
                name: name.clone(),
                value,
            })
        })
        .collect()
}

/// Walk `s` and call `on_ref(name, start, end)` for each `${NAME}`; `$${` is
/// an escape and `${...}` that is not a plain name is left alone.
fn scan(s: &str, mut on_ref: impl FnMut(&str, usize, usize)) {
    let mut i = 0;
    while let Some(found) = s[i..].find('$') {
        let start = i + found;
        let rest = &s[start..];
        i = start + 1;
        if rest.starts_with("$${") {
            i = start + 3;
        } else if let Some(body) = rest.strip_prefix("${") {
            // Stop at the first character a name cannot have instead of
            // looking for the `}`, which may be far away or missing.
            let len = body
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(body.len());
            if body[len..].starts_with('}') && is_ident(&body[..len]) {
                i = start + len + 3;
                on_ref(&body[..len], start, i);
            }
        }
    }
}

/// Names referenced as `${NAME}` in `s`.
fn references(s: &str) -> Vec<String> {
    let mut names = Vec::new();
    scan(s, |name, _, _| names.push(name.to_string()));
    names
}

/// Most bytes that references may add to the vars of a task. Operating
/// systems refuse a larger environment, and without a limit a few vars that
/// each use the previous one twice would fill the memory.
const MAX_EXPANSION: usize = 8 * 1024 * 1024;

/// Why a text could not be interpolated.
#[derive(Debug, PartialEq)]
enum InterpolateError {
    Unknown(String),
    TooLarge,
}

impl std::fmt::Display for InterpolateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InterpolateError::Unknown(name) => write!(f, "unknown variable `${{{}}}`", name),
            InterpolateError::TooLarge => write!(
                f,
                "the variables expand to more than {} MiB",
                MAX_EXPANSION / (1024 * 1024)
            ),
        }
    }
}

/// Replace `${NAME}` using `lookup`. A name `lookup` does not know is an
/// error when `strict`, else the reference is kept as it was written. The
/// size of the inserted values is taken from `budget`.
fn interpolate(
    s: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
    strict: bool,
    budget: &mut usize,
) -> std::result::Result<String, InterpolateError> {
    let mut found: Vec<(usize, usize, String)> = Vec::new();
    let mut error = None;
    scan(s, |name, start, end| {
        if error.is_some() {
            return;
        }
        match lookup(name) {
            Some(value) => match budget.checked_sub(value.len()) {
                Some(left) => {
                    *budget = left;
                    found.push((start, end, value));
                }
                None => error = Some(InterpolateError::TooLarge),
            },
            None if strict => error = Some(InterpolateError::Unknown(name.to_string())),
            None => {}
        }
    });
    if let Some(error) = error {
        return Err(error);
    }
    let mut out = String::new();
    let mut at = 0;
    for (start, end, value) in found {
        out.push_str(&s[at..start]);
        out.push_str(&value);
        at = end;
    }
    out.push_str(&s[at..]);
    Ok(out.replace("$${", "${"))
}

fn read_all<R: Read>(pipe: Option<&mut R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(pipe) = pipe {
        let _ = pipe.read_to_end(&mut buf);
    }
    buf
}

/// Run `command` with `sh -c` (`cmd /C` on Windows) and return its output.
/// Like a task's own process it is stopped on cancellation and at `io`'s
/// deadline.
fn run_shell(
    name: &str,
    command: &str,
    env: &BTreeMap<String, String>,
    dir: Option<&Path>,
    io: &TaskIo,
) -> Result<String> {
    #[cfg(unix)]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    #[cfg(not(unix))]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(command);
        c
    };
    cmd.envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own process group, so stopping it also stops what it started.
    ProcTree::prepare(&mut cmd, true);
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let failed = |e: std::io::Error| {
        Error::Variable(
            name.to_string(),
            format!("could not run `{}`: {}", command, e),
        )
    };
    let mut child = cmd.spawn().map_err(failed)?;
    let tree = ProcTree::attach(&mut child, true)?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();

    let (status, out, err) = std::thread::scope(|s| {
        let out = s.spawn(|| read_all(stdout.as_mut()));
        let err = s.spawn(|| read_all(stderr.as_mut()));
        let status = wait_for(&mut child, io, &tree);
        (
            status,
            out.join().unwrap_or_default(),
            err.join().unwrap_or_default(),
        )
    });
    let status = status?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&err);
        let detail = stderr.lines().next().unwrap_or("").trim();
        return Err(Error::Variable(
            name.to_string(),
            format!(
                "`{}` exited with {}{}{}",
                command,
                status
                    .code()
                    .map_or("a signal".to_string(), |c| format!("code {}", c)),
                if detail.is_empty() { "" } else { ": " },
                detail
            ),
        ));
    }
    Ok(String::from_utf8_lossy(&out)
        .trim_end_matches(['\n', '\r'])
        .to_string())
}

/// Everything `resolve` needs besides the definitions.
pub struct ResolveContext<'a> {
    /// Values a `${NAME}` can refer to besides other vars, in increasing
    /// precedence (`.env` files, loop variables, `env`, `--env`). The process
    /// environment is consulted last.
    pub base: &'a [(String, String)],
    /// Names set by `env` or `--env`: they win over a var of the same name,
    /// which is then not evaluated at all.
    pub fixed: &'a [String],
    /// Where shell commands run.
    pub dir: Option<&'a Path>,
    /// Do not run commands; show them instead.
    pub dry_run: bool,
    pub cache: &'a ShellCache,
    /// Which vars to evaluate.
    pub select: Select<'a>,
    /// Cancellation and deadline for the commands, as for the task itself.
    pub io: &'a TaskIo<'a>,
}

/// Names of the vars in `defs` that use any of `roots` (such as loop
/// variables), directly or through other vars, in declaration order.
pub fn depending_on(defs: &[VarDef], roots: &[String]) -> Vec<String> {
    // From each name to the vars that use it, followed from the roots.
    let mut users: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, def) in defs.iter().enumerate() {
        for r in references(&def.value.text()) {
            if r != def.name {
                users.entry(r).or_default().push(i);
            }
        }
    }
    let mut found: HashSet<&str> = HashSet::new();
    let mut pending: Vec<&str> = roots.iter().map(String::as_str).collect();
    while let Some(name) = pending.pop() {
        for &i in users.get(name).into_iter().flatten() {
            if found.insert(&defs[i].name) {
                pending.push(&defs[i].name);
            }
        }
    }
    let mut names: Vec<String> = Vec::new();
    for def in defs {
        if found.remove(def.name.as_str()) {
            names.push(def.name.clone());
        }
    }
    names
}

/// How long an mq query may take when the task has no `timeout`. It runs in
/// this process, so Ctrl+C could not stop one that loops forever.
const MQ_TIMEOUT: Duration = Duration::from_secs(60);

/// Run an mq `query` over the file `from` (relative to `dir`) and join the
/// results, one per line. The kind of input follows the extension:
/// Markdown (also the fallback), MDX, HTML or plain text. Stops at `io`'s
/// deadline.
fn run_mq(name: &str, query: &str, from: &str, dir: Option<&Path>, io: &TaskIo) -> Result<String> {
    let fail = |why: String| Error::Variable(name.to_string(), why);
    let path = match dir {
        Some(dir) if !Path::new(from).is_absolute() => dir.join(from),
        _ => PathBuf::from(from),
    };
    let content = std::fs::read_to_string(&path)
        .map_err(|e| fail(format!("cannot read '{}': {}", path.display(), e)))?;
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let input = match extension.as_str() {
        "mdx" => mq_lang::parse_mdx_input(&content),
        "html" | "htm" => mq_lang::parse_html_input(&content),
        "txt" | "text" => mq_lang::parse_text_input(&content),
        _ => mq_lang::parse_markdown_input(&content),
    }
    .map_err(|e| fail(format!("cannot read '{}': {}", path.display(), e)))?;

    let mut engine: mq_lang::Engine = mq_lang::Engine::default();
    engine.load_builtin_module();
    engine.set_timeout(
        io.deadline
            .map_or(MQ_TIMEOUT, |d| d.saturating_duration_since(Instant::now())),
    );
    let results = engine.eval(query, input.into_iter()).map_err(|e| {
        if e.is_timeout() && io.deadline.is_some() {
            Error::Timeout(io.name.to_string())
        } else {
            fail(format!("mq query `{}` failed: {}", query, e))
        }
    })?;
    let lines: Vec<String> = results
        .into_iter()
        .filter(|v| !v.is_none())
        .map(|v| v.to_string())
        // The nodes a selector does not match come back empty; the mq
        // command line leaves them out too.
        .filter(|line| !line.is_empty())
        .collect();
    Ok(lines.join("\n").trim_end_matches(['\n', '\r']).to_string())
}

/// Wait for the entry of a command another task is running, giving up when
/// the run is cancelled or the deadline passes.
fn lock_entry<'a>(
    entry: &'a Mutex<Option<String>>,
    io: &TaskIo,
) -> Result<std::sync::MutexGuard<'a, Option<String>>> {
    loop {
        match entry.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
            Err(TryLockError::WouldBlock) => {}
        }
        if io.cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        if io.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Error::Timeout(io.name.to_string()));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Evaluate `defs` (later definitions of a name replace earlier ones) and
/// return the resulting variables. A var may refer to another one; a
/// reference to its own name means the outer value of that name.
pub fn resolve(defs: &[VarDef], ctx: &ResolveContext) -> Result<Vec<(String, String)>> {
    let mut by_name: Vec<&VarDef> = Vec::new();
    for def in defs {
        by_name.retain(|d| d.name != def.name);
        by_name.push(def);
    }
    by_name.retain(|d| !ctx.fixed.contains(&d.name));
    by_name.retain(|d| match ctx.select {
        Select::All => true,
        Select::Except(names) => !names.contains(&d.name),
        Select::Only(names) => names.contains(&d.name),
    });
    let index: HashMap<&str, usize> = by_name
        .iter()
        .enumerate()
        .map(|(i, d)| (d.name.as_str(), i))
        .collect();

    // Order so that a var comes after the vars it refers to. The walk keeps
    // its own stack: a long chain of vars must not overflow the thread's.
    let uses: Vec<Vec<usize>> = by_name
        .iter()
        .map(|d| {
            references(&d.value.text())
                .iter()
                .filter(|r| **r != d.name)
                .filter_map(|r| index.get(r.as_str()).copied())
                .collect()
        })
        .collect();
    let mut order: Vec<usize> = Vec::new();
    let mut state = vec![0u8; by_name.len()]; // 0 new, 1 visiting, 2 done
    for root in 0..by_name.len() {
        if state[root] != 0 {
            continue;
        }
        state[root] = 1;
        // Each var being visited, with how many of its `uses` were followed.
        let mut path = vec![(root, 0)];
        while let Some((i, next)) = path.last_mut() {
            let Some(&j) = uses[*i].get(*next) else {
                state[*i] = 2;
                order.push(*i);
                path.pop();
                continue;
            };
            *next += 1;
            match state[j] {
                0 => {
                    state[j] = 1;
                    path.push((j, 0));
                }
                1 => {
                    let names: Vec<&str> = path
                        .iter()
                        .map(|(i, _)| *i)
                        .chain([j])
                        .map(|i| by_name[i].name.as_str())
                        .collect();
                    return Err(Error::Variable(
                        by_name[j].name.clone(),
                        format!("circular reference: {}", names.join(" -> ")),
                    ));
                }
                _ => {}
            }
        }
    }

    let mut budget = MAX_EXPANSION;
    let mut resolved: Vec<(String, String)> = Vec::new();
    for i in order {
        let def = by_name[i];
        let lookup = |name: &str| -> Option<String> {
            if name != def.name
                && let Some((_, v)) = resolved.iter().find(|(k, _)| k == name)
            {
                return Some(v.clone());
            }
            ctx.base
                .iter()
                .rev()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
                .or_else(|| std::env::var(name).ok())
        };
        let fail = |e: InterpolateError| Error::Variable(def.name.clone(), e.to_string());
        let value = match &def.value {
            VarValue::Literal(s) => interpolate(s, &lookup, true, &mut budget).map_err(fail)?,
            VarValue::Shell(cmd) => {
                // Unknown names stay: the shell may define them itself.
                let cmd = interpolate(cmd, &lookup, false, &mut budget).map_err(fail)?;
                if ctx.dry_run {
                    format!("<sh: {}>", cmd)
                } else {
                    let env: BTreeMap<String, String> =
                        ctx.base.iter().chain(resolved.iter()).cloned().collect();
                    let key = (
                        ctx.dir.map(Path::to_path_buf),
                        cmd.clone(),
                        env.clone().into_iter().collect(),
                    );
                    let entry = {
                        let mut cache = ctx.cache.lock().unwrap_or_else(|e| e.into_inner());
                        cache.entry(key).or_default().clone()
                    };
                    let mut slot = lock_entry(&entry, ctx.io)?;
                    match &*slot {
                        Some(hit) => hit.clone(),
                        None => {
                            let out = run_shell(&def.name, &cmd, &env, ctx.dir, ctx.io)?;
                            *slot = Some(out.clone());
                            out
                        }
                    }
                }
            }
            VarValue::Mq { query, from } => {
                // As in a command, a name that is not a var stays: mq has its
                // own `${...}` in interpolated strings.
                let query = interpolate(query, &lookup, false, &mut budget).map_err(fail)?;
                let from = interpolate(from, &lookup, true, &mut budget).map_err(fail)?;
                if ctx.dry_run {
                    format!("<mq: {} {}>", from, query)
                } else {
                    let key = (
                        ctx.dir.map(Path::to_path_buf),
                        format!("mq {}\n{}", from, query),
                        Vec::new(),
                    );
                    let entry = {
                        let mut cache = ctx.cache.lock().unwrap_or_else(|e| e.into_inner());
                        cache.entry(key).or_default().clone()
                    };
                    let mut slot = lock_entry(&entry, ctx.io)?;
                    match &*slot {
                        Some(hit) => hit.clone(),
                        None => {
                            let out = run_mq(&def.name, &query, &from, ctx.dir, ctx.io)?;
                            *slot = Some(out.clone());
                            out
                        }
                    }
                }
            }
        };
        resolved.push((def.name.clone(), value));
    }

    // Report in the order the vars were declared.
    let declared: HashSet<&str> = by_name.iter().map(|d| d.name.as_str()).collect();
    debug_assert_eq!(declared.len(), resolved.len());
    resolved.sort_by_key(|(name, _)| by_name.iter().position(|d| d.name == *name));
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::NullObserver;
    use proptest::prelude::*;
    use std::sync::atomic::AtomicBool;

    fn io(cancel: &AtomicBool, deadline: Option<Instant>) -> TaskIo<'_> {
        TaskIo {
            name: "t",
            observer: &NullObserver,
            piped: false,
            capture: false,
            cancel,
            deadline,
            shielded: false,
        }
    }

    fn lit(name: &str, value: &str) -> VarDef {
        VarDef {
            name: name.into(),
            value: VarValue::Literal(value.into()),
        }
    }

    fn sh(name: &str, cmd: &str) -> VarDef {
        VarDef {
            name: name.into(),
            value: VarValue::Shell(cmd.into()),
        }
    }

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn run(
        defs: &[VarDef],
        base: &[(&str, &str)],
        fixed: &[&str],
    ) -> Result<Vec<(String, String)>> {
        let cache = ShellCache::default();
        let cancel = AtomicBool::new(false);
        resolve(
            defs,
            &ResolveContext {
                base: &pairs(base),
                fixed: &fixed.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                dir: None,
                dry_run: false,
                cache: &cache,
                select: Select::All,
                io: &io(&cancel, None),
            },
        )
    }

    fn value(vars: &[(String, String)], name: &str) -> String {
        vars.iter().find(|(k, _)| k == name).unwrap().1.clone()
    }

    #[test]
    fn names_must_be_identifiers() {
        for good in ["A", "_x", "Version2", "a_b"] {
            assert!(is_ident(good), "{good}");
        }
        for bad in ["", "1a", "a-b", "a b", "a.b", "日本"] {
            assert!(!is_ident(bad), "{bad}");
        }
    }

    #[test]
    fn parses_literals_numbers_booleans_and_shell_values() {
        let table: toml::Table =
            toml::from_str("S = \"text\"\nI = 3\nF = 1.5\nB = true\nC = { sh = \"echo hi\" }\n")
                .unwrap();
        let mut vars = parse_table("ctx", &table).unwrap();
        vars.sort_by(|a, b| a.name.cmp(&b.name));
        let by = |n: &str| vars.iter().find(|v| v.name == n).unwrap().value.clone();
        assert_eq!(by("S"), VarValue::Literal("text".into()));
        assert_eq!(by("I"), VarValue::Literal("3".into()));
        assert_eq!(by("F"), VarValue::Literal("1.5".into()));
        assert_eq!(by("B"), VarValue::Literal("true".into()));
        assert_eq!(by("C"), VarValue::Shell("echo hi".into()));
    }

    #[test]
    fn rejects_invalid_names_and_values() {
        for src in [
            "\"a-b\" = 1",
            "A = [1, 2]",
            "A = { cmd = \"x\" }",
            "A = { sh = 3 }",
            "A = { sh = \"\" }",
            "A = { sh = \"x\", extra = 1 }",
        ] {
            let table: toml::Table = toml::from_str(src).unwrap();
            let err = parse_table("ctx", &table).unwrap_err().to_string();
            assert!(err.contains("ctx: var `"), "{src}: {err}");
        }
    }

    #[test]
    fn references_skip_escapes_and_non_names() {
        assert_eq!(references("${A} and ${B}"), vec!["A", "B"]);
        assert!(references("$${A}").is_empty());
        assert!(references("${x:-default}").is_empty());
        assert!(references("${}").is_empty());
        assert!(references("$A and $(cmd)").is_empty());
        assert!(references("unterminated ${A").is_empty());
        assert_eq!(references("日本語 ${A}"), vec!["A"]);
    }

    /// [`interpolate`] with the whole budget.
    fn expand(
        s: &str,
        lookup: &dyn Fn(&str) -> Option<String>,
        strict: bool,
    ) -> std::result::Result<String, InterpolateError> {
        interpolate(s, lookup, strict, &mut MAX_EXPANSION.clone())
    }

    #[test]
    fn interpolation_replaces_known_names_only_in_braces() {
        let lookup = |n: &str| (n == "A").then(|| "1".to_string());
        assert_eq!(expand("x${A}y${A}", &lookup, true).unwrap(), "x1y1");
        assert_eq!(expand("$A ${x:-d}", &lookup, true).unwrap(), "$A ${x:-d}");
        assert_eq!(expand("$${A}", &lookup, true).unwrap(), "${A}");
        assert_eq!(expand("${B}", &lookup, false).unwrap(), "${B}");
        assert_eq!(
            expand("${B} ${A}", &lookup, true).unwrap_err(),
            InterpolateError::Unknown("B".into())
        );
        assert_eq!(expand("日本${A}語", &lookup, true).unwrap(), "日本1語");
    }

    #[test]
    fn vars_can_refer_to_each_other_in_any_order() {
        let vars = run(
            &[
                lit("IMAGE", "${NAME}:${VERSION}"),
                lit("VERSION", "v${MAJOR}.0"),
                lit("MAJOR", "2"),
                lit("NAME", "app"),
            ],
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(value(&vars, "IMAGE"), "app:v2.0");
        // Reported in declaration order.
        let names: Vec<&str> = vars.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, vec!["IMAGE", "VERSION", "MAJOR", "NAME"]);
    }

    #[test]
    fn a_later_definition_replaces_an_earlier_one() {
        let vars = run(&[lit("A", "first"), lit("A", "second")], &[], &[]).unwrap();
        assert_eq!(vars, pairs(&[("A", "second")]));
    }

    #[test]
    fn a_var_naming_itself_extends_the_outer_value() {
        let vars = run(
            &[lit("PATH_X", "${PATH_X}:/opt")],
            &[("PATH_X", "/bin")],
            &[],
        )
        .unwrap();
        assert_eq!(value(&vars, "PATH_X"), "/bin:/opt");
        let err = run(
            &[lit("MQ_TASK_SURELY_UNSET", "${MQ_TASK_SURELY_UNSET}")],
            &[],
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown variable"), "{err}");
    }

    #[test]
    fn references_fall_back_to_base_then_the_process_environment() {
        let vars = run(
            &[lit("A", "${FROM_BASE}-${PATH}")],
            &[("FROM_BASE", "b"), ("FROM_BASE", "later")],
            &[],
        )
        .unwrap();
        // PATH exists on every platform (HOME does not on Windows).
        let path = std::env::var("PATH").unwrap_or_default();
        assert!(!path.is_empty(), "PATH is expected to be set");
        assert_eq!(value(&vars, "A"), format!("later-{path}"));
    }

    #[test]
    fn circular_references_are_reported_with_the_path() {
        let err = run(
            &[lit("A", "${B}"), lit("B", "${C}"), lit("C", "${A}")],
            &[],
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("circular reference"), "{err}");
        assert!(err.contains("A -> B -> C -> A"), "{err}");
    }

    #[test]
    fn unknown_references_name_the_variable_and_the_unknown_name() {
        let err = run(&[lit("A", "${MQ_TASK_NOPE}")], &[], &[])
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Variable 'A': unknown variable `${MQ_TASK_NOPE}`");
    }

    #[test]
    fn fixed_names_win_and_are_not_evaluated() {
        let cache = ShellCache::default();
        let vars = resolve(
            &[sh("VERSION", "exit 9"), lit("TAG", "v${VERSION}")],
            &ResolveContext {
                base: &pairs(&[("VERSION", "7")]),
                fixed: &["VERSION".to_string()],
                dir: None,
                dry_run: false,
                cache: &cache,
                select: Select::All,
                io: &io(&AtomicBool::new(false), None),
            },
        )
        .unwrap();
        // The failing command never ran, and TAG sees the fixed value.
        assert_eq!(vars, pairs(&[("TAG", "v7")]));
    }

    #[cfg(unix)]
    #[test]
    fn shell_values_are_trimmed_and_can_use_other_vars_and_the_base_env() {
        let vars = run(
            &[
                lit("GREETING", "hello"),
                sh("A", "printf '%s\\n\\n' \"${GREETING} $FROM_BASE\""),
                sh("B", "echo ${A}-via-env"),
            ],
            &[("FROM_BASE", "world")],
            &[],
        )
        .unwrap();
        assert_eq!(value(&vars, "A"), "hello world");
        assert_eq!(value(&vars, "B"), "hello world-via-env");
    }

    #[cfg(unix)]
    #[test]
    fn shell_commands_that_name_unknown_variables_leave_them_to_the_shell() {
        let vars = run(
            &[sh("A", "for i in 1 2; do printf \"${i}\"; done")],
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(value(&vars, "A"), "12");
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_command_reports_its_code_and_first_stderr_line() {
        let err = run(
            &[sh("A", "echo first >&2; echo second >&2; exit 3")],
            &[],
            &[],
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "Variable 'A': `echo first >&2; echo second >&2; exit 3` exited with code 3: first"
        );
        let err = run(&[sh("B", "exit 1")], &[], &[]).unwrap_err().to_string();
        assert_eq!(err, "Variable 'B': `exit 1` exited with code 1");
    }

    #[cfg(unix)]
    #[test]
    fn the_same_command_runs_once_per_cache() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs");
        let cmd = format!("echo x >> {}; echo value", log.display());
        let cache = ShellCache::default();
        // Two tasks declaring the same command.
        let ctx = |cache: &ShellCache, name: &str| {
            resolve(
                &[sh(name, &cmd)],
                &ResolveContext {
                    base: &[],
                    fixed: &[],
                    dir: None,
                    dry_run: false,
                    cache,
                    select: Select::All,
                    io: &io(&AtomicBool::new(false), None),
                },
            )
            .unwrap()
        };
        assert_eq!(value(&ctx(&cache, "A"), "A"), "value");
        assert_eq!(value(&ctx(&cache, "B"), "B"), "value");
        let runs = std::fs::read_to_string(&log).unwrap().lines().count();
        assert_eq!(runs, 1, "cached after the first run");

        // A fresh cache (the next run) evaluates again.
        ctx(&ShellCache::default(), "A");
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn commands_run_in_the_given_directory() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ShellCache::default();
        let vars = resolve(
            &[sh("WHERE", "pwd")],
            &ResolveContext {
                base: &[],
                fixed: &[],
                dir: Some(dir.path()),
                dry_run: false,
                cache: &cache,
                select: Select::All,
                io: &io(&AtomicBool::new(false), None),
            },
        )
        .unwrap();
        let expected = dir.path().canonicalize().unwrap();
        assert_eq!(
            Path::new(&value(&vars, "WHERE")).canonicalize().unwrap(),
            expected
        );
    }

    fn mq(name: &str, query: &str, from: &str) -> VarDef {
        VarDef {
            name: name.into(),
            value: VarValue::Mq {
                query: query.into(),
                from: from.into(),
            },
        }
    }

    fn resolve_in(
        defs: &[VarDef],
        dir: Option<&Path>,
        dry_run: bool,
    ) -> Result<Vec<(String, String)>> {
        let cache = ShellCache::default();
        resolve(
            defs,
            &ResolveContext {
                base: &[],
                fixed: &[],
                dir,
                dry_run,
                cache: &cache,
                select: Select::All,
                io: &io(&AtomicBool::new(false), None),
            },
        )
    }

    #[test]
    fn parses_mq_values() {
        let table: toml::Table =
            toml::from_str("V = { mq = \".h2\", from = \"CHANGELOG.md\" }\n").unwrap();
        let vars = parse_table("ctx", &table).unwrap();
        assert_eq!(
            vars[0].value,
            VarValue::Mq {
                query: ".h2".into(),
                from: "CHANGELOG.md".into()
            }
        );
        for src in [
            "A = { mq = \".h2\" }",
            "A = { from = \"x.md\" }",
            "A = { mq = \"\", from = \"x.md\" }",
            "A = { mq = \".h2\", from = \"x.md\", sh = \"x\" }",
            "A = { mq = 1, from = \"x.md\" }",
        ] {
            let table: toml::Table = toml::from_str(src).unwrap();
            let err = parse_table("ctx", &table).unwrap_err().to_string();
            assert!(
                err.contains("`{ mq = \"query\", from = \"file\" }`"),
                "{src}: {err}"
            );
        }
    }

    #[test]
    fn an_mq_query_reads_a_file_relative_to_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("CHANGELOG.md"),
            "# Changelog\n\n## 1.4.0\n\n- a\n\n## 1.3.2\n",
        )
        .unwrap();
        let defs = [
            lit("FILE", "CHANGELOG"),
            mq(
                "LATEST",
                "nodes | filter(is_h2) | first() | to_text()",
                "${FILE}.md",
            ),
            mq("ALL", ".h2 | to_text()", "CHANGELOG.md"),
            lit("TAG", "v${LATEST}"),
        ];
        let vars = resolve_in(&defs, Some(dir.path()), false).unwrap();
        assert_eq!(value(&vars, "LATEST"), "1.4.0");
        // Nodes the selector skips do not leave blank lines.
        assert_eq!(value(&vars, "ALL"), "1.4.0\n1.3.2");
        assert_eq!(value(&vars, "TAG"), "v1.4.0");
    }

    #[test]
    fn a_missing_file_or_a_bad_query_names_the_variable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "## x\n").unwrap();
        let err = resolve_in(&[mq("V", ".h2", "nope.md")], Some(dir.path()), false)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("Variable 'V': cannot read"), "{err}");
        let err = resolve_in(&[mq("V", ".h9", "a.md")], Some(dir.path()), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Variable 'V': mq query `.h9` failed"), "{err}");
    }

    #[test]
    fn a_dry_run_shows_the_query_instead_of_running_it() {
        let vars = resolve_in(&[mq("V", ".h2", "nope.md")], None, true).unwrap();
        assert_eq!(value(&vars, "V"), "<mq: nope.md .h2>");
    }

    #[test]
    fn a_dry_run_shows_the_command_instead_of_running_it() {
        let cache = ShellCache::default();
        let vars = resolve(
            &[lit("N", "app"), sh("V", "exit 9 # ${N}")],
            &ResolveContext {
                base: &[],
                fixed: &[],
                dir: None,
                dry_run: true,
                cache: &cache,
                select: Select::All,
                io: &io(&AtomicBool::new(false), None),
            },
        )
        .unwrap();
        assert_eq!(value(&vars, "V"), "<sh: exit 9 # app>");
    }

    #[cfg(unix)]
    #[test]
    fn the_same_command_runs_again_for_a_different_environment() {
        let cmd = "printf %s \"$REGION\"";
        let cache = ShellCache::default();
        let cancel = AtomicBool::new(false);
        let region = |value: &str| {
            let vars = resolve(
                &[sh("TARGET", cmd)],
                &ResolveContext {
                    base: &pairs(&[("REGION", value)]),
                    fixed: &[],
                    dir: None,
                    dry_run: false,
                    cache: &cache,
                    select: Select::All,
                    io: &io(&cancel, None),
                },
            )
            .unwrap();
            value_of(&vars, "TARGET")
        };
        assert_eq!(region("eu"), "eu");
        assert_eq!(region("us"), "us");
        assert_eq!(region("eu"), "eu");
        assert_eq!(cache.lock().unwrap().len(), 2);
    }

    #[cfg(unix)]
    fn value_of(vars: &[(String, String)], name: &str) -> String {
        value(vars, name)
    }

    #[cfg(unix)]
    #[test]
    fn a_hanging_command_is_stopped_at_the_deadline() {
        let cache = ShellCache::default();
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let err = resolve(
            &[sh("V", "sleep 30")],
            &ResolveContext {
                base: &[],
                fixed: &[],
                dir: None,
                dry_run: false,
                cache: &cache,
                select: Select::All,
                io: &io(&cancel, Some(Instant::now() + Duration::from_millis(200))),
            },
        )
        .unwrap_err();
        assert!(matches!(err, Error::Timeout(_)), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn a_hanging_command_is_stopped_by_cancellation() {
        let cache = ShellCache::default();
        let cancel = AtomicBool::new(false);
        let err = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                cancel.store(true, Ordering::SeqCst);
            });
            resolve(
                &[sh("V", "sleep 30")],
                &ResolveContext {
                    base: &[],
                    fixed: &[],
                    dir: None,
                    dry_run: false,
                    cache: &cache,
                    select: Select::All,
                    io: &io(&cancel, None),
                },
            )
            .unwrap_err()
        });
        assert!(matches!(err, Error::Cancelled), "{err}");
    }

    #[test]
    fn depending_on_follows_references_through_other_vars() {
        let defs = [
            lit("OUT", "out/${MX_ITEM}"),
            lit("DEEP", "${OUT}/x"),
            lit("PLAIN", "p"),
            lit("SELF", "${SELF}:${PLAIN}"),
        ];
        assert_eq!(
            depending_on(&defs, &["MX_ITEM".to_string()]),
            vec!["OUT", "DEEP"]
        );
        assert!(depending_on(&defs, &["NOPE".to_string()]).is_empty());
    }

    #[test]
    fn select_limits_which_vars_are_evaluated() {
        let defs = [lit("A", "a"), lit("B", "${A}-${MX_ITEM}")];
        let cache = ShellCache::default();
        let cancel = AtomicBool::new(false);
        let b = ["B".to_string()];
        let only = resolve(
            &defs,
            &ResolveContext {
                base: &pairs(&[("A", "from-base"), ("MX_ITEM", "x")]),
                fixed: &[],
                dir: None,
                dry_run: false,
                cache: &cache,
                select: Select::Only(&b),
                io: &io(&cancel, None),
            },
        )
        .unwrap();
        assert_eq!(only, pairs(&[("B", "from-base-x")]));
        let except = resolve(
            &defs,
            &ResolveContext {
                base: &[],
                fixed: &[],
                dir: None,
                dry_run: false,
                cache: &cache,
                select: Select::Except(&b),
                io: &io(&cancel, None),
            },
        )
        .unwrap();
        assert_eq!(except, pairs(&[("A", "a")]));
    }

    #[test]
    fn an_endless_mq_query_stops_at_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "# x\n").unwrap();
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_millis(100);
        let err = run_mq(
            "V",
            "while (true): 1;",
            "a.md",
            Some(dir.path()),
            &io(&cancel, Some(deadline)),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Timeout(_)), "{err:?}");
    }

    #[test]
    fn unclosed_references_take_linear_time() {
        let started = Instant::now();
        let text = "${".repeat(1_000_000);
        assert_eq!(expand(&text, &|_| None, true).unwrap(), text);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn values_that_multiply_are_an_error() {
        let mut defs = vec![lit("V0", "0123456789")];
        for i in 1..64 {
            defs.push(lit(&format!("V{i}"), &format!("${{V{0}}}${{V{0}}}", i - 1)));
        }
        let err = run(&defs, &[], &[]).unwrap_err().to_string();
        assert!(err.contains("expand to more than 8 MiB"), "{err}");
    }

    #[test]
    fn a_long_chain_of_vars_does_not_overflow_the_stack() {
        let n = 20_000;
        let mut defs: Vec<VarDef> = (0..n)
            .map(|i| lit(&format!("V{i}"), &format!("${{V{}}}", i + 1)))
            .collect();
        defs.push(lit(&format!("V{n}"), "end"));
        assert_eq!(depending_on(&defs, &[format!("V{n}")]).len(), n);
        let vars = run(&defs, &[], &[]).unwrap();
        assert_eq!(vars[0], ("V0".to_string(), "end".to_string()));
    }

    /// Text made of the pieces that mean something to `scan`.
    fn template() -> impl Strategy<Value = String> {
        let piece = prop_oneof![
            prop::sample::select(vec![
                "$", "{", "}", "${", "$${", "${A}", "${B}", "$${A}", "é"
            ])
            .prop_map(str::to_string),
            "[A-C_0 ]{0,3}",
            any::<char>().prop_map(String::from),
        ];
        prop::collection::vec(piece, 0..16).prop_map(|v| v.concat())
    }

    proptest! {
        #[test]
        fn interpolation_never_panics(s in template(), strict in any::<bool>()) {
            let lookup = |n: &str| (n == "A").then(|| "${A}é".to_string());
            let _ = expand(&s, &lookup, strict);
        }

        #[test]
        fn unknown_names_are_kept_unless_strict(s in template()) {
            prop_assert_eq!(expand(&s, &|_| None, false).unwrap(), s.replace("$${", "${"));
            let strict = expand(&s, &|_| None, true);
            match references(&s).first() {
                Some(name) => {
                    prop_assert_eq!(strict.unwrap_err(), InterpolateError::Unknown(name.clone()));
                }
                None => prop_assert!(strict.is_ok()),
            }
        }

        #[test]
        fn inserted_values_stay_within_the_budget(s in template(), budget in 0usize..12) {
            let mut left = budget;
            let result = interpolate(&s, &|_| Some("xyz".into()), true, &mut left);
            let needed = references(&s).len() * 3;
            prop_assert_eq!(result.is_ok(), needed <= budget);
            if result.is_ok() {
                prop_assert_eq!(left, budget - needed);
            }
        }

        // Any graph of references resolves or is reported as circular.
        #[test]
        fn resolving_literals_terminates(values in prop::collection::vec(template(), 1..5)) {
            let defs: Vec<VarDef> = ["A", "B", "C", "D"]
                .iter()
                .zip(&values)
                .map(|(name, value)| lit(name, value))
                .collect();
            if let Ok(vars) = run(&defs, &[], &[]) {
                prop_assert_eq!(vars.len(), defs.len());
            }
        }
    }
}
