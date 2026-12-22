//! Process-group helpers that wrap raw process calls safely.
#![allow(unsafe_code)]

use std::io;
use std::process::Child;

/// Return whether `child` has exited, without reaping it.
///
/// Returns `true` once the child has exited, and `false` while it still runs. A
/// child that is not reaped keeps its process id, so its group can still be killed.
pub(crate) fn has_exited(child: &Child) -> io::Result<bool> {
    // SAFETY: `siginfo_t` is a plain C struct of integers and pointers, for which
    // all-zero bytes are a valid value.
    let mut information: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `information` is a valid, writable `siginfo_t` for the whole call, and
    // `WNOWAIT` leaves the child for `child` to reap.
    let status = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut information,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    // `waitid` leaves the signal number zero while the child is still running.
    Ok(information.si_signo != 0)
}

/// Send SIGKILL to every process in the group that `leader` leads.
///
/// Fails without sending anything when `leader` was already reaped, because its id
/// may name an unrelated group by then.
pub(crate) fn kill_process_group(leader: &Child) -> io::Result<()> {
    // Whether the leader exited does not matter, only that it can still be waited for.
    has_exited(leader)?;
    // SAFETY: `killpg` takes two integers and touches no memory of this process.
    let status = unsafe { libc::killpg(leader.id() as libc::pid_t, libc::SIGKILL) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    /// A reaped leader must be refused before any signal is sent.
    ///
    /// Sending the signal anyway would fail with `ESRCH` here, not `ECHILD`.
    #[test]
    fn test_kill_process_group_refuses_a_reaped_leader() {
        let mut leader = Command::new("true")
            .process_group(0)
            .spawn()
            .expect("start true");
        leader.wait().expect("reap the leader");

        let error = kill_process_group(&leader).expect_err("a reaped leader must be refused");

        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
    }
}
