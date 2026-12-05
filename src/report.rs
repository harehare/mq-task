//! `--report`: a JSON record of a run (what each task did, how long it took
//! and how the run ended) for CI to read after the run.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::error::{Error, Result};
use crate::events::{RunObserver, Stream, TaskStatus};

/// Version of the report's layout; raised when a field changes meaning or
/// goes away, not when one is added.
pub const REPORT_VERSION: u32 = 1;

/// How one task ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Succeeded,
    Failed,
    Skipped,
    Cancelled,
}

/// One task of the run, in the order it was first reported.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskReport {
    pub name: String,
    pub outcome: Outcome,
    /// True when it ran only as a dependency of a requested task.
    pub dependency: bool,
    /// Wall time from its start to its end; absent when it never started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// How many times it was tried (more than 1 after `retries`); 0 when it
    /// never started.
    pub attempts: u32,
    /// Why it was skipped or cancelled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What went wrong, for a failed task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The whole report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunReport {
    pub version: u32,
    /// The tasks asked for on the command line.
    pub requested: Vec<String>,
    pub success: bool,
    pub exit_code: i32,
    /// The error that ended the run, as `mq-task` prints it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Seconds since the Unix epoch when the run started.
    pub started_at: u64,
    pub elapsed_ms: u64,
    pub tasks: Vec<TaskReport>,
}

/// Where a run's report goes; several can be asked for at once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReportTargets {
    /// `--report`: the report as JSON.
    pub json: Option<PathBuf>,
    /// `--step-summary`: a Markdown table appended to this file (GitHub
    /// Actions' `$GITHUB_STEP_SUMMARY`).
    pub markdown_append: Option<PathBuf>,
}

impl ReportTargets {
    pub fn is_empty(&self) -> bool {
        self.json.is_none() && self.markdown_append.is_none()
    }

    /// Write `report` everywhere asked for. Every target is tried; the first
    /// error is returned.
    pub fn write(&self, report: &RunReport) -> Result<()> {
        let mut first = None;
        let mut keep = |result: Result<()>| {
            if let Err(err) = result {
                first.get_or_insert(err);
            }
        };
        if let Some(path) = &self.json {
            keep(
                serde_json::to_string_pretty(report)
                    .map_err(|e| Error::Invalid(format!("report: {}", e)))
                    .and_then(|json| write_new(path, &(json + "\n"))),
            );
        }
        if let Some(path) = &self.markdown_append {
            keep(append(path, &report.to_markdown()));
        }
        first.map_or(Ok(()), Err)
    }
}

fn write_new(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(Error::Io)?;
    }
    std::fs::write(path, text).map_err(|e| file_error(path, e))
}

fn append(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| file_error(path, e))
}

fn file_error(path: &Path, err: std::io::Error) -> Error {
    Error::Io(std::io::Error::new(
        err.kind(),
        format!("{}: {}", path.display(), err),
    ))
}

impl RunReport {
    /// The report as a Markdown section: a headline, then a table of tasks.
    pub fn to_markdown(&self) -> String {
        let requested = self
            .requested
            .iter()
            .map(|t| format!("`{}`", t.replace('`', "'")))
            .collect::<Vec<_>>()
            .join(", ");
        let headline = if self.success {
            format!("✅ passed in {}", duration(self.elapsed_ms))
        } else {
            format!(
                "❌ failed (exit {}) after {}",
                self.exit_code,
                duration(self.elapsed_ms)
            )
        };
        let mut out = format!("### mq-task {}: {}\n\n", requested, headline);
        if let Some(error) = self.error.as_deref().filter(|_| !self.success) {
            out.push_str(&format!("> {}\n\n", cell(error)));
        }
        if !self.tasks.is_empty() {
            out.push_str("| Task | Result | Time | Attempts |\n|---|---|---|---:|\n");
            for task in &self.tasks {
                let result = match task.outcome {
                    Outcome::Succeeded if task.attempts > 1 => "⚠️ passed after retry".to_string(),
                    Outcome::Succeeded => "✅ passed".to_string(),
                    Outcome::Failed => {
                        format!("❌ failed: {}", cell(task.error.as_deref().unwrap_or("")))
                    }
                    Outcome::Skipped => {
                        format!("⏭️ skipped: {}", cell(task.reason.as_deref().unwrap_or("")))
                    }
                    Outcome::Cancelled => {
                        format!("⊘ not run: {}", cell(task.reason.as_deref().unwrap_or("")))
                    }
                };
                let time = task.elapsed_ms.map_or("–".to_string(), duration);
                let name = if task.dependency {
                    format!("{} _(dep)_", cell(&task.name))
                } else {
                    format!("**{}**", cell(&task.name))
                };
                out.push_str(&format!(
                    "| {} | {} | {} | {} |\n",
                    name, result, time, task.attempts
                ));
            }
            out.push('\n');
        }
        out
    }
}

/// A short human duration: `850ms`, `12.3s`, `2m 05s`.
fn duration(ms: u64) -> String {
    match ms {
        0..1000 => format!("{}ms", ms),
        1000..60_000 => format!("{:.1}s", ms as f64 / 1000.0),
        _ => format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1000),
    }
}

/// Text that is safe inside a Markdown table cell, on one line.
fn cell(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace(['\r', '\n'], " ")
}

struct Entry {
    report: TaskReport,
    started: Option<Instant>,
}

/// Forwards everything to `inner` and remembers what each task did.
pub struct ReportRecorder {
    inner: Arc<dyn RunObserver>,
    /// A label that stands for the whole request (running several tasks at
    /// once) rather than a task of the file; not reported.
    hidden: Option<String>,
    entries: Mutex<Vec<Entry>>,
    started_at: SystemTime,
}

impl ReportRecorder {
    pub fn new(inner: Arc<dyn RunObserver>, hidden: Option<String>) -> Self {
        Self {
            inner,
            hidden,
            entries: Mutex::default(),
            started_at: SystemTime::now(),
        }
    }

    fn update(&self, task: &str, status: &TaskStatus) {
        if self.hidden.as_deref() == Some(task) {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let index = match entries.iter().position(|e| e.report.name == task) {
            Some(index) => index,
            None => {
                entries.push(Entry {
                    report: TaskReport {
                        name: task.to_string(),
                        outcome: Outcome::Cancelled,
                        dependency: false,
                        elapsed_ms: None,
                        attempts: 0,
                        reason: None,
                        error: None,
                    },
                    started: None,
                });
                entries.len() - 1
            }
        };
        let entry = &mut entries[index];
        let report = &mut entry.report;
        match status {
            TaskStatus::Started { dependency } => {
                // A task called again with other arguments starts afresh.
                report.dependency = *dependency;
                report.attempts = 1;
                entry.started = Some(Instant::now());
            }
            TaskStatus::Retrying { attempt, .. } => report.attempts = attempt + 1,
            TaskStatus::Succeeded { elapsed } => {
                report.outcome = Outcome::Succeeded;
                report.elapsed_ms = Some(millis(*elapsed));
            }
            TaskStatus::Failed { error } => {
                report.outcome = Outcome::Failed;
                report.error = Some(error.clone());
                report.elapsed_ms = entry.started.map(|s| millis(s.elapsed()));
            }
            TaskStatus::Skipped { reason } => {
                // Reported as started before its `if` or up-to-date check.
                report.attempts = 0;
                report.outcome = Outcome::Skipped;
                report.reason = Some(reason.clone());
            }
            TaskStatus::Cancelled { reason } => {
                report.outcome = Outcome::Cancelled;
                report.reason = Some(reason.clone());
            }
        }
    }

    /// The report for a run that ended with `result` after `elapsed`.
    pub fn report(
        &self,
        requested: &[String],
        result: &Result<()>,
        elapsed: Duration,
    ) -> RunReport {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let signal = crate::signal::exit_code().map(i32::from);
        let exit_code = match result {
            Ok(()) => signal.unwrap_or(0),
            Err(err) => signal.unwrap_or_else(|| err.exit_code()),
        };
        RunReport {
            version: REPORT_VERSION,
            requested: requested.to_vec(),
            success: exit_code == 0,
            exit_code,
            error: result.as_ref().err().map(ToString::to_string),
            started_at: self
                .started_at
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            elapsed_ms: millis(elapsed),
            tasks: entries.iter().map(|e| e.report.clone()).collect(),
        }
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl RunObserver for ReportRecorder {
    fn plan(&self, tasks: &[String]) {
        self.inner.plan(tasks);
    }

    fn graph(&self, edges: &[(String, Vec<String>)]) {
        self.inner.graph(edges);
    }

    fn output(&self, task: &str, stream: Stream, line: &str) {
        self.inner.output(task, stream, line);
    }

    fn status(&self, task: &str, status: &TaskStatus) {
        self.update(task, status);
        self.inner.status(task, status);
    }

    fn finished(&self, elapsed: Duration) {
        self.inner.finished(elapsed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::NullObserver;

    fn recorder(hidden: Option<&str>) -> ReportRecorder {
        ReportRecorder::new(Arc::new(NullObserver), hidden.map(str::to_string))
    }

    #[test]
    fn records_each_outcome_in_order() {
        let r = recorder(None);
        r.status("build", &TaskStatus::Started { dependency: true });
        r.status(
            "build",
            &TaskStatus::Succeeded {
                elapsed: Duration::from_millis(1500),
            },
        );
        r.status(
            "lint",
            &TaskStatus::Skipped {
                reason: "up to date".into(),
            },
        );
        r.status("test", &TaskStatus::Started { dependency: false });
        r.status(
            "test",
            &TaskStatus::Retrying {
                attempt: 1,
                max: 2,
                delay: Duration::ZERO,
            },
        );
        r.status(
            "test",
            &TaskStatus::Failed {
                error: "exit 3".into(),
            },
        );
        r.status(
            "deploy",
            &TaskStatus::Cancelled {
                reason: "a dependency failed".into(),
            },
        );
        let report = r.report(
            &["test".into()],
            &Err(Error::ExecutionFailed(3)),
            Duration::from_secs(2),
        );
        assert!(!report.success);
        assert_eq!(report.exit_code, 3);
        assert_eq!(report.elapsed_ms, 2000);
        let names: Vec<_> = report.tasks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["build", "lint", "test", "deploy"]);
        let [build, lint, test, deploy] = &report.tasks[..] else {
            panic!("four tasks");
        };
        assert_eq!(
            (
                build.outcome,
                build.dependency,
                build.elapsed_ms,
                build.attempts
            ),
            (Outcome::Succeeded, true, Some(1500), 1)
        );
        assert_eq!((lint.outcome, lint.attempts), (Outcome::Skipped, 0));
        assert_eq!(lint.reason.as_deref(), Some("up to date"));
        assert_eq!((test.outcome, test.attempts), (Outcome::Failed, 2));
        assert_eq!(test.error.as_deref(), Some("exit 3"));
        assert!(test.elapsed_ms.is_some());
        assert_eq!(deploy.outcome, Outcome::Cancelled);
    }

    #[test]
    fn leaves_out_the_label_for_several_requested_tasks() {
        let r = recorder(Some("a, b"));
        r.status("a, b", &TaskStatus::Started { dependency: false });
        r.status(
            "a",
            &TaskStatus::Succeeded {
                elapsed: Duration::ZERO,
            },
        );
        let report = r.report(&["a".into(), "b".into()], &Ok(()), Duration::ZERO);
        assert!(report.success);
        assert_eq!(report.tasks.len(), 1);
        assert_eq!(report.tasks[0].name, "a");
    }

    fn sample() -> RunReport {
        RunReport {
            version: REPORT_VERSION,
            requested: vec!["ci".into()],
            success: false,
            exit_code: 3,
            error: Some("Task exited with status code 3 (in task 'a|b', t.md:2)".into()),
            started_at: 0,
            elapsed_ms: 61_500,
            tasks: vec![
                TaskReport {
                    name: "a|b".into(),
                    outcome: Outcome::Failed,
                    dependency: true,
                    elapsed_ms: Some(1234),
                    attempts: 1,
                    reason: None,
                    error: Some("x < y & \"z\"\nnext".into()),
                },
                TaskReport {
                    name: "ci".into(),
                    outcome: Outcome::Cancelled,
                    dependency: false,
                    elapsed_ms: None,
                    attempts: 0,
                    reason: Some("a dependency failed".into()),
                    error: None,
                },
            ],
        }
    }

    #[test]
    fn markdown_keeps_each_task_on_one_row() {
        let md = sample().to_markdown();
        assert!(
            md.starts_with("### mq-task `ci`: ❌ failed (exit 3) after 1m 01s\n"),
            "{md}"
        );
        assert!(
            md.contains("> Task exited with status code 3 (in task 'a\\|b', t.md:2)"),
            "{md}"
        );
        assert!(
            md.contains("| a\\|b _(dep)_ | ❌ failed: x < y & \"z\" next | 1.2s | 1 |"),
            "{md}"
        );
        assert!(
            md.contains("| **ci** | ⊘ not run: a dependency failed | – | 0 |"),
            "{md}"
        );
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration(850), "850ms");
        assert_eq!(duration(12_345), "12.3s");
        assert_eq!(duration(125_000), "2m 05s");
    }

    #[test]
    fn every_target_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let summary = dir.path().join("summary.md");
        std::fs::write(&summary, "before\n").unwrap();
        let targets = ReportTargets {
            json: Some(dir.path().join("a/report.json")),
            markdown_append: Some(summary.clone()),
        };
        targets.write(&sample()).unwrap();
        assert!(dir.path().join("a/report.json").exists());
        let text = std::fs::read_to_string(&summary).unwrap();
        assert!(text.starts_with("before\n### mq-task"), "{text}");
    }
}
