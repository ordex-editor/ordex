//! Workspace resolution that never makes the editor thread wait for a subprocess.
//!
//! The editor thread holds a [`WorkspaceResolver`], which answers from the
//! filesystem and from its cache. Whatever needs Cargo goes to the resolver
//! thread, which is the only place that waits for `cargo metadata`.

use super::{ProjectWorkspace, WorkspaceDetection, WorkspaceError, locate_workspace, rust};
use crate::lsp::process_group::ProcessGroup;
use crate::lsp::progress::WaitingServer;
use crate::lsp::server::LspServerDescriptor;
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdout, Output, Stdio};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// What the resolver knows about the workspace of one file.
#[derive(Debug)]
pub(crate) enum WorkspaceLookup {
    /// The workspace is known.
    Ready(ProjectWorkspace),
    /// Cargo is still resolving the workspace of `manifest_path`.
    Pending { manifest_path: PathBuf },
}

/// End of one resolution that a lookup reported as pending.
#[derive(Debug)]
pub(crate) struct FinishedResolution {
    /// Manifest whose workspace was being resolved.
    pub(crate) manifest_path: PathBuf,
    /// Whether the workspace is known, or why it could not be resolved.
    pub(crate) result: Result<(), WorkspaceError>,
}

/// One workspace Cargo named, together with the manifest state behind it.
struct KnownWorkspace {
    /// Manifest modification time observed when the resolution was requested.
    manifest_modified: Option<SystemTime>,
    /// Workspace Cargo reported for that manifest.
    workspace: ProjectWorkspace,
}

/// One resolution the resolver thread has not answered yet.
struct RunningResolution {
    /// Manifest modification time observed when the resolution was requested.
    manifest_modified: Option<SystemTime>,
    /// Server that cannot start before the resolution ends.
    server_name: &'static str,
    /// Instant at which the resolution was requested.
    requested_at: Instant,
}

/// Message the resolver thread takes from its mailbox.
enum ResolverMessage {
    /// Ask Cargo for the workspace of one manifest.
    Resolve { manifest_path: PathBuf },
    /// The running `cargo` closed both of its output pipes.
    CargoOutput { stdout: Vec<u8>, stderr: Vec<u8> },
    /// Kill the running `cargo` and end the thread.
    Stop,
}

/// Answer of the resolver thread for one manifest.
struct CargoAnswer {
    /// Manifest the answer is about.
    manifest_path: PathBuf,
    /// Workspace Cargo named, or why it named none.
    result: Result<ProjectWorkspace, WorkspaceError>,
}

/// Editor-side end of workspace resolution.
///
/// None of its methods waits, except that dropping it waits briefly for the
/// thread to kill a running `cargo`.
pub(crate) struct WorkspaceResolver {
    /// Workspaces Cargo already named, by manifest path.
    known: HashMap<PathBuf, KnownWorkspace>,
    /// Resolutions the thread has not answered yet, by manifest path.
    running: HashMap<PathBuf, RunningResolution>,
    /// Sending side of the resolver thread's mailbox.
    mailbox: Sender<ResolverMessage>,
    /// Answers of the resolver thread. The channel closes when the thread ends.
    answers: Receiver<CargoAnswer>,
}

impl WorkspaceResolver {
    /// How long a resolution runs before the overlay mentions it.
    const STATUS_DELAY: Duration = Duration::from_secs(1);
    /// Longest wait for the thread to kill a running `cargo` when the editor quits.
    const STOP_TIMEOUT: Duration = Duration::from_millis(500);

    /// Create a resolver with an empty cache and start its thread.
    pub(crate) fn new() -> Self {
        let (mailbox, messages) = mpsc::channel();
        let (answer_sender, answers) = mpsc::channel();
        let resolver_thread = ResolverThread {
            messages,
            mailbox: mailbox.clone(),
            answers: answer_sender,
            queued: VecDeque::new(),
        };
        thread::spawn(move || resolver_thread.run());
        Self {
            known: HashMap::new(),
            running: HashMap::new(),
            mailbox,
            answers,
        }
    }

    /// Return the workspace of `path` for `server`, or start resolving it.
    ///
    /// A pending answer is followed by one [`FinishedResolution`] from [`Self::poll`].
    pub(crate) fn resolve(
        &mut self,
        path: &Path,
        server: &'static LspServerDescriptor,
    ) -> Result<WorkspaceLookup, WorkspaceError> {
        let manifest_path = match locate_workspace(path, server)? {
            WorkspaceDetection::Found(workspace) => return Ok(WorkspaceLookup::Ready(workspace)),
            WorkspaceDetection::NeedsCargo { manifest_path } => manifest_path,
        };
        if let Some(workspace) = self.known_workspace(&manifest_path) {
            return Ok(WorkspaceLookup::Ready(workspace.clone()));
        }
        // A manifest that is already being resolved needs no second Cargo process.
        if !self.running.contains_key(&manifest_path) {
            // Reading the time before Cargo starts makes an edit during the
            // resolution expire its answer.
            let running = RunningResolution {
                manifest_modified: rust::manifest_modified(&manifest_path),
                server_name: server.display_name,
                requested_at: Instant::now(),
            };
            let request = ResolverMessage::Resolve {
                manifest_path: manifest_path.clone(),
            };
            if self.mailbox.send(request).is_err() {
                return Err(resolver_stopped_error(&manifest_path));
            }
            self.running.insert(manifest_path.clone(), running);
        }
        Ok(WorkspaceLookup::Pending { manifest_path })
    }

    /// Return the workspace of `path` for `server` when it is known already.
    ///
    /// This never starts a resolution.
    pub(crate) fn resolved(
        &self,
        path: &Path,
        server: &LspServerDescriptor,
    ) -> Option<ProjectWorkspace> {
        match locate_workspace(path, server).ok()? {
            WorkspaceDetection::Found(workspace) => Some(workspace),
            WorkspaceDetection::NeedsCargo { manifest_path } => {
                self.known_workspace(&manifest_path).cloned()
            }
        }
    }

    /// Return the next resolution that ended since the last call, if any.
    pub(crate) fn poll(&mut self) -> Option<FinishedResolution> {
        match self.answers.try_recv() {
            Ok(answer) => Some(self.record(answer)),
            Err(TryRecvError::Empty) => None,
            // Only a panic ends the thread this early, and nothing else would
            // ever end the resolutions it left behind.
            Err(TryRecvError::Disconnected) => {
                let manifest_path = self.running.keys().next()?.clone();
                self.running.remove(&manifest_path);
                Some(FinishedResolution {
                    result: Err(resolver_stopped_error(&manifest_path)),
                    manifest_path,
                })
            }
        }
    }

    /// Return whether a resolution is still running.
    ///
    /// Returns `true` while [`Self::poll`] has at least one more resolution to
    /// report, and `false` when nothing waits for Cargo.
    pub(crate) fn is_busy(&self) -> bool {
        !self.running.is_empty()
    }

    /// Return the servers held up at `now` for long enough to tell the user.
    pub(crate) fn waiting_servers(&self, now: Instant) -> Vec<WaitingServer> {
        let mut server_names = self
            .running
            .values()
            .filter(|running| {
                now.saturating_duration_since(running.requested_at) >= Self::STATUS_DELAY
            })
            .map(|running| running.server_name)
            .collect::<Vec<_>>();
        // Several projects can wait for the same server, which reads as one line.
        server_names.sort_unstable();
        server_names.dedup();
        server_names
            .into_iter()
            .map(|server_name| WaitingServer {
                server_name,
                reason: rust::WAITING_STATUS,
            })
            .collect()
    }

    /// Return the workspace Cargo named for `manifest_path`, unless the manifest changed since.
    fn known_workspace(&self, manifest_path: &Path) -> Option<&ProjectWorkspace> {
        let known = self.known.get(manifest_path)?;
        (known.manifest_modified == rust::manifest_modified(manifest_path))
            .then_some(&known.workspace)
    }

    /// Remember one answer and report the end of its resolution.
    ///
    /// Failures are not remembered, so a transient Cargo error does not stick
    /// for the whole session.
    fn record(&mut self, answer: CargoAnswer) -> FinishedResolution {
        let CargoAnswer {
            manifest_path,
            result,
        } = answer;
        let running = self.running.remove(&manifest_path);
        let result = result.map(|workspace| {
            let known = KnownWorkspace {
                manifest_modified: running.and_then(|running| running.manifest_modified),
                workspace,
            };
            self.known.insert(manifest_path.clone(), known);
        });
        FinishedResolution {
            manifest_path,
            result,
        }
    }
}

impl Drop for WorkspaceResolver {
    /// Have the thread kill a running `cargo`, without waiting for `cargo` to finish.
    fn drop(&mut self) {
        // A thread that already ended has nothing left to kill.
        let _ = self.mailbox.send(ResolverMessage::Stop);
        let deadline = Instant::now() + Self::STOP_TIMEOUT;
        // The channel closes once the thread has killed `cargo`. A thread that
        // misses the deadline is abandoned.
        while self
            .answers
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
        {}
    }
}

/// Build the error for a resolution that no thread is left to run.
fn resolver_stopped_error(manifest_path: &Path) -> WorkspaceError {
    WorkspaceError::cargo_metadata(manifest_path, "the workspace resolver stopped")
}

/// State of the thread that runs `cargo metadata`, one manifest at a time.
struct ResolverThread {
    /// Receiving side of the mailbox.
    messages: Receiver<ResolverMessage>,
    /// Sending side of the mailbox, for the threads that read Cargo's output.
    mailbox: Sender<ResolverMessage>,
    /// Channel that carries the answers to the editor thread.
    answers: Sender<CargoAnswer>,
    /// Manifests requested while Cargo was running for another one.
    queued: VecDeque<PathBuf>,
}

impl ResolverThread {
    /// Answer requests until the editor asks this thread to stop.
    fn run(mut self) {
        while let Some(manifest_path) = self.next_manifest() {
            let result = match self.query_cargo(&manifest_path) {
                Some(result) => result,
                None => return,
            };
            let answer = CargoAnswer {
                manifest_path,
                result,
            };
            if self.answers.send(answer).is_err() {
                return;
            }
        }
    }

    /// Wait for the next message, however long it takes.
    #[allow(
        clippy::disallowed_methods,
        reason = "runs on the resolver thread, never the editor thread, and has nothing to do \
                  until a message arrives; the editor ends it by sending `Stop`"
    )]
    fn next_message(&self) -> ResolverMessage {
        // This thread holds a sender itself, so the mailbox never closes.
        self.messages.recv().unwrap_or(ResolverMessage::Stop)
    }

    /// Return the next manifest to resolve, or `None` once the thread must stop.
    fn next_manifest(&mut self) -> Option<PathBuf> {
        if let Some(manifest_path) = self.queued.pop_front() {
            return Some(manifest_path);
        }
        loop {
            match self.next_message() {
                ResolverMessage::Resolve { manifest_path } => return Some(manifest_path),
                ResolverMessage::CargoOutput { .. } => {}
                ResolverMessage::Stop => return None,
            }
        }
    }

    /// Ask Cargo which workspace owns `manifest_path`.
    ///
    /// Returns `None` when the thread must stop, after killing Cargo.
    fn query_cargo(
        &mut self,
        manifest_path: &Path,
    ) -> Option<Result<ProjectWorkspace, WorkspaceError>> {
        if !rust::cargo_available() {
            return Some(rust::workspace_beside_manifest(manifest_path));
        }
        let mut cargo = match ProcessGroup::spawn(
            rust::metadata_command(manifest_path)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        ) {
            Ok(cargo) => cargo,
            Err(error) => return Some(Err(WorkspaceError::cargo_metadata(manifest_path, error))),
        };
        spawn_output_reader(
            cargo.take_stdout(),
            cargo.take_stderr(),
            self.mailbox.clone(),
        );

        // The mailbox stays served while Cargo runs, so `Stop` takes effect at once.
        loop {
            match self.next_message() {
                ResolverMessage::Resolve { manifest_path } => self.queued.push_back(manifest_path),
                ResolverMessage::Stop => return None,
                ResolverMessage::CargoOutput { stdout, stderr } => {
                    let result = cargo
                        .wait()
                        .map_err(|error| WorkspaceError::cargo_metadata(manifest_path, error))
                        .and_then(|status| {
                            let output = Output {
                                status,
                                stdout,
                                stderr,
                            };
                            rust::workspace_from_metadata(manifest_path, &output)
                        });
                    return Some(result);
                }
            }
        }
    }
}

/// Read both output pipes of `cargo` to their end, then post them to `mailbox`.
///
/// Each pipe has its own thread, because Cargo blocks once either pipe is full.
fn spawn_output_reader(
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    mailbox: Sender<ResolverMessage>,
) {
    thread::spawn(move || {
        let stderr_reader = thread::spawn(move || read_to_end(stderr));
        let stdout = read_to_end(stdout);
        #[allow(
            clippy::disallowed_methods,
            reason = "runs on the thread that reads Cargo's standard output, never the editor \
                      thread, and no other thread waits for that thread to end"
        )]
        let stderr = stderr_reader.join().unwrap_or_default();
        // The resolver thread is gone when the editor quit meanwhile.
        let _ = mailbox.send(ResolverMessage::CargoOutput { stdout, stderr });
    });
}

/// Return everything `pipe` delivers before it closes or fails.
fn read_to_end(pipe: Option<impl Read>) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        // Output cut short by an error fails to parse, which reports the problem.
        let _ = pipe.read_to_end(&mut bytes);
    }
    bytes
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::lsp::server::RUST_ANALYZER;
    use test_utils::TempTree;

    /// Resolver thread played by a test, which decides when and what Cargo answers.
    pub(crate) struct ScriptedCargo {
        /// Requests the resolver sent.
        messages: Receiver<ResolverMessage>,
        /// Channel that carries the scripted answers.
        answers: Sender<CargoAnswer>,
    }

    impl ScriptedCargo {
        /// Create a resolver together with the script that answers for its thread.
        pub(crate) fn new() -> (WorkspaceResolver, Self) {
            let (mailbox, messages) = mpsc::channel();
            let (answer_sender, answers) = mpsc::channel();
            let resolver = WorkspaceResolver {
                known: HashMap::new(),
                running: HashMap::new(),
                mailbox,
                answers,
            };
            let script = Self {
                messages,
                answers: answer_sender,
            };
            (resolver, script)
        }

        /// Return the manifests requested since the last call.
        pub(crate) fn requested_manifests(&self) -> Vec<PathBuf> {
            self.messages
                .try_iter()
                .filter_map(|message| match message {
                    ResolverMessage::Resolve { manifest_path } => Some(manifest_path),
                    ResolverMessage::CargoOutput { .. } | ResolverMessage::Stop => None,
                })
                .collect()
        }

        /// Answer that the directory of `manifest_path` is the workspace root.
        pub(crate) fn succeed(&self, manifest_path: &Path) {
            self.answer(
                manifest_path,
                rust::workspace_beside_manifest(manifest_path),
            );
        }

        /// Answer that `cargo metadata` failed with `message`.
        pub(crate) fn fail(&self, manifest_path: &Path, message: &str) {
            self.answer(
                manifest_path,
                Err(WorkspaceError::cargo_metadata(manifest_path, message)),
            );
        }

        /// Send one answer to the resolver.
        fn answer(&self, manifest_path: &Path, result: Result<ProjectWorkspace, WorkspaceError>) {
            self.answers
                .send(CargoAnswer {
                    manifest_path: manifest_path.to_path_buf(),
                    result,
                })
                .expect("the resolver should still listen");
        }
    }

    impl WorkspaceResolver {
        /// Return the workspace of `path` for `server`, waiting for Cargo when it is needed.
        pub(crate) fn wait_for_workspace(
            &mut self,
            path: &Path,
            server: &'static LspServerDescriptor,
        ) -> Result<ProjectWorkspace, WorkspaceError> {
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                match self.resolve(path, server)? {
                    WorkspaceLookup::Ready(workspace) => return Ok(workspace),
                    WorkspaceLookup::Pending { .. } => {}
                }
                thread::sleep(Duration::from_millis(5));
                // A failure is reported once here and would start over when asked again.
                while let Some(finished) = self.poll() {
                    finished.result?;
                }
            }
            panic!("cargo should answer for {}", path.display());
        }
    }

    /// Cargo project with a source file, for a resolver that a script answers.
    struct Project {
        tree: TempTree,
        manifest_path: PathBuf,
        source_path: PathBuf,
    }

    impl Project {
        /// Create a project with one manifest and one source file.
        fn new() -> Self {
            let tree = TempTree::new().expect("temp tree");
            tree.write_file("Cargo.toml", "[package]\nname = \"fixture\"\n")
                .expect("write manifest");
            tree.write_file("src/main.rs", "fn main() {}\n")
                .expect("write source");
            let root = tree.path().canonicalize().expect("canonical root");
            Self {
                manifest_path: root.join("Cargo.toml"),
                source_path: root.join("src/main.rs"),
                tree,
            }
        }

        /// Move the manifest's modification time, as an edit does.
        fn touch_manifest(&self) {
            let manifest = std::fs::File::options()
                .append(true)
                .open(self.tree.path().join("Cargo.toml"))
                .expect("open manifest");
            manifest
                .set_modified(SystemTime::now() + Duration::from_secs(60))
                .expect("move the modification time");
        }
    }

    /// Look `project` up and report whether its workspace is ready.
    ///
    /// Returns `true` when the workspace is known, and `false` when it is pending.
    fn is_ready(resolver: &mut WorkspaceResolver, project: &Project) -> bool {
        let lookup = resolver
            .resolve(&project.source_path, &RUST_ANALYZER)
            .expect("the project should be supported");
        matches!(lookup, WorkspaceLookup::Ready(_))
    }

    /// One manifest must start one Cargo process, whoever asks and however often.
    #[test]
    fn test_requests_for_one_manifest_share_one_resolution() {
        let project = Project::new();
        let (mut resolver, cargo) = ScriptedCargo::new();

        assert!(!is_ready(&mut resolver, &project));
        assert!(!is_ready(&mut resolver, &project));
        assert_eq!(
            cargo.requested_manifests(),
            [project.manifest_path.as_path()]
        );
        assert!(resolver.is_busy());

        cargo.succeed(&project.manifest_path);
        let finished = resolver.poll().expect("the resolution should end");
        assert_eq!(finished.manifest_path, project.manifest_path);
        assert_eq!(finished.result, Ok(()));
        assert!(!resolver.is_busy());

        // The cache answers from here on.
        assert!(is_ready(&mut resolver, &project));
        assert!(cargo.requested_manifests().is_empty());
    }

    /// An edited manifest can move the workspace root, so its cached answer must expire.
    #[test]
    fn test_a_manifest_change_starts_a_new_resolution() {
        let project = Project::new();
        let (mut resolver, cargo) = ScriptedCargo::new();
        assert!(!is_ready(&mut resolver, &project));
        cargo.succeed(&project.manifest_path);
        let _ = resolver.poll();
        assert!(is_ready(&mut resolver, &project));
        let _ = cargo.requested_manifests();

        project.touch_manifest();

        assert_eq!(
            resolver.resolved(&project.source_path, &RUST_ANALYZER),
            None
        );
        assert!(!is_ready(&mut resolver, &project));
        assert_eq!(
            cargo.requested_manifests(),
            [project.manifest_path.as_path()]
        );
    }

    /// A failed resolution must be tried again by the next request.
    #[test]
    fn test_a_failure_is_not_cached() {
        let project = Project::new();
        let (mut resolver, cargo) = ScriptedCargo::new();
        assert!(!is_ready(&mut resolver, &project));
        let _ = cargo.requested_manifests();

        cargo.fail(&project.manifest_path, "no network");
        let finished = resolver.poll().expect("the resolution should end");

        assert!(finished.result.is_err());
        assert!(!is_ready(&mut resolver, &project));
        assert_eq!(
            cargo.requested_manifests(),
            [project.manifest_path.as_path()]
        );
    }

    /// Asking for a known workspace must not start a resolution.
    #[test]
    fn test_resolved_never_starts_a_resolution() {
        let project = Project::new();
        let (resolver, cargo) = ScriptedCargo::new();

        assert_eq!(
            resolver.resolved(&project.source_path, &RUST_ANALYZER),
            None
        );

        assert!(cargo.requested_manifests().is_empty());
        assert!(!resolver.is_busy());
    }

    /// A resolver thread that died must fail its resolutions instead of leaving them pending.
    #[test]
    fn test_a_dead_thread_fails_its_resolutions() {
        let project = Project::new();
        let (mut resolver, cargo) = ScriptedCargo::new();
        assert!(!is_ready(&mut resolver, &project));

        {
            let _ended = cargo;
        }

        let finished = resolver.poll().expect("the resolution should end");
        assert!(finished.result.is_err());
        assert!(resolver.poll().is_none());
        assert!(
            resolver
                .resolve(&project.source_path, &RUST_ANALYZER)
                .is_err()
        );
    }

    /// Only a resolution that outlasts the delay may be reported to the user.
    #[test]
    fn test_waiting_servers_lists_only_slow_resolutions() {
        let project = Project::new();
        let (mut resolver, _cargo) = ScriptedCargo::new();
        let started = Instant::now();
        assert!(!is_ready(&mut resolver, &project));

        assert!(resolver.waiting_servers(started).is_empty());
        assert_eq!(
            resolver.waiting_servers(started + Duration::from_secs(5)),
            [WaitingServer {
                server_name: "rust-analyzer",
                reason: "waiting for cargo metadata",
            }]
        );
    }
}
