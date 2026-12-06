//! Closing a process group without assuming one group signal reaches
//! every member. A running process can fork while the kernel delivers a
//! signal to its group; we kill until an observation finds no member
//! that can still execute.
//!
//! No member is ever stopped first. A process that leaves the group as
//! it closes — a detached daemon calling `setsid` — is either killed
//! before it leaves or runs on outside it. A stop that caught it leaving
//! would leave it frozen outside the group, holding whatever it
//! inherited, with nothing left that would continue or kill it. What runs
//! on outside a session's group is the walk's and the sweep's to close:
//! [`tree`](super::tree) while it hangs from the CLI,
//! [`mark`](super::mark) wherever its parent is.

use std::io;
use std::time::Duration;

use thiserror::Error;

#[cfg(target_os = "macos")]
use crate::process::signal::{liveness, Liveness};
use crate::process::signal::{signal_group, Signal, SignalError};
use crate::Pid;

/// Observes a child after it exits without collecting it. Keeping the
/// zombie waitable until process-group cleanup is finished prevents its PID
/// from being reused as a different group's ID while signals are sent.
pub fn child_has_exited_unreaped(pid: Pid) -> io::Result<bool> {
    use rustix::process::{waitid, Pid as RustixPid, WaitId, WaitIdOptions};

    let pid = RustixPid::from_raw(pid.as_i32()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "a child pid must be positive")
    })?;
    let status = waitid(
        WaitId::Pid(pid),
        WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
    )
    .map_err(io::Error::other)?;
    Ok(status.is_some_and(|status| status.exited() || status.killed() || status.dumped()))
}

const OBSERVATION_INTERVAL: Duration = Duration::from_millis(10);
/// How soon a kill looks again after its first signal, each later look
/// waiting twice as long until a whole interval: a member the kernel kills
/// is gone within a few milliseconds even on a busy machine, so most closes
/// end at those looks instead of a whole interval later.
const FIRST_LOOK: Duration = Duration::from_millis(1);
/// How many observations of a group's members a kill waits for, one tick apart.
const MAX_OBSERVATIONS: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Stopped,
    Terminated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Member {
    pid: i32,
    state: State,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Running => "running",
            State::Stopped => "stopped",
            State::Terminated => "terminated",
        }
    }
}

/// `members` as a person reads them: each process and the state it was
/// last seen in.
fn listed(members: &[Member]) -> String {
    members
        .iter()
        .map(|member| format!("pid {} {}", member.pid, member.state.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Error)]
pub enum GroupError {
    #[error("failed to signal {signal} to process group {pgid}")]
    Signal {
        pgid: Pid,
        signal: Signal,
        #[source]
        source: SignalError,
    },
    #[error("failed to inspect process group {pgid}: {source}")]
    Inspect {
        pgid: Pid,
        #[source]
        source: io::Error,
    },
    #[error("process group {pgid} still has executable members after SIGKILL: {members}")]
    DidNotExit { pgid: Pid, members: String },
    #[error(
        "{cause}; emergency SIGKILL for process group {pgid} also failed: {signal}: {}",
        signal.source
    )]
    EmergencyKill {
        pgid: Pid,
        #[source]
        cause: Box<GroupError>,
        signal: SignalError,
    },
}

/// Kills every member of `pgid`, including descendants that joined while
/// an earlier signal was being delivered, until none can still execute.
/// The engine keeps the group leader unreaped until this returns: its pid
/// is the group id, and retaining it prevents that identity from being
/// recycled while signals are still sent. `yunta cancel` calls this on the
/// groups its registry names after the engine has exited, when the leader
/// may already be reaped.
pub async fn force_kill_group(pgid: Pid) -> Result<(), GroupError> {
    let mut observation = tokio::time::interval(OBSERVATION_INTERVAL);
    let mut last_members = Vec::new();
    let mut refused = None;
    let mut waits = waits();
    for _ in 0..MAX_OBSERVATIONS {
        observation.tick().await;
        let members = match inspect(pgid) {
            Ok(members) => members,
            Err(source) => return Err(emergency_kill(pgid, GroupError::Inspect { pgid, source })),
        };
        // An empty group, or one represented only by zombies, needs no
        // signal. In particular, macOS can answer EPERM when killpg
        // targets a group whose only remaining member has already exited,
        // which a member exiting between the look and the signal reaches.
        if members
            .iter()
            .all(|member| member.state == State::Terminated)
        {
            return Ok(());
        }
        refused = signal_group(pgid, Signal::SIGKILL).err();
        last_members = members;
        observation.reset_after(waits.next().unwrap_or(OBSERVATION_INTERVAL));
    }
    Err(match refused {
        Some(source) => GroupError::Signal {
            pgid,
            signal: Signal::SIGKILL,
            source,
        },
        None => GroupError::DidNotExit {
            pgid,
            members: listed(&last_members),
        },
    })
}

/// The waits between a kill's looks at its group, one after each signal:
/// [`FIRST_LOOK`], twice that, and so on up to one interval, then an
/// interval each.
fn waits() -> impl Iterator<Item = Duration> {
    std::iter::successors(Some(FIRST_LOOK), |wait| {
        Some((*wait * 2).min(OBSERVATION_INTERVAL))
    })
}

/// Whether any member of `pgid` can execute. A leader that exited
/// can leave a child running in the group, and that child keeps the group
/// running, so every member is read rather than the leader alone. A group
/// with no member, or only zombies, does not run: the reading
/// `force_kill_group` takes for an empty group.
pub fn group_runs(pgid: Pid) -> io::Result<bool> {
    Ok(inspect(pgid)?
        .iter()
        .any(|member| member.state != State::Terminated))
}

/// Sends `SIGINT` to the session's process group, skipping a Linux `bwrap`
/// supervisor leader so `SIGINT` reaches the sandboxed child without killing
/// `bwrap` before `allow_exit` can observe the child's grace period.
#[cfg(target_os = "linux")]
pub(crate) fn interrupt_group(pgid: Pid) -> Result<(), SignalError> {
    if is_bwrap_supervisor(pgid) {
        if let Ok(members) = inspect(pgid) {
            let children: Vec<Pid> = members
                .into_iter()
                .filter(|m| m.state != State::Terminated && m.pid != pgid.as_i32())
                .filter_map(|m| {
                    u32::try_from(m.pid)
                        .ok()
                        .and_then(|r| Pid::try_from(r).ok())
                })
                .collect();
            if !children.is_empty() {
                for child in children {
                    if let Err(err) = crate::process::signal::signal_process(child, Signal::SIGINT)
                    {
                        if !err.is_gone() {
                            return Err(err);
                        }
                    }
                }
                return Ok(());
            }
        }
    }
    signal_group(pgid, Signal::SIGINT)
}

/// Sends `SIGINT` to every process in `pgid`'s group.
#[cfg(not(target_os = "linux"))]
pub(crate) fn interrupt_group(pgid: Pid) -> Result<(), SignalError> {
    signal_group(pgid, Signal::SIGINT)
}

#[cfg(target_os = "linux")]
fn is_bwrap_supervisor(pgid: Pid) -> bool {
    procfs::process::Process::new(pgid.as_i32())
        .and_then(|proc| proc.stat())
        .is_ok_and(|stat| stat.comm == "bwrap")
}

fn emergency_kill(pgid: Pid, cause: GroupError) -> GroupError {
    match signal_group(pgid, Signal::SIGKILL) {
        Ok(()) => cause,
        Err(signal) => GroupError::EmergencyKill {
            pgid,
            cause: Box::new(cause),
            signal,
        },
    }
}

#[cfg(target_os = "linux")]
fn inspect(pgid: Pid) -> io::Result<Vec<Member>> {
    use procfs::process::{all_processes, ProcState};
    use procfs::ProcError;

    let processes = all_processes().map_err(proc_error)?;
    let mut members = Vec::new();
    for process in processes {
        let process = match process {
            Ok(process) => process,
            Err(ProcError::NotFound(_)) => continue,
            Err(error) => return Err(proc_error(error)),
        };
        let stat = match process.stat() {
            Ok(stat) => stat,
            Err(ProcError::NotFound(_)) => continue,
            Err(error) => return Err(proc_error(error)),
        };
        if stat.pgrp != pgid.as_i32() {
            continue;
        }
        let state = match stat.state().map_err(proc_error)? {
            ProcState::Stopped | ProcState::Tracing => State::Stopped,
            ProcState::Zombie | ProcState::Dead => State::Terminated,
            ProcState::Running
            | ProcState::Sleeping
            | ProcState::Waiting
            | ProcState::Wakekill
            | ProcState::Waking
            | ProcState::Parked
            | ProcState::Idle => State::Running,
        };
        members.push(Member {
            pid: stat.pid,
            state,
        });
    }
    members.sort_by_key(|member| member.pid);
    Ok(members)
}

#[cfg(target_os = "linux")]
fn proc_error(error: procfs::ProcError) -> io::Error {
    io::Error::other(error)
}

#[cfg(target_os = "macos")]
fn inspect(pgid: Pid) -> io::Result<Vec<Member>> {
    use libproc::bsd_info::BSDInfo;
    use libproc::proc_pid::pidinfo;

    let pids = pids_in_group(pgid)?;
    let mut members = Vec::new();
    for pid in pids {
        let info = match pidinfo::<BSDInfo>(pid as i32, 0) {
            Ok(info) => info,
            Err(error) => {
                // libproc reads the errno of the failed `proc_pidinfo` into
                // its message and leaves it set. It is read here before any
                // other call can replace it.
                let answer = errno::errno();
                let process = Pid::try_from(pid).ok();
                if process.is_some_and(|pid| liveness(pid) == Liveness::Dead) {
                    continue;
                }
                // libproc can list a process immediately before it becomes
                // a zombie, and then `proc_pidinfo` answers ESRCH. A zombie
                // still answers `kill`, so the errno of `proc_pidinfo` is
                // what says it no longer executes. Keep that fact in the
                // snapshot so the next observation still has to confirm
                // stable membership.
                if answer == errno::Errno(libc::ESRCH) {
                    members.push(Member {
                        pid: pid as i32,
                        state: State::Terminated,
                    });
                    continue;
                }
                return Err(io::Error::other(format!(
                    "libproc could not inspect process {pid}: {error}"
                )));
            }
        };
        if info.pbi_pgid != pgid.as_i32() as u32 {
            continue;
        }
        let state = match info.pbi_status {
            libc::SSTOP => State::Stopped,
            libc::SZOMB => State::Terminated,
            _ => State::Running,
        };
        members.push(Member {
            pid: info.pbi_pid as i32,
            state,
        });
    }
    members.sort_by_key(|member| member.pid);
    Ok(members)
}

#[cfg(target_os = "macos")]
fn pids_in_group(pgid: Pid) -> io::Result<Vec<u32>> {
    use errno::{set_errno, Errno};
    use libproc::processes::{pids_by_type, ProcFilter};

    // libproc treats a zero-byte result as an error when errno is nonzero.
    // proc_listpids can legitimately return zero for an empty group without
    // clearing the thread-local errno left by an unrelated earlier call.
    set_errno(Errno(0));
    let pids = pids_by_type(ProcFilter::ByProgramGroup {
        pgrpid: pgid.as_i32() as u32,
    })?;
    Ok(pids)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn inspect(_pgid: Pid) -> io::Result<Vec<Member>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process-group inspection is only implemented for Linux and macOS",
    ))
}

#[cfg(test)]
mod tests;
