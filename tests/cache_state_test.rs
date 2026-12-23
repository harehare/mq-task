//! `cache::record` / `cache::is_fresh`.
//!
//! The cache lives in `./.mq-task/cache.json`, relative to the process's
//! current directory, so everything runs inside one test that owns the CWD.

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use mq_task::cache::{Fingerprint, fingerprint, is_fresh, record};
use mq_task::section::Section;

fn section(title: &str, outputs: &[&str]) -> Section {
    Section {
        title: title.into(),
        outputs: outputs.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

#[test]
fn cache_round_trip() {
    let work = tempfile::tempdir().unwrap();
    std::env::set_current_dir(work.path()).unwrap();
    let dir = Some(work.path());
    let plain = section("build", &[]);

    // Nothing recorded yet.
    assert!(!is_fresh("scope", &plain, "fp1", dir));

    // A recorded fingerprint is fresh; any other is not.
    record("scope", "build", "fp1");
    assert!(Path::new(".mq-task/cache.json").is_file());
    assert!(is_fresh("scope", &plain, "fp1", dir));
    assert!(!is_fresh("scope", &plain, "fp2", dir));

    // Entries are keyed by scope and title.
    assert!(!is_fresh("other-scope", &plain, "fp1", dir));
    assert!(!is_fresh("scope", &section("test", &[]), "fp1", dir));

    // Recording another task keeps earlier entries.
    record("scope", "test", "fpT");
    assert!(is_fresh("scope", &plain, "fp1", dir));
    assert!(is_fresh("scope", &section("test", &[]), "fpT", dir));

    // Re-recording replaces the fingerprint.
    record("scope", "build", "fp2");
    assert!(!is_fresh("scope", &plain, "fp1", dir));
    assert!(is_fresh("scope", &plain, "fp2", dir));

    // Declared outputs must exist for the task to count as fresh.
    let with_outputs = section("build", &["dist/*.bin"]);
    assert!(!is_fresh("scope", &with_outputs, "fp2", dir));
    fs::create_dir(work.path().join("dist")).unwrap();
    fs::write(work.path().join("dist/app.bin"), "x").unwrap();
    assert!(is_fresh("scope", &with_outputs, "fp2", dir));
    // ...and a wrong fingerprint is stale no matter what exists.
    assert!(!is_fresh("scope", &with_outputs, "nope", dir));

    // Every output pattern has to match something.
    let two_outputs = section("build", &["dist/*.bin", "dist/*.map"]);
    assert!(!is_fresh("scope", &two_outputs, "fp2", dir));

    // A corrupted cache file is treated as empty and repaired by `record`.
    fs::write(".mq-task/cache.json", "{ not json").unwrap();
    assert!(!is_fresh("scope", &plain, "fp2", dir));
    record("scope", "build", "fp3");
    assert!(is_fresh("scope", &plain, "fp3", dir));

    // No temp files are left behind.
    let leftovers: Vec<_> = fs::read_dir(".mq-task")
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    metadata_shortcut(work.path());
}

fn set_age(path: &Path, seconds: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(seconds))
        .unwrap();
}

fn entry(name: &str) -> String {
    let cache = fs::read_to_string(".mq-task/cache.json").unwrap();
    let map: serde_json::Value = serde_json::from_str(&cache).unwrap();
    map[format!("s::{name}")].as_str().unwrap().to_string()
}

/// Called from `cache_round_trip`, which owns the CWD.
fn metadata_shortcut(dir: &Path) {
    let input = dir.join("in.txt");
    fs::write(&input, "one").unwrap();
    let task = Section {
        sources: vec!["in.txt".into()],
        ..section("meta", &[])
    };
    let of = || Fingerprint::of("s", "meta", &task, &[], &[], Some(dir));
    let fresh = || of().is_fresh("s", "meta", &task, Some(dir));
    let content = || fingerprint(&task, &[], &[], Some(dir));

    // A file that was just written is not trusted by its metadata.
    of().record("s", "meta");
    assert_eq!(entry("meta"), content());
    assert!(fresh());

    // Once it has settled, an up-to-date check remembers the metadata...
    set_age(&input, 60);
    of().refresh("s", "meta");
    let stored = entry("meta");
    let (hash, metadata) = stored.split_once(' ').unwrap();
    assert_eq!(hash, content());

    // ...and while that matches, the file is not read: a planted hash is
    // taken at its word.
    record("s", "meta", &format!("planted {metadata}"));
    assert!(fresh());
    record("s", "meta", &stored);

    // A touched file is read again, found unchanged and re-remembered.
    set_age(&input, 30);
    assert!(fresh());
    of().refresh("s", "meta");
    assert_ne!(entry("meta"), stored);
    assert!(entry("meta").starts_with(hash));

    // Same size and mtime age, different contents.
    fs::write(&input, "two").unwrap();
    set_age(&input, 30);
    assert!(!fresh());

    // Restoring the old mtime, as `cp -p` does, is still noticed.
    #[cfg(unix)]
    {
        of().record("s", "meta");
        let mtime = fs::metadata(&input).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&input, "six").unwrap();
        fs::File::options()
            .write(true)
            .open(&input)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert!(!fresh());
    }
}
