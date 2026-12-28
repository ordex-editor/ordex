//! Liveness coverage for the editor while a language server misbehaves.
//!
//! Language-server traffic runs on worker threads so the editor keeps drawing and
//! reading keys while a server is slow. A server that accepts the connection and
//! then stops draining its stdin must therefore cost nothing but language
//! features: the buffer stays editable and the screen stays live.

#![allow(
    clippy::disallowed_methods,
    reason = "test threads wait for short helper commands, and no editor runs on those threads"
)]

use std::path::Path;
use std::process::Command;
use std::time::Duration;
use test_utils::{PtySession, PtySessionConfig, TempTree, wait_for_write_confirmation};

/// Source of the fake language server this suite puts on `PATH`.
const NON_DRAINING_SERVER_SOURCE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/non_draining_lsp_server.rs"
);

/// Environment variable the fake server reads to pick when it stops reading.
const WEDGE_POINT_VARIABLE: &str = "ORDEX_FAKE_LSP_WEDGE_AFTER";

/// Environment variable naming the directory the fake server signals this suite through.
const SIGNAL_DIRECTORY_VARIABLE: &str = "ORDEX_FAKE_LSP_SIGNAL_DIR";

/// File the fake server creates once it holds a definition request it will not answer.
const REQUEST_PENDING_FILE: &str = "definition-pending";

/// File the fake server creates once the editor has opened a document.
const DOCUMENT_OPEN_FILE: &str = "document-open";

/// Source of the fake `cargo` that answers only once a test releases it.
const SLOW_CARGO_SOURCE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/slow_cargo.rs");

/// File the fake `cargo` keeps growing for as long as it runs.
const CARGO_HEARTBEAT_FILE: &str = "cargo-heartbeat";

/// File a test creates to let the fake `cargo` answer.
const CARGO_RELEASE_FILE: &str = "cargo-release";

/// File the fake server's helper process keeps growing for as long as it runs.
const HELPER_HEARTBEAT_FILE: &str = "helper-heartbeat";

/// Time a wedged write needs to reach the pipe and stay there.
///
/// The keystroke that probes for liveness has to arrive after the document write
/// has actually blocked, otherwise it is answered before the transport is
/// contended at all and the assertion proves nothing.
const WEDGE_SETTLE_DELAY: Duration = Duration::from_secs(2);

/// Return the path of the Ordex binary built for this test run.
fn ordex_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ordex")
}

/// Compile the fixture `source` into the program `executable`.
///
/// Building it here rather than declaring a Cargo target keeps a test-only helper
/// out of the binaries Ordex ships, and `rustc` is already required to reach this
/// test at all.
fn compile_fixture(source: &str, executable: &Path) {
    let output = Command::new("rustc")
        .args(["--edition", "2024", "-o"])
        .arg(executable)
        .arg(source)
        .output()
        .expect("run rustc");
    assert!(
        output.status.success(),
        "compiling {source} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Open a Cargo project on a source file large enough to overflow the server pipe.
///
/// The document notification Ordex sends for this file is far past the 64 KiB
/// pipe buffer, so a server that never reads leaves the write blocked mid-payload.
/// `wedge_point` selects how far the server plays along before it stops reading.
fn spawn_editor_against_non_draining_server(
    tools: &TempTree,
    project: &TempTree,
    wedge_point: &str,
) -> PtySession {
    // Ordex looks the server up on `PATH` under this name.
    compile_fixture(
        NON_DRAINING_SERVER_SOURCE,
        &tools.path().join("rust-analyzer"),
    );

    project
        .write_file(
            "Cargo.toml",
            "[package]\nname = \"liveness\"\nversion = \"0.1.0\"\n",
        )
        .expect("write manifest");
    let mut source = String::from("fn main() {}\n");
    for index in 0..8_000 {
        source.push_str(&format!(
            "// filler line {index} padded out so the payload passes the pipe buffer\n"
        ));
    }
    project
        .write_file("src/main.rs", &source)
        .expect("write source");

    let source_path = project.path().join("src/main.rs");
    let search_path = format!(
        "{}:{}",
        tools.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    PtySession::spawn(
        ordex_bin(),
        &[source_path.to_string_lossy().as_ref()],
        PtySessionConfig {
            current_dir: Some(project.path().to_path_buf()),
            env: vec![
                ("PATH".to_string(), search_path),
                (WEDGE_POINT_VARIABLE.to_string(), wedge_point.to_string()),
                (
                    SIGNAL_DIRECTORY_VARIABLE.to_string(),
                    tools.path().display().to_string(),
                ),
            ],
            ..Default::default()
        },
    )
    .expect("spawn ordex")
}

/// Assert the editor still answers the keyboard by switching into insert mode.
fn assert_editor_answers_keys(session: &mut PtySession) {
    session.send_text("i").expect("send insert key");
    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("INSERT ")
        })
        .expect("editor must react to keystrokes while the server is wedged");
}

#[test]
fn test_opening_frame_precedes_language_server_traffic() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session = spawn_editor_against_non_draining_server(&tools, &project, "initialize");

    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("NORMAL ")
                && snapshot.row_trimmed_ends_with(1, "fn main() {}")
        })
        .expect("opening frame must not wait for language-server traffic");
}

/// Editing must stay possible while a language server refuses to read its stdin.
///
/// The `didOpen` payload outgrows the pipe buffer, so a client that writes it
/// from a thread holding a session lock parks every later user of that lock,
/// including the editor's own event loop.
#[test]
fn test_editor_stays_responsive_while_language_server_stops_reading() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session = spawn_editor_against_non_draining_server(&tools, &project, "initialize");

    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("NORMAL ")
        })
        .expect("opening frame must be painted");

    std::thread::sleep(WEDGE_SETTLE_DELAY);
    assert_editor_answers_keys(&mut session);
}

/// A server that wedges only after the document is open must not freeze editing.
///
/// One edit is enough: the debounced `didChange` carries the whole file, so it
/// blocks on the pipe exactly like the opening notification would, and the
/// editor must still return to normal mode and take the next key.
#[test]
fn test_editor_stays_responsive_after_editing_against_a_wedged_server() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session = spawn_editor_against_non_draining_server(&tools, &project, "did_open");

    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("NORMAL ")
        })
        .expect("opening frame must be painted");

    session.send_text("ix").expect("insert one character");
    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.row_trimmed_ends_with(1, "xfn main() {}")
        })
        .expect("the edit must land in the buffer");
    session.send_escape().expect("leave insert mode");
    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("NORMAL ")
        })
        .expect("editor must return to normal mode");

    std::thread::sleep(WEDGE_SETTLE_DELAY);
    assert_editor_answers_keys(&mut session);
}

/// Saving must not freeze the editor when a watching server stops reading.
///
/// The server registers a watcher for the whole workspace and then wedges, so
/// the save path has both a `didSave` and a `didChangeWatchedFiles` to deliver
/// from the editor's own thread.
#[test]
fn test_editor_stays_responsive_after_saving_against_a_wedged_server() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session = spawn_editor_against_non_draining_server(&tools, &project, "watched_files");

    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("NORMAL ")
        })
        .expect("opening frame must be painted");

    session.send_text("ix").expect("insert one character");
    session.send_escape().expect("leave insert mode");
    session.send_text(":w").expect("start the write command");
    session.send_enter().expect("run the write command");
    wait_for_write_confirmation(&mut session);

    std::thread::sleep(WEDGE_SETTLE_DELAY);
    assert_editor_answers_keys(&mut session);
}

/// The editor must answer keys while a lookup waits on a server that never replies.
///
/// The server keeps reading but answers nothing after the handshake. An editor
/// that waits for the definition response on its own thread, or behind a lock
/// that thread needs, stops reacting to keys until the server answers.
#[test]
fn test_editor_answers_keys_while_a_lookup_is_pending() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session =
        spawn_editor_against_non_draining_server(&tools, &project, "unanswered_definition");

    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("NORMAL ")
        })
        .expect("opening frame must be painted");

    // "Resolving definition..." is a one-frame flash, so the server reports
    // the pending request itself. Waiting through `wait_until` keeps reading
    // the screen, so the editor never blocks on a full terminal.
    session.send_text("gd").expect("request definition");
    let pending_marker = tools.path().join(REQUEST_PENDING_FILE);
    session
        .wait_until(Duration::from_secs(10), |_| pending_marker.exists())
        .expect("the definition request must reach the server");
    assert_editor_answers_keys(&mut session);
}

/// A lookup pending when the server exits must fail instead of waiting forever.
///
/// The server exits as soon as it reads the definition request, without
/// answering it. A client that only learns about failures from responses
/// never reports one.
#[test]
fn test_pending_lookup_fails_once_the_language_server_exits() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session =
        spawn_editor_against_non_draining_server(&tools, &project, "exit_on_definition");

    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("NORMAL ")
        })
        .expect("opening frame must be painted");

    session.send_text("gd").expect("request definition");
    session
        .wait_until(Duration::from_secs(15), |snapshot| {
            snapshot.message_line_contains("language server transport closed")
        })
        .expect("the closed transport must fail the pending lookup");
}

/// Quitting must not wait on a language server that stopped answering.
///
/// The `shutdown` request is the last thing Ordex asks a server for, and a
/// wedged one never replies, so an editor that waits for that reply never
/// reaches its own exit.
#[test]
fn test_editor_exits_while_the_language_server_is_wedged() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session = spawn_editor_against_non_draining_server(&tools, &project, "did_open");

    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("NORMAL ")
        })
        .expect("opening frame must be painted");

    session.send_text("ix").expect("insert one character");
    session.send_escape().expect("leave insert mode");
    std::thread::sleep(WEDGE_SETTLE_DELAY);

    session.send_text(":").expect("open the command line");
    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("COMMAND ")
        })
        .expect("command line must open");
    session.send_text("q!").expect("type the quit command");
    session
        .wait_until(Duration::from_secs(10), |snapshot| snapshot.contains(":q!"))
        .expect("the quit command must be typed");
    session.send_enter().expect("run the quit command");

    session
        .wait_for_exit(Duration::from_secs(15))
        .expect("editor must exit while the server is wedged");
}

/// Quit without saving, and wait for the editor process to end.
///
/// The bound leaves room for the shutdown windows a silent server is given.
fn quit_and_wait_for_exit(session: &mut PtySession) {
    session.send_text(":q!").expect("type the quit command");
    session
        .wait_until(Duration::from_secs(10), |snapshot| snapshot.contains(":q!"))
        .expect("the quit command must be typed");
    session.send_enter().expect("run the quit command");
    session
        .wait_for_exit(Duration::from_secs(15))
        .expect("editor must exit although another process holds the server's pipes");
}

/// Open the editor against a server whose helper process holds its pipes.
fn spawn_editor_with_running_helper(
    tools: &TempTree,
    project: &TempTree,
    wedge_point: &str,
) -> PtySession {
    let mut session = spawn_editor_against_non_draining_server(tools, project, wedge_point);
    let heartbeat = tools.path().join(HELPER_HEARTBEAT_FILE);
    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("NORMAL ") && heartbeat_length(&heartbeat) > 0
        })
        .expect("the editor must open and the helper must run");
    session
}

/// Return how many beats the helper process has written to `heartbeat` so far.
fn heartbeat_length(heartbeat: &Path) -> u64 {
    std::fs::metadata(heartbeat).map_or(0, |metadata| metadata.len())
}

/// Quitting must not wait for a process that inherited the server's pipes.
///
/// The helper leaves the server's process group, so killing the server and its
/// group leaves both pipes open. An editor that waits for them to close never exits.
#[test]
fn test_editor_exits_while_a_helper_process_holds_the_server_pipes() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session = spawn_editor_with_running_helper(&tools, &project, "helper_outside_group");

    quit_and_wait_for_exit(&mut session);
}

/// Quitting must also end the processes a wedged server started in its group.
///
/// An editor that kills only the server process leaves its helper running.
#[test]
fn test_quitting_kills_the_helper_processes_of_a_wedged_server() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session = spawn_editor_with_running_helper(&tools, &project, "helper_in_group");

    quit_and_wait_for_exit(&mut session);

    let heartbeat = tools.path().join(HELPER_HEARTBEAT_FILE);
    let length_at_exit = heartbeat_length(&heartbeat);
    // A surviving helper beats many times during this pause.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        heartbeat_length(&heartbeat),
        length_at_exit,
        "the helper must not outlive the editor"
    );
}

/// Lookups must keep getting answers after a server crashed and left a helper behind.
///
/// The helper keeps the crashed server's stdout open. A session that waits for
/// it to close before it reports the crash answers no later lookup.
#[test]
fn test_lookups_are_answered_after_a_crash_leaves_a_helper_running() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session =
        spawn_editor_with_running_helper(&tools, &project, "exit_on_definition_with_helper");

    // The open stdout hides the crash until a later request fails to reach the
    // server, so the lookup is repeated until one reports it.
    let reported = (0..10).any(|_| {
        session.send_text("gd").expect("request definition");
        session
            .wait_until(Duration::from_secs(1), |snapshot| {
                snapshot.message_line_contains("language server transport closed")
            })
            .is_ok()
    });
    assert!(reported, "a lookup must report the crashed server");
}

/// Open the editor with a `cargo` that stays silent until a test releases it.
///
/// Returns once the editor has painted its opening frame and `cargo` runs.
fn spawn_editor_with_slow_cargo(tools: &TempTree, project: &TempTree) -> PtySession {
    compile_fixture(SLOW_CARGO_SOURCE, &tools.path().join("cargo"));
    let mut session =
        spawn_editor_against_non_draining_server(tools, project, "unanswered_definition");
    let heartbeat = tools.path().join(CARGO_HEARTBEAT_FILE);
    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.status_line_contains("NORMAL ") && heartbeat_length(&heartbeat) > 0
        })
        .expect("the editor must open and ask cargo for the workspace");
    session
}

/// The editor must answer keys while `cargo metadata` runs, however long it takes.
///
/// Rustup installs a missing toolchain before it runs Cargo, which takes minutes.
/// What the editor held back meanwhile must reach the server once Cargo answers.
#[test]
fn test_editor_answers_keys_while_cargo_metadata_runs() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session = spawn_editor_with_slow_cargo(&tools, &project);

    session.send_text("i").expect("send insert key");
    session
        .wait_until(Duration::from_secs(1), |snapshot| {
            snapshot.status_line_contains("INSERT ")
        })
        .expect("editor must react to keystrokes while cargo runs");
    session.exit_to_normal_mode(Duration::from_secs(1));
    let document_open = tools.path().join(DOCUMENT_OPEN_FILE);
    assert!(
        !document_open.exists(),
        "no server can start before its workspace is known"
    );

    std::fs::write(tools.path().join(CARGO_RELEASE_FILE), b"").expect("release cargo");
    session
        .wait_until(Duration::from_secs(10), |_| document_open.exists())
        .expect("the document must reach the server once cargo has answered");
}

/// A definition asked for while `cargo metadata` runs must be looked up afterwards.
///
/// The overlay names what the lookup waits for, and only while it waits.
#[test]
fn test_lookup_waits_for_cargo_metadata_and_the_overlay_says_so() {
    const WAITING_LINE: &str = "rust-analyzer: waiting for cargo metadata";
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session = spawn_editor_with_slow_cargo(&tools, &project);

    session.send_text("gd").expect("request definition");
    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            snapshot.any_row_contains(WAITING_LINE)
        })
        .expect("the overlay must say that cargo holds the server up");

    std::fs::write(tools.path().join(CARGO_RELEASE_FILE), b"").expect("release cargo");
    let request_pending = tools.path().join(REQUEST_PENDING_FILE);
    session
        .wait_until(Duration::from_secs(10), |snapshot| {
            request_pending.exists() && !snapshot.any_row_contains(WAITING_LINE)
        })
        .expect("the lookup must reach the server and the overlay must clear");
}

/// Quitting while `cargo metadata` runs must end both the editor and Cargo.
#[test]
fn test_quitting_kills_a_running_cargo_metadata() {
    let tools = TempTree::with_prefix("ordex_liveness_bin").expect("create tool tree");
    let project = TempTree::with_prefix("ordex_liveness_project").expect("create project");
    let mut session = spawn_editor_with_slow_cargo(&tools, &project);

    quit_and_wait_for_exit(&mut session);

    let heartbeat = tools.path().join(CARGO_HEARTBEAT_FILE);
    let length_at_exit = heartbeat_length(&heartbeat);
    // A surviving cargo beats many times during this pause.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        heartbeat_length(&heartbeat),
        length_at_exit,
        "cargo must not outlive the editor"
    );
}
