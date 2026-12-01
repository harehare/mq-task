//! Stopping a task stops everything it started, not just the shell it ran in.
//! On Unix that is the process group; on Windows the task's Job Object.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn a_timeout_also_stops_processes_the_task_started() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("tasks.md"),
        r#"
## spawner

```meta
timeout = "500ms"
```

```bash
(sleep 3; echo survived > late.txt) &
wait
```
"#,
    )
    .unwrap();

    let started = Instant::now();
    let status = Command::new(env!("CARGO_BIN_EXE_mq-task"))
        .args(["-f", "tasks.md", "spawner"])
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success());
    assert!(started.elapsed() < Duration::from_secs(3));

    // Long enough for a surviving background process to have written its file.
    std::thread::sleep(Duration::from_secs(4));
    assert!(
        !dir.path().join("late.txt").exists(),
        "a process started by the task outlived its timeout"
    );
}
