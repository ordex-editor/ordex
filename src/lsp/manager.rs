//! App-owned orchestration for background LSP navigation lookups.

use super::configuration::LspConfigurationStore;
use super::deferred::{DeferredRequests, LspRequest};
use super::diagnostics::{LspDiagnostic, LspFileDiagnostics, should_ignore_update};
use super::progress::{LspProgressEvent, ProgressTracker};
use super::project::resolver::{FinishedResolution, WorkspaceLookup, WorkspaceResolver};
use super::project::{ProjectWorkspace, WorkspaceError};
use super::protocol::{
    LspCodeAction, LspCompletionItem, LspPosition, LspRange, LspSignatureHelp, LspTextChange,
    LspWorkspaceEdit,
};
use super::server::{
    LspRouteKind, LspServerDescriptor, LspServerId, language_for_path, route_servers,
    supported_project_description,
};
use super::session::{
    CodeActionLookupRequest, CompletionLookupRequest, DocumentSyncRequest, HoverLookupRequest,
    NavigationLookupRequest, RenameLookupRequest, ServerDiagnosticsEvent, ServerSessionEvent,
    SessionCapabilities, SessionClient, SessionError, SessionEvent, SessionEventSenders,
    SessionHandle, SessionNavigationTarget, SignatureHelpLookupRequest,
};
use super::watched_files::LspFileChangeKind;
use crate::completion::CompletionRequest;
use crate::path_utils::display_path_for_ui;
use ropey::Rope;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Instant;

/// One jump target shown to the editor and picker UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NavigationTarget {
    /// Canonical filesystem path for the destination file.
    pub(crate) file_path: PathBuf,
    /// Zero-based line index.
    pub(crate) line: usize,
    /// Zero-based UTF-16 code-unit column.
    pub(crate) character: usize,
    /// User-facing label shown in the picker UI.
    pub(crate) display_label: String,
}

/// Stable navigation requests supported by the manager/editor flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavigationKind {
    Definition,
    References,
}

impl NavigationKind {
    /// Return the progress message shown while this lookup is in flight.
    pub(crate) fn resolving_message(self) -> &'static str {
        match self {
            Self::Definition => "Resolving definition...",
            Self::References => "Resolving references...",
        }
    }

    /// Return the message shown when no file is available for lookup.
    pub(crate) fn unavailable_file_message(self) -> &'static str {
        match self {
            Self::Definition => "No file is open for go-to-definition",
            Self::References => "No file is open for go-to-references",
        }
    }

    /// Return the status message shown for an empty lookup result.
    pub(crate) fn not_found_message(self) -> &'static str {
        match self {
            Self::Definition => "No definition found",
            Self::References => "No references found",
        }
    }

    /// Return the title shown for one multi-target picker.
    pub(crate) fn picker_title(self) -> &'static str {
        match self {
            Self::Definition => "Definitions",
            Self::References => "References",
        }
    }

    /// Return the empty-state text shown while filtering one location picker.
    pub(crate) fn picker_empty_message(self) -> &'static str {
        match self {
            Self::Definition => "No matching definitions",
            Self::References => "No matching references",
        }
    }
}

/// Final outcome of one navigation lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NavigationLookupOutcome {
    Single(NavigationTarget),
    Multiple(Vec<NavigationTarget>),
    NotFound,
    UnsupportedFile(String),
    UnsupportedProject(String),
    Unavailable(String),
    Error(String),
}

/// Final outcome of one hover lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HoverLookupOutcome {
    Found(String),
    NotFound,
    UnsupportedFile(String),
    UnsupportedProject(String),
    Unavailable(String),
    Error(String),
}

/// Final outcome of one signature-help lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SignatureHelpLookupOutcome {
    Found(LspSignatureHelp),
    NotFound,
    /// The request never reached a server, so its text was not synced either.
    Dropped,
    UnsupportedFile(String),
    UnsupportedProject(String),
    Unavailable(String),
    Error(String),
}

/// Final outcome of one rename lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RenameLookupOutcome {
    Applied(LspWorkspaceEdit),
    NotFound,
    UnsupportedFile(String),
    UnsupportedProject(String),
    Unavailable(String),
    Error(String),
}

/// Final outcome of one code-action lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodeActionLookupOutcome {
    Found(Vec<LspCodeAction>),
    NotFound,
    UnsupportedFile(String),
    UnsupportedProject(String),
    Unavailable(String),
    Error(String),
}

/// Final outcome of one completion lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CompletionLookupOutcome {
    Found(Vec<LspCompletionItem>),
    NotFound,
    /// The request never reached a server, so its text was not synced either.
    Dropped,
    UnsupportedFile(String),
    UnsupportedProject(String),
    Unavailable(String),
    Error(String),
}

/// One completed background lookup routed back to the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NavigationLookupResult {
    /// Lookup kind that produced this result.
    pub(crate) kind: NavigationKind,
    /// Stable source-buffer id that initiated the lookup.
    pub(crate) buffer_id: usize,
    /// Monotonic lookup token used to reject stale responses.
    pub(crate) lookup_token: u64,
    /// Buffer version captured when the lookup was queued.
    pub(crate) document_version: i32,
    /// Final server outcome for this lookup.
    pub(crate) outcome: NavigationLookupOutcome,
}

/// One completed background hover lookup routed back to the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HoverLookupResult {
    /// Stable source-buffer id that initiated the lookup.
    pub(crate) buffer_id: usize,
    /// Monotonic lookup token used to reject stale responses.
    pub(crate) lookup_token: u64,
    /// Buffer version captured when the lookup was queued.
    pub(crate) document_version: i32,
    /// Final server outcome for this lookup.
    pub(crate) outcome: HoverLookupOutcome,
}

/// One completed background signature-help lookup routed back to the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SignatureHelpLookupResult {
    /// Stable source-buffer id that initiated the lookup.
    pub(crate) buffer_id: usize,
    /// Monotonic lookup token used to reject stale responses.
    pub(crate) lookup_token: u64,
    /// Buffer version captured when the lookup was queued.
    pub(crate) document_version: i32,
    /// Whether startup failed because the server executable was missing from `PATH`.
    pub(crate) missing_server_binary: bool,
    /// Final server outcome for this lookup.
    pub(crate) outcome: SignatureHelpLookupOutcome,
}

/// One completed background rename lookup routed back to the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenameLookupResult {
    /// Stable source-buffer id that initiated the lookup.
    pub(crate) buffer_id: usize,
    /// Monotonic lookup token used to reject stale responses.
    pub(crate) lookup_token: u64,
    /// Buffer version captured when the lookup was queued.
    pub(crate) document_version: i32,
    /// Final server outcome for this lookup.
    pub(crate) outcome: RenameLookupOutcome,
}

/// One completed background code-action lookup routed back to the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodeActionLookupResult {
    /// Stable source-buffer id that initiated the lookup.
    pub(crate) buffer_id: usize,
    /// Monotonic lookup token used to reject stale responses.
    pub(crate) lookup_token: u64,
    /// Buffer version captured when the lookup was queued.
    pub(crate) document_version: i32,
    /// Final server outcome for this lookup.
    pub(crate) outcome: CodeActionLookupOutcome,
}

/// One completed background completion lookup routed back to the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompletionLookupResult {
    /// Stable source-buffer id that initiated the lookup.
    pub(crate) buffer_id: usize,
    /// Buffer version captured when the lookup was queued.
    pub(crate) document_version: i32,
    /// Completion request that initiated this lookup.
    pub(crate) request: CompletionRequest,
    /// Popup anchor preserved while the completion query was in flight.
    pub(crate) popup_anchor_char_idx: usize,
    /// Final server outcome for this lookup.
    pub(crate) outcome: CompletionLookupOutcome,
}

/// One completed background document-sync attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DocumentSyncOutcome {
    /// The session accepted the current version and the editor can clear queued edits.
    Synced {
        buffer_id: usize,
        document_version: i32,
    },
    /// The active file is outside the supported LSP scope for this project.
    Unsupported {
        buffer_id: usize,
        document_version: i32,
    },
    /// The sync attempt failed and the editor should keep queued edits for later fallback.
    Failed {
        buffer_id: usize,
        document_version: i32,
    },
}

/// Immutable snapshot of one buffer used for background document sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DocumentSyncSnapshot {
    /// Stable source-buffer id that owns this document version.
    pub(crate) buffer_id: usize,
    /// Monotonic document version captured when the snapshot was queued.
    pub(crate) document_version: i32,
    /// Canonical filesystem path for the source document.
    pub(crate) file_path: PathBuf,
    /// Cheaply cloned source snapshot stored as a rope.
    pub(crate) text: Rope,
    /// Ordered edits recorded since the previous successful sync.
    pub(crate) changes: Vec<LspTextChange>,
}

/// Immutable snapshot of one saved buffer used for save-triggered LSP sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DocumentSaveSnapshot {
    /// Stable source-buffer id that owns this document version.
    pub(crate) buffer_id: usize,
    /// Monotonic document version captured when the save completed.
    pub(crate) document_version: i32,
    /// Previously owned filesystem path, if the save changed the document URI.
    pub(crate) previous_file_path: Option<PathBuf>,
    /// Canonical filesystem path that now owns the saved document contents.
    pub(crate) file_path: PathBuf,
    /// Cheaply cloned saved snapshot stored as a rope.
    pub(crate) text: Rope,
    /// Ordered edits recorded since the previous successful sync.
    pub(crate) changes: Vec<LspTextChange>,
}

/// Stable session key that scopes reuse by workspace root and server identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionKey {
    root_path: PathBuf,
    server_id: LspServerId,
}

/// Where one request goes, as far as it is known.
#[derive(Debug, PartialEq, Eq)]
enum Routing {
    /// The sessions that serve the request, in the order to try them.
    Routed(Vec<SessionKey>),
    /// Cargo is still resolving the workspace of `manifest_path`.
    Pending { manifest_path: PathBuf },
}

/// Immutable snapshot of the active buffer used for a background lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LookupRequestSnapshot {
    /// Stable source-buffer id that initiated the lookup.
    pub(crate) buffer_id: usize,
    /// Monotonic lookup token used to reject stale responses.
    pub(crate) lookup_token: u64,
    /// Buffer version captured when the lookup was queued.
    pub(crate) document_version: i32,
    /// Canonical filesystem path for the source document.
    pub(crate) file_path: PathBuf,
    /// Cheaply cloned source snapshot stored as a rope.
    pub(crate) text: Rope,
    /// Whether the editor still has unsaved changes in this buffer.
    pub(crate) force_full_sync: bool,
    /// Ordered edits recorded since the previous successful sync.
    pub(crate) changes: Vec<LspTextChange>,
    /// Zero-based line index.
    pub(crate) line: usize,
    /// Zero-based UTF-16 code-unit column.
    pub(crate) character: usize,
}

/// Shared request snapshot type used by navigation and hover lookups.
pub(crate) type NavigationRequestSnapshot = LookupRequestSnapshot;

/// Shared request snapshot type used by navigation and hover lookups.
pub(crate) type HoverRequestSnapshot = LookupRequestSnapshot;

/// Immutable snapshot of the active buffer used for a background signature-help request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SignatureHelpRequestSnapshot {
    /// Stable source-buffer id that initiated the lookup.
    pub(crate) buffer_id: usize,
    /// Monotonic lookup token used to reject stale responses.
    pub(crate) lookup_token: u64,
    /// Buffer version captured when the lookup was queued.
    pub(crate) document_version: i32,
    /// Canonical filesystem path for the source document.
    pub(crate) file_path: PathBuf,
    /// Cheaply cloned source snapshot stored as a rope.
    pub(crate) text: Rope,
    /// Whether the editor still has unsaved changes in this buffer.
    pub(crate) force_full_sync: bool,
    /// Ordered edits recorded since the previous successful sync.
    pub(crate) changes: Vec<LspTextChange>,
    /// Zero-based line index.
    pub(crate) line: usize,
    /// Zero-based UTF-16 code-unit column.
    pub(crate) character: usize,
    /// Stable anchor kept at the start of the active call context.
    pub(crate) anchor_char_idx: usize,
    /// Recently typed trigger text used to classify one immediate trigger request.
    pub(crate) trigger_text: Option<String>,
    /// Whether this request refreshes an already-visible signature-help popup.
    pub(crate) is_retrigger: bool,
}

/// Immutable snapshot of the active buffer used for a background completion request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompletionRequestSnapshot {
    /// Stable source-buffer id that initiated the lookup.
    pub(crate) buffer_id: usize,
    /// Buffer version captured when the lookup was queued.
    pub(crate) document_version: i32,
    /// Canonical filesystem path for the source document.
    pub(crate) file_path: PathBuf,
    /// Cheaply cloned source snapshot stored as a rope.
    pub(crate) text: Rope,
    /// Whether the editor still has unsaved changes in this buffer.
    pub(crate) force_full_sync: bool,
    /// Ordered edits recorded since the previous successful sync.
    pub(crate) changes: Vec<LspTextChange>,
    /// Zero-based line index.
    pub(crate) line: usize,
    /// Zero-based UTF-16 code-unit column.
    pub(crate) character: usize,
    /// Completion request that should receive the result.
    pub(crate) request: CompletionRequest,
    /// Popup anchor preserved while the request is in flight.
    pub(crate) popup_anchor_char_idx: usize,
    /// Recently typed trigger text used to classify immediate trigger requests.
    pub(crate) trigger_text: Option<String>,
}

/// Immutable snapshot of the active buffer used for a background rename request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenameRequestSnapshot {
    /// Stable source-buffer id that initiated the lookup.
    pub(crate) buffer_id: usize,
    /// Monotonic lookup token used to reject stale responses.
    pub(crate) lookup_token: u64,
    /// Buffer version captured when the lookup was queued.
    pub(crate) document_version: i32,
    /// Canonical filesystem path for the source document.
    pub(crate) file_path: PathBuf,
    /// Cheaply cloned source snapshot stored as a rope.
    pub(crate) text: Rope,
    /// Whether the editor still has unsaved changes in this buffer.
    pub(crate) force_full_sync: bool,
    /// Ordered edits recorded since the previous successful sync.
    pub(crate) changes: Vec<LspTextChange>,
    /// Zero-based line index.
    pub(crate) line: usize,
    /// Zero-based UTF-16 code-unit column.
    pub(crate) character: usize,
    /// Replacement symbol name chosen by the user.
    pub(crate) new_name: String,
}

/// Immutable snapshot of the active buffer used for a background code-action request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodeActionRequestSnapshot {
    /// Stable source-buffer id that initiated the lookup.
    pub(crate) buffer_id: usize,
    /// Monotonic lookup token used to reject stale responses.
    pub(crate) lookup_token: u64,
    /// Buffer version captured when the lookup was queued.
    pub(crate) document_version: i32,
    /// Canonical filesystem path for the source document.
    pub(crate) file_path: PathBuf,
    /// Cheaply cloned source snapshot stored as a rope.
    pub(crate) text: Rope,
    /// Whether the editor still has unsaved changes in this buffer.
    pub(crate) force_full_sync: bool,
    /// Ordered edits recorded since the previous successful sync.
    pub(crate) changes: Vec<LspTextChange>,
    /// Requested code-action range in LSP coordinates.
    pub(crate) range: LspRange,
    /// Diagnostics relevant to the requested cursor context.
    pub(crate) diagnostics: Vec<LspDiagnostic>,
}

/// One app-owned registry of reusable workspace-scoped language-server sessions.
pub(crate) struct LspManager {
    sessions: HashMap<SessionKey, SessionHandle>,
    /// Trigger metadata each running session last reported.
    session_capabilities: HashMap<SessionKey, SessionCapabilities>,
    session_event_sender: Sender<ServerSessionEvent>,
    session_event_receiver: Receiver<ServerSessionEvent>,
    /// Finds the workspace of each file without making this thread wait.
    resolver: WorkspaceResolver,
    /// Requests that wait for the resolver.
    deferred: DeferredRequests,
    configuration: Arc<LspConfigurationStore>,
    navigation_sender: Sender<NavigationLookupResult>,
    navigation_receiver: Receiver<NavigationLookupResult>,
    hover_sender: Sender<HoverLookupResult>,
    hover_receiver: Receiver<HoverLookupResult>,
    signature_help_sender: Sender<SignatureHelpLookupResult>,
    signature_help_receiver: Receiver<SignatureHelpLookupResult>,
    rename_sender: Sender<RenameLookupResult>,
    rename_receiver: Receiver<RenameLookupResult>,
    code_action_sender: Sender<CodeActionLookupResult>,
    code_action_receiver: Receiver<CodeActionLookupResult>,
    completion_sender: Sender<CompletionLookupResult>,
    completion_receiver: Receiver<CompletionLookupResult>,
    sync_sender: Sender<DocumentSyncOutcome>,
    sync_receiver: Receiver<DocumentSyncOutcome>,
    progress_tracker: ProgressTracker,
    progress_sender: Sender<LspProgressEvent>,
    progress_receiver: Receiver<LspProgressEvent>,
    diagnostics_sender: Sender<ServerDiagnosticsEvent>,
    diagnostics_receiver: Receiver<ServerDiagnosticsEvent>,
    diagnostics_snapshots: HashMap<(LspServerId, PathBuf), LspFileDiagnostics>,
    pending_navigation_requests: usize,
    pending_hover_requests: usize,
    pending_signature_help_requests: usize,
    pending_rename_requests: usize,
    pending_code_action_requests: usize,
    pending_completion_requests: usize,
    pending_sync_requests: usize,
}

impl LspManager {
    /// Create one manager that spawns the default language-server executable.
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_configuration(Arc::new(LspConfigurationStore::default()))
    }

    /// Create one manager with one explicit LSP configuration snapshot.
    pub(crate) fn with_configuration(configuration: Arc<LspConfigurationStore>) -> Self {
        // Channels remain local to each manager instance so replacing configs
        // never cross-talks between unrelated test runs or app sessions.
        let (navigation_sender, navigation_receiver) = mpsc::channel();
        let (hover_sender, hover_receiver) = mpsc::channel();
        let (signature_help_sender, signature_help_receiver) = mpsc::channel();
        let (rename_sender, rename_receiver) = mpsc::channel();
        let (code_action_sender, code_action_receiver) = mpsc::channel();
        let (completion_sender, completion_receiver) = mpsc::channel();
        let (sync_sender, sync_receiver) = mpsc::channel();
        let (progress_sender, progress_receiver) = mpsc::channel();
        let (diagnostics_sender, diagnostics_receiver) = mpsc::channel();
        let (session_event_sender, session_event_receiver) = mpsc::channel();
        Self {
            sessions: HashMap::new(),
            session_capabilities: HashMap::new(),
            session_event_sender,
            session_event_receiver,
            resolver: WorkspaceResolver::new(),
            deferred: DeferredRequests::default(),
            configuration,
            navigation_sender,
            navigation_receiver,
            hover_sender,
            hover_receiver,
            signature_help_sender,
            signature_help_receiver,
            rename_sender,
            rename_receiver,
            code_action_sender,
            code_action_receiver,
            completion_sender,
            completion_receiver,
            sync_sender,
            sync_receiver,
            progress_tracker: ProgressTracker::default(),
            progress_sender,
            progress_receiver,
            diagnostics_sender,
            diagnostics_receiver,
            diagnostics_snapshots: HashMap::new(),
            pending_navigation_requests: 0,
            pending_hover_requests: 0,
            pending_signature_help_requests: 0,
            pending_rename_requests: 0,
            pending_code_action_requests: 0,
            pending_completion_requests: 0,
            pending_sync_requests: 0,
        }
    }

    /// Replace the configuration used for future session creation.
    pub(crate) fn replace_configuration(&mut self, configuration: Arc<LspConfigurationStore>) {
        self.configuration = configuration;
    }

    /// Return the maximum cached trigger-text length for routed completion sessions.
    pub(crate) fn max_completion_trigger_chars(&self, file_path: &Path) -> usize {
        let mut max_trigger_chars = 0;
        for capabilities in
            self.existing_routed_capabilities_for_path(file_path, LspRouteKind::Completion)
        {
            max_trigger_chars = max_trigger_chars.max(capabilities.max_completion_trigger_chars());
        }
        max_trigger_chars
    }

    /// Return the known routed completion trigger that matches `recent_text`.
    ///
    /// Returns `Some(trigger)` when one already-initialized routed session has
    /// advertised a trigger text that matches the end of `recent_text`, and
    /// `None` when no cached provider metadata currently matches.
    pub(crate) fn matching_completion_trigger(
        &self,
        file_path: &Path,
        recent_text: &str,
    ) -> Option<String> {
        let mut best_match = None;
        let mut best_match_chars = 0;
        for capabilities in
            self.existing_routed_capabilities_for_path(file_path, LspRouteKind::Completion)
        {
            let trigger_text = match capabilities.matching_completion_trigger(recent_text) {
                Some(trigger_text) => trigger_text,
                None => continue,
            };
            let trigger_chars = trigger_text.chars().count();
            if trigger_chars > best_match_chars {
                best_match_chars = trigger_chars;
                best_match = Some(trigger_text);
            }
        }
        best_match
    }

    /// Return the maximum cached trigger-text length for routed signature-help sessions.
    pub(crate) fn max_signature_help_trigger_chars(&self, file_path: &Path) -> usize {
        let mut max_trigger_chars = 0;
        for capabilities in
            self.existing_routed_capabilities_for_path(file_path, LspRouteKind::SignatureHelp)
        {
            max_trigger_chars =
                max_trigger_chars.max(capabilities.max_signature_help_trigger_chars());
        }
        max_trigger_chars
    }

    /// Return the known routed signature-help trigger that matches `recent_text`.
    pub(crate) fn matching_signature_help_trigger(
        &self,
        file_path: &Path,
        recent_text: &str,
    ) -> Option<String> {
        let mut best_match = None;
        let mut best_match_chars = 0;
        for capabilities in
            self.existing_routed_capabilities_for_path(file_path, LspRouteKind::SignatureHelp)
        {
            let trigger_text = match capabilities.matching_signature_help_trigger(recent_text) {
                Some(trigger_text) => trigger_text,
                None => continue,
            };
            let trigger_chars = trigger_text.chars().count();
            if trigger_chars > best_match_chars {
                best_match_chars = trigger_chars;
                best_match = Some(trigger_text);
            }
        }
        best_match
    }

    /// Start one background definition lookup from the supplied editor snapshot.
    pub(crate) fn request_definition(&mut self, snapshot: NavigationRequestSnapshot) {
        self.submit(LspRequest::Navigation {
            snapshot,
            kind: NavigationKind::Definition,
        });
    }

    /// Start one background references lookup from the supplied editor snapshot.
    pub(crate) fn request_references(&mut self, snapshot: NavigationRequestSnapshot) {
        self.submit(LspRequest::Navigation {
            snapshot,
            kind: NavigationKind::References,
        });
    }

    /// Start one background hover lookup from the supplied editor snapshot.
    pub(crate) fn request_hover(&mut self, snapshot: HoverRequestSnapshot) {
        self.submit(LspRequest::Hover(snapshot));
    }

    /// Start one background signature-help lookup from the supplied editor snapshot.
    pub(crate) fn request_signature_help(&mut self, snapshot: SignatureHelpRequestSnapshot) {
        self.submit(LspRequest::SignatureHelp(snapshot));
    }

    /// Start one background completion lookup from the supplied editor snapshot.
    pub(crate) fn request_completion(&mut self, snapshot: CompletionRequestSnapshot) {
        self.submit(LspRequest::Completion(snapshot));
    }

    /// Start one background rename lookup from the supplied editor snapshot.
    pub(crate) fn request_rename(&mut self, snapshot: RenameRequestSnapshot) {
        self.submit(LspRequest::Rename(snapshot));
    }

    /// Start one background code-action lookup from the supplied editor snapshot.
    pub(crate) fn request_code_actions(&mut self, snapshot: CodeActionRequestSnapshot) {
        self.submit(LspRequest::CodeAction(snapshot));
    }

    /// Start one background document sync from the supplied editor snapshot.
    pub(crate) fn request_document_sync(&mut self, snapshot: DocumentSyncSnapshot) {
        self.submit(LspRequest::Sync(snapshot));
    }

    /// Start one background save-triggered sync and `didSave` notification.
    pub(crate) fn request_document_save(&mut self, snapshot: DocumentSaveSnapshot) {
        self.submit(LspRequest::Save(snapshot));
    }

    /// Run `request` on the sessions of its file, once their workspace is known.
    ///
    /// Every editor request goes through here, so none of them can wait for Cargo.
    fn submit(&mut self, request: LspRequest) {
        match self.route_sessions_for_path(request.file_path(), request.route()) {
            Ok(Routing::Routed(sessions)) => self.run(request, Ok(sessions)),
            Ok(Routing::Pending { manifest_path }) => self.defer(manifest_path, request),
            Err(error) => self.run(request, Err(error)),
        }
    }

    /// Hold `request` back until the workspace of `manifest_path` is resolved.
    ///
    /// Popups are dropped instead, because they would open for a cursor position
    /// that can be minutes old by then.
    fn defer(&mut self, manifest_path: PathBuf, request: LspRequest) {
        match request {
            LspRequest::Completion(snapshot) => {
                self.pending_completion_requests += 1;
                let result = CompletionLookupResult {
                    buffer_id: snapshot.buffer_id,
                    document_version: snapshot.document_version,
                    request: snapshot.request,
                    popup_anchor_char_idx: snapshot.popup_anchor_char_idx,
                    outcome: CompletionLookupOutcome::Dropped,
                };
                send_unless_editor_quit(&self.completion_sender, result);
            }
            LspRequest::SignatureHelp(snapshot) => {
                self.pending_signature_help_requests += 1;
                let result = SignatureHelpLookupResult {
                    buffer_id: snapshot.buffer_id,
                    lookup_token: snapshot.lookup_token,
                    document_version: snapshot.document_version,
                    missing_server_binary: false,
                    outcome: SignatureHelpLookupOutcome::Dropped,
                };
                send_unless_editor_quit(&self.signature_help_sender, result);
            }
            request @ (LspRequest::Navigation { .. }
            | LspRequest::Hover(_)
            | LspRequest::Rename(_)
            | LspRequest::CodeAction(_)
            | LspRequest::Sync(_)
            | LspRequest::Save(_)) => self.deferred.park(manifest_path, request),
        }
    }

    /// Run `request` on `sessions`, or report the error that prevented finding them.
    fn run(&mut self, request: LspRequest, sessions: Result<Vec<SessionKey>, WorkspaceError>) {
        match request {
            LspRequest::Navigation { snapshot, kind } => {
                self.run_navigation(snapshot, kind, sessions)
            }
            LspRequest::Hover(snapshot) => self.run_hover(snapshot, sessions),
            LspRequest::SignatureHelp(snapshot) => self.run_signature_help(snapshot, sessions),
            LspRequest::Completion(snapshot) => self.run_completion(snapshot, sessions),
            LspRequest::Rename(snapshot) => self.run_rename(snapshot, sessions),
            LspRequest::CodeAction(snapshot) => self.run_code_actions(snapshot, sessions),
            LspRequest::Sync(snapshot) => self.run_document_sync(snapshot, sessions),
            LspRequest::Save(snapshot) => self.run_document_save(snapshot, sessions),
        }
    }

    /// Run the requests whose workspace was resolved since the last poll.
    fn poll_workspace_resolutions(&mut self) {
        while let Some(FinishedResolution {
            manifest_path,
            result,
        }) = self.resolver.poll()
        {
            for request in self.deferred.take(&manifest_path) {
                match &result {
                    Ok(()) => self.submit(request),
                    // Submitting again would only start the same resolution over.
                    Err(error) => self.run(request, Err(error.clone())),
                }
            }
        }
    }

    /// Look up hover text on `sessions`, or report the error that prevented finding them.
    fn run_hover(
        &mut self,
        snapshot: HoverRequestSnapshot,
        sessions: Result<Vec<SessionKey>, WorkspaceError>,
    ) {
        self.pending_hover_requests += 1;
        let sender = self.hover_sender.clone();
        let sessions = match sessions {
            Ok(sessions) => sessions,
            Err(error) => {
                send_unless_editor_quit(
                    &sender,
                    HoverLookupResult {
                        buffer_id: snapshot.buffer_id,
                        lookup_token: snapshot.lookup_token,
                        document_version: snapshot.document_version,
                        outcome: workspace_error_hover_outcome(&error),
                    },
                );
                return;
            }
        };
        self.spawn_session_worker(&sessions, move |clients| {
            let request = HoverLookupRequest {
                document: DocumentSyncRequest {
                    file_path: snapshot.file_path.clone(),
                    version: snapshot.document_version,
                    text: snapshot.text.clone(),
                    changes: snapshot.changes.clone(),
                },
                force_full_sync: snapshot.force_full_sync,
                position: LspPosition {
                    line: snapshot.line,
                    character: snapshot.character,
                },
            };
            let mut deferred_unavailable = None;
            for client in clients {
                let outcome = hover_outcome_from_result(client.lookup_hover(&request));
                if let HoverLookupOutcome::Unavailable(message) = outcome {
                    deferred_unavailable = Some(message);
                    continue;
                }
                send_unless_editor_quit(
                    &sender,
                    HoverLookupResult {
                        buffer_id: snapshot.buffer_id,
                        lookup_token: snapshot.lookup_token,
                        document_version: snapshot.document_version,
                        outcome,
                    },
                );
                return;
            }
            send_unless_editor_quit(
                &sender,
                HoverLookupResult {
                    buffer_id: snapshot.buffer_id,
                    lookup_token: snapshot.lookup_token,
                    document_version: snapshot.document_version,
                    outcome: HoverLookupOutcome::Unavailable(
                        deferred_unavailable.unwrap_or_else(|| {
                            "no available language server for hover".to_string()
                        }),
                    ),
                },
            );
        });
    }

    /// Look up signature help on `sessions`, or report the error that prevented finding them.
    fn run_signature_help(
        &mut self,
        snapshot: SignatureHelpRequestSnapshot,
        sessions: Result<Vec<SessionKey>, WorkspaceError>,
    ) {
        self.pending_signature_help_requests += 1;
        let sender = self.signature_help_sender.clone();
        let sessions = match sessions {
            Ok(sessions) => sessions,
            Err(error) => {
                send_unless_editor_quit(
                    &sender,
                    SignatureHelpLookupResult {
                        buffer_id: snapshot.buffer_id,
                        lookup_token: snapshot.lookup_token,
                        document_version: snapshot.document_version,
                        missing_server_binary: false,
                        outcome: workspace_error_signature_help_outcome(&error),
                    },
                );
                return;
            }
        };
        self.spawn_session_worker(&sessions, move |clients| {
            let request = SignatureHelpLookupRequest {
                document: DocumentSyncRequest {
                    file_path: snapshot.file_path.clone(),
                    version: snapshot.document_version,
                    text: snapshot.text.clone(),
                    changes: snapshot.changes.clone(),
                },
                force_full_sync: snapshot.force_full_sync,
                position: LspPosition {
                    line: snapshot.line,
                    character: snapshot.character,
                },
                trigger_text: snapshot.trigger_text,
                is_retrigger: snapshot.is_retrigger,
            };
            let mut deferred_unavailable = None;
            let mut deferred_missing_server_binary = false;
            for client in clients {
                let (outcome, missing_server_binary) =
                    signature_help_outcome_from_result(client.lookup_signature_help(&request));
                if let SignatureHelpLookupOutcome::Unavailable(message) = outcome {
                    deferred_unavailable = Some(message);
                    deferred_missing_server_binary = missing_server_binary;
                    continue;
                }
                send_unless_editor_quit(
                    &sender,
                    SignatureHelpLookupResult {
                        buffer_id: snapshot.buffer_id,
                        lookup_token: snapshot.lookup_token,
                        document_version: snapshot.document_version,
                        missing_server_binary,
                        outcome,
                    },
                );
                return;
            }
            send_unless_editor_quit(
                &sender,
                SignatureHelpLookupResult {
                    buffer_id: snapshot.buffer_id,
                    lookup_token: snapshot.lookup_token,
                    document_version: snapshot.document_version,
                    missing_server_binary: deferred_missing_server_binary,
                    outcome: SignatureHelpLookupOutcome::Unavailable(
                        deferred_unavailable.unwrap_or_else(|| {
                            "no available language server for signature help".to_string()
                        }),
                    ),
                },
            );
        });
    }

    /// Look up completions on `sessions`, or report the error that prevented finding them.
    fn run_completion(
        &mut self,
        snapshot: CompletionRequestSnapshot,
        sessions: Result<Vec<SessionKey>, WorkspaceError>,
    ) {
        self.pending_completion_requests += 1;
        let sender = self.completion_sender.clone();
        let CompletionRequestSnapshot {
            buffer_id,
            document_version,
            file_path,
            text,
            force_full_sync,
            changes,
            line,
            character,
            request: completion_request,
            popup_anchor_char_idx,
            trigger_text,
        } = snapshot;
        let sessions = match sessions {
            Ok(sessions) => sessions,
            Err(error) => {
                send_unless_editor_quit(
                    &sender,
                    CompletionLookupResult {
                        buffer_id,
                        document_version,
                        request: completion_request,
                        popup_anchor_char_idx,
                        outcome: workspace_error_completion_outcome(&error),
                    },
                );
                return;
            }
        };
        self.spawn_session_worker(&sessions, move |clients| {
            // Completion requests reuse the same background LSP flow as hover so
            // typing never blocks on transport startup or server indexing.
            let request = CompletionLookupRequest {
                document: DocumentSyncRequest {
                    file_path,
                    version: document_version,
                    text,
                    changes,
                },
                force_full_sync,
                position: LspPosition { line, character },
                trigger_text,
            };
            let mut deferred_unavailable = None;
            for client in clients {
                let outcome = completion_outcome_from_result(client.lookup_completion(&request));
                if let CompletionLookupOutcome::Unavailable(message) = outcome {
                    deferred_unavailable = Some(message);
                    continue;
                }
                send_unless_editor_quit(
                    &sender,
                    CompletionLookupResult {
                        buffer_id,
                        document_version,
                        request: completion_request.clone(),
                        popup_anchor_char_idx,
                        outcome,
                    },
                );
                return;
            }
            send_unless_editor_quit(
                &sender,
                CompletionLookupResult {
                    buffer_id,
                    document_version,
                    request: completion_request,
                    popup_anchor_char_idx,
                    outcome: CompletionLookupOutcome::Unavailable(
                        deferred_unavailable.unwrap_or_else(|| {
                            "no available language server for completion".to_string()
                        }),
                    ),
                },
            );
        });
    }

    /// Look up one rename on `sessions`, or report the error that prevented finding them.
    fn run_rename(
        &mut self,
        snapshot: RenameRequestSnapshot,
        sessions: Result<Vec<SessionKey>, WorkspaceError>,
    ) {
        self.pending_rename_requests += 1;
        let sender = self.rename_sender.clone();
        let sessions = match sessions {
            Ok(sessions) => sessions,
            Err(error) => {
                send_unless_editor_quit(
                    &sender,
                    RenameLookupResult {
                        buffer_id: snapshot.buffer_id,
                        lookup_token: snapshot.lookup_token,
                        document_version: snapshot.document_version,
                        outcome: workspace_error_rename_outcome(&error),
                    },
                );
                return;
            }
        };
        self.spawn_session_worker(&sessions, move |clients| {
            let request = RenameLookupRequest {
                document: DocumentSyncRequest {
                    file_path: snapshot.file_path.clone(),
                    version: snapshot.document_version,
                    text: snapshot.text.clone(),
                    changes: snapshot.changes.clone(),
                },
                force_full_sync: snapshot.force_full_sync,
                position: LspPosition {
                    line: snapshot.line,
                    character: snapshot.character,
                },
                new_name: snapshot.new_name,
            };
            let mut deferred_unavailable = None;
            for client in clients {
                let outcome = rename_outcome_from_result(client.lookup_rename(&request));
                if let RenameLookupOutcome::Unavailable(message) = outcome {
                    deferred_unavailable = Some(message);
                    continue;
                }
                send_unless_editor_quit(
                    &sender,
                    RenameLookupResult {
                        buffer_id: snapshot.buffer_id,
                        lookup_token: snapshot.lookup_token,
                        document_version: snapshot.document_version,
                        outcome,
                    },
                );
                return;
            }
            send_unless_editor_quit(
                &sender,
                RenameLookupResult {
                    buffer_id: snapshot.buffer_id,
                    lookup_token: snapshot.lookup_token,
                    document_version: snapshot.document_version,
                    outcome: RenameLookupOutcome::Unavailable(
                        deferred_unavailable.unwrap_or_else(|| {
                            "no available language server for rename".to_string()
                        }),
                    ),
                },
            );
        });
    }

    /// Look up code actions on `sessions`, or report the error that prevented finding them.
    fn run_code_actions(
        &mut self,
        snapshot: CodeActionRequestSnapshot,
        sessions: Result<Vec<SessionKey>, WorkspaceError>,
    ) {
        self.pending_code_action_requests += 1;
        let sender = self.code_action_sender.clone();
        let sessions = match sessions {
            Ok(sessions) => sessions,
            Err(error) => {
                send_unless_editor_quit(
                    &sender,
                    CodeActionLookupResult {
                        buffer_id: snapshot.buffer_id,
                        lookup_token: snapshot.lookup_token,
                        document_version: snapshot.document_version,
                        outcome: workspace_error_code_action_outcome(&error),
                    },
                );
                return;
            }
        };
        self.spawn_session_worker(&sessions, move |clients| {
            let request = CodeActionLookupRequest {
                document: DocumentSyncRequest {
                    file_path: snapshot.file_path.clone(),
                    version: snapshot.document_version,
                    text: snapshot.text.clone(),
                    changes: snapshot.changes.clone(),
                },
                force_full_sync: snapshot.force_full_sync,
                range: snapshot.range,
                diagnostics: snapshot.diagnostics.clone(),
            };
            let mut deferred_unavailable = None;
            for client in clients {
                let outcome = code_action_outcome_from_result(client.lookup_code_actions(&request));
                if let CodeActionLookupOutcome::Unavailable(message) = outcome {
                    deferred_unavailable = Some(message);
                    continue;
                }
                send_unless_editor_quit(
                    &sender,
                    CodeActionLookupResult {
                        buffer_id: snapshot.buffer_id,
                        lookup_token: snapshot.lookup_token,
                        document_version: snapshot.document_version,
                        outcome,
                    },
                );
                return;
            }
            send_unless_editor_quit(
                &sender,
                CodeActionLookupResult {
                    buffer_id: snapshot.buffer_id,
                    lookup_token: snapshot.lookup_token,
                    document_version: snapshot.document_version,
                    outcome: CodeActionLookupOutcome::Unavailable(
                        deferred_unavailable.unwrap_or_else(|| {
                            "no available language server for code actions".to_string()
                        }),
                    ),
                },
            );
        });
    }

    /// Look up navigation targets on `sessions`, or report the error that prevented finding them.
    fn run_navigation(
        &mut self,
        snapshot: NavigationRequestSnapshot,
        kind: NavigationKind,
        sessions: Result<Vec<SessionKey>, WorkspaceError>,
    ) {
        self.pending_navigation_requests += 1;
        let sender = self.navigation_sender.clone();
        let sessions = match sessions {
            Ok(sessions) => sessions,
            Err(error) => {
                send_unless_editor_quit(
                    &sender,
                    NavigationLookupResult {
                        kind,
                        buffer_id: snapshot.buffer_id,
                        lookup_token: snapshot.lookup_token,
                        document_version: snapshot.document_version,
                        outcome: workspace_error_outcome(&error),
                    },
                );
                return;
            }
        };
        self.spawn_session_worker(&sessions, move |clients| {
            let request = NavigationLookupRequest {
                document: DocumentSyncRequest {
                    file_path: snapshot.file_path.clone(),
                    version: snapshot.document_version,
                    text: snapshot.text.clone(),
                    changes: snapshot.changes.clone(),
                },
                force_full_sync: snapshot.force_full_sync,
                position: LspPosition {
                    line: snapshot.line,
                    character: snapshot.character,
                },
            };
            let mut deferred_unavailable = None;
            for client in clients {
                let result = match kind {
                    NavigationKind::Definition => client.lookup_definition(&request),
                    NavigationKind::References => client.lookup_references(&request),
                };
                let outcome = navigation_outcome_from_result(result);
                if let NavigationLookupOutcome::Unavailable(message) = outcome {
                    deferred_unavailable = Some(message);
                    continue;
                }
                send_unless_editor_quit(
                    &sender,
                    NavigationLookupResult {
                        kind,
                        buffer_id: snapshot.buffer_id,
                        lookup_token: snapshot.lookup_token,
                        document_version: snapshot.document_version,
                        outcome,
                    },
                );
                return;
            }
            send_unless_editor_quit(
                &sender,
                NavigationLookupResult {
                    kind,
                    buffer_id: snapshot.buffer_id,
                    lookup_token: snapshot.lookup_token,
                    document_version: snapshot.document_version,
                    outcome: NavigationLookupOutcome::Unavailable(
                        deferred_unavailable.unwrap_or_else(|| {
                            "no available language server for navigation".to_string()
                        }),
                    ),
                },
            );
        });
    }

    /// Sync one document to `sessions`.
    ///
    /// An error that prevented finding the sessions is reported as a failed or unsupported sync.
    fn run_document_sync(
        &mut self,
        snapshot: DocumentSyncSnapshot,
        sessions: Result<Vec<SessionKey>, WorkspaceError>,
    ) {
        self.pending_sync_requests += 1;
        let sender = self.sync_sender.clone();
        let sessions = match sessions {
            Ok(sessions) => sessions,
            Err(
                WorkspaceError::UnsupportedFileType(_) | WorkspaceError::UnsupportedProject { .. },
            ) => {
                send_unless_editor_quit(
                    &sender,
                    DocumentSyncOutcome::Unsupported {
                        buffer_id: snapshot.buffer_id,
                        document_version: snapshot.document_version,
                    },
                );
                return;
            }
            Err(_) => {
                send_unless_editor_quit(
                    &sender,
                    DocumentSyncOutcome::Failed {
                        buffer_id: snapshot.buffer_id,
                        document_version: snapshot.document_version,
                    },
                );
                return;
            }
        };
        self.spawn_session_worker(&sessions, move |clients| {
            let request = DocumentSyncRequest {
                file_path: snapshot.file_path,
                version: snapshot.document_version,
                text: snapshot.text,
                changes: snapshot.changes,
            };
            let mut synced_any = false;
            for client in clients {
                if client.sync_document(&request).is_ok() {
                    synced_any = true;
                }
            }
            let outcome = if synced_any {
                DocumentSyncOutcome::Synced {
                    buffer_id: snapshot.buffer_id,
                    document_version: snapshot.document_version,
                }
            } else {
                DocumentSyncOutcome::Failed {
                    buffer_id: snapshot.buffer_id,
                    document_version: snapshot.document_version,
                }
            };
            send_unless_editor_quit(&sender, outcome);
        });
    }

    /// Sync one saved document to `sessions` and send `didSave`.
    ///
    /// An error that prevented finding the sessions is reported as a failed or unsupported sync.
    fn run_document_save(
        &mut self,
        snapshot: DocumentSaveSnapshot,
        sessions: Result<Vec<SessionKey>, WorkspaceError>,
    ) {
        self.pending_sync_requests += 1;
        let sender = self.sync_sender.clone();
        // Reuse the old session only when it already exists so save-as can close
        // the former URI without accidentally starting a second workspace session.
        let previous_sessions = snapshot
            .previous_file_path
            .as_ref()
            .map(|path| self.existing_sessions_for_path(path))
            .unwrap_or_default();
        let sessions = match sessions {
            Ok(sessions) => sessions,
            Err(
                WorkspaceError::UnsupportedFileType(_) | WorkspaceError::UnsupportedProject { .. },
            ) => {
                send_unless_editor_quit(
                    &sender,
                    DocumentSyncOutcome::Unsupported {
                        buffer_id: snapshot.buffer_id,
                        document_version: snapshot.document_version,
                    },
                );
                return;
            }
            Err(_) => {
                send_unless_editor_quit(
                    &sender,
                    DocumentSyncOutcome::Failed {
                        buffer_id: snapshot.buffer_id,
                        document_version: snapshot.document_version,
                    },
                );
                return;
            }
        };
        if let Some(previous_path) = snapshot.previous_file_path.as_ref() {
            // Save-as needs each server session to release the old URI before the
            // replacement path becomes the authoritative one; the close reaches
            // the driver ahead of the worker's sync.
            for key in previous_sessions
                .iter()
                .filter(|key| sessions.contains(key))
            {
                if let Some(session) = self.sessions.get(key) {
                    session.close_document(previous_path);
                }
            }
        }
        self.spawn_session_worker(&sessions, move |clients| {
            let DocumentSaveSnapshot {
                buffer_id,
                document_version,
                file_path,
                text,
                changes,
                ..
            } = snapshot;
            let request = DocumentSyncRequest {
                file_path,
                version: document_version,
                text,
                changes,
            };
            let mut synced_any = false;
            for client in clients {
                let save_result = client.sync_document_for_save(&request).and_then(|()| {
                    client.save_document(&request.file_path, &request.text);
                    client.request_document_diagnostics(&request.file_path, document_version)
                });
                if save_result.is_ok() {
                    synced_any = true;
                }
            }
            let outcome = if synced_any {
                DocumentSyncOutcome::Synced {
                    buffer_id,
                    document_version,
                }
            } else {
                DocumentSyncOutcome::Failed {
                    buffer_id,
                    document_version,
                }
            };
            send_unless_editor_quit(&sender, outcome);
        });
    }

    /// Drain any completed background lookups and apply them to `editor`.
    pub(crate) fn poll(&mut self, editor: &mut crate::editor_state::EditorState) {
        let mut saw_progress_event = false;
        self.poll_workspace_resolutions();
        self.poll_session_events();
        loop {
            match self.navigation_receiver.try_recv() {
                Ok(result) => {
                    self.pending_navigation_requests =
                        self.pending_navigation_requests.saturating_sub(1);
                    editor.apply_navigation_lookup_result(result);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending_navigation_requests = 0;
                    break;
                }
            }
        }
        loop {
            match self.hover_receiver.try_recv() {
                Ok(result) => {
                    self.pending_hover_requests = self.pending_hover_requests.saturating_sub(1);
                    editor.apply_hover_lookup_result(result);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending_hover_requests = 0;
                    break;
                }
            }
        }
        loop {
            match self.signature_help_receiver.try_recv() {
                Ok(result) => {
                    self.pending_signature_help_requests =
                        self.pending_signature_help_requests.saturating_sub(1);
                    editor.apply_signature_help_lookup_result(result);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending_signature_help_requests = 0;
                    break;
                }
            }
        }
        loop {
            match self.rename_receiver.try_recv() {
                Ok(result) => {
                    self.pending_rename_requests = self.pending_rename_requests.saturating_sub(1);
                    editor.apply_rename_lookup_result(result);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending_rename_requests = 0;
                    break;
                }
            }
        }
        loop {
            match self.code_action_receiver.try_recv() {
                Ok(result) => {
                    self.pending_code_action_requests =
                        self.pending_code_action_requests.saturating_sub(1);
                    editor.apply_code_action_lookup_result(result);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending_code_action_requests = 0;
                    break;
                }
            }
        }
        loop {
            match self.completion_receiver.try_recv() {
                Ok(result) => {
                    self.pending_completion_requests =
                        self.pending_completion_requests.saturating_sub(1);
                    editor.apply_completion_lookup_result(result);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending_completion_requests = 0;
                    break;
                }
            }
        }
        loop {
            match self.sync_receiver.try_recv() {
                Ok(outcome) => {
                    self.pending_sync_requests = self.pending_sync_requests.saturating_sub(1);
                    editor.apply_document_sync_outcome(outcome);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending_sync_requests = 0;
                    break;
                }
            }
        }
        loop {
            match self.diagnostics_receiver.try_recv() {
                Ok(event) => {
                    self.apply_server_diagnostics(editor, event);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        let waiting_changed = self
            .progress_tracker
            .set_waiting_servers(self.resolver.waiting_servers(Instant::now()));
        loop {
            match self.progress_receiver.try_recv() {
                Ok(event) => {
                    saw_progress_event = true;
                    editor.set_lsp_progress_lines(self.progress_tracker.apply(event));
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        if !saw_progress_event && (waiting_changed || self.progress_tracker.has_visible_lines()) {
            // Quiet polls keep the overlay moving forward even without fresh
            // events, which lets the spinner animate and stale lines expire.
            editor.set_lsp_progress_lines(self.progress_tracker.poll_visible_lines());
        }
    }

    /// Return whether any LSP work is still running in the background.
    pub(crate) fn has_pending_work(&self) -> bool {
        self.pending_navigation_requests > 0
            || self.pending_hover_requests > 0
            || self.pending_signature_help_requests > 0
            || self.pending_rename_requests > 0
            || self.pending_code_action_requests > 0
            || self.pending_completion_requests > 0
            || self.pending_sync_requests > 0
            || self.resolver.is_busy()
            || self.progress_tracker.has_visible_lines()
    }

    /// Return whether the app loop should keep polling idle sessions for notifications.
    pub(crate) fn should_background_poll(&self) -> bool {
        !self.sessions.is_empty() || self.has_pending_work()
    }

    /// Resolve or create the reusable sessions for one file path and route kind.
    fn route_sessions_for_path(
        &mut self,
        file_path: &Path,
        route: LspRouteKind,
    ) -> Result<Routing, WorkspaceError> {
        let language = language_for_path(file_path)
            .ok_or_else(|| WorkspaceError::UnsupportedFileType(file_path.to_path_buf()))?;
        let servers = route_servers(language, route);
        if servers.is_empty() {
            return Err(WorkspaceError::UnsupportedFileType(file_path.to_path_buf()));
        }

        // Each route can resolve through multiple cooperating built-ins. We keep
        // the successful sessions and only surface an unsupported-project error
        // when none of the candidate servers can claim the file's workspace.
        let mut resolved = Vec::new();
        let mut fatal_error = None;
        for server in servers {
            match self.resolver.resolve(file_path, server) {
                Ok(WorkspaceLookup::Ready(workspace)) => {
                    resolved.push(self.session_for_workspace(workspace, server));
                }
                // The request is routed again as a whole once Cargo has answered.
                Ok(WorkspaceLookup::Pending { manifest_path }) => {
                    return Ok(Routing::Pending { manifest_path });
                }
                Err(WorkspaceError::UnsupportedProject { .. }) => {}
                Err(error) => {
                    fatal_error = Some(error);
                    break;
                }
            }
        }
        if !resolved.is_empty() {
            return Ok(Routing::Routed(resolved));
        }
        if let Some(error) = fatal_error {
            return Err(error);
        }
        Err(WorkspaceError::unsupported_project(
            file_path.to_path_buf(),
            supported_project_description(language),
        ))
    }

    /// Return the reusable session for one workspace and server, creating it when needed.
    fn session_for_workspace(
        &mut self,
        workspace: ProjectWorkspace,
        server: &'static LspServerDescriptor,
    ) -> SessionKey {
        let key = SessionKey {
            root_path: workspace.root_path.clone(),
            server_id: server.id,
        };
        // A driver that panicked has dropped everything it owned, so a fresh
        // session replaces it instead of failing every later request.
        if self
            .sessions
            .get(&key)
            .is_some_and(|session| !session.is_alive())
        {
            self.sessions.remove(&key);
            self.session_capabilities.remove(&key);
        }
        if !self.sessions.contains_key(&key) {
            let session = SessionHandle::new_with_configuration(
                workspace,
                server,
                Arc::clone(&self.configuration),
                SessionEventSenders {
                    progress: self.progress_sender.clone(),
                    diagnostics: self.diagnostics_sender.clone(),
                    session: self.session_event_sender.clone(),
                },
            );
            self.sessions.insert(key.clone(), session);
        }
        key
    }

    /// Run `work` on a worker thread that may wait on the sessions behind `keys`.
    fn spawn_session_worker(
        &self,
        keys: &[SessionKey],
        work: impl FnOnce(Vec<SessionClient>) + Send + 'static,
    ) {
        SessionHandle::spawn_worker(keys.iter().filter_map(|key| self.sessions.get(key)), work);
    }

    /// Report one filesystem change Ordex performed to every interested server.
    ///
    /// Only already-running sessions whose workspace contains `path` are told,
    /// so this never starts a server just to announce a write.
    pub(crate) fn notify_watched_file_change(&self, path: &Path, kind: LspFileChangeKind) {
        for (key, session) in &self.sessions {
            if !path.starts_with(&key.root_path) {
                continue;
            }
            session.notify_watched_file_change(path, kind);
        }
    }

    /// Return the existing reusable sessions for one file path without creating them.
    fn existing_sessions_for_path(&self, file_path: &Path) -> Vec<SessionKey> {
        let Some(language) = language_for_path(file_path) else {
            return Vec::new();
        };
        // Existing-session lookup should stay non-destructive, so it reuses only
        // already-created sessions whose server-specific project root still matches.
        route_servers(language, LspRouteKind::Sync)
            .into_iter()
            .filter_map(|server| {
                let workspace = self.resolver.resolved(file_path, server)?;
                let key = SessionKey {
                    root_path: workspace.root_path,
                    server_id: server.id,
                };
                self.sessions.contains_key(&key).then_some(key)
            })
            .collect()
    }

    /// Return the capabilities of the running routed sessions for one file path.
    fn existing_routed_capabilities_for_path(
        &self,
        file_path: &Path,
        kind: LspRouteKind,
    ) -> Vec<&SessionCapabilities> {
        let Some(language) = language_for_path(file_path) else {
            return Vec::new();
        };
        // Trigger metadata should be read from already-started sessions only so
        // main-loop polling never creates new sessions or repeats initialization.
        route_servers(language, kind)
            .into_iter()
            .filter_map(|server| {
                self.session_capabilities
                    .iter()
                    .filter(|(key, _)| {
                        key.server_id == server.id && file_path.starts_with(&key.root_path)
                    })
                    .max_by_key(|(key, _)| key.root_path.components().count())
                    .map(|(_, capabilities)| capabilities)
            })
            .collect()
    }

    /// Merge one per-server diagnostics snapshot and apply the combined file view.
    ///
    /// Returns `true` when the editor-visible diagnostics changed after applying
    /// the update, and `false` when the update was stale or produced no visible
    /// change.
    fn apply_server_diagnostics(
        &mut self,
        editor: &mut crate::editor_state::EditorState,
        event: ServerDiagnosticsEvent,
    ) -> bool {
        let key = (event.server_id, event.update.file_path.clone());
        // Ignore stale snapshots before touching the merged per-file cache.
        if let Some(existing) = self.diagnostics_snapshots.get(&key)
            && should_ignore_update(existing, &event.update)
        {
            return false;
        }
        if event.update.is_empty() {
            self.diagnostics_snapshots.remove(&key);
        } else {
            self.diagnostics_snapshots.insert(key, event.update.clone());
        }

        let Some(merged) = self.merged_diagnostics_for_file(&event.update.file_path) else {
            return editor.apply_lsp_file_diagnostics(LspFileDiagnostics::new(
                event.update.file_path,
                event.update.version,
                Vec::new(),
            ));
        };
        editor.apply_lsp_file_diagnostics(merged)
    }

    /// Combine all per-server diagnostics snapshots for one file into one view.
    fn merged_diagnostics_for_file(&self, file_path: &Path) -> Option<LspFileDiagnostics> {
        // Multiple LSP servers may contribute diagnostics for the same file, so
        // the editor receives one merged snapshot rather than one server clobbering
        // another server's results in the active-file cache.
        let mut saw_snapshot = false;
        let mut version = None;
        let mut diagnostics = Vec::new();
        for update in self
            .diagnostics_snapshots
            .iter()
            .filter_map(|((_, path), update)| (path == file_path).then_some(update))
        {
            saw_snapshot = true;
            version = version.max(update.version);
            diagnostics.extend(update.diagnostics.iter().cloned());
        }
        if !saw_snapshot {
            return None;
        }
        Some(LspFileDiagnostics::new(
            file_path.to_path_buf(),
            version,
            diagnostics,
        ))
    }

    /// Apply the capabilities and refresh requests sessions reported since the last poll.
    fn poll_session_events(&mut self) {
        while let Ok(ServerSessionEvent {
            workspace_root,
            server_id,
            event,
        }) = self.session_event_receiver.try_recv()
        {
            let key = SessionKey {
                root_path: workspace_root,
                server_id,
            };
            match event {
                SessionEvent::Capabilities(capabilities) => {
                    self.session_capabilities.insert(key, capabilities);
                }
                SessionEvent::DiagnosticRefreshRequested => {
                    // Diagnostic refresh issues nested request/response round
                    // trips, so that work stays off the UI thread.
                    self.spawn_session_worker(&[key], |clients| {
                        for client in clients {
                            let _ = client.refresh_diagnostics();
                        }
                    });
                }
                // Progress and diagnostics travel on their own channels.
                SessionEvent::Progress(_) | SessionEvent::Diagnostics(_) => {}
            }
        }
    }
}

/// Convert one session hover result into one manager-level outcome.
fn hover_outcome_from_result(result: Result<Option<String>, SessionError>) -> HoverLookupOutcome {
    match result {
        Ok(Some(text)) => HoverLookupOutcome::Found(text),
        Ok(None) => HoverLookupOutcome::NotFound,
        Err(SessionError::Spawn(error)) => HoverLookupOutcome::Unavailable(error.to_string()),
        Err(SessionError::MissingStdin | SessionError::MissingStdout) => {
            HoverLookupOutcome::Unavailable(
                "language server did not expose its stdio transport".to_string(),
            )
        }
        Err(SessionError::Protocol(error)) => HoverLookupOutcome::Error(error.to_string()),
        Err(error @ SessionError::Superseded(_)) => HoverLookupOutcome::Error(error.to_string()),
        Err(SessionError::Server(error))
        | Err(SessionError::RequestCancelled(error))
        | Err(SessionError::ContentModified(error)) => HoverLookupOutcome::Error(error),
    }
}

/// Convert one session signature-help result into one manager-level outcome.
fn signature_help_outcome_from_result(
    result: Result<Option<LspSignatureHelp>, SessionError>,
) -> (SignatureHelpLookupOutcome, bool) {
    match result {
        Ok(Some(help)) => (SignatureHelpLookupOutcome::Found(help), false),
        Ok(None) => (SignatureHelpLookupOutcome::NotFound, false),
        Err(SessionError::Spawn(error)) => (
            SignatureHelpLookupOutcome::Unavailable(error.to_string()),
            error.is_missing_from_path(),
        ),
        Err(SessionError::MissingStdin | SessionError::MissingStdout) => (
            SignatureHelpLookupOutcome::Unavailable(
                "language server did not expose its stdio transport".to_string(),
            ),
            false,
        ),
        Err(SessionError::Protocol(error)) => {
            (SignatureHelpLookupOutcome::Error(error.to_string()), false)
        }
        Err(error @ SessionError::Superseded(_)) => {
            (SignatureHelpLookupOutcome::Error(error.to_string()), false)
        }
        Err(SessionError::Server(error))
        | Err(SessionError::RequestCancelled(error))
        | Err(SessionError::ContentModified(error)) => {
            (SignatureHelpLookupOutcome::Error(error), false)
        }
    }
}

/// Convert one session completion result into one manager-level outcome.
fn completion_outcome_from_result(
    result: Result<Vec<LspCompletionItem>, SessionError>,
) -> CompletionLookupOutcome {
    match result {
        Ok(items) if !items.is_empty() => CompletionLookupOutcome::Found(items),
        Ok(_) => CompletionLookupOutcome::NotFound,
        Err(SessionError::Spawn(error)) => CompletionLookupOutcome::Unavailable(error.to_string()),
        Err(SessionError::MissingStdin | SessionError::MissingStdout) => {
            CompletionLookupOutcome::Unavailable(
                "language server did not expose its stdio transport".to_string(),
            )
        }
        Err(SessionError::Protocol(error)) => CompletionLookupOutcome::Error(error.to_string()),
        Err(error @ SessionError::Superseded(_)) => {
            CompletionLookupOutcome::Error(error.to_string())
        }
        Err(SessionError::Server(error))
        | Err(SessionError::RequestCancelled(error))
        | Err(SessionError::ContentModified(error)) => CompletionLookupOutcome::Error(error),
    }
}

/// Convert one session rename result into one manager-level outcome.
fn rename_outcome_from_result(
    result: Result<Option<LspWorkspaceEdit>, SessionError>,
) -> RenameLookupOutcome {
    match result {
        Ok(Some(edit)) => RenameLookupOutcome::Applied(edit),
        Ok(None) => RenameLookupOutcome::NotFound,
        Err(SessionError::Spawn(error)) => RenameLookupOutcome::Unavailable(error.to_string()),
        Err(SessionError::MissingStdin | SessionError::MissingStdout) => {
            RenameLookupOutcome::Unavailable(
                "language server did not expose its stdio transport".to_string(),
            )
        }
        Err(SessionError::Protocol(error)) => RenameLookupOutcome::Error(error.to_string()),
        Err(error @ SessionError::Superseded(_)) => RenameLookupOutcome::Error(error.to_string()),
        Err(SessionError::Server(error))
        | Err(SessionError::RequestCancelled(error))
        | Err(SessionError::ContentModified(error)) => RenameLookupOutcome::Error(error),
    }
}

/// Convert one session code-action result into one manager-level outcome.
fn code_action_outcome_from_result(
    result: Result<Vec<LspCodeAction>, SessionError>,
) -> CodeActionLookupOutcome {
    match result {
        Ok(actions) if !actions.is_empty() => CodeActionLookupOutcome::Found(actions),
        Ok(_) => CodeActionLookupOutcome::NotFound,
        Err(SessionError::Spawn(error)) => CodeActionLookupOutcome::Unavailable(error.to_string()),
        Err(SessionError::MissingStdin | SessionError::MissingStdout) => {
            CodeActionLookupOutcome::Unavailable(
                "language server did not expose its stdio transport".to_string(),
            )
        }
        Err(SessionError::Protocol(error)) => CodeActionLookupOutcome::Error(error.to_string()),
        Err(error @ SessionError::Superseded(_)) => {
            CodeActionLookupOutcome::Error(error.to_string())
        }
        Err(SessionError::Server(error))
        | Err(SessionError::RequestCancelled(error))
        | Err(SessionError::ContentModified(error)) => CodeActionLookupOutcome::Error(error),
    }
}

/// Convert one session navigation result into one manager-level outcome.
fn navigation_outcome_from_result(
    result: Result<Vec<SessionNavigationTarget>, SessionError>,
) -> NavigationLookupOutcome {
    match result {
        Ok(targets) => targets_to_outcome(targets),
        Err(SessionError::Spawn(error)) => NavigationLookupOutcome::Unavailable(error.to_string()),
        Err(SessionError::MissingStdin | SessionError::MissingStdout) => {
            NavigationLookupOutcome::Unavailable(
                "language server did not expose its stdio transport".to_string(),
            )
        }
        Err(SessionError::Protocol(error)) => NavigationLookupOutcome::Error(error.to_string()),
        Err(error @ SessionError::Superseded(_)) => {
            NavigationLookupOutcome::Error(error.to_string())
        }
        Err(SessionError::Server(error))
        | Err(SessionError::RequestCancelled(error))
        | Err(SessionError::ContentModified(error)) => NavigationLookupOutcome::Error(error),
    }
}

/// Convert a workspace discovery failure into a user-visible navigation outcome.
fn workspace_error_outcome(error: &WorkspaceError) -> NavigationLookupOutcome {
    match error {
        WorkspaceError::UnsupportedFileType(_) => {
            NavigationLookupOutcome::UnsupportedFile(error.to_string())
        }
        WorkspaceError::UnsupportedProject { .. } => {
            NavigationLookupOutcome::UnsupportedProject(error.to_string())
        }
        WorkspaceError::CurrentDirectory(_)
        | WorkspaceError::Canonicalize { .. }
        | WorkspaceError::CargoMetadata { .. } => NavigationLookupOutcome::Error(error.to_string()),
    }
}

/// Convert a workspace discovery failure into a user-visible hover outcome.
fn workspace_error_hover_outcome(error: &WorkspaceError) -> HoverLookupOutcome {
    match error {
        WorkspaceError::UnsupportedFileType(_) => {
            HoverLookupOutcome::UnsupportedFile(error.to_string())
        }
        WorkspaceError::UnsupportedProject { .. } => {
            HoverLookupOutcome::UnsupportedProject(error.to_string())
        }
        WorkspaceError::CurrentDirectory(_)
        | WorkspaceError::Canonicalize { .. }
        | WorkspaceError::CargoMetadata { .. } => HoverLookupOutcome::Error(error.to_string()),
    }
}

/// Convert a workspace discovery failure into a user-visible signature-help outcome.
fn workspace_error_signature_help_outcome(error: &WorkspaceError) -> SignatureHelpLookupOutcome {
    match error {
        WorkspaceError::UnsupportedFileType(_) => {
            SignatureHelpLookupOutcome::UnsupportedFile(error.to_string())
        }
        WorkspaceError::UnsupportedProject { .. } => {
            SignatureHelpLookupOutcome::UnsupportedProject(error.to_string())
        }
        WorkspaceError::CurrentDirectory(_)
        | WorkspaceError::Canonicalize { .. }
        | WorkspaceError::CargoMetadata { .. } => {
            SignatureHelpLookupOutcome::Error(error.to_string())
        }
    }
}

/// Convert a workspace discovery failure into a manager-level completion outcome.
fn workspace_error_completion_outcome(error: &WorkspaceError) -> CompletionLookupOutcome {
    match error {
        WorkspaceError::UnsupportedFileType(_) => {
            CompletionLookupOutcome::UnsupportedFile(error.to_string())
        }
        WorkspaceError::UnsupportedProject { .. } => {
            CompletionLookupOutcome::UnsupportedProject(error.to_string())
        }
        WorkspaceError::CurrentDirectory(_)
        | WorkspaceError::Canonicalize { .. }
        | WorkspaceError::CargoMetadata { .. } => CompletionLookupOutcome::Error(error.to_string()),
    }
}

/// Convert a workspace discovery failure into a user-visible rename outcome.
fn workspace_error_rename_outcome(error: &WorkspaceError) -> RenameLookupOutcome {
    match error {
        WorkspaceError::UnsupportedFileType(_) => {
            RenameLookupOutcome::UnsupportedFile(error.to_string())
        }
        WorkspaceError::UnsupportedProject { .. } => {
            RenameLookupOutcome::UnsupportedProject(error.to_string())
        }
        WorkspaceError::CurrentDirectory(_)
        | WorkspaceError::Canonicalize { .. }
        | WorkspaceError::CargoMetadata { .. } => RenameLookupOutcome::Error(error.to_string()),
    }
}

/// Convert a workspace discovery failure into a user-visible code-action outcome.
fn workspace_error_code_action_outcome(error: &WorkspaceError) -> CodeActionLookupOutcome {
    match error {
        WorkspaceError::UnsupportedFileType(_) => {
            CodeActionLookupOutcome::UnsupportedFile(error.to_string())
        }
        WorkspaceError::UnsupportedProject { .. } => {
            CodeActionLookupOutcome::UnsupportedProject(error.to_string())
        }
        WorkspaceError::CurrentDirectory(_)
        | WorkspaceError::Canonicalize { .. }
        | WorkspaceError::CargoMetadata { .. } => CodeActionLookupOutcome::Error(error.to_string()),
    }
}

/// Convert one list of normalized session targets into a lookup outcome.
fn targets_to_outcome(targets: Vec<SessionNavigationTarget>) -> NavigationLookupOutcome {
    match targets.len() {
        0 => NavigationLookupOutcome::NotFound,
        1 => NavigationLookupOutcome::Single(map_navigation_target(
            targets.into_iter().next().expect("single target"),
        )),
        _ => NavigationLookupOutcome::Multiple(
            targets.into_iter().map(map_navigation_target).collect(),
        ),
    }
}

/// Send the `result` of one request to the editor.
///
/// The send fails only once the editor has quit and dropped the receiver, and then
/// nothing is left to show the result.
fn send_unless_editor_quit<T>(sender: &Sender<T>, result: T) {
    let _ = sender.send(result);
}

/// Convert one session-owned target into the editor-facing picker representation.
fn map_navigation_target(target: SessionNavigationTarget) -> NavigationTarget {
    NavigationTarget {
        display_label: format_navigation_label(&target.path, target.line, target.character),
        file_path: target.path,
        line: target.line,
        character: target.character,
    }
}

/// Format one navigation target label for picker display.
fn format_navigation_label(path: &Path, line: usize, character: usize) -> String {
    format!(
        "{}:{}:{}",
        display_path_for_ui(path),
        line + 1,
        character + 1
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::completion::{
        CompletionRequest, CompletionRequestContext, CompletionRequestIdentity,
    };
    use crate::lsp::project::resolver::tests::ScriptedCargo;
    use crate::lsp::server::{RUFF, RUST_ANALYZER, TY};
    use std::fs;
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};
    use test_utils::{CurrentDirectoryGuard, EnvVarGuard, TempTree, lock_process_environment};

    /// Return one repository fixture path for manager tests.
    fn fixture_path(relative: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative)
    }

    /// Build one completion snapshot for `file_path` with a word-prefix request.
    fn slow_completion_snapshot(
        file_path: &Path,
        request_generation: usize,
    ) -> CompletionRequestSnapshot {
        let prefix = "value".to_string();
        CompletionRequestSnapshot {
            buffer_id: 1,
            document_version: 1,
            file_path: file_path.to_path_buf(),
            text: Rope::from_str("fn main() {\nlet mut value = 1\n}\n"),
            force_full_sync: true,
            changes: Vec::new(),
            line: 1,
            character: 13,
            request: CompletionRequest::new(
                1,
                request_generation,
                CompletionRequestIdentity {
                    replace_start_char_idx: 16,
                    cursor_char_idx: 21,
                    original_text: prefix.clone(),
                    context: CompletionRequestContext::Word {
                        prefix_text: prefix.clone(),
                        normalized_prefix: prefix,
                    },
                },
            ),
            popup_anchor_char_idx: 21,
            trigger_text: None,
        }
    }

    /// Wait until `log_path` contains `needle`, returning the elapsed time since `start`.
    fn wait_for_log_entry(log_path: &Path, needle: &str, start: Instant) -> Duration {
        let deadline = start + Duration::from_secs(5);
        while Instant::now() < deadline {
            // Re-read the whole file because the fake server only appends a few lines.
            if fs::read_to_string(log_path)
                .unwrap_or_default()
                .lines()
                .any(|line| line.contains(needle))
            {
                return start.elapsed();
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "timed out waiting for log entry {needle}; log contents:\n{}",
            fs::read_to_string(log_path).unwrap_or_default()
        );
    }

    /// Return the session that serves `file_path`, waiting for Cargo when it is needed.
    fn session_for_path(
        manager: &mut LspManager,
        file_path: &Path,
        server: &'static LspServerDescriptor,
    ) -> SessionKey {
        let workspace = manager
            .resolver
            .wait_for_workspace(file_path, server)
            .expect("the file should belong to a workspace");
        manager.session_for_workspace(workspace, server)
    }

    /// Cargo project whose workspace stays unresolved until the test answers for Cargo.
    struct UnresolvedProject {
        tree: TempTree,
        file_path: PathBuf,
        manifest_path: PathBuf,
    }

    impl UnresolvedProject {
        /// Create the project together with a manager that waits for the returned script.
        fn new() -> (Self, LspManager, ScriptedCargo) {
            let tree = TempTree::new().expect("temp tree");
            tree.write_file("Cargo.toml", "[package]\nname = \"unresolved\"\n")
                .expect("write manifest");
            tree.write_file("src/main.rs", "fn main() {}\n")
                .expect("write source");
            let root = tree.path().canonicalize().expect("canonical root");
            let project = Self {
                file_path: root.join("src/main.rs"),
                manifest_path: root.join("Cargo.toml"),
                tree,
            };
            let (resolver, cargo) = ScriptedCargo::new();
            let mut manager = LspManager::new();
            manager.resolver = resolver;
            (project, manager, cargo)
        }

        /// Build one sync whose first line names `document_version`.
        fn sync(&self, document_version: i32) -> DocumentSyncSnapshot {
            DocumentSyncSnapshot {
                buffer_id: 1,
                document_version,
                file_path: self.file_path.clone(),
                text: Rope::from_str(&format!("// version {document_version}\nfn main() {{}}\n")),
                changes: Vec::new(),
            }
        }

        /// Build one lookup at the start of the file.
        fn lookup(&self, lookup_token: u64) -> LookupRequestSnapshot {
            LookupRequestSnapshot {
                buffer_id: 1,
                lookup_token,
                document_version: 1,
                file_path: self.file_path.clone(),
                text: Rope::from_str("fn main() {}\n"),
                force_full_sync: false,
                changes: Vec::new(),
                line: 0,
                character: 0,
            }
        }
    }

    /// Syncs made while Cargo runs must reach the server afterwards, as the newest text only.
    #[test]
    fn test_only_the_newest_deferred_sync_runs_once_the_workspace_is_resolved() {
        let lock = lock_process_environment();
        let (project, mut manager, cargo) = UnresolvedProject::new();
        let mut editor = crate::editor_state::EditorState::new(24);
        let log_path = project.tree.path().join("documents.log");
        crate::lsp::test_servers::write_fake_rust_analyzer(
            &project.tree,
            &crate::lsp::test_servers::FakeRustAnalyzerConfig::document_syncs(&log_path, &["."]),
        );
        let _path_guard = EnvVarGuard::prepend_to_path(&lock, project.tree.path());

        manager.request_document_sync(project.sync(1));
        manager.request_document_sync(project.sync(2));
        manager.poll(&mut editor);
        assert!(manager.sessions.is_empty());
        assert!(manager.has_pending_work());

        cargo.succeed(&project.manifest_path);
        manager.poll(&mut editor);

        let _ = wait_for_log_entry(&log_path, "// version 2", Instant::now());
        let log = fs::read_to_string(&log_path).expect("read document log");
        assert!(
            !log.contains("// version 1"),
            "outdated text was sent: {log}"
        );
    }

    /// A popup requested while Cargo runs must be dropped at once and never replayed.
    #[test]
    fn test_popup_requests_are_dropped_while_the_workspace_is_unresolved() {
        let (project, mut manager, cargo) = UnresolvedProject::new();

        manager.request_completion(slow_completion_snapshot(&project.file_path, 1));
        manager.request_signature_help(SignatureHelpRequestSnapshot {
            buffer_id: 1,
            lookup_token: 3,
            document_version: 1,
            file_path: project.file_path.clone(),
            text: Rope::from_str("fn main() {}\n"),
            force_full_sync: false,
            changes: Vec::new(),
            line: 0,
            character: 0,
            anchor_char_idx: 0,
            trigger_text: None,
            is_retrigger: false,
        });

        let completion = manager
            .completion_receiver
            .try_recv()
            .expect("completion result");
        assert_eq!(completion.outcome, CompletionLookupOutcome::Dropped);
        let signature_help = manager
            .signature_help_receiver
            .try_recv()
            .expect("signature-help result");
        assert_eq!(signature_help.outcome, SignatureHelpLookupOutcome::Dropped);

        cargo.succeed(&project.manifest_path);
        manager.poll_workspace_resolutions();
        assert!(manager.sessions.is_empty(), "a dropped request was run");
    }

    /// A failed resolution must fail every request that waited for it.
    ///
    /// Resolving again on their behalf would repeat a permanent failure forever.
    #[test]
    fn test_a_failed_resolution_fails_every_deferred_request() {
        let (project, mut manager, cargo) = UnresolvedProject::new();

        manager.request_document_sync(project.sync(1));
        manager.request_hover(project.lookup(4));
        manager.request_definition(project.lookup(5));
        assert_eq!(
            cargo.requested_manifests(),
            [project.manifest_path.as_path()]
        );
        cargo.fail(&project.manifest_path, "invalid manifest");
        manager.poll_workspace_resolutions();

        assert_eq!(
            manager.sync_receiver.try_recv(),
            Ok(DocumentSyncOutcome::Failed {
                buffer_id: 1,
                document_version: 1,
            })
        );
        let hover = manager.hover_receiver.try_recv().expect("hover result");
        assert_eq!(hover.lookup_token, 4);
        assert!(matches!(&hover.outcome, HoverLookupOutcome::Error(message)
                if message.contains("invalid manifest")));
        let definition = manager
            .navigation_receiver
            .try_recv()
            .expect("definition result");
        assert_eq!(definition.lookup_token, 5);
        assert!(matches!(
            definition.outcome,
            NavigationLookupOutcome::Error(_)
        ));
        assert!(cargo.requested_manifests().is_empty());
        assert!(!manager.resolver.is_busy());
    }

    /// Verify session reuse stays scoped to one workspace root.
    #[test]
    fn test_session_for_workspace_reuses_one_session_per_workspace() {
        let mut manager = LspManager::new();
        let workspace_one_main = fixture_path("tests/fixtures/lsp/workspace_one/src/main.rs");
        let workspace_one_lib = fixture_path("tests/fixtures/lsp/workspace_one/src/lib.rs");
        let workspace_two_main = fixture_path("tests/fixtures/lsp/workspace_two/src/main.rs");

        // Opening two files from the same workspace should reuse the exact same session.
        let first = session_for_path(&mut manager, &workspace_one_main, &RUST_ANALYZER);
        let second = session_for_path(&mut manager, &workspace_one_lib, &RUST_ANALYZER);
        let third = session_for_path(&mut manager, &workspace_two_main, &RUST_ANALYZER);

        assert_eq!(first, second);
        assert_ne!(first, third);
        assert_eq!(manager.sessions.len(), 2);
    }

    /// Verify one workspace may keep separate sessions for different servers.
    #[test]
    fn test_session_key_includes_server_identity() {
        let mut manager = LspManager::new();
        let tree = TempTree::new().expect("temp tree");
        tree.write_file("pyproject.toml", "[project]\nname = \"fixture\"\n")
            .expect("write pyproject");
        tree.write_file("pkg/main.py", "print('hi')\n")
            .expect("write python source");
        let path = tree.path().join("pkg/main.py");

        let ty_session = session_for_path(&mut manager, &path, &TY);
        let ruff_session = session_for_path(&mut manager, &path, &RUFF);

        assert_eq!(manager.sessions.len(), 2);
        assert_ne!(ty_session.server_id, ruff_session.server_id);
    }

    /// Confirm that the manager reports idle state before any lookups are queued.
    #[test]
    fn test_manager_starts_idle() {
        let manager = LspManager::new();

        assert!(!manager.has_pending_work());
    }

    #[test]
    fn test_targets_to_outcome_returns_multiple_when_needed() {
        let outcome = targets_to_outcome(vec![
            SessionNavigationTarget {
                path: PathBuf::from("/tmp/a.rs"),
                line: 1,
                character: 2,
            },
            SessionNavigationTarget {
                path: PathBuf::from("/tmp/b.rs"),
                line: 3,
                character: 4,
            },
        ]);

        assert!(matches!(outcome, NavigationLookupOutcome::Multiple(_)));
    }

    /// Verify navigation labels prefer current-directory-relative paths when available.
    #[test]
    fn test_map_navigation_target_formats_relative_display_label_within_current_directory() {
        let tree = TempTree::new().expect("temp tree");
        tree.write_file("src/app.rs", "fn main() {}\n")
            .expect("write app file");
        let _guard = CurrentDirectoryGuard::change_to(tree.path());

        let target = map_navigation_target(SessionNavigationTarget {
            path: tree.path().join("src/app.rs"),
            line: 3,
            character: 5,
        });

        assert_eq!(target.display_label, "src/app.rs:4:6");
    }

    /// Verify navigation labels compact home paths outside the current directory.
    #[test]
    fn test_map_navigation_target_formats_home_relative_display_label() {
        let lock = lock_process_environment();
        let tree = TempTree::new().expect("temp tree");
        let home = tree.path().join("home");
        let project = tree.path().join("project");
        std::fs::create_dir_all(home.join("workspace")).expect("create home workspace");
        std::fs::create_dir_all(&project).expect("create project");
        let _home_guard = EnvVarGuard::set(&lock, "HOME", home.clone().into_os_string());
        let _cwd_guard = CurrentDirectoryGuard::change_to(&project);

        let target = map_navigation_target(SessionNavigationTarget {
            path: home.join("workspace/lib.rs"),
            line: 3,
            character: 5,
        });

        assert_eq!(target.display_label, "~/workspace/lib.rs:4:6");
    }

    /// Ensure fast begin/end progress bursts still leave one visible overlay frame.
    #[test]
    fn test_poll_keeps_recent_progress_visible_after_begin_end_same_cycle() {
        let mut manager = LspManager::new();
        let mut editor = crate::editor_state::EditorState::new(24);

        manager
            .progress_sender
            .send(LspProgressEvent {
                workspace_root: PathBuf::from("/tmp/workspace"),
                server_name: "rust-analyzer".to_string(),
                notification: crate::lsp::protocol::LspProgressNotification::Begin {
                    token: "cargo-index".to_string(),
                    title: "Indexing".to_string(),
                    message: Some("crate graph".to_string()),
                    percentage: Some(5),
                },
            })
            .expect("send begin progress");
        manager
            .progress_sender
            .send(LspProgressEvent {
                workspace_root: PathBuf::from("/tmp/workspace"),
                server_name: "rust-analyzer".to_string(),
                notification: crate::lsp::protocol::LspProgressNotification::End {
                    token: "cargo-index".to_string(),
                    message: Some("done".to_string()),
                },
            })
            .expect("send end progress");

        manager.poll(&mut editor);

        assert_eq!(editor.lsp_progress_lines()[0], "Indexing: crate graph (5%)");
        assert!(editor.lsp_progress_lines()[1].contains("rust-analyzer"));
        assert!(manager.has_pending_work());

        manager.poll(&mut editor);
        assert_eq!(editor.lsp_progress_lines()[0], "Indexing: crate graph (5%)");

        for _ in 0..9 {
            manager.poll(&mut editor);
        }
        assert!(editor.lsp_progress_lines().is_empty());
        assert!(!manager.has_pending_work());
    }

    /// Receive the next completion result while keeping every editor poll immediate.
    fn wait_for_completion_result(
        manager: &mut LspManager,
        editor: &mut crate::editor_state::EditorState,
    ) -> CompletionLookupResult {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let poll_started = Instant::now();
            manager.poll_session_events();
            assert!(
                poll_started.elapsed() < Duration::from_millis(100),
                "polling sessions must never wait on a session"
            );
            if let Ok(result) = manager.completion_receiver.try_recv() {
                return result;
            }
            editor.set_lsp_progress_lines(manager.progress_tracker.poll_visible_lines());
            thread::sleep(Duration::from_millis(10));
        }
        panic!("the completion lookup should finish instead of waiting forever");
    }

    /// A driver that panics mid-request must cost that request, not the editor or the session.
    ///
    /// The panic drops every reply channel the driver held, so the waiting
    /// lookup reports an error instead of waiting forever, and the next request
    /// gets a fresh driver and server. A manager that kept the dead session
    /// would fail every later request on it.
    #[test]
    fn test_driver_panic_fails_the_request_and_the_session_restarts() {
        let lock = lock_process_environment();
        let tree = TempTree::new().expect("temp tree");
        let log_path = tree.path().join("server.log");
        crate::lsp::test_servers::write_fake_rust_analyzer(
            &tree,
            &crate::lsp::test_servers::FakeRustAnalyzerConfig::slow_completion(
                &log_path,
                &["."],
                2_000,
            ),
        );
        let _path_guard = EnvVarGuard::prepend_to_path(&lock, tree.path());
        tree.write_file(
            "Cargo.toml",
            "[package]\nname = \"driver_panic_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo.toml");
        tree.write_file("src/main.rs", "fn main() {\n}\n")
            .expect("write main.rs");
        let file_path = tree.path().join("src/main.rs");
        let mut manager = LspManager::new();
        let mut editor = crate::editor_state::EditorState::new(24);

        // Completions are dropped for as long as the workspace is unresolved.
        let _ = session_for_path(&mut manager, &file_path, &RUST_ANALYZER);

        let started = Instant::now();
        manager.request_completion(slow_completion_snapshot(&file_path, 1));
        let _ = wait_for_log_entry(&log_path, "completion-start", started);
        let key = manager
            .sessions
            .keys()
            .next()
            .cloned()
            .expect("the completion should have created a session");
        manager.sessions[&key].panic_driver();

        let failed = wait_for_completion_result(&mut manager, &mut editor);
        assert!(
            matches!(failed.outcome, CompletionLookupOutcome::Error(_)),
            "the lookup in flight must fail with the driver: {:?}",
            failed.outcome
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while manager.sessions[&key].is_alive() {
            assert!(Instant::now() < deadline, "the panicked driver should end");
            thread::sleep(Duration::from_millis(10));
        }

        manager.request_completion(slow_completion_snapshot(&file_path, 2));
        let recovered = wait_for_completion_result(&mut manager, &mut editor);
        assert!(
            matches!(recovered.outcome, CompletionLookupOutcome::Found(_)),
            "a fresh session should answer the next request: {:?}",
            recovered.outcome
        );
        assert!(manager.sessions[&key].is_alive());
    }

    /// Verify save does not wait behind a backlog of stale completion workers.
    #[test]
    fn test_document_save_is_not_blocked_by_queued_completion_requests() {
        let lock = lock_process_environment();
        let tree = TempTree::new().expect("temp tree");
        let log_path = tree.path().join("server.log");
        crate::lsp::test_servers::write_fake_rust_analyzer(
            &tree,
            &crate::lsp::test_servers::FakeRustAnalyzerConfig::slow_completion(
                &log_path,
                &["."],
                200,
            ),
        );
        let _path_guard = EnvVarGuard::prepend_to_path(&lock, tree.path());
        tree.write_file(
            "Cargo.toml",
            "[package]\nname = \"save_priority_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo.toml");
        tree.write_file("src/main.rs", "fn main() {\n}\n")
            .expect("write main.rs");
        let file_path = tree.path().join("src/main.rs");
        let mut manager = LspManager::new();
        // Completions are dropped for as long as the workspace is unresolved.
        let _ = session_for_path(&mut manager, &file_path, &RUST_ANALYZER);
        let startup_begin = Instant::now();

        manager.request_document_sync(DocumentSyncSnapshot {
            buffer_id: 1,
            document_version: 1,
            file_path: file_path.clone(),
            text: Rope::from_str("fn main() {\n}\n"),
            changes: Vec::new(),
        });
        let _ = wait_for_log_entry(&log_path, "diagnostic", startup_begin);

        for generation in 1..=4 {
            manager.request_completion(slow_completion_snapshot(&file_path, generation));
        }

        let save_started = Instant::now();
        manager.request_document_save(DocumentSaveSnapshot {
            buffer_id: 1,
            document_version: 2,
            previous_file_path: None,
            file_path: file_path.clone(),
            text: Rope::from_str("fn main() {\nlet mut value = 10;\n}\n"),
            changes: Vec::new(),
        });

        let did_save_after = wait_for_log_entry(&log_path, "did-save", save_started);

        assert!(
            did_save_after < Duration::from_millis(650),
            "didSave waited {:?} behind queued completion requests",
            did_save_after
        );
    }
}
