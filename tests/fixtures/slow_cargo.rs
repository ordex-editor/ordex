//! Fake `cargo` that answers `cargo metadata` only once the test allows it.
//!
//! It stands in for a Cargo that rustup holds up while it installs a toolchain.
//! It beats into a file for as long as it waits, so the test can tell whether it
//! still runs, and then reports the manifest's directory as the workspace root.
//!
//! Compiled with `rustc` by `tests/lsp_liveness_test.rs`; it is a fixture rather
//! than a Cargo target so it never ends up in what Ordex ships.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

/// Environment variable naming the directory this program shares with the test.
const SIGNAL_DIRECTORY_VARIABLE: &str = "ORDEX_FAKE_LSP_SIGNAL_DIR";

/// File this program grows by one byte per beat while it waits.
const HEARTBEAT_FILE: &str = "cargo-heartbeat";

/// File the test creates to let this program answer.
const RELEASE_FILE: &str = "cargo-release";

/// Time between two heartbeats.
const BEAT_INTERVAL: Duration = Duration::from_millis(50);

/// Append one beat to `heartbeat`.
///
/// Returns `true` when the beat was written, and `false` when the test has
/// already removed the shared directory.
fn beat(heartbeat: &Path) -> bool {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(heartbeat)
        .and_then(|mut file| file.write_all(b"."))
        .is_ok()
}

/// Return the manifest named by the `--manifest-path` argument.
fn manifest_path() -> PathBuf {
    std::env::args_os()
        .skip_while(|argument| argument != "--manifest-path")
        .nth(1)
        .map(PathBuf::from)
        .expect("the editor must name a manifest")
}

/// Wait for the test's permission, then print the workspace root.
fn main() {
    let signals = std::env::var_os(SIGNAL_DIRECTORY_VARIABLE)
        .map(PathBuf::from)
        .expect("the test must name the signal directory");
    let heartbeat = signals.join(HEARTBEAT_FILE);
    let release = signals.join(RELEASE_FILE);

    while !release.exists() {
        if !beat(&heartbeat) {
            return;
        }
        thread::sleep(BEAT_INTERVAL);
    }

    let manifest_path = manifest_path();
    let root = manifest_path.parent().expect("a manifest has a directory");
    println!("{{\"workspace_root\":{:?}}}", root.display().to_string());
}
