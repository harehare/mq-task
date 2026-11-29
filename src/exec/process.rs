//! Supervising a running task: its process tree, waiting for it to end
//! (or killing it on cancellation and timeout) and forwarding its output.

use std::io::{BufRead, BufReader, Read};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::TaskIo;
use crate::error::{Error, Result};
use crate::events::Stream;

/// How to reach everything a task started, so that stopping it does not leave
/// grandchildren behind.
pub(crate) struct ProcTree {
    /// The task leads its own process group (Unix) or console process group
    /// (Windows) and no longer shares the terminal's Ctrl+C.
    own_group: bool,
    /// Windows: the Job Object holding the task's processes.
    #[cfg(windows)]
    job: Option<crate::winproc::Job>,
}

impl ProcTree {
    /// Set `command` up to run in its own group when `own_group`.
    pub(crate) fn prepare(command: &mut Command, own_group: bool) {
        if !own_group {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Created suspended: `attach` puts it in its Job Object and
            // resumes it, so nothing it starts can escape the job.
            command.creation_flags(
                crate::winproc::CREATE_NEW_PROCESS_GROUP | crate::winproc::CREATE_SUSPENDED,
            );
        }
    }

    /// Track the freshly spawned `child`. On Windows a child with its own
    /// group was created suspended: it joins its Job Object first and only
    /// then starts running.
    pub(crate) fn attach(child: &mut std::process::Child, own_group: bool) -> Result<Self> {
        #[cfg(windows)]
        {
            let job = own_group
                .then(|| crate::winproc::Job::with_child(child))
                .flatten();
            if own_group && !crate::winproc::resume_process(child.id()) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Execution(
                    "Failed to start the process after creating it".to_string(),
                ));
            }
            Ok(ProcTree { own_group, job })
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Ok(ProcTree { own_group })
        }
    }

    /// Whether this task is cut off from the terminal's Ctrl+C.
    pub(crate) fn is_detached(&self) -> bool {
        self.own_group
    }

    /// Stop everything still running in the tree.
    fn sweep(&self, #[allow(unused_variables)] child: &std::process::Child) {
        #[cfg(unix)]
        if self.own_group {
            // SAFETY: plain signal delivery to a process group we created.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
    }
}

/// Terminate a task: ask politely first (SIGTERM, or Ctrl+Break on Windows),
/// then force it after a short grace period. With its own group the whole
/// tree goes; otherwise only the direct child is signalled.
pub(super) fn kill_task(child: &mut std::process::Child, tree: &ProcTree) {
    const GRACE: Duration = Duration::from_millis(300);

    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        // SAFETY: plain signal delivery to a process (group) we started.
        unsafe {
            if tree.own_group {
                libc::killpg(pid, libc::SIGTERM);
            } else {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }
    #[cfg(windows)]
    if tree.own_group {
        // Without a console the event cannot be delivered; the forced stop
        // below still happens.
        crate::winproc::ctrl_break(child.id());
    }
    #[cfg(not(any(unix, windows)))]
    let _ = child.kill();

    let grace_end = Instant::now() + GRACE;
    while Instant::now() < grace_end {
        if matches!(child.try_wait(), Ok(Some(_))) {
            // The leader exited; sweep any stragglers in its tree.
            tree.sweep(child);
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    tree.sweep(child);
    let _ = child.kill();
    let _ = child.wait();
}

/// How often [`wait_for`] checks on a running task: quickly at first, so a
/// short task is noticed as soon as it ends, then settling at the cap so a
/// long one costs next to nothing.
const MIN_WAIT_POLL: Duration = Duration::from_micros(200);
const MAX_WAIT_POLL: Duration = Duration::from_millis(5);

/// Wait for `child`, killing it on cancellation or deadline expiry.
pub(crate) fn wait_for(
    child: &mut std::process::Child,
    io: &TaskIo,
    tree: &ProcTree,
) -> Result<ExitStatus> {
    let mut nap = MIN_WAIT_POLL;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(e) => {
                return Err(Error::Execution(format!(
                    "Failed to wait for process: {}",
                    e
                )));
            }
        }
        // A task in its own group no longer receives the terminal's Ctrl+C,
        // so forward it. SIGTERM/SIGHUP never reach the task at all, whether
        // or not it has its own group, so they are always forwarded.
        let interrupted = !io.shielded
            && ((tree.is_detached() && crate::INTERRUPTED.load(Ordering::SeqCst))
                || crate::signal::terminated());
        if io.cancel.load(Ordering::SeqCst) || interrupted {
            kill_task(child, tree);
            return Err(Error::Cancelled);
        }
        if let Some(deadline) = io.deadline
            && Instant::now() >= deadline
        {
            kill_task(child, tree);
            return Err(Error::Timeout(io.name.to_string()));
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(MAX_WAIT_POLL);
    }
}

/// Forward each line of `reader` to the observer; optionally keep a copy.
pub(super) fn pump<R: Read>(reader: R, stream: Stream, io: &TaskIo, keep: bool) -> String {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    let mut kept = String::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Err(e) => {
                // The rest of the output is lost; say so instead of
                // presenting what was read as the whole of it.
                io.observer.output(
                    io.name,
                    Stream::Stderr,
                    &format!("mq-task: stopped reading task output: {e}"),
                );
                break;
            }
            Ok(_) => {
                let text = String::from_utf8_lossy(&buf);
                let line = text.trim_end_matches(['\n', '\r']);
                io.observer.output(io.name, stream, line);
                if keep {
                    kept.push_str(line);
                    kept.push('\n');
                }
            }
        }
    }
    kept
}

/// Sleep for `delay`, returning false early if `cancel` was raised or, when
/// `watch_signal`, a termination signal arrived.
pub(super) fn sleep_unless_cancelled(
    delay: Duration,
    cancel: &AtomicBool,
    watch_signal: bool,
) -> bool {
    let stopped = || cancel.load(Ordering::SeqCst) || (watch_signal && crate::signal::terminated());
    let end = Instant::now() + delay;
    while Instant::now() < end {
        if stopped() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20).min(end - Instant::now()));
    }
    !stopped()
}
