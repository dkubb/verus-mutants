//! Runs oracle commands so that a timeout or an interrupt stops everything
//! they started, not only the direct child.
//!
//! An oracle is often a wrapper: a script that runs `cargo verus`, or a
//! `docker run` client whose container does the work. Killing only the direct
//! child would leave the rest running, still writing into the worker's target
//! directory while the next mutant builds there. On Unix each command
//! therefore runs in its own process group. On timeout the group gets
//! `SIGTERM` (which `docker run` forwards to its container), then `SIGKILL`
//! after a grace period. Because the groups no longer receive the terminal's
//! Ctrl-C, an interrupt handler terminates every live group before exiting.

use std::collections::BTreeSet;
use std::process::{Child, Command, ExitStatus};
use std::sync::{Mutex, Once};
use std::time::Duration;

use anyhow::{Context, Result};
#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
use wait_timeout::ChildExt;

/// How long a timed-out command may take to exit after `SIGTERM`.
const GRACE: Duration = Duration::from_secs(10);

static LIVE_GROUPS: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());
static HANDLER: Once = Once::new();

/// Exit status of a finished command, or `None` when it timed out and was
/// stopped.
pub struct Finished {
    pub status: Option<ExitStatus>,
}

/// Spawns `command` in its own process group and waits up to `timeout`.
pub fn run_with_timeout(command: &mut Command, timeout: Duration) -> Result<Finished> {
    install_interrupt_handler();
    isolate(command);
    // Registration and spawn share the interrupt lock. A signal cannot miss
    // a group between spawning it and publishing its PID.
    let mut child = {
        let mut groups = LIVE_GROUPS.lock().expect("live process groups");
        let child = command.spawn()?;
        groups.insert(child.id());
        child
    };
    let group = child.id();
    wait(&mut child, group, timeout)
}

// Keep the leader's PID reserved through the last signal to its group. A
// zombie leader is still a member, so the group cannot disappear and reuse
// its number while an interrupt handler owns the registry lock.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn leader_exited(pid: rustix::process::Pid) -> rustix::io::Result<bool> {
    use rustix::process::{waitid, WaitId, WaitIdOptions};
    rustix::io::retry_on_intr(|| {
        waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        )
    })
    .map(|event| event.is_some())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn wait(child: &mut Child, group: u32, timeout: Duration) -> Result<Finished> {
    use rustix::process::Pid;
    use std::time::Instant;

    let pid = Pid::from_child(child);
    let exited = |limit: Duration| -> Result<bool> {
        let started = Instant::now();
        loop {
            if leader_exited(pid)? {
                return Ok(true);
            }
            let Some(remaining) = limit.checked_sub(started.elapsed()) else {
                return Ok(false);
            };
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        }
    };
    let timely = exited(timeout).and_then(|finished| {
        if !finished {
            signal_group(group, Signal::Terminate);
            exited(GRACE)?;
        }
        Ok(finished)
    });
    {
        let mut groups = LIVE_GROUPS.lock().expect("live process groups");
        signal_group(group, Signal::Kill);
        groups.remove(&group);
    }
    let status = child.wait().context("reaping the oracle command")?;
    Ok(Finished {
        status: timely?.then_some(status),
    })
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn wait(child: &mut Child, group: u32, timeout: Duration) -> Result<Finished> {
    let result = wait_and_reap(child, group, timeout);
    LIVE_GROUPS
        .lock()
        .expect("live process groups")
        .remove(&group);
    result
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn wait_and_reap(child: &mut Child, group: u32, timeout: Duration) -> Result<Finished> {
    if let Some(status) = child.wait_timeout(timeout)? {
        // Background processes the command left behind still share its group.
        signal_group(group, Signal::Kill);
        return Ok(Finished {
            status: Some(status),
        });
    }
    signal_group(group, Signal::Terminate);
    if child.wait_timeout(GRACE)?.is_none() {
        signal_group(group, Signal::Kill);
        child.kill().ok();
        child
            .wait()
            .context("waiting for a killed oracle command")?;
    }
    signal_group(group, Signal::Kill);
    Ok(Finished { status: None })
}

#[derive(Clone, Copy)]
enum Signal {
    Terminate,
    Kill,
}

#[cfg(unix)]
fn isolate(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn isolate(_command: &mut Command) {}

#[cfg(unix)]
fn signal_group(group: u32, signal: Signal) {
    let signal = match signal {
        Signal::Terminate => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    if let Ok(group) = libc::pid_t::try_from(group) {
        // SAFETY: `kill` takes no pointers; a negative pid names the process
        // group this module created with `process_group(0)`, whose id is the
        // child's pid. An already-empty group only yields ESRCH.
        unsafe {
            libc::kill(-group, signal);
        }
    }
}

#[cfg(not(unix))]
fn signal_group(_group: u32, _signal: Signal) {}

fn install_interrupt_handler() {
    HANDLER.call_once(|| {
        let installed = ctrlc::set_handler(|| {
            let groups = LIVE_GROUPS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for &group in groups.iter() {
                signal_group(group, Signal::Terminate);
            }
            // A wrapper may need time to forward TERM. Keep the registry
            // locked until all admitted leaders are stopped and reaped.
            #[cfg(any(target_os = "linux", target_vendor = "apple"))]
            {
                use rustix::process::{waitpid, Pid, WaitOptions};
                let pids: Vec<_> = groups
                    .iter()
                    .filter_map(|group| Pid::from_raw((*group).try_into().ok()?))
                    .collect();
                let started = std::time::Instant::now();
                while started.elapsed() < GRACE
                    && pids
                        .iter()
                        .any(|pid| matches!(leader_exited(*pid), Ok(false)))
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                for &group in groups.iter() {
                    signal_group(group, Signal::Kill);
                }
                for pid in pids {
                    let _ = rustix::io::retry_on_intr(|| waitpid(Some(pid), WaitOptions::empty()));
                }
            }
            #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
            for &group in groups.iter() {
                signal_group(group, Signal::Kill);
            }
            std::process::exit(130);
        });
        if let Err(error) = installed {
            eprintln!("warning: cannot install the interrupt handler: {error}");
        }
    });
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::Path;

    /// A command whose own child outlives it must not survive the timeout.
    #[test]
    fn timeout_stops_the_whole_process_group() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("late");
        let script = format!(
            "sh -c 'sleep 3; touch \"$0\"' {} & sleep 30",
            marker.display()
        );
        let finished = run_with_timeout(
            Command::new("sh").args(["-c", &script]),
            Duration::from_millis(300),
        )
        .unwrap();
        assert!(finished.status.is_none());
        wait_until_gone(&marker);
    }

    /// Background processes left by a command that exited are stopped too.
    #[test]
    fn finished_command_leaves_no_background_processes() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("late");
        let script = format!("sh -c 'sleep 3; touch \"$0\"' {} &", marker.display());
        let finished = run_with_timeout(
            Command::new("sh").args(["-c", &script]),
            Duration::from_secs(30),
        )
        .unwrap();
        assert!(finished.status.is_some_and(|status| status.success()));
        wait_until_gone(&marker);
    }

    /// The marker would appear 3 s after start; checking past that proves the
    /// writer was stopped. The wait is a bound, not a synchronization.
    fn wait_until_gone(marker: &Path) {
        std::thread::sleep(Duration::from_secs(4));
        assert!(
            !marker.exists(),
            "a process of the group outlived the oracle"
        );
    }
}
