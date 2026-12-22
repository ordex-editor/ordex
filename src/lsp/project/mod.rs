//! Project-root detection shared by built-in language servers.

pub(crate) mod resolver;
mod rust;

use super::server::{
    LspServerDescriptor, ProjectDetection, language_for_path, supported_project_description,
};
use rust::RustProject;
use std::fmt;
use std::path::{Path, PathBuf};

/// Marker kind used to describe how one reusable LSP project root was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ProjectRootKind {
    CargoWorkspace,
    RustProjectJson,
    MarkerFile(&'static str),
    FileDirectory,
}

/// Canonical project context used to key one reusable language-server session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ProjectWorkspace {
    pub(crate) root_path: PathBuf,
    pub(crate) kind: ProjectRootKind,
    pub(crate) marker_path: PathBuf,
}

/// Outcome of looking for one file's workspace on the filesystem alone.
enum WorkspaceDetection {
    /// The filesystem names the workspace.
    Found(ProjectWorkspace),
    /// Only Cargo can name the workspace that owns `manifest_path`.
    NeedsCargo { manifest_path: PathBuf },
}

/// Failure returned when a file cannot be mapped to one reusable LSP project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkspaceError {
    UnsupportedFileType(PathBuf),
    UnsupportedProject {
        path: PathBuf,
        required_root_description: String,
    },
    CurrentDirectory(String),
    Canonicalize {
        path: PathBuf,
        error: String,
    },
    CargoMetadata {
        manifest_path: PathBuf,
        error: String,
    },
}

impl WorkspaceError {
    /// Build one unsupported-project failure with a caller-supplied explanation.
    pub(crate) fn unsupported_project(
        path: PathBuf,
        required_root_description: impl Into<String>,
    ) -> Self {
        Self::UnsupportedProject {
            path,
            required_root_description: required_root_description.into(),
        }
    }

    /// Build the failure of one attempt to inspect `manifest_path` with Cargo.
    fn cargo_metadata(manifest_path: &Path, error: impl fmt::Display) -> Self {
        Self::CargoMetadata {
            manifest_path: manifest_path.to_path_buf(),
            error: error.to_string(),
        }
    }
}

impl fmt::Display for WorkspaceError {
    /// Format a user-facing explanation for one project-detection failure.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFileType(path) => {
                write!(
                    f,
                    "\"{}\" is not a supported file for built-in LSP",
                    path.display()
                )
            }
            Self::UnsupportedProject {
                path,
                required_root_description,
            } => {
                write!(
                    f,
                    "\"{}\" is not inside {required_root_description}",
                    path.display()
                )
            }
            Self::CurrentDirectory(error) => {
                write!(f, "failed to read the current directory: {error}")
            }
            Self::Canonicalize { path, error } => {
                write!(f, "failed to resolve \"{}\": {error}", path.display())
            }
            Self::CargoMetadata {
                manifest_path,
                error,
            } => write!(
                f,
                "failed to inspect Cargo project at \"{}\": {}",
                manifest_path.display(),
                error
            ),
        }
    }
}

impl std::error::Error for WorkspaceError {}

/// Look for the workspace of one file path for `server`, without starting any process.
///
/// Only [`resolver::WorkspaceResolver`] calls this, since it can also ask Cargo.
fn locate_workspace(
    path: &Path,
    server: &LspServerDescriptor,
) -> Result<WorkspaceDetection, WorkspaceError> {
    let language = language_for_path(path)
        .ok_or_else(|| WorkspaceError::UnsupportedFileType(path.to_path_buf()))?;
    if !server.supports_language(language) {
        return Err(WorkspaceError::UnsupportedFileType(path.to_path_buf()));
    }
    let canonical_path = canonicalize_path(path)?;
    let start_dir = canonical_path.parent().ok_or_else(|| {
        WorkspaceError::unsupported_project(
            canonical_path.clone(),
            supported_project_description(language),
        )
    })?;

    // Root detection is server-specific so Rust can keep Cargo semantics while
    // Python and C-family servers follow their own marker or fallback rules.
    let detection = match server.project_detection() {
        ProjectDetection::RustWorkspace => {
            rust::locate_project(start_dir)?.map(|project| match project {
                RustProject::Described(workspace) => WorkspaceDetection::Found(workspace),
                RustProject::CargoManifest(manifest_path) => {
                    WorkspaceDetection::NeedsCargo { manifest_path }
                }
            })
        }
        ProjectDetection::MarkerBased {
            markers,
            fallback_to_file_directory,
        } => detect_marker_workspace(start_dir, markers, fallback_to_file_directory)
            .map(WorkspaceDetection::Found),
    };
    detection.ok_or_else(|| {
        WorkspaceError::unsupported_project(canonical_path, supported_project_description(language))
    })
}

/// Canonicalize one path, resolving relative inputs against the current directory.
fn canonicalize_path(path: &Path) -> Result<PathBuf, WorkspaceError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| WorkspaceError::CurrentDirectory(error.to_string()))?
            .join(path)
    };
    absolute
        .canonicalize()
        .map_err(|error| WorkspaceError::Canonicalize {
            path: absolute,
            error: error.to_string(),
        })
}

/// Walk upward until one marker-based project root is found.
fn detect_marker_workspace(
    start_dir: &Path,
    markers: &'static [&'static str],
    fallback_to_file_directory: bool,
) -> Option<ProjectWorkspace> {
    // Marker-based servers follow the editor conventions we surveyed: walk up the
    // ancestor chain and stop at the first root marker that should own the file.
    for ancestor in start_dir.ancestors() {
        for marker in markers {
            let marker_path = ancestor.join(marker);
            if marker_path.is_file() || marker_path.is_dir() {
                return Some(ProjectWorkspace {
                    root_path: ancestor.canonicalize().ok()?,
                    kind: ProjectRootKind::MarkerFile(marker),
                    marker_path: marker_path.canonicalize().unwrap_or(marker_path),
                });
            }
        }
    }
    if fallback_to_file_directory {
        let root_path = start_dir.canonicalize().ok()?;
        return Some(ProjectWorkspace {
            root_path: root_path.clone(),
            kind: ProjectRootKind::FileDirectory,
            marker_path: root_path,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::server::{
        CLANGD, GOPLS, HTML_LANGUAGE_SERVER, JSON_LANGUAGE_SERVER, PHPACTOR, PYLSP, RUFF, TY,
        TYPESCRIPT_LANGUAGE_SERVER, YAML_LANGUAGE_SERVER,
    };
    use crate::syntax::profile::LanguageId;
    use resolver::WorkspaceResolver;
    use std::os::unix::fs::PermissionsExt;
    use test_utils::{EnvVarGuard, TempTree, lock_process_environment};

    /// Install one fake `cargo` in `tree` that logs each call and reports `root`.
    fn write_logging_cargo(tree: &TempTree, root: &Path, log_path: &Path) {
        tree.write_file(
            "cargo",
            &format!(
                "#!/bin/sh\necho \"$@\" >> {log:?}\nprintf '{{\"workspace_root\":{root:?}}}'\n",
                log = log_path.display().to_string(),
                root = root.display().to_string(),
            ),
        )
        .expect("write fake cargo");
        let script_path = tree.path().join("cargo");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("stat fake cargo")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod fake cargo");
    }

    /// Write one file into a temporary tree and return its path.
    fn write_source(tree: &TempTree, relative: &str) -> PathBuf {
        tree.write_file(relative, "pass\n").expect("write source");
        tree.path().join(relative)
    }

    /// Resolve one path with an empty cache, waiting for Cargo when it is needed.
    fn detect_workspace_for_server(
        path: &Path,
        server: &'static LspServerDescriptor,
    ) -> Result<ProjectWorkspace, WorkspaceError> {
        WorkspaceResolver::new().wait_for_workspace(path, server)
    }

    /// Return one stable fixture language for marker-based test trees.
    fn expected_language(path: &Path) -> crate::syntax::profile::LanguageId {
        language_for_path(path).expect("test path should map to one built-in language")
    }

    /// Verify Rust project detection resolves Cargo workspaces.
    #[test]
    fn test_detect_workspace_for_rust_cargo_project() {
        // Resolving through Cargo reads the process `PATH`, so this test has to
        // take the same lock as the tests that rewrite it.
        let _lock = lock_process_environment();
        let tree = TempTree::new().expect("temp tree");
        tree.write_file(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo manifest");
        let path = write_source(&tree, "src/main.rs");

        let workspace = detect_workspace_for_server(&path, &crate::lsp::server::RUST_ANALYZER)
            .expect("workspace");

        assert_eq!(workspace.kind, ProjectRootKind::CargoWorkspace);
    }

    /// Verify Rust project detection falls back to the nearest manifest without `cargo`.
    #[test]
    fn test_detect_workspace_for_nested_rust_workspace_without_cargo_on_path() {
        let lock = lock_process_environment();
        let _path_guard = EnvVarGuard::set(&lock, "PATH", "".into());
        let tree = TempTree::new().expect("temp tree");
        tree.write_file("Cargo.toml", "[workspace]\nmembers = [\"member\"]\n")
            .expect("write workspace Cargo manifest");
        tree.write_file(
            "member/Cargo.toml",
            "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write member Cargo manifest");
        let path = write_source(&tree, "member/src/main.rs");

        let workspace = detect_workspace_for_server(&path, &crate::lsp::server::RUST_ANALYZER)
            .expect("workspace");

        assert_eq!(workspace.kind, ProjectRootKind::CargoWorkspace);
        assert_eq!(
            workspace.root_path,
            tree.path()
                .join("member")
                .canonicalize()
                .expect("member root")
        );
        assert_eq!(
            workspace.marker_path,
            tree.path()
                .join("member/Cargo.toml")
                .canonicalize()
                .expect("member Cargo manifest")
        );
    }

    /// Verify Rust project detection promotes member crates to the outer workspace with `cargo`.
    #[test]
    fn test_detect_workspace_for_nested_rust_workspace_uses_cargo_metadata_when_available() {
        // Resolving through Cargo reads the process `PATH`, so this test has to
        // take the same lock as the tests that rewrite it.
        let _lock = lock_process_environment();
        let tree = TempTree::new().expect("temp tree");
        tree.write_file("Cargo.toml", "[workspace]\nmembers = [\"member\"]\n")
            .expect("write workspace Cargo manifest");
        tree.write_file(
            "member/Cargo.toml",
            "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write member Cargo manifest");
        let path = write_source(&tree, "member/src/main.rs");

        let workspace = detect_workspace_for_server(&path, &crate::lsp::server::RUST_ANALYZER)
            .expect("workspace");

        assert_eq!(workspace.kind, ProjectRootKind::CargoWorkspace);
        assert_eq!(
            workspace.root_path,
            tree.path().canonicalize().expect("workspace root")
        );
        assert_eq!(
            workspace.marker_path,
            tree.path()
                .join("member/Cargo.toml")
                .canonicalize()
                .expect("member Cargo manifest")
        );
    }

    /// Verify repeated detection asks Cargo about one manifest only once.
    #[test]
    fn test_detect_workspace_reuses_one_cargo_resolution_per_manifest() {
        let lock = lock_process_environment();
        let tree = TempTree::new().expect("temp tree");
        tree.write_file(
            "Cargo.toml",
            "[package]\nname = \"memo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo manifest");
        let path = write_source(&tree, "src/main.rs");
        let log_path = tree.path().join("cargo-calls.log");
        let root = tree.path().canonicalize().expect("canonical root");
        write_logging_cargo(&tree, &root, &log_path);
        let _path_guard = EnvVarGuard::prepend_to_path(&lock, tree.path());

        let mut resolver = WorkspaceResolver::new();
        for _ in 0..5 {
            let workspace = resolver
                .wait_for_workspace(&path, &crate::lsp::server::RUST_ANALYZER)
                .expect("workspace");
            assert_eq!(workspace.root_path, root);
        }

        // Every lookup after the first must answer from the remembered
        // resolution instead of paying for another Cargo process.
        assert_eq!(
            std::fs::read_to_string(&log_path)
                .expect("read cargo call log")
                .lines()
                .count(),
            1
        );
    }

    /// Verify editing one manifest makes detection ask Cargo again.
    #[test]
    fn test_detect_workspace_reresolves_after_the_manifest_changes() {
        let lock = lock_process_environment();
        let tree = TempTree::new().expect("temp tree");
        tree.write_file(
            "Cargo.toml",
            "[package]\nname = \"memo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo manifest");
        let path = write_source(&tree, "src/main.rs");
        let log_path = tree.path().join("cargo-calls.log");
        let root = tree.path().canonicalize().expect("canonical root");
        write_logging_cargo(&tree, &root, &log_path);
        let _path_guard = EnvVarGuard::prepend_to_path(&lock, tree.path());

        let mut resolver = WorkspaceResolver::new();
        resolver
            .wait_for_workspace(&path, &crate::lsp::server::RUST_ANALYZER)
            .expect("workspace");
        // A rewritten manifest can move the workspace root, so the remembered
        // answer has to be dropped once its modification time moves.
        std::thread::sleep(std::time::Duration::from_millis(10));
        tree.write_file(
            "Cargo.toml",
            "[package]\nname = \"memo\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
        )
        .expect("rewrite Cargo manifest");
        resolver
            .wait_for_workspace(&path, &crate::lsp::server::RUST_ANALYZER)
            .expect("workspace");

        assert_eq!(
            std::fs::read_to_string(&log_path)
                .expect("read cargo call log")
                .lines()
                .count(),
            2
        );
    }

    /// Verify Python marker-based servers detect their configured roots.
    #[test]
    fn test_detect_workspace_for_python_marker_servers() {
        let cases = [(&TY, "ty.toml"), (&RUFF, "ruff.toml"), (&PYLSP, "Pipfile")];
        for (server, marker) in cases {
            let tree = TempTree::new().expect("temp tree");
            tree.write_file(marker, "root\n").expect("write marker");
            let path = write_source(&tree, "pkg/main.py");

            let workspace = detect_workspace_for_server(&path, server).expect("workspace");

            assert_eq!(expected_language(&path), LanguageId::Python);
            assert_eq!(
                workspace.root_path,
                tree.path().canonicalize().expect("root")
            );
        }
    }

    /// Verify clangd uses marker-based root detection for C-family files.
    #[test]
    fn test_detect_workspace_for_clangd_marker_project() {
        let tree = TempTree::new().expect("temp tree");
        tree.write_file("compile_commands.json", "[]\n")
            .expect("write compile_commands");
        let path = write_source(&tree, "src/main.cpp");

        let workspace = detect_workspace_for_server(&path, &CLANGD).expect("workspace");

        assert_eq!(
            workspace.kind,
            ProjectRootKind::MarkerFile("compile_commands.json")
        );
    }

    /// Verify clangd falls back to the opened file directory when no marker exists.
    #[test]
    fn test_detect_workspace_for_clangd_without_markers() {
        let tree = TempTree::new().expect("temp tree");
        let path = write_source(&tree, "src/main.cpp");

        let workspace = detect_workspace_for_server(&path, &CLANGD).expect("workspace");

        assert_eq!(workspace.kind, ProjectRootKind::FileDirectory);
        assert_eq!(
            workspace.root_path,
            tree.path()
                .join("src")
                .canonicalize()
                .expect("source directory")
        );
    }

    /// Verify unsupported LSP file types fail before project-root detection starts.
    #[test]
    fn test_detect_workspace_rejects_unsupported_file_type() {
        let tree = TempTree::new().expect("temp tree");
        let path = write_source(&tree, "notes.txt");

        let error = detect_workspace_for_server(&path, &TY).expect_err("unsupported file");

        assert!(matches!(error, WorkspaceError::UnsupportedFileType(_)));
    }

    /// Verify standalone Python files fall back to their containing directory.
    #[test]
    fn test_detect_workspace_for_python_without_markers() {
        let tree = TempTree::new().expect("temp tree");
        let path = write_source(&tree, "pkg/main.py");

        let workspace = detect_workspace_for_server(&path, &TY).expect("workspace");

        assert_eq!(workspace.kind, ProjectRootKind::FileDirectory);
        assert_eq!(
            workspace.root_path,
            tree.path()
                .join("pkg")
                .canonicalize()
                .expect("source directory")
        );
    }

    /// Verify JavaScript and TypeScript marker-based servers detect package roots.
    #[test]
    fn test_detect_workspace_for_web_marker_project() {
        let tree = TempTree::new().expect("temp tree");
        tree.write_file("package.json", "{}\n")
            .expect("write package.json");
        let path = write_source(&tree, "src/main.ts");

        // Package-root detection should let one shared JS/TS server reuse a
        // workspace across both file types instead of starting per-file roots.
        let workspace =
            detect_workspace_for_server(&path, &TYPESCRIPT_LANGUAGE_SERVER).expect("workspace");

        assert_eq!(expected_language(&path), LanguageId::TypeScript);
        assert_eq!(
            workspace.root_path,
            tree.path().canonicalize().expect("workspace root")
        );
    }

    /// Verify standalone JavaScript files fall back to their containing directory.
    #[test]
    fn test_detect_workspace_for_web_without_markers() {
        let tree = TempTree::new().expect("temp tree");
        let path = write_source(&tree, "src/main.js");

        // Standalone files should remain usable even when no package marker is
        // present, matching the zero-config goal for built-in defaults.
        let workspace =
            detect_workspace_for_server(&path, &TYPESCRIPT_LANGUAGE_SERVER).expect("workspace");

        assert_eq!(workspace.kind, ProjectRootKind::FileDirectory);
        assert_eq!(
            workspace.root_path,
            tree.path()
                .join("src")
                .canonicalize()
                .expect("source directory")
        );
    }

    /// Verify Go projects detect `go.mod` roots before falling back to directories.
    #[test]
    fn test_detect_workspace_for_gopls_marker_project() {
        let tree = TempTree::new().expect("temp tree");
        tree.write_file("go.mod", "module example.com/test\n\ngo 1.23\n")
            .expect("write go.mod");
        let path = write_source(&tree, "pkg/main.go");

        // Marker ownership should prefer the Go module root so session reuse
        // aligns with the same package graph that `gopls` resolves.
        let workspace = detect_workspace_for_server(&path, &GOPLS).expect("workspace");

        assert_eq!(workspace.kind, ProjectRootKind::MarkerFile("go.mod"));
        assert_eq!(expected_language(&path), LanguageId::Go);
    }

    /// Verify standalone JSON files fall back to the opened file directory.
    #[test]
    fn test_detect_workspace_for_json_without_markers() {
        let tree = TempTree::new().expect("temp tree");
        let path = write_source(&tree, "configs/app.json");

        let workspace = detect_workspace_for_server(&path, &JSON_LANGUAGE_SERVER).expect("root");

        assert_eq!(workspace.kind, ProjectRootKind::FileDirectory);
        assert_eq!(expected_language(&path), LanguageId::Json);
    }

    /// Verify standalone YAML files fall back to the opened file directory.
    #[test]
    fn test_detect_workspace_for_yaml_without_markers() {
        let tree = TempTree::new().expect("temp tree");
        let path = write_source(&tree, "configs/app.yaml");

        let workspace = detect_workspace_for_server(&path, &YAML_LANGUAGE_SERVER).expect("root");

        assert_eq!(workspace.kind, ProjectRootKind::FileDirectory);
        assert_eq!(expected_language(&path), LanguageId::Yaml);
    }

    /// Verify HTML projects use marker roots when available.
    #[test]
    fn test_detect_workspace_for_html_marker_project() {
        let tree = TempTree::new().expect("temp tree");
        tree.write_file("package.json", "{}\n")
            .expect("write package.json");
        let path = write_source(&tree, "src/index.html");

        // Web-oriented servers should reuse a package root when one exists so
        // related HTML/CSS/JS files stay inside the same workspace session.
        let workspace =
            detect_workspace_for_server(&path, &HTML_LANGUAGE_SERVER).expect("workspace");

        assert_eq!(workspace.kind, ProjectRootKind::MarkerFile("package.json"));
        assert_eq!(expected_language(&path), LanguageId::Html);
    }

    /// Verify PHP support requires an explicit project root marker.
    #[test]
    fn test_detect_workspace_for_php_requires_project_root() {
        let tree = TempTree::new().expect("temp tree");
        let path = write_source(&tree, "src/main.php");

        // Phpactor documents that workspace context matters, so standalone files
        // should surface an unsupported-project error instead of guessing a root.
        let error = detect_workspace_for_server(&path, &PHPACTOR).expect_err("project root");

        assert!(matches!(error, WorkspaceError::UnsupportedProject { .. }));
    }
}
