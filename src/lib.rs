//! mq_task - Markdown-based task runner
//!
//! mq_task is a task runner that executes code blocks in Markdown files based on section titles.
//! Sections are read with `mq-markdown`; the [mq](https://github.com/harehare/mq) query
//! language evaluates `if` conditions and `vars` queries.

pub mod cache;
pub mod check;
pub mod condition;
pub mod config;
pub mod discover;
pub mod error;
pub mod events;
pub mod exec;
pub mod graph;
pub mod report;
pub mod runner;
pub mod schedule;
pub mod section;
pub mod signal;
pub mod summary;
pub mod template;
pub mod tui;
pub mod util;
pub mod vars;
#[cfg(windows)]
pub(crate) mod winproc;

pub use config::{Config, ExecutionMode};
pub use error::{Error, Result};
pub use events::{ConsoleObserver, OutputMode, RunObserver, Stream, TaskStatus};
pub use graph::GraphFormat;
pub use runner::Runner;
pub use runner::{RunOptions, WatchTarget};

use std::sync::atomic::AtomicBool;

/// Set when the user presses Ctrl+C. The process itself keeps running (so
/// child processes can report their own exit status); long-lived loops such
/// as `--watch` check this to shut down.
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);
