//! Fake language server that completes the handshake and then stops reading.
//!
//! It answers `initialize` so Ordex treats the session as healthy, then leaves
//! its stdin unread from the point `ORDEX_FAKE_LSP_WEDGE_AFTER` names. The
//! editor's next document notification fills the pipe buffer and the write
//! blocks part-way through the payload. Its definition modes keep reading
//! instead and never answer a request: one holds the definition request
//! forever, the other exits under it. Its helper modes also start a second
//! process that inherits the server's pipes.
//!
//! Compiled with `rustc` by `tests/lsp_liveness_test.rs`; it is a fixture rather
//! than a Cargo target so it never ends up in what Ordex ships.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// How long the process lingers after answering, holding its stdin unread.
const WEDGE_DURATION: Duration = Duration::from_secs(120);

/// Environment variable that selects when the server stops reading its stdin.
const WEDGE_POINT_VARIABLE: &str = "ORDEX_FAKE_LSP_WEDGE_AFTER";

/// Environment variable naming the directory the server signals the test through.
const SIGNAL_DIRECTORY_VARIABLE: &str = "ORDEX_FAKE_LSP_SIGNAL_DIR";

/// File the server creates once it holds a definition request it will not answer.
const REQUEST_PENDING_FILE: &str = "definition-pending";

/// File the server creates once the editor has opened a document.
const DOCUMENT_OPEN_FILE: &str = "document-open";

/// File the helper process grows by one byte per beat for as long as it runs.
const HELPER_HEARTBEAT_FILE: &str = "helper-heartbeat";

/// Time between two heartbeats of the helper process.
const HELPER_BEAT_INTERVAL: Duration = Duration::from_millis(50);

/// Argument that makes this program run as the helper process.
const HELPER_ARGUMENT: &str = "helper";

/// Request id the server uses for the capability registration it sends itself.
const REGISTRATION_REQUEST_ID: u32 = 9001;

/// Point in the conversation at which the server stops reading its stdin.
enum WedgePoint {
    /// Stop as soon as the handshake is answered, before any document arrives.
    Handshake,
    /// Keep reading until the editor opens a document, then stop.
    DocumentOpen,
    /// Read until the document opens, register a watcher for every file in the
    /// workspace, then stop, so saves have somewhere to send notifications.
    WatchedFiles,
    /// Keep reading but never answer, and announce the opened document and the
    /// first definition request so the test knows what reached the server.
    UnansweredDefinition,
    /// Keep reading but never answer, and exit on the first definition request,
    /// which closes the transport under that request.
    ExitOnDefinition,
    /// Like `DocumentOpen`, with a helper in the server's process group that
    /// holds both pipes.
    HelperInGroup,
    /// Like `DocumentOpen`, with a helper in its own process group that holds
    /// both pipes.
    HelperOutsideGroup,
    /// Like `ExitOnDefinition`, with a helper in its own process group that
    /// holds only stdout.
    ExitOnDefinitionWithHelper,
}

impl WedgePoint {
    /// Read the wedge point from the environment, defaulting to the handshake.
    fn from_environment() -> Self {
        let selection = std::env::var(WEDGE_POINT_VARIABLE).unwrap_or_default();
        match selection.as_str() {
            "did_open" => Self::DocumentOpen,
            "watched_files" => Self::WatchedFiles,
            "unanswered_definition" => Self::UnansweredDefinition,
            "exit_on_definition" => Self::ExitOnDefinition,
            "helper_in_group" => Self::HelperInGroup,
            "helper_outside_group" => Self::HelperOutsideGroup,
            "exit_on_definition_with_helper" => Self::ExitOnDefinitionWithHelper,
            _ => Self::Handshake,
        }
    }

    /// Start the helper process this wedge point asks for, if it asks for one.
    fn start_helper(&self) {
        match self {
            Self::HelperInGroup => start_helper(false, Stdio::inherit()),
            Self::HelperOutsideGroup => start_helper(true, Stdio::inherit()),
            Self::ExitOnDefinitionWithHelper => start_helper(true, Stdio::null()),
            Self::Handshake
            | Self::DocumentOpen
            | Self::WatchedFiles
            | Self::UnansweredDefinition
            | Self::ExitOnDefinition => {}
        }
    }
}

/// Return the directory the test exchanges signal files through, when it named one.
fn signal_directory() -> Option<PathBuf> {
    std::env::var_os(SIGNAL_DIRECTORY_VARIABLE).map(PathBuf::from)
}

/// Start a second process that inherits stdout, and `stdin` as given.
///
/// `own_group` moves it to its own process group, out of reach of a signal sent
/// to the server's group.
fn start_helper(own_group: bool, stdin: Stdio) {
    let heartbeat = signal_directory()
        .expect("helper modes need a signal directory")
        .join(HELPER_HEARTBEAT_FILE);
    File::create(&heartbeat).expect("create the heartbeat file");
    let mut command = Command::new(std::env::current_exe().expect("find this program"));
    command.arg(HELPER_ARGUMENT).arg(&heartbeat).stdin(stdin);
    if own_group {
        command.process_group(0);
    }
    command.spawn().expect("start the helper process");
}

/// Beat into `heartbeat` until the test removes it, holding the inherited pipes open.
fn run_helper(heartbeat: &Path) {
    let deadline = Instant::now() + WEDGE_DURATION;
    while Instant::now() < deadline {
        // Opening without `create` fails once the test has cleaned its directory up.
        let beat = OpenOptions::new()
            .append(true)
            .open(heartbeat)
            .and_then(|mut file| file.write_all(b"."));
        if beat.is_err() {
            return;
        }
        thread::sleep(HELPER_BEAT_INTERVAL);
    }
}

/// Read one LSP message and return its body, or `None` at end of stream.
fn read_message(stdin: &mut impl BufRead) -> Option<String> {
    // Header block: `Content-Length` matters, every other field is ignored, and
    // the empty line ends the block.
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if stdin.read_line(&mut line).unwrap_or(0) == 0 {
            return None;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        let lowered = trimmed.to_ascii_lowercase();
        if let Some(value) = lowered.strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }

    let mut body = vec![0u8; content_length];
    stdin.read_exact(&mut body).ok()?;
    Some(String::from_utf8_lossy(&body).into_owned())
}

/// Extract the `id` field of one JSON-RPC request body.
///
/// The handshake is the only request this server ever sees, so scanning for the
/// field beats pulling in a JSON parser.
fn request_id(body: &str) -> String {
    body.split("\"id\":")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .map(|value| value.trim().trim_end_matches('}').to_string())
        .unwrap_or_else(|| "1".to_string())
}

/// Write one framed message to stdout.
///
/// Returns `true` when the whole message reached the editor, and `false` when
/// the pipe broke, which means the editor is already gone.
fn send_message(body: &str) -> bool {
    let mut stdout = std::io::stdout();
    write!(stdout, "Content-Length: {}\r\n\r\n{}", body.len(), body)
        .and_then(|()| stdout.flush())
        .is_ok()
}

/// Read messages until the editor opens a document.
///
/// Returns `true` when the `didOpen` arrived, and `false` when the stream ended
/// first, which leaves nothing worth wedging against.
fn read_until_document_open(stdin: &mut impl BufRead) -> bool {
    while let Some(body) = read_message(stdin) {
        if body.contains("textDocument/didOpen") {
            return true;
        }
    }
    false
}

/// Create the signal file `name` for the test, when it named a directory for it.
fn announce(name: &str) {
    if let Some(signal_directory) = signal_directory() {
        let _ = std::fs::write(signal_directory.join(name), b"");
    }
}

/// Answer `initialize`, then hold stdin unread until the editor gives up on us.
fn main() {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().is_some_and(|argument| argument == HELPER_ARGUMENT) {
        let heartbeat = arguments.next().expect("the helper needs a heartbeat file");
        run_helper(Path::new(&heartbeat));
        return;
    }

    let wedge_point = WedgePoint::from_environment();
    wedge_point.start_helper();
    let mut stdin = std::io::stdin().lock();
    let Some(body) = read_message(&mut stdin) else {
        return;
    };

    let response = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"capabilities\":{{\"textDocumentSync\":1}}}}}}",
        request_id(&body)
    );
    if !send_message(&response) {
        return;
    }

    match wedge_point {
        WedgePoint::Handshake => {}
        WedgePoint::DocumentOpen | WedgePoint::HelperInGroup | WedgePoint::HelperOutsideGroup => {
            if !read_until_document_open(&mut stdin) {
                return;
            }
        }
        WedgePoint::WatchedFiles => {
            if !read_until_document_open(&mut stdin) {
                return;
            }
            let registration = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{REGISTRATION_REQUEST_ID},\
                 \"method\":\"client/registerCapability\",\
                 \"params\":{{\"registrations\":[{{\"id\":\"watch-all\",\
                 \"method\":\"workspace/didChangeWatchedFiles\",\
                 \"registerOptions\":{{\"watchers\":[{{\"globPattern\":\"**/*\"}}]}}}}]}}}}"
            );
            if !send_message(&registration) {
                return;
            }
        }
        WedgePoint::UnansweredDefinition => {
            // Reading on until the editor closes stdin keeps every later write
            // flowing, so only the unanswered request is left pending.
            while let Some(body) = read_message(&mut stdin) {
                if body.contains("textDocument/didOpen") {
                    announce(DOCUMENT_OPEN_FILE);
                }
                if body.contains("textDocument/definition") {
                    announce(REQUEST_PENDING_FILE);
                }
            }
            return;
        }
        WedgePoint::ExitOnDefinition | WedgePoint::ExitOnDefinitionWithHelper => {
            while let Some(body) = read_message(&mut stdin) {
                if body.contains("textDocument/definition") {
                    // Returning closes both pipes, which is how the editor
                    // learns that this request will never be answered.
                    return;
                }
            }
            return;
        }
    }

    thread::sleep(WEDGE_DURATION);
}
