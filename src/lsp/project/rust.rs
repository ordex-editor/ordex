//! Rust-specific workspace detection helpers.

use super::{ProjectRootKind, ProjectWorkspace, WorkspaceError};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::SystemTime;

/// What the overlay says while Cargo has not named the workspace yet.
pub(super) const WAITING_STATUS: &str = "waiting for cargo metadata";

/// Project description found by walking up from one Rust file.
pub(super) enum RustProject {
    /// A `rust-project.json` that names its own workspace.
    Described(ProjectWorkspace),
    /// The nearest Cargo manifest, whose workspace only Cargo can name.
    CargoManifest(PathBuf),
}

/// Return the modification time `manifest_path` reports, when it has one.
pub(super) fn manifest_modified(manifest_path: &Path) -> Option<SystemTime> {
    fs::metadata(manifest_path).ok()?.modified().ok()
}

/// Walk upward from one directory until a supported Rust project is found.
pub(super) fn locate_project(start_dir: &Path) -> Result<Option<RustProject>, WorkspaceError> {
    let mut package_manifest = None;
    for ancestor in start_dir.ancestors() {
        // `rust-project.json` is an explicit rust-analyzer project description,
        // so it owns the workspace immediately without any Cargo probing.
        let rust_project = ancestor.join("rust-project.json");
        if rust_project.is_file() {
            let root_path =
                ancestor
                    .canonicalize()
                    .map_err(|error| WorkspaceError::Canonicalize {
                        path: ancestor.to_path_buf(),
                        error: error.to_string(),
                    })?;
            let marker_path = rust_project.canonicalize().unwrap_or(rust_project);
            return Ok(Some(RustProject::Described(ProjectWorkspace {
                root_path,
                kind: ProjectRootKind::RustProjectJson,
                marker_path,
            })));
        }

        // Keep the nearest Cargo manifest, since Cargo resolves the real
        // workspace root from there.
        let cargo_toml = ancestor.join("Cargo.toml");
        if package_manifest.is_none() && cargo_toml.is_file() {
            package_manifest = Some(cargo_toml);
        }
    }
    Ok(package_manifest.map(RustProject::CargoManifest))
}

/// Return whether the current process `PATH` offers a `cargo` command.
///
/// Returns `true` when one `PATH` entry contains a `cargo` file, and `false`
/// when none does or `PATH` is unset.
pub(super) fn cargo_available() -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("cargo").is_file()))
}

/// Build the command that asks Cargo which workspace owns `manifest_path`.
pub(super) fn metadata_command(manifest_path: &Path) -> Command {
    let mut command = Command::new("cargo");
    command
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
        ])
        .arg(manifest_path);
    command
}

/// Read the workspace of `manifest_path` from what `cargo metadata` printed.
pub(super) fn workspace_from_metadata(
    manifest_path: &Path,
    output: &Output,
) -> Result<ProjectWorkspace, WorkspaceError> {
    if !output.status.success() {
        return Err(WorkspaceError::cargo_metadata(
            manifest_path,
            String::from_utf8_lossy(&output.stderr).trim(),
        ));
    }
    let parsed = json::parse(&String::from_utf8_lossy(&output.stdout))
        .map_err(|error| WorkspaceError::cargo_metadata(manifest_path, error))?;
    // Cargo can resolve the true workspace root for member crates, but keep the
    // manifest directory as a production-style fallback if metadata is incomplete.
    match parsed["workspace_root"].as_str() {
        Some(workspace_root) => cargo_workspace(Path::new(workspace_root), manifest_path),
        None => workspace_beside_manifest(manifest_path),
    }
}

/// Treat the directory of `manifest_path` as the workspace root.
pub(super) fn workspace_beside_manifest(
    manifest_path: &Path,
) -> Result<ProjectWorkspace, WorkspaceError> {
    cargo_workspace(
        manifest_path.parent().unwrap_or(manifest_path),
        manifest_path,
    )
}

/// Build the canonical Cargo-backed workspace rooted at `root_dir`.
fn cargo_workspace(
    root_dir: &Path,
    manifest_path: &Path,
) -> Result<ProjectWorkspace, WorkspaceError> {
    let root_path = root_dir
        .canonicalize()
        .map_err(|error| WorkspaceError::cargo_metadata(manifest_path, error))?;
    Ok(ProjectWorkspace {
        root_path,
        kind: ProjectRootKind::CargoWorkspace,
        marker_path: manifest_path
            .canonicalize()
            .unwrap_or_else(|_| manifest_path.to_path_buf()),
    })
}
