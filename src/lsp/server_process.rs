//! Language-server child process together with the processes it starts.

use crate::unsafe_process::{has_exited, kill_process_group};
use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command};
use std::thread;
use std::time::{Duration, Instant};

/// Running language server that leads its own process group.
///
/// Dropping it is the only way to end it, which kills the whole group. Helpers
/// and wrapper scripts therefore end with the server.
pub(super) struct ServerProcess(Child);

impl ServerProcess {
    /// Delay between two checks for a server that is exiting on its own.
    const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

    /// Start `command` as the leader of a new process group.
    pub(super) fn spawn(command: &mut Command) -> io::Result<Self> {
        command.process_group(0).spawn().map(Self)
    }

    /// Take the server's stdin, when it is piped and was not taken before.
    pub(super) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.0.stdin.take()
    }

    /// Take the server's stdout, when it is piped and was not taken before.
    pub(super) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.0.stdout.take()
    }

    /// Give the server up to `grace` to exit on its own, then end its whole group.
    pub(super) fn stop(self, grace: Duration) {
        let deadline = Instant::now() + grace;
        // Reaping the server here would free its process id before the group is killed.
        while !has_exited(&self.0).unwrap_or(true) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            thread::sleep(remaining.min(Self::EXIT_POLL_INTERVAL));
        }
    }
}

impl Drop for ServerProcess {
    /// Kill every process left in the server's group and reap the server.
    fn drop(&mut self) {
        let _ = kill_process_group(&self.0);
        // A server that moved itself to another group is only reached directly.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::process::Stdio;

    /// Start `script` in a shell whose stdout is piped.
    fn spawn_shell(script: &str) -> ServerProcess {
        ServerProcess::spawn(
            Command::new("sh")
                .args(["-c", script])
                .stdin(Stdio::null())
                .stdout(Stdio::piped()),
        )
        .expect("start sh")
    }

    /// Stopping a server that already exited must still end what it left running.
    ///
    /// The background `sleep` holds stdout open, so the read ends early only if
    /// the group was killed.
    #[test]
    fn test_stop_kills_the_group_of_a_server_that_exited() {
        let mut server = spawn_shell("sleep 30 &");
        let mut stdout = server.take_stdout().expect("piped stdout");
        let started = Instant::now();

        server.stop(Duration::from_secs(10));

        stdout.read_to_end(&mut Vec::new()).expect("read stdout");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the background process must end with the server"
        );
    }

    /// A server that does not exit must be killed once its grace period ends.
    #[test]
    fn test_stop_kills_a_server_that_outlasts_its_grace_period() {
        let server = spawn_shell("sleep 30");
        let started = Instant::now();

        server.stop(Duration::from_millis(50));

        assert!(
            started.elapsed() < Duration::from_secs(10),
            "stopping must not wait for the server to finish"
        );
    }
}
