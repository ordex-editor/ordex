//! Requests the manager holds back until their workspace is resolved.

use super::manager::{
    CodeActionRequestSnapshot, CompletionRequestSnapshot, DocumentSaveSnapshot,
    DocumentSyncSnapshot, HoverRequestSnapshot, NavigationKind, NavigationRequestSnapshot,
    RenameRequestSnapshot, SignatureHelpRequestSnapshot,
};
use super::server::LspRouteKind;
use std::collections::HashMap;
use std::mem;
use std::path::{Path, PathBuf};

/// One editor request that needs the sessions of one file.
#[derive(Debug)]
pub(super) enum LspRequest {
    Navigation {
        snapshot: NavigationRequestSnapshot,
        kind: NavigationKind,
    },
    Hover(HoverRequestSnapshot),
    SignatureHelp(SignatureHelpRequestSnapshot),
    Completion(CompletionRequestSnapshot),
    Rename(RenameRequestSnapshot),
    CodeAction(CodeActionRequestSnapshot),
    Sync(DocumentSyncSnapshot),
    Save(DocumentSaveSnapshot),
}

impl LspRequest {
    /// Return the file whose workspace decides which sessions serve this request.
    pub(super) fn file_path(&self) -> &Path {
        match self {
            Self::Navigation { snapshot, .. } => &snapshot.file_path,
            Self::Hover(snapshot) => &snapshot.file_path,
            Self::SignatureHelp(snapshot) => &snapshot.file_path,
            Self::Completion(snapshot) => &snapshot.file_path,
            Self::Rename(snapshot) => &snapshot.file_path,
            Self::CodeAction(snapshot) => &snapshot.file_path,
            Self::Sync(snapshot) => &snapshot.file_path,
            Self::Save(snapshot) => &snapshot.file_path,
        }
    }

    /// Return the route that picks the servers for this request.
    pub(super) fn route(&self) -> LspRouteKind {
        match self {
            Self::Navigation { .. } => LspRouteKind::Navigation,
            Self::Hover(_) => LspRouteKind::Hover,
            Self::SignatureHelp(_) => LspRouteKind::SignatureHelp,
            Self::Completion(_) => LspRouteKind::Completion,
            Self::Rename(_) => LspRouteKind::Rename,
            Self::CodeAction(_) => LspRouteKind::CodeAction,
            Self::Sync(_) | Self::Save(_) => LspRouteKind::Sync,
        }
    }

    /// Return whether `earlier` has no purpose left once this request is parked too.
    ///
    /// Returns `true` when the editor would ignore the outcome of `earlier` or
    /// this request carries newer text, and `false` when both must still run.
    fn replaces(&self, earlier: &Self) -> bool {
        match self {
            // The editor tracks one lookup of each kind and drops older results.
            Self::Navigation { .. }
            | Self::Hover(_)
            | Self::SignatureHelp(_)
            | Self::Completion(_)
            | Self::Rename(_)
            | Self::CodeAction(_) => mem::discriminant(self) == mem::discriminant(earlier),
            Self::Sync(newer) => match earlier {
                Self::Sync(older) => newer.buffer_id == older.buffer_id,
                // The server still has to receive `didSave` for an earlier save.
                Self::Save(_)
                | Self::Navigation { .. }
                | Self::Hover(_)
                | Self::SignatureHelp(_)
                | Self::Completion(_)
                | Self::Rename(_)
                | Self::CodeAction(_) => false,
            },
            Self::Save(newer) => match earlier {
                Self::Sync(older) => newer.buffer_id == older.buffer_id,
                // A save-as still has to close the document's former path.
                Self::Save(older) => {
                    newer.buffer_id == older.buffer_id && older.previous_file_path.is_none()
                }
                Self::Navigation { .. }
                | Self::Hover(_)
                | Self::SignatureHelp(_)
                | Self::Completion(_)
                | Self::Rename(_)
                | Self::CodeAction(_) => false,
            },
        }
    }
}

/// Requests waiting for Cargo, grouped by the manifest being resolved.
#[derive(Debug, Default)]
pub(super) struct DeferredRequests {
    /// Parked requests in arrival order, by manifest path.
    by_manifest: HashMap<PathBuf, Vec<LspRequest>>,
}

impl DeferredRequests {
    /// Park `request` until the workspace of `manifest_path` is resolved.
    pub(super) fn park(&mut self, manifest_path: PathBuf, request: LspRequest) {
        let parked = self.by_manifest.entry(manifest_path).or_default();
        // Dropping replaced requests bounds what a long resolution piles up.
        parked.retain(|earlier| !request.replaces(earlier));
        parked.push(request);
    }

    /// Remove and return all requests parked for `manifest_path`, in the order they arrived.
    pub(super) fn take(&mut self, manifest_path: &Path) -> Vec<LspRequest> {
        self.by_manifest.remove(manifest_path).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ropey::Rope;

    /// Build one sync request for `buffer_id` at `document_version`.
    fn sync(buffer_id: usize, document_version: i32) -> LspRequest {
        LspRequest::Sync(DocumentSyncSnapshot {
            buffer_id,
            document_version,
            file_path: PathBuf::from("/project/src/main.rs"),
            text: Rope::new(),
            changes: Vec::new(),
        })
    }

    /// Build one save request for `buffer_id` at `document_version`.
    fn save(buffer_id: usize, document_version: i32, previous: Option<&str>) -> LspRequest {
        LspRequest::Save(DocumentSaveSnapshot {
            buffer_id,
            document_version,
            previous_file_path: previous.map(PathBuf::from),
            file_path: PathBuf::from("/project/src/main.rs"),
            text: Rope::new(),
            changes: Vec::new(),
        })
    }

    /// Park `requests` in order and return the document versions that are kept.
    fn kept_versions(requests: Vec<LspRequest>) -> Vec<i32> {
        let manifest_path = Path::new("/project/Cargo.toml");
        let mut deferred = DeferredRequests::default();
        for request in requests {
            deferred.park(manifest_path.to_path_buf(), request);
        }
        deferred
            .take(manifest_path)
            .iter()
            .map(|request| match request {
                LspRequest::Sync(snapshot) => snapshot.document_version,
                LspRequest::Save(snapshot) => snapshot.document_version,
                other => panic!("unexpected request: {other:?}"),
            })
            .collect()
    }

    /// Only the newest text of each buffer is worth sending.
    #[test]
    fn test_a_newer_sync_replaces_the_same_buffers_older_one() {
        assert_eq!(
            kept_versions(vec![sync(1, 1), sync(2, 7), sync(1, 2)]),
            [7, 2]
        );
    }

    /// A save carries the text too, but a later sync must not swallow the save.
    #[test]
    fn test_a_save_replaces_older_text_but_survives_a_newer_sync() {
        assert_eq!(
            kept_versions(vec![sync(1, 1), save(1, 2, None), save(1, 3, None)]),
            [3]
        );
        assert_eq!(kept_versions(vec![save(1, 2, None), sync(1, 3)]), [2, 3]);
    }

    /// A replaced save-as would leave the former path open in the server.
    #[test]
    fn test_a_save_as_survives_a_later_save() {
        assert_eq!(
            kept_versions(vec![
                save(1, 2, Some("/project/src/old.rs")),
                save(1, 3, None)
            ]),
            [2, 3]
        );
    }

    /// Requests of one project must not wait for another project's manifest.
    #[test]
    fn test_take_returns_only_the_requests_of_one_manifest() {
        let mut deferred = DeferredRequests::default();
        deferred.park(PathBuf::from("/first/Cargo.toml"), sync(1, 1));
        deferred.park(PathBuf::from("/second/Cargo.toml"), sync(2, 1));

        assert_eq!(deferred.take(Path::new("/first/Cargo.toml")).len(), 1);
        assert!(deferred.take(Path::new("/first/Cargo.toml")).is_empty());
        assert_eq!(deferred.take(Path::new("/second/Cargo.toml")).len(), 1);
    }
}
