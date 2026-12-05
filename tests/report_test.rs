//! `--report`: the JSON record of a run.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const TASKS: &str = r#"
## base

```bash
echo base
```

## flaky

```meta
retries = 1
retry_delay = "0s"
```

```bash
if [ -f tried ]; then exit 0; fi
touch tried
exit 1
```

## skipped

```meta
if = 'flag("MQ_TASK_SURELY_UNSET_VAR")'
```

```bash
echo never
```

## ci

```meta
depends = ["base", "flaky", "skipped"]
```

```bash
echo ci
```

## boom

```meta
depends = ["base"]
```

```bash
exit 3
```

## after

```meta
depends = ["boom"]
```

```bash
echo after
```

## deploy

```meta
params = ["env"]
```

```bash
echo "$MX_PARAM_ENV"
```
"#;

fn setup() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("tasks.md"), TASKS).unwrap();
    dir
}

fn cli(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mq-task"))
        .args(["-f", "tasks.md"])
        .args(args)
        .env_remove("GITHUB_ACTIONS")
        .env_remove("MQ_TASK_REPORT")
        .current_dir(dir)
        .output()
        .unwrap()
}

fn read(path: &Path) -> Value {
    let text = std::fs::read_to_string(path).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn task<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .unwrap_or_else(|| panic!("no task {name} in {report:#}"))
}

#[test]
fn a_successful_run_reports_every_task() {
    let dir = setup();
    let o = cli(dir.path(), &["ci", "--report", "out/report.json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));

    let report = read(&dir.path().join("out/report.json"));
    assert_eq!(report["version"], 1);
    assert_eq!(report["requested"], serde_json::json!(["ci"]));
    assert_eq!(report["success"], true);
    assert_eq!(report["exit_code"], 0);
    assert!(report.get("error").is_none());

    let base = task(&report, "base");
    assert_eq!(base["outcome"], "succeeded");
    assert_eq!(base["dependency"], true);
    assert_eq!(base["attempts"], 1);
    assert!(base["elapsed_ms"].is_u64());

    let flaky = task(&report, "flaky");
    assert_eq!(flaky["outcome"], "succeeded");
    assert_eq!(flaky["attempts"], 2);

    let skipped = task(&report, "skipped");
    assert_eq!(skipped["outcome"], "skipped");
    assert_eq!(skipped["attempts"], 0);
    assert!(skipped["reason"].is_string());

    let ci = task(&report, "ci");
    assert_eq!(ci["outcome"], "succeeded");
    assert_eq!(ci["dependency"], false);
}

#[test]
fn a_failed_run_reports_the_failure_and_what_did_not_run() {
    let dir = setup();
    let o = cli(dir.path(), &["after", "--report", "report.json"]);
    assert_eq!(o.status.code(), Some(3));

    let report = read(&dir.path().join("report.json"));
    assert_eq!(report["success"], false);
    assert_eq!(report["exit_code"], 3);
    assert!(
        report["error"].as_str().unwrap().contains("'boom'"),
        "{report:#}"
    );
    assert_eq!(task(&report, "base")["outcome"], "succeeded");
    let boom = task(&report, "boom");
    assert_eq!(boom["outcome"], "failed");
    assert!(boom["error"].is_string());
    assert!(boom["elapsed_ms"].is_u64());
    // `after` never started, whether or not the scheduler reports it.
    if let Some(after) = report["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "after")
    {
        assert_ne!(after["outcome"], "succeeded");
        assert_eq!(after["attempts"], 0);
    }
}

#[test]
fn a_run_that_cannot_start_still_writes_a_report() {
    let dir = setup();
    let o = cli(dir.path(), &["deploy", "--report", "report.json"]);
    assert!(!o.status.success());

    let report = read(&dir.path().join("report.json"));
    assert_eq!(report["success"], false);
    assert_eq!(report["exit_code"], 1);
    assert!(report["error"].as_str().unwrap().contains("env"));
    assert_eq!(report["tasks"], serde_json::json!([]));
}

#[test]
fn several_tasks_are_reported_without_the_label_that_joins_them() {
    let dir = setup();
    let o = cli(dir.path(), &["base", "skipped", "--report", "report.json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));

    let report = read(&dir.path().join("report.json"));
    assert_eq!(report["requested"], serde_json::json!(["base", "skipped"]));
    let names: Vec<_> = report["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["base", "skipped"]);
}

#[test]
fn the_terminal_output_is_unchanged_by_a_report() {
    let dir = setup();
    let plain = cli(dir.path(), &["base"]);
    let reported = cli(dir.path(), &["base", "--report", "report.json"]);
    assert_eq!(plain.stdout, reported.stdout);
}

#[test]
fn step_summary_appends_to_the_github_summary_file() {
    let dir = setup();
    let summary = dir.path().join("summary.md");
    for task in ["base", "boom"] {
        Command::new(env!("CARGO_BIN_EXE_mq-task"))
            .args(["-f", "tasks.md", task, "--step-summary"])
            .env("GITHUB_STEP_SUMMARY", &summary)
            .current_dir(dir.path())
            .output()
            .unwrap();
    }
    let text = std::fs::read_to_string(&summary).unwrap();
    assert!(text.contains("### mq-task `base`: ✅ passed"), "{text}");
    assert!(
        text.contains("### mq-task `boom`: ❌ failed (exit 3)"),
        "{text}"
    );
}

#[test]
fn step_summary_outside_github_actions_only_warns() {
    let dir = setup();
    let o = Command::new(env!("CARGO_BIN_EXE_mq-task"))
        .args(["-f", "tasks.md", "base", "--step-summary"])
        .env_remove("GITHUB_STEP_SUMMARY")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("GITHUB_STEP_SUMMARY is not set"));
}

#[test]
fn report_and_step_summary_can_be_combined() {
    let dir = setup();
    let summary = dir.path().join("summary.md");
    let o = Command::new(env!("CARGO_BIN_EXE_mq-task"))
        .args(["-f", "tasks.md", "boom"])
        .args(["--report", "report.json", "--step-summary"])
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env_remove("MQ_TASK_REPORT")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3));

    let report = read(&dir.path().join("report.json"));
    assert_eq!(report["exit_code"], 3);
    assert_eq!(task(&report, "boom")["outcome"], "failed");

    let text = std::fs::read_to_string(&summary).unwrap();
    assert!(
        text.contains("### mq-task `boom`: ❌ failed (exit 3)"),
        "{text}"
    );
    assert!(text.contains("| **boom** | ❌ failed"), "{text}");
}
