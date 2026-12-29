//! Terminal rendering helpers and redraw decisions.

use crate::command_completion::CommandCompletionPopup;
use crate::completion::CompletionPopup;
use crate::cursor::Cursor;
use crate::dialogs::{
    HoverPopup, PickerPopup, PickerPopupEntry, PickerPreviewPopup, SignatureHelpPopup,
    format_search_result_label_for_width,
};
use crate::display_columns;
use crate::editor_state::{
    DiagnosticCounts, EditorState, SequenceDiscoveryPopup, StatusMessageKind,
};
use crate::lsp::LspFileDiagnostics;
use crate::mode;
use crate::soft_wrap;
use crate::themes::ThemeStyle;
use crate::tui;
use crate::visible_whitespace::VisibleWhitespace;
use row_styles::RowStyles;
use std::borrow::Cow;
use std::io;
use std::path::Path;

mod row_styles;

const MIN_GUTTER_DIGITS: usize = 3;
const GUTTER_MARKER_WIDTH: usize = 1;
const GUTTER_SEPARATOR_WIDTH: usize = 1;
const DIAGNOSTIC_GUTTER_DOT: char = '●';
const RESERVED_TOP_ROWS: u16 = 1;
const CONTENT_START_ROW: u16 = RESERVED_TOP_ROWS + 1;
const RESERVED_BOTTOM_ROWS: u16 = 2;
const MIN_TERMINAL_HEIGHT: u16 = RESERVED_TOP_ROWS + RESERVED_BOTTOM_ROWS + 1;
const MIN_WIDTH_FOR_TAB_MODIFIED_MARKER: usize = 40;
const POPUP_MIN_WIDTH: usize = 4;
const POPUP_MIN_HEIGHT: usize = 3;
const POPUP_BORDER_INSET: usize = 2;
const POPUP_TITLE_PADDING: usize = 1;
const POPUP_ENTRY_GAP: &str = "  ";
const POPUP_TOP_LEFT: char = '┌';
const POPUP_TOP_RIGHT: char = '┐';
const POPUP_LEFT_TEE: char = '├';
const POPUP_RIGHT_TEE: char = '┤';
const POPUP_BOTTOM_LEFT: char = '└';
const POPUP_BOTTOM_RIGHT: char = '┘';
const POPUP_HORIZONTAL: char = '─';
const POPUP_VERTICAL: char = '│';
const COMPLETION_POPUP_MAX_WIDTH: usize = 48;
const COMPLETION_POPUP_MAX_HEIGHT: usize = 20;
const COMPLETION_POPUP_MIN_PREFERRED_BELOW_ENTRIES: usize = 10;
const COMMAND_COMPLETION_POPUP_MAX_HEIGHT: usize = 20;
const COMMAND_COMPLETION_POPUP_ENTRY_GAP: &str = "  ";
const COMMAND_COMPLETION_POPUP_CELL_PADDING: usize = 2;
const COMMAND_COMPLETION_POPUP_MIN_CELL_WIDTH: usize = 3;
const TEXT_POPUP_MAX_WIDTH: usize = 100;
const TEXT_POPUP_MAX_HEIGHT: usize = 16;
const TEXT_POPUP_MIN_PREFERRED_BELOW_LINES: usize = 6;
const TEXT_POPUP_HORIZONTAL_MARGIN: usize = 1;
const BUFFER_SWITCH_POPUP_MAX_WIDTH: usize = 84;
const BUFFER_SWITCH_POPUP_MAX_HEIGHT: usize = 20;
const BUFFER_SWITCH_POPUP_MIN_HEIGHT: usize = 5;
const BUFFER_SWITCH_POPUP_NON_RESULT_ROWS: usize = 4;
const BUFFER_SWITCH_POPUP_COMPACT_NON_RESULT_ROWS: usize = 3;
const BUFFER_SWITCH_POPUP_HORIZONTAL_MARGIN: usize = 4;
const BUFFER_SWITCH_POPUP_VERTICAL_MARGIN: usize = 1;
const PICKER_PREVIEW_GAP: usize = 1;
const PICKER_PREVIEW_MIN_WIDTH: usize = 28;
const PICKER_SPLIT_PICKER_MIN_WIDTH: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TerminalSize {
    pub(crate) width: u16,
    pub(crate) height: u16,
}

impl TerminalSize {
    /// Clamp raw terminal dimensions to a small usable editing area.
    pub(crate) fn from_termion((width, height): (u16, u16)) -> Self {
        Self {
            width: width.max(1),
            height: height.max(MIN_TERMINAL_HEIGHT),
        }
    }

    /// Return the number of rows available for buffer content.
    fn content_height(self) -> usize {
        self.height
            .saturating_sub(RESERVED_TOP_ROWS + RESERVED_BOTTOM_ROWS) as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RenderLayout {
    gutter_digits: usize,
    gutter_total_width: usize,
    content_width: usize,
}

impl RenderLayout {
    fn from_size(size: TerminalSize, total_lines: usize) -> Self {
        let gutter_digits = total_lines.max(1).to_string().len().max(MIN_GUTTER_DIGITS);
        let gutter_total_width = GUTTER_MARKER_WIDTH + gutter_digits + GUTTER_SEPARATOR_WIDTH;
        let content_width = (size.width as usize).saturating_sub(gutter_total_width);
        Self {
            gutter_digits,
            gutter_total_width,
            content_width,
        }
    }
}

/// Synchronize viewport width with the current render layout before painting.
fn prepare_viewport_for_render(editor: &mut EditorState, size: TerminalSize) -> RenderLayout {
    let layout = RenderLayout::from_size(size, editor.render_buffer_line_count());
    editor.sync_viewport_width_for_render(layout.content_width.max(1));
    layout
}

/// Update editor viewport dimensions after a terminal resize.
pub(crate) fn resize_editor(editor: &mut EditorState, size: TerminalSize) {
    let layout = RenderLayout::from_size(size, editor.render_buffer_line_count());
    // Width tracks visible text columns, excluding the line-number gutter.
    editor.handle_resize(layout.content_width.max(1), size.height as usize);
}

/// Semantic mode identity used for redraw decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderMode {
    Normal,
    Visual(mode::VisualKind),
    Insert,
    Command,
    Search,
    BufferSwitch,
    FilePicker,
    SearchPicker,
    LocationPicker,
    DiagnosticPicker,
    CodeActionPicker,
}

impl RenderMode {
    /// Capture the stable redraw-relevant identity of one editor mode.
    fn capture(mode: &mode::Mode) -> Self {
        match mode {
            mode::Mode::Normal => RenderMode::Normal,
            mode::Mode::Visual(kind) => RenderMode::Visual(*kind),
            mode::Mode::Insert => RenderMode::Insert,
            mode::Mode::Command(_) => RenderMode::Command,
            mode::Mode::Search(_) => RenderMode::Search,
            mode::Mode::BufferSwitch(_) => RenderMode::BufferSwitch,
            mode::Mode::FilePicker(_) => RenderMode::FilePicker,
            mode::Mode::SearchPicker(_) => RenderMode::SearchPicker,
            mode::Mode::LocationPicker(_) => RenderMode::LocationPicker,
            mode::Mode::DiagnosticPicker(_) => RenderMode::DiagnosticPicker,
            mode::Mode::CodeActionPicker(_) => RenderMode::CodeActionPicker,
        }
    }

    /// Return whether this mode paints the active cursor directly into content.
    ///
    /// Returns `true` when the cursor is rendered as part of the text content
    /// itself, and `false` when the terminal cursor remains the visible indicator.
    fn paints_content_cursor(self) -> bool {
        matches!(self, RenderMode::Visual(_))
    }
}

/// Snapshot of all editor state that can affect what the terminal must redraw.
///
/// This is used to avoid full-screen redraws when only the message line changed
/// (for example, when typing a sequence prefix like `g`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderSnapshot {
    cursor_line: usize,
    cursor_column: usize,
    first_visible_line: usize,
    first_visible_row: usize,
    first_visible_column: usize,
    relative_line_numbers: bool,
    soft_wrap: bool,
    tab_width: usize,
    long_line_column: Option<usize>,
    visible_whitespace: VisibleWhitespace,
    mode: RenderMode,
    file_name: String,
    modified: bool,
    read_only: bool,
    buffer_lines: usize,
    buffer_chars: usize,
    syntax_generation: u64,
    theme_name: &'static str,
    visible_match: Option<(usize, usize, usize, usize)>,
    visible_search_matches: Vec<(usize, usize)>,
    substitute_preview_revision: u64,
    cursor_diagnostic: Option<(crate::lsp::LspDiagnosticSeverity, String)>,
    diagnostic_counts: DiagnosticCounts,
    /// The active visual selection span in character units, if any.
    ///
    /// Captures both the anchor and cursor positions so that text-object
    /// operations that move only the anchor (without moving the cursor)
    /// still produce a snapshot difference and trigger a full redraw.
    visual_selection_range: Option<(usize, usize)>,
    pending_prefix: Option<String>,
    input_prompt: Option<char>,
    input_line: Option<String>,
    input_cursor_col: Option<usize>,
    swap_recovery_prompt: Option<String>,
    soft_read_only_save_prompt: Option<String>,
    overwrite_prompt: Option<String>,
    external_change_prompt: Option<String>,
    quit_prompt: Option<String>,
    session_open_prompt: Option<String>,
    buffer_close_prompt: Option<String>,
    reload_prompt: Option<String>,
    status_message: Option<String>,
    status_message_kind: StatusMessageKind,
    message_line_needs_clear: bool,
    status_overlay_needs_clear: bool,
    redraw_requested: bool,
    lsp_progress_lines: Vec<String>,
    sequence_discovery_popup: Option<SequenceDiscoveryPopup>,
    picker_popup: Option<PickerPopup>,
    completion_popup: Option<CompletionPopup>,
    command_completion_popup: Option<CommandCompletionPopup>,
    hover_popup: Option<HoverPopup>,
    signature_help_popup: Option<SignatureHelpPopup>,
    search_count_label: Option<String>,
}

impl RenderSnapshot {
    /// Build a render snapshot from the current editor state.
    ///
    /// The snapshot contains only fields that affect terminal output so we can
    /// compare two states and choose the smallest valid redraw.
    pub(crate) fn capture(editor: &EditorState) -> Self {
        Self {
            cursor_line: editor.cursor_line(),
            cursor_column: editor.cursor_column(),
            first_visible_line: editor.first_visible_line(),
            first_visible_row: editor.first_visible_row(),
            first_visible_column: editor.first_visible_column(),
            relative_line_numbers: editor.relative_line_numbers_enabled(),
            soft_wrap: editor.soft_wrap_enabled(),
            tab_width: editor.tab_width(),
            long_line_column: editor.long_line_column(),
            visible_whitespace: editor.visible_whitespace(),
            mode: RenderMode::capture(editor.mode()),
            file_name: editor.file_name().to_string(),
            modified: editor.is_modified(),
            read_only: editor.is_read_only(),
            buffer_lines: editor.render_buffer_line_count(),
            buffer_chars: editor.render_buffer_char_count(),
            syntax_generation: editor.syntax_generation(),
            theme_name: editor.theme_name(),
            visible_match: editor.visible_match_snapshot(),
            visible_search_matches: editor.search_highlight_snapshot(),
            substitute_preview_revision: editor.substitute_preview_revision(),
            cursor_diagnostic: editor
                .cursor_diagnostic()
                .map(|diagnostic| (diagnostic.severity, diagnostic.message.clone())),
            diagnostic_counts: editor.active_diagnostic_counts(),
            visual_selection_range: editor.selection_range(),
            pending_prefix: editor.pending_prefix_label(),
            input_prompt: editor.input_prompt(),
            input_line: editor.input_line().map(str::to_string),
            input_cursor_col: editor.input_cursor_column(),
            swap_recovery_prompt: editor.swap_recovery_prompt().map(str::to_string),
            soft_read_only_save_prompt: editor.soft_read_only_save_prompt(),
            overwrite_prompt: editor.overwrite_prompt(),
            external_change_prompt: editor.external_change_prompt(),
            quit_prompt: editor.quit_prompt(),
            session_open_prompt: editor.session_open_prompt(),
            buffer_close_prompt: editor.buffer_close_prompt(),
            reload_prompt: editor.reload_prompt(),
            status_message: editor.status_message().map(str::to_string),
            status_message_kind: editor.status_message_kind(),
            message_line_needs_clear: editor.message_line_needs_clear(),
            status_overlay_needs_clear: editor.status_overlay_needs_clear(),
            redraw_requested: editor.redraw_requested(),
            lsp_progress_lines: editor.lsp_progress_lines().to_vec(),
            sequence_discovery_popup: editor.sequence_discovery_popup(),
            picker_popup: editor.picker_popup(),
            completion_popup: editor.completion_popup(),
            command_completion_popup: editor.command_completion_popup(),
            hover_popup: editor.hover_popup().cloned(),
            signature_help_popup: editor.signature_help_popup().cloned(),
            search_count_label: editor.search_count_label(),
        }
    }

    /// Return the captured cursor line for targeted vertical redraw decisions.
    pub(crate) fn cursor_line(&self) -> usize {
        self.cursor_line
    }

    /// Return the captured single-line status message, if any.
    fn single_line_status_message(&self) -> Option<&str> {
        self.status_message
            .as_deref()
            .filter(|message| !message.contains('\n'))
    }

    /// Return the captured multi-line status overlay message, if any.
    fn multiline_status_message(&self) -> Option<&str> {
        self.status_message
            .as_deref()
            .filter(|message| message.contains('\n'))
    }

    /// Decide the minimal redraw required between two snapshots.
    ///
    /// Returns:
    /// - `Full` when viewport/status/cursor/content changed,
    /// - `VerticalCursor` when only a stable vertical cursor move changed the
    ///   active content rows, status line, and terminal cursor,
    /// - `CursorOnly` when only a same-line cursor move changed the status/cursor,
    /// - `MessageOnly` when only message-row state changed,
    /// - `None` when nothing visible changed.
    pub(crate) fn decide(before: &Self, after: &Self) -> RenderDecision {
        let same_viewport = before.first_visible_line == after.first_visible_line
            && before.first_visible_row == after.first_visible_row
            && before.first_visible_column == after.first_visible_column;
        let same_buffer = before.buffer_lines == after.buffer_lines
            && before.buffer_chars == after.buffer_chars
            && before.syntax_generation == after.syntax_generation;
        let same_surface = before.relative_line_numbers == after.relative_line_numbers
            && before.soft_wrap == after.soft_wrap
            && before.tab_width == after.tab_width
            && before.long_line_column == after.long_line_column
            && before.visible_whitespace == after.visible_whitespace
            && before.mode == after.mode
            && before.file_name == after.file_name
            && before.modified == after.modified
            && before.read_only == after.read_only
            && before.theme_name == after.theme_name
            && before.visible_match == after.visible_match
            && before.visible_search_matches == after.visible_search_matches
            && before.substitute_preview_revision == after.substitute_preview_revision
            && before.cursor_diagnostic == after.cursor_diagnostic
            && before.multiline_status_message() == after.multiline_status_message()
            && before.status_overlay_needs_clear == after.status_overlay_needs_clear
            && before.diagnostic_counts == after.diagnostic_counts
            && before.lsp_progress_lines == after.lsp_progress_lines
            && before.sequence_discovery_popup == after.sequence_discovery_popup
            && before.picker_popup == after.picker_popup
            && before.completion_popup == after.completion_popup
            && before.command_completion_popup == after.command_completion_popup
            && before.hover_popup == after.hover_popup
            && before.signature_help_popup == after.signature_help_popup;
        let message_changed = before.pending_prefix != after.pending_prefix
            || before.input_prompt != after.input_prompt
            || before.input_line != after.input_line
            || before.input_cursor_col != after.input_cursor_col
            || before.swap_recovery_prompt != after.swap_recovery_prompt
            || before.soft_read_only_save_prompt != after.soft_read_only_save_prompt
            || before.overwrite_prompt != after.overwrite_prompt
            || before.external_change_prompt != after.external_change_prompt
            || before.quit_prompt != after.quit_prompt
            || before.session_open_prompt != after.session_open_prompt
            || before.buffer_close_prompt != after.buffer_close_prompt
            || before.reload_prompt != after.reload_prompt
            || before.single_line_status_message() != after.single_line_status_message()
            || before.status_message_kind != after.status_message_kind
            || before.message_line_needs_clear
            || after.message_line_needs_clear
            || before.search_count_label != after.search_count_label;
        let overlay_changed = before.multiline_status_message() != after.multiline_status_message()
            || before.status_overlay_needs_clear != after.status_overlay_needs_clear;
        let paints_content_cursor = before.mode.paints_content_cursor();
        let stable_frame_surface = same_viewport && same_buffer && same_surface;
        let visual_cursor_changed = before.cursor_line == after.cursor_line
            && before.cursor_column != after.cursor_column
            && paints_content_cursor;
        let cursor_only_changed = before.cursor_line == after.cursor_line
            && before.cursor_column != after.cursor_column
            && !visual_cursor_changed
            && stable_frame_surface
            && !message_changed;
        let vertical_cursor_changed = before.cursor_line != after.cursor_line
            && stable_frame_surface
            && !message_changed
            && !before.relative_line_numbers
            && before.sequence_discovery_popup.is_none()
            && after.sequence_discovery_popup.is_none()
            && before.completion_popup.is_none()
            && after.completion_popup.is_none()
            && before.command_completion_popup.is_none()
            && after.command_completion_popup.is_none()
            && before.hover_popup.is_none()
            && after.hover_popup.is_none()
            && before.signature_help_popup.is_none()
            && after.signature_help_popup.is_none()
            && !paints_content_cursor;

        // Vertical cursor moves only need to repaint the old/new cursor rows
        // when the viewport and all other themed surfaces stay unchanged.
        if vertical_cursor_changed {
            return RenderDecision::VerticalCursor;
        }
        if cursor_only_changed {
            return RenderDecision::CursorOnly;
        }

        // Any content/layout/mode change beyond the targeted cursor motions can
        // affect the main viewport or themed surfaces, so it requires a full redraw.
        let full_changed = visual_cursor_changed
            || before.cursor_line != after.cursor_line
            || before.cursor_column != after.cursor_column
            || before.first_visible_line != after.first_visible_line
            || before.first_visible_row != after.first_visible_row
            || before.first_visible_column != after.first_visible_column
            || before.relative_line_numbers != after.relative_line_numbers
            || before.soft_wrap != after.soft_wrap
            || before.tab_width != after.tab_width
            || before.long_line_column != after.long_line_column
            || before.visible_whitespace != after.visible_whitespace
            || before.mode != after.mode
            || before.file_name != after.file_name
            || before.modified != after.modified
            || before.read_only != after.read_only
            || before.buffer_lines != after.buffer_lines
            || before.buffer_chars != after.buffer_chars
            || before.syntax_generation != after.syntax_generation
            || before.theme_name != after.theme_name
            || before.visible_match != after.visible_match
            || before.visible_search_matches != after.visible_search_matches
            || before.substitute_preview_revision != after.substitute_preview_revision
            || before.cursor_diagnostic != after.cursor_diagnostic
            || before.visual_selection_range != after.visual_selection_range
            || overlay_changed
            || before.redraw_requested
            || after.redraw_requested
            || before.diagnostic_counts != after.diagnostic_counts
            || before.lsp_progress_lines != after.lsp_progress_lines
            || before.sequence_discovery_popup != after.sequence_discovery_popup
            || before.picker_popup != after.picker_popup
            || before.completion_popup != after.completion_popup
            || before.command_completion_popup != after.command_completion_popup
            || before.hover_popup != after.hover_popup
            || before.signature_help_popup != after.signature_help_popup;

        if full_changed {
            return RenderDecision::Full;
        }

        // If only prompt/message/prefix changed, redraw just the message row to
        // avoid unnecessary full-screen work and cursor repositioning.
        if message_changed {
            RenderDecision::MessageOnly
        } else {
            RenderDecision::None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenderDecision {
    /// Nothing visible changed; skip rendering to avoid unnecessary cursor blink.
    None,
    /// Only command/message-row state changed; update that row without full redraw.
    MessageOnly,
    /// Only the status line and cursor position changed on the same visible row.
    CursorOnly,
    /// Only the status line, cursor, and old/new cursor rows changed.
    VerticalCursor,
    /// Cursor/content/status layout changed; perform full render.
    Full,
}

/// One fully materialized screen row ready for terminal output.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScreenRow {
    /// Source buffer line for this row, or `None` for EOF filler rows.
    line_idx: Option<usize>,
    /// Wrapped-row index within `line_idx`; `0` is the first screen row for a line.
    row_offset: usize,
    content: String,
}

/// Materialized popup geometry in 1-based terminal coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PopupLayout {
    start_x: u16,
    start_y: u16,
    width: u16,
    height: u16,
}

impl PopupLayout {
    /// Return whether the popup covers the given 1-based terminal cell.
    fn covers(self, x: u16, y: u16) -> bool {
        let end_x = self.start_x.saturating_add(self.width.saturating_sub(1));
        let end_y = self.start_y.saturating_add(self.height.saturating_sub(1));
        (self.start_x..=end_x).contains(&x) && (self.start_y..=end_y).contains(&y)
    }

    /// Return whether `self` overlaps `other` on the terminal grid.
    fn overlaps(self, other: Self) -> bool {
        let self_end_x = self.start_x.saturating_add(self.width.saturating_sub(1));
        let self_end_y = self.start_y.saturating_add(self.height.saturating_sub(1));
        let other_end_x = other.start_x.saturating_add(other.width.saturating_sub(1));
        let other_end_y = other.start_y.saturating_add(other.height.saturating_sub(1));
        self.start_x <= other_end_x
            && other.start_x <= self_end_x
            && self.start_y <= other_end_y
            && other.start_y <= self_end_y
    }
}

/// Materialized overlay rows in 1-based terminal coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OverlayLayout {
    rows: Vec<OverlayRow>,
}

/// One rendered overlay row used for exact cursor coverage checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OverlayRow {
    start_x: u16,
    y: u16,
    width: u16,
}

impl OverlayLayout {
    /// Return whether the overlay writes over the given 1-based terminal cell.
    fn covers(&self, x: u16, y: u16) -> bool {
        self.rows.iter().any(|row| {
            let end_x = row.start_x.saturating_add(row.width.saturating_sub(1));
            row.y == y && (row.start_x..=end_x).contains(&x)
        })
    }
}

/// Build the visible content rows for the current viewport.
///
/// A logical buffer line may produce multiple screen rows when soft wrap is
/// enabled, so the return value is row-based rather than line-based.
fn build_screen_rows(
    editor: &EditorState,
    content_height: usize,
    content_width: usize,
) -> Vec<ScreenRow> {
    if editor.soft_wrap_enabled() {
        return build_wrapped_screen_rows(editor, content_height, content_width);
    }

    build_unwrapped_screen_rows(editor, content_height, content_width)
}

/// Build screen rows for soft-wrapped rendering.
fn build_wrapped_screen_rows(
    editor: &EditorState,
    content_height: usize,
    content_width: usize,
) -> Vec<ScreenRow> {
    let mut rows = Vec::with_capacity(content_height);
    let width = content_width.max(1);
    let mut line_idx = editor.first_visible_line();
    let mut row_offset = editor.first_visible_row();
    let mut cached_row_count: Option<(usize, usize)> = None;

    // Pre-compute the cursor visual so we can detect the insert-mode
    // exact-wrap case during the main loop.
    let cursor_line = editor.cursor_line();
    let in_normal_mode = editor.mode_uses_modal_bindings();
    let cursor_visual = if !in_normal_mode {
        Some(soft_wrap::visual_cursor(
            editor.buffer(),
            cursor_line,
            editor.cursor_column(),
            width,
            in_normal_mode,
            editor.tab_width(),
        ))
    } else {
        None
    };

    // In wrapped mode one logical line can occupy several screen rows, so we
    // keep both the source line index and the row offset within that line.
    for _ in 0..content_height {
        if let Some(line) = editor.render_buffer().line_for_display(line_idx) {
            // `row_offset` identifies which wrapped slice of the line is visible.
            // Each row advances by `width` content columns, not terminal columns.
            let start = soft_wrap::row_start_column(row_offset, width);
            let markers = editor.visible_whitespace();
            let content = crate::visible_whitespace::expand_display_window_with_visible_whitespace(
                line.chars(),
                start,
                width,
                editor.tab_width(),
                markers,
            );
            rows.push(ScreenRow {
                line_idx: Some(line_idx),
                row_offset,
                content,
            });

            // A long wrapped line can occupy many visible rows. Cache its wrapped
            // row count so one frame computes display width once per source line.
            let row_count = if let Some((cached_line, cached_count)) = cached_row_count {
                if cached_line == line_idx {
                    cached_count
                } else {
                    let computed = soft_wrap::wrap_row_count(
                        display_columns::line_display_width_chars(line.chars(), editor.tab_width()),
                        width,
                    );
                    cached_row_count = Some((line_idx, computed));
                    computed
                }
            } else {
                let computed = soft_wrap::wrap_row_count(
                    display_columns::line_display_width_chars(line.chars(), editor.tab_width()),
                    width,
                );
                cached_row_count = Some((line_idx, computed));
                computed
            };
            if row_offset + 1 < row_count {
                row_offset += 1;
            } else {
                // When the cursor line exactly fills the content width in
                // insert mode, the cursor gets its own visual row past the
                // line's content.  Insert that row here so the next line is
                // shifted down instead of rendered on the cursor row.
                // `cursor_line` is always kept visible by the scroll logic,
                // so `line_idx == cursor_line` reliably identifies the right
                // position within the visible range.
                if let Some(cv) = &cursor_visual
                    && line_idx == cursor_line
                    && cv.position.row >= row_count
                {
                    rows.push(ScreenRow {
                        line_idx: Some(cursor_line),
                        row_offset: row_count,
                        content: String::new(),
                    });
                }
                line_idx += 1;
                row_offset = 0;
            }
        } else {
            rows.push(ScreenRow {
                line_idx: None,
                row_offset: 0,
                content: String::new(),
            });
        }
    }

    // The exact-wrap branch above may push one extra row inside the loop
    // when the cursor sits on a new visual row past its line's content.
    // Truncate back to the requested height to keep the output stable.
    rows.truncate(content_height);
    rows
}

/// Build screen rows for non-wrapped rendering.
fn build_unwrapped_screen_rows(
    editor: &EditorState,
    content_height: usize,
    content_width: usize,
) -> Vec<ScreenRow> {
    let mut rows = Vec::with_capacity(content_height);
    let first_line = editor.first_visible_line();
    let first_col = editor.first_visible_column();
    for row in 0..content_height {
        let line_idx = first_line + row;
        if let Some(line) = editor.render_buffer().line_for_display(line_idx) {
            // In unwrapped mode every visible row corresponds to exactly one
            // logical line, so `row_offset` stays at 0 throughout.
            let markers = editor.visible_whitespace();
            let content = crate::visible_whitespace::expand_display_window_with_visible_whitespace(
                line.chars(),
                first_col,
                content_width,
                editor.tab_width(),
                markers,
            );
            rows.push(ScreenRow {
                line_idx: Some(line_idx),
                row_offset: 0,
                content,
            });
        } else {
            rows.push(ScreenRow {
                line_idx: None,
                row_offset: 0,
                content: String::new(),
            });
        }
    }

    rows
}

/// One preformatted gutter row split into marker and line-number segments.
struct ScreenRowGutter {
    marker: char,
    marker_severity: Option<crate::lsp::LspDiagnosticSeverity>,
    number_text: String,
}

/// Format the gutter segments for one screen row.
fn format_screen_row_gutter(
    editor: &EditorState,
    diagnostics: Option<&LspFileDiagnostics>,
    row: &ScreenRow,
    gutter_digits: usize,
) -> ScreenRowGutter {
    match row.line_idx {
        Some(line_idx) if row.row_offset == 0 => {
            let marker_severity =
                diagnostics.and_then(|diagnostics| diagnostics.line_severity(line_idx));
            ScreenRowGutter {
                marker: marker_severity
                    .map(|_| DIAGNOSTIC_GUTTER_DOT)
                    .unwrap_or(' '),
                marker_severity,
                number_text: format!(
                    "{:>width$} ",
                    editor.display_line_number(line_idx),
                    width = gutter_digits
                ),
            }
        }
        Some(_) => ScreenRowGutter {
            marker: ' ',
            marker_severity: None,
            number_text: format!("{:>width$} ", "", width = gutter_digits),
        },
        None => ScreenRowGutter {
            marker: ' ',
            marker_severity: None,
            number_text: format!("{:>width$} ", "~", width = gutter_digits),
        },
    }
}

/// Return the starting buffer column for the visible content inside this row.
fn screen_row_start_column(editor: &EditorState, row: &ScreenRow, content_width: usize) -> usize {
    if editor.soft_wrap_enabled() {
        soft_wrap::row_start_column(row.row_offset, content_width.max(1))
    } else {
        editor.first_visible_column()
    }
}

/// Return whether this visible row belongs to the cursor's logical line.
///
/// Returns `true` when the row displays the same logical line as the cursor and
/// `false` when it belongs to another line or an EOF filler row.
fn screen_row_is_current_line(editor: &EditorState, row: &ScreenRow) -> bool {
    row.line_idx == Some(editor.cursor_line())
}

/// Return the background style used to clear and pad one visible row.
fn row_background_style(editor: &EditorState, row: &ScreenRow) -> ThemeStyle {
    let mut style = editor.theme().background_style();
    if screen_row_is_current_line(editor, row) {
        style = style.overlay(editor.theme().current_line_style());
    }
    style
}

/// Render one visible screen row, including its gutter, content, and trailing space.
fn render_screen_row(
    batch: &mut tui::TerminalBatch,
    editor: &EditorState,
    diagnostics: Option<&LspFileDiagnostics>,
    layout: RenderLayout,
    screen_row: &ScreenRow,
    y: u16,
) {
    let theme = editor.theme();
    let color_capability = editor.color_capability();
    let gutter = format_screen_row_gutter(editor, diagnostics, screen_row, layout.gutter_digits);
    let content = render_row_content(editor, diagnostics, screen_row, layout.content_width);
    let number_style = screen_row
        .line_idx
        .map(|line_idx| theme.gutter_style(line_idx == editor.cursor_line()))
        .unwrap_or_else(|| theme.eof_marker_style());
    let marker_style = screen_row
        .line_idx
        .and_then(|line_idx| {
            gutter.marker_severity.map(|severity| {
                theme.diagnostic_marker_style(severity, line_idx == editor.cursor_line())
            })
        })
        .unwrap_or(number_style);

    // Clear first so trailing cells inherit the same current-line or buffer background.
    batch.clear_to_eol_styled_at(
        1,
        y,
        row_background_style(editor, screen_row),
        color_capability,
    );
    batch.write_styled_at(
        1,
        y,
        marker_style,
        color_capability,
        gutter.marker.to_string(),
    );
    batch.write_styled_at(2, y, number_style, color_capability, &gutter.number_text);
    paint_overflow_background_zone(batch, editor, screen_row, layout, y);
    batch.write_at(1 + layout.gutter_total_width as u16, y, &content);
    paint_trailing_cursor_cell(batch, editor, screen_row, layout, y);
}

/// Paint the long-line overflow zone for one visible buffer row.
///
/// The overflow zone is the visible part of a wrapped/unwrapped screen row whose
/// display columns are strictly beyond the configured `long_line_column`
/// threshold. This paints that zone's background even when no glyphs occupy
/// those cells.
fn paint_overflow_background_zone(
    batch: &mut tui::TerminalBatch,
    editor: &EditorState,
    row: &ScreenRow,
    layout: RenderLayout,
    y: u16,
) {
    let Some(limit) = editor.long_line_column() else {
        return;
    };
    let Some(start_offset) = overflow_zone_start_offset(editor, row, layout.content_width, limit)
    else {
        return;
    };
    let overflow_width = layout.content_width.saturating_sub(start_offset);
    if overflow_width == 0 {
        return;
    }
    // Keep row-level overlays (current-line background) while tinting only the
    // overflow zone so line-length feedback remains visible.
    let mut style = row_background_style(editor, row);
    style = style.overlay(editor.theme().long_line_overflow_style());
    // Clear from the first overflow cell to end-of-line with the overflow
    // background style so empty overflow cells always remain visible.
    batch.clear_to_eol_styled_at(
        (1 + layout.gutter_total_width + start_offset) as u16,
        y,
        style,
        editor.color_capability(),
    );
}

/// Return the first visible content-cell offset that lies in the overflow zone.
///
/// The overflow zone begins immediately after the configured line-length
/// threshold and includes any displayed columns to the right of that boundary.
fn overflow_zone_start_offset(
    editor: &EditorState,
    row: &ScreenRow,
    content_width: usize,
    long_line_column: usize,
) -> Option<usize> {
    if row.line_idx.is_none() {
        return None;
    }
    // Overflow starts strictly after the configured 1-based threshold, which
    // maps to a zero-based display-column index equal to `long_line_column`.
    let row_start = screen_row_start_column(editor, row, content_width);
    let overflow_start = long_line_column;
    // Skip rows where the visible slice lies completely before overflow starts.
    if overflow_start >= row_start.saturating_add(content_width) {
        return None;
    }
    Some(overflow_start.saturating_sub(row_start))
}

/// Apply selection highlighting to visible characters inside the active selection.
fn render_row_content<'a>(
    editor: &EditorState,
    diagnostics: Option<&LspFileDiagnostics>,
    row: &'a ScreenRow,
    content_width: usize,
) -> Cow<'a, str> {
    let Some(line_idx) = row.line_idx else {
        return Cow::Borrowed(&row.content);
    };

    let current_line = screen_row_is_current_line(editor, row);
    let mut styles = RowStyles::new(editor, diagnostics, line_idx, current_line);
    if styles.is_plain() {
        return render_plain_row_content(editor, &row.content, current_line);
    }

    let row_start = screen_row_start_column(editor, row, content_width);
    let line_text = editor.render_buffer().line_for_display(line_idx);
    let mut rendered = String::new();
    let mut active_style = None;
    let theme = editor.theme();
    let color_capability = editor.color_capability();
    let selected_empty_row = row.content.is_empty() && styles.selects(0);

    // Both column-mapping paths below style their cells through this closure.
    let mut push_rendered_char = |column: usize, display_column: usize, ch: char| {
        tui::push_styled_char(
            &mut rendered,
            &mut active_style,
            styles.style_at(column, display_column),
            theme,
            color_capability,
            ch,
        );
    };

    if let Some(line) = line_text {
        let mut source_chars = line.chars().peekable();
        let mut mapped_display_column = 0usize;
        let mut mapped_buffer_column = 0usize;

        // Visible display columns grow monotonically across the row, so one
        // incremental mapping pass avoids restarting from line start per cell.
        for (offset, ch) in row.content.chars().enumerate() {
            let target_display_column = row_start + offset;
            while let Some(next_char) = source_chars.peek().copied() {
                let next_display_column = display_columns::advance_display_column(
                    mapped_display_column,
                    next_char,
                    editor.tab_width(),
                );
                if target_display_column < next_display_column {
                    break;
                }
                source_chars.next();
                mapped_display_column = next_display_column;
                mapped_buffer_column += 1;
            }
            push_rendered_char(mapped_buffer_column, target_display_column, ch);
        }
    } else {
        for (offset, ch) in row.content.chars().enumerate() {
            let display_column = row_start + offset;
            push_rendered_char(display_column, display_column, ch);
        }
    }

    // When the line is empty the character loop above produces no iterations and
    // emits nothing. A selected empty line must still show one highlighted space
    // so the selection background is visible even with no printable content.
    if selected_empty_row {
        let style = tui::CellStyle::from_syntax(
            None,
            None,
            true,
            current_line,
            tui::CellDecorations::default(),
        );
        tui::push_styled_char(
            &mut rendered,
            &mut active_style,
            style,
            theme,
            color_capability,
            ' ',
        );
    }

    tui::finish_styled_output(&mut rendered, &mut active_style);
    Cow::Owned(rendered)
}

/// Render one plain-text row with the active theme background and foreground.
fn render_plain_row_content<'a>(
    editor: &EditorState,
    content: &'a str,
    current_line: bool,
) -> Cow<'a, str> {
    if content.is_empty() {
        return Cow::Borrowed(content);
    }

    let mut rendered = String::with_capacity(content.len() + 32);
    let mut active_style = None;
    tui::push_styled_text(
        &mut rendered,
        &mut active_style,
        tui::CellStyle::from_syntax(
            None,
            None,
            false,
            current_line,
            tui::CellDecorations::default(),
        ),
        editor.theme(),
        editor.color_capability(),
        content,
    );

    tui::finish_styled_output(&mut rendered, &mut active_style);
    Cow::Owned(rendered)
}

/// Return the screen-space cursor position for the current editor state.
fn cursor_screen_position(
    editor: &EditorState,
    layout: RenderLayout,
    content_height: usize,
    size: TerminalSize,
) -> (u16, u16) {
    if let Some(popup) = editor.picker_popup() {
        let overlay = layout_picker_overlay(&popup, size, editor.tab_width());
        return (overlay.picker.cursor_x, overlay.picker.cursor_y);
    }

    if let (Some(prompt), Some(cursor_col)) = (editor.input_prompt(), editor.input_cursor_column())
    {
        // Input prompts temporarily own the cursor, so bypass viewport math and
        // place it directly on the message row.
        let input_x = 1 + prompt.len_utf8() + cursor_col.saturating_sub(1);
        return ((input_x as u16).clamp(1, size.width), size.height);
    }

    // Normal editing uses either wrapped or unwrapped cursor math depending on
    // whether one logical line may span several screen rows.
    buffer_screen_position(
        editor,
        layout,
        content_height,
        editor.cursor_line(),
        editor.cursor_column(),
    )
}

/// Return the screen position for one buffer location under the active wrap mode.
fn buffer_screen_position(
    editor: &EditorState,
    layout: RenderLayout,
    content_height: usize,
    line: usize,
    column: usize,
) -> (u16, u16) {
    if editor.soft_wrap_enabled() {
        wrapped_buffer_screen_position(editor, layout, content_height, line, column)
    } else {
        unwrapped_buffer_screen_position(editor, layout, line, column)
    }
}

/// Return the screen position for one wrapped buffer location.
fn wrapped_buffer_screen_position(
    editor: &EditorState,
    layout: RenderLayout,
    content_height: usize,
    line: usize,
    column: usize,
) -> (u16, u16) {
    // Convert the logical buffer location into a visual row/column so overlays
    // and the terminal cursor share the same wrapped-layout interpretation.
    let cursor_visual = soft_wrap::visual_cursor(
        editor.buffer(),
        line,
        column,
        layout.content_width,
        editor.mode_uses_modal_bindings(),
        editor.tab_width(),
    );
    let viewport_origin =
        soft_wrap::VisualPosition::new(editor.first_visible_line(), editor.first_visible_row());
    // The on-screen Y position is the number of wrapped rows between the
    // viewport origin and the target location's wrapped row.
    let visual_row = soft_wrap::visual_rows_between(
        viewport_origin,
        cursor_visual.position,
        editor.buffer(),
        layout.content_width,
        editor.tab_width(),
    );

    (
        // X is the gutter width plus the location's column inside its wrapped row.
        (layout.gutter_total_width + cursor_visual.column + 1) as u16,
        // Clamp to the last content row so the position never drops into the
        // status/message area even when it sits just beyond the view.
        (visual_row.min(content_height.saturating_sub(1)) as u16) + CONTENT_START_ROW,
    )
}

/// Return the screen position for one non-wrapped buffer location.
fn unwrapped_buffer_screen_position(
    editor: &EditorState,
    layout: RenderLayout,
    line: usize,
    column: usize,
) -> (u16, u16) {
    let display_column = editor
        .buffer()
        .line_for_display(line)
        .map_or(column, |line_text| {
            display_columns::buffer_column_to_display_column_chars(
                line_text.chars(),
                column,
                editor.tab_width(),
            )
        });
    (
        // In unwrapped mode the horizontal position uses display columns
        // relative to the leftmost visible display column.
        (layout.gutter_total_width
            + display_column.saturating_sub(editor.first_visible_column())
            + 1) as u16,
        // Each logical line maps to exactly one screen row in unwrapped mode.
        (line.saturating_sub(editor.first_visible_line()) as u16) + CONTENT_START_ROW,
    )
}

/// Return the effective terminal cursor color for the current editor state.
fn cursor_color(
    editor: &EditorState,
    cursor_shape: tui::CursorShape,
) -> Option<crate::themes::ThemeColor> {
    let theme = editor.theme();
    if cursor_shape == tui::CursorShape::Block && editor.cursor_on_visible_search_match() {
        return theme
            .search_match_style()
            .fg
            .or(theme.cursor_color(cursor_shape));
    }

    theme.cursor_color(cursor_shape)
}

/// Render only the status line and terminal cursor for same-line cursor motion.
pub(crate) fn render_status_cursor(
    term: &mut tui::Terminal,
    editor: &EditorState,
    size: TerminalSize,
    cursor_hidden_by_overlay: &mut bool,
) -> io::Result<()> {
    let mut batch = tui::TerminalBatch::new();
    let cursor_shape = editor.cursor_shape();
    let color_capability = editor.color_capability();
    render_status_line(&mut batch, editor, size);
    batch.set_cursor_shape(cursor_shape);
    batch.set_cursor_color(cursor_color(editor, cursor_shape), color_capability);
    if *cursor_hidden_by_overlay {
        batch.show_cursor();
        *cursor_hidden_by_overlay = false;
    }
    let content_height = size.content_height();
    let layout = RenderLayout::from_size(size, editor.render_buffer_line_count());
    let (cursor_x, cursor_y) = cursor_screen_position(editor, layout, content_height, size);
    batch.goto(
        cursor_x.clamp(1, size.width),
        cursor_y.clamp(1, size.height),
    );
    term.write_batch(&batch)
}

/// Render the status line plus the rows affected by a vertical cursor move.
pub(crate) fn render_vertical_cursor_motion(
    term: &mut tui::Terminal,
    editor: &mut EditorState,
    size: TerminalSize,
    previous_cursor_line: usize,
    cursor_hidden_by_overlay: &mut bool,
) -> io::Result<()> {
    let mut batch = tui::TerminalBatch::new();
    let cursor_was_visible = !*cursor_hidden_by_overlay;
    let content_height = size.content_height();
    let layout = RenderLayout::from_size(size, editor.render_buffer_line_count());
    let cursor_shape = editor.cursor_shape();
    let color_capability = editor.color_capability();
    editor.prepare_syntax_view(content_height);

    // Even this smaller multi-row update jumps through multiple screen rows, so
    // hide the cursor while the batch is being applied to avoid visible stepping.
    if cursor_was_visible {
        batch.hide_cursor();
    }

    // Repaint the previous and new cursor rows first so the active-line
    // styling updates without clearing the rest of the viewport.
    render_cursor_transition_rows(
        &mut batch,
        editor,
        layout,
        content_height,
        previous_cursor_line,
    );
    render_status_line(&mut batch, editor, size);
    batch.set_cursor_shape(cursor_shape);
    batch.set_cursor_color(cursor_color(editor, cursor_shape), color_capability);
    if *cursor_hidden_by_overlay || cursor_was_visible {
        batch.show_cursor();
        *cursor_hidden_by_overlay = false;
    }
    let (cursor_x, cursor_y) = cursor_screen_position(editor, layout, content_height, size);
    batch.goto(
        cursor_x.clamp(1, size.width),
        cursor_y.clamp(1, size.height),
    );
    term.write_batch(&batch)
}

/// Repaint only the visible rows touched by a vertical cursor transition.
fn render_cursor_transition_rows(
    batch: &mut tui::TerminalBatch,
    editor: &EditorState,
    layout: RenderLayout,
    content_height: usize,
    previous_cursor_line: usize,
) {
    let screen_rows = build_screen_rows(editor, content_height, layout.content_width);
    let diagnostics = editor.active_file_diagnostics();
    for (row_index, screen_row) in screen_rows.iter().enumerate() {
        let Some(line_idx) = screen_row.line_idx else {
            continue;
        };
        if line_idx != previous_cursor_line && line_idx != editor.cursor_line() {
            continue;
        }

        // Current-line highlighting affects the full content row, so the old and
        // new logical cursor lines are repainted in place without redrawing the
        // rest of the viewport.
        let y = CONTENT_START_ROW + row_index as u16;
        render_screen_row(batch, editor, diagnostics, layout, screen_row, y);
    }
}

/// Return the visible trailing cursor-cell offset when the cursor sits past row content.
fn trailing_cursor_cell_offset(
    editor: &EditorState,
    row: &ScreenRow,
    content_width: usize,
) -> Option<usize> {
    if row.line_idx != Some(editor.cursor_line()) {
        return None;
    }
    let row_start = screen_row_start_column(editor, row, content_width);
    let cursor_col = editor
        .render_buffer()
        .line_for_display(editor.cursor_line())
        .map_or(editor.cursor_column(), |line_text| {
            display_columns::buffer_column_to_display_column_chars(
                line_text.chars(),
                editor.cursor_column(),
                editor.tab_width(),
            )
        });
    let content_len = row.content.chars().count();
    if cursor_col < row_start + content_len || cursor_col >= row_start + content_width {
        return None;
    }
    Some(cursor_col - row_start)
}

/// Paint a real themed space under the terminal cursor when no character exists there.
fn paint_trailing_cursor_cell(
    batch: &mut tui::TerminalBatch,
    editor: &EditorState,
    row: &ScreenRow,
    layout: RenderLayout,
    y: u16,
) {
    if let Some(offset) = trailing_cursor_cell_offset(editor, row, layout.content_width) {
        // Blank cursor cells need one explicit themed space so light-theme cursors
        // do not sit on an attribute-less empty area after line clears.
        batch.write_styled_at(
            (layout.gutter_total_width + offset + 1) as u16,
            y,
            row_background_style(editor, row),
            editor.color_capability(),
            " ",
        );
    }
}

/// Return one tab label for a buffer summary using the chosen detail level.
fn format_buffer_tab_label(
    summary: &crate::editor_state::BufferSummary,
    show_modified: bool,
) -> String {
    let path_label = trim_tab_path_label(&summary.display_path);
    let modified = if show_modified && summary.modified {
        "+"
    } else {
        ""
    };
    format!(" {path_label}{modified} ")
}

/// Return a compact tab label path like `s/t/module.rs` for one display path.
fn trim_tab_path_label(path_label: &str) -> String {
    // Scratch buffers already expose a compact synthetic label such as
    // `[No Name]`, so path compression would only make that UI text worse.
    if path_label.starts_with('[') {
        return path_label.to_string();
    }

    let path = std::path::Path::new(path_label);
    let mut components = path.components().peekable();
    let mut trimmed = String::new();
    while let Some(component) = components.next() {
        let part = component.as_os_str().to_string_lossy();
        if components.peek().is_none() {
            if !trimmed.is_empty() && !trimmed.ends_with(std::path::MAIN_SEPARATOR) {
                trimmed.push(std::path::MAIN_SEPARATOR);
            }
            trimmed.push_str(&part);
            break;
        }

        if trimmed.is_empty() && matches!(component, std::path::Component::RootDir) {
            trimmed.push(std::path::MAIN_SEPARATOR);
            continue;
        }
        if !trimmed.is_empty() && !trimmed.ends_with(std::path::MAIN_SEPARATOR) {
            trimmed.push(std::path::MAIN_SEPARATOR);
        }
        // Preserve leading dots for hidden directories by keeping all leading
        // dots plus the first non-dot character. This distinguishes hidden
        // directories from regular ones while keeping labels compact.
        if part.starts_with('.') {
            let leading_dots = part.chars().take_while(|&c| c == '.').count();
            let end_index = part.char_indices().nth(leading_dots).map(|(i, _)| i + 1);
            if let Some(end) = end_index {
                if let Some(slice) = part.get(..end) {
                    trimmed.push_str(slice);
                } else {
                    // Fallback if slicing fails (should not happen with valid UTF-8)
                    trimmed.push_str(&part);
                }
            } else {
                // Directory is only dots, keep as is
                trimmed.push_str(&part);
            }
        } else if let Some(ch) = part.chars().next() {
            trimmed.push(ch);
        }
    }

    if trimmed.is_empty() {
        path_label.to_string()
    } else {
        trimmed
    }
}

/// Return the terminal width consumed by one contiguous tab range plus edge markers.
fn tab_range_width(
    summaries: &[crate::editor_state::BufferSummary],
    start: usize,
    end: usize,
    show_modified: bool,
) -> usize {
    let left_marker = usize::from(start > 0);
    let right_marker = usize::from(end + 1 < summaries.len());
    let tab_width = summaries[start..=end]
        .iter()
        .map(|summary| {
            format_buffer_tab_label(summary, show_modified)
                .chars()
                .count()
        })
        .sum::<usize>();
    let piece_count = end + 1 - start + left_marker + right_marker;
    let separators = piece_count.saturating_sub(1);
    let marker_width = (left_marker + right_marker) * " ... ".chars().count();
    tab_width + separators + marker_width
}

/// Return the widest contiguous tab range that fits while keeping the active tab visible.
fn visible_tab_range(
    summaries: &[crate::editor_state::BufferSummary],
    width: usize,
    show_modified: bool,
) -> (usize, usize) {
    let active_index = summaries
        .iter()
        .position(|summary| summary.active)
        .unwrap_or(0);
    let mut start = active_index;
    let mut end = active_index;

    // Expand around the active tab so narrow terminals still keep context near the
    // current buffer while preserving the original open-buffer ordering.
    loop {
        let mut best_candidate = None;
        if start > 0 {
            let candidate_width = tab_range_width(summaries, start - 1, end, show_modified);
            if candidate_width <= width {
                best_candidate = Some((start - 1, end, candidate_width));
            }
        }
        if end + 1 < summaries.len() {
            let candidate_width = tab_range_width(summaries, start, end + 1, show_modified);
            if candidate_width <= width {
                match best_candidate {
                    Some((_, _, best_width)) if best_width <= candidate_width => {}
                    _ => best_candidate = Some((start, end + 1, candidate_width)),
                }
            }
        }

        let Some((next_start, next_end, _)) = best_candidate else {
            break;
        };
        start = next_start;
        end = next_end;
    }

    (start, end)
}

/// Render the persistent top-row tab strip that lists open buffers in order.
fn render_tab_line(batch: &mut tui::TerminalBatch, editor: &EditorState, size: TerminalSize) {
    let theme = editor.theme();
    let color_capability = editor.color_capability();
    let width = size.width as usize;
    let summaries = editor.buffer_summaries();
    let strip_style = theme.statusline_base_style();
    let active_style = theme.statusline_mode_style("NORMAL");
    let separator = "|";
    let ellipsis = " ... ";
    let show_modified = width >= MIN_WIDTH_FOR_TAB_MODIFIED_MARKER;
    let (start, end) = visible_tab_range(&summaries, width, show_modified);
    let mut pieces: Vec<(String, bool)> = Vec::new();
    if start > 0 {
        pieces.push((ellipsis.to_string(), false));
    }
    for summary in &summaries[start..=end] {
        pieces.push((
            format_buffer_tab_label(summary, show_modified),
            summary.active,
        ));
    }
    if end + 1 < summaries.len() {
        pieces.push((ellipsis.to_string(), false));
    }

    batch.clear_to_eol_styled_at(1, 1, strip_style, color_capability);
    let mut x = 1u16;

    // Tabs are written piece-by-piece so the active buffer can use accent styling
    // while the full strip still inherits the shared chrome background.
    for (index, (piece, active)) in pieces.iter().enumerate() {
        if x > size.width {
            break;
        }
        let remaining = width.saturating_sub((x - 1) as usize);
        let visible = truncate_display_width(piece, remaining);
        if !visible.is_empty() {
            batch.write_styled_at(
                x,
                1,
                if *active { active_style } else { strip_style },
                color_capability,
                visible,
            );
            x += visible.chars().count() as u16;
        }
        if index + 1 == pieces.len() || x > size.width {
            continue;
        }

        let remaining = width.saturating_sub((x - 1) as usize);
        let visible_separator = truncate_display_width(separator, remaining);
        if visible_separator.is_empty() {
            break;
        }
        batch.write_styled_at(x, 1, strip_style, color_capability, visible_separator);
        x += visible_separator.chars().count() as u16;
    }
}

/// Return the terminal title for the current editor context.
fn terminal_window_title(editor: &EditorState) -> String {
    let modified_marker = if editor.is_modified() { " +" } else { "" };
    format!(
        "{}{} ({}) - ordex",
        editor.file_name(),
        modified_marker,
        display_working_directory_for_title()
    )
}

/// Return the current working directory formatted for terminal-title display.
fn display_working_directory_for_title() -> String {
    std::env::current_dir()
        .ok()
        .map(|cwd| path_with_home_prefix(&cwd))
        .unwrap_or_else(|| "?".to_string())
}

/// Return one path string that replaces the home-directory prefix with `~`.
fn path_with_home_prefix(path: &Path) -> String {
    let Some(home) = std::env::home_dir() else {
        return path.display().to_string();
    };
    if path == home {
        return "~".to_string();
    }
    // Preserve absolute-path readability while compacting only the user-home prefix.
    if let Ok(relative) = path.strip_prefix(&home) {
        if relative.as_os_str().is_empty() {
            return "~".to_string();
        }
        return format!("~{}{}", std::path::MAIN_SEPARATOR, relative.display());
    }
    path.display().to_string()
}

/// Render the editor state to the terminal.
pub(crate) fn render_editor(
    term: &mut tui::Terminal,
    editor: &mut EditorState,
    size: TerminalSize,
    cursor_hidden_by_overlay: &mut bool,
) -> io::Result<()> {
    term.write_batch(&compose_editor_frame(
        editor,
        size,
        cursor_hidden_by_overlay,
    ))
}

/// Build the terminal output of one full frame.
fn compose_editor_frame(
    editor: &mut EditorState,
    size: TerminalSize,
    cursor_hidden_by_overlay: &mut bool,
) -> tui::TerminalBatch {
    let mut batch = tui::TerminalBatch::new();
    batch.set_window_title(&terminal_window_title(editor));
    let cursor_shape = editor.cursor_shape();
    let color_capability = editor.color_capability();
    let cursor_was_visible = !*cursor_hidden_by_overlay;

    // Hide the terminal cursor while a full frame is being repainted so large
    // themed redraws never show it stepping through intermediate row positions.
    if cursor_was_visible {
        batch.hide_cursor();
    }

    let content_height = size.content_height();
    let layout = prepare_viewport_for_render(editor, size);
    editor.prepare_syntax_view(content_height);
    render_tab_line(&mut batch, editor, size);

    // Screen rows are built first so rendering can share the same wrapped-row
    // traversal for content, gutter numbering, and EOF markers.
    let screen_rows = build_screen_rows(editor, content_height, layout.content_width);
    let diagnostics = editor.active_file_diagnostics();
    for (row, screen_row) in screen_rows.iter().enumerate() {
        let y = CONTENT_START_ROW + row as u16;
        render_screen_row(&mut batch, editor, diagnostics, layout, screen_row, y);
    }

    render_top_right_overlays(&mut batch, editor, size, layout);
    render_status_line(&mut batch, editor, size);
    write_message_line(&mut batch, editor, size);
    let progress_layout = render_lsp_progress_overlay(&mut batch, editor, size);
    let (cursor_x, cursor_y) = cursor_screen_position(editor, layout, content_height, size);
    let cursor_x = cursor_x.clamp(1, size.width);
    let cursor_y = cursor_y.clamp(1, size.height);
    let picker_popup = editor.picker_popup();
    let completion_popup = editor.completion_popup();
    let command_completion_popup = editor.command_completion_popup();
    let hover_popup = editor.hover_popup();
    let signature_help_popup = editor.signature_help_popup();
    let popup_layouts = if let Some(popup) = picker_popup.as_ref() {
        vec![render_picker_popup(&mut batch, popup, editor, size)]
    } else if let Some(popup) = command_completion_popup.as_ref() {
        render_command_completion_popup(&mut batch, popup, editor, size)
            .into_iter()
            .collect()
    } else if completion_popup.is_some() || signature_help_popup.is_some() {
        let mut layouts = Vec::new();
        let completion_rendered = completion_popup
            .as_ref()
            .and_then(|popup| completion_popup_layout(popup, editor, size, layout, content_height));
        let signature_rendered = if let Some(popup) = signature_help_popup {
            let forced_side = completion_rendered.as_ref().map(|layout| {
                if layout.layout.start_y > cursor_y {
                    TextPopupSide::Above
                } else {
                    TextPopupSide::Below
                }
            });
            signature_help_popup_layout(
                popup,
                editor,
                size,
                layout,
                cursor_y,
                content_height,
                forced_side,
            )
            .or_else(|| {
                // When both popups cannot coexist, keep signature help visible and
                // drop completion so the active call context still has priority.
                signature_help_popup_layout(
                    popup,
                    editor,
                    size,
                    layout,
                    cursor_y,
                    content_height,
                    None,
                )
            })
        } else {
            None
        };
        let suppress_completion = signature_help_popup.is_some()
            && completion_rendered.is_some()
            && signature_rendered.is_some()
            && completion_rendered.as_ref().is_some_and(|completion| {
                signature_rendered
                    .as_ref()
                    .is_some_and(|signature| completion.layout.overlaps(signature.layout))
            });
        if let Some(rendered) = completion_rendered.as_ref()
            && !suppress_completion
        {
            layouts.push(render_completion_popup(&mut batch, rendered, editor));
        }
        if let (Some(popup), Some(rendered)) = (signature_help_popup, signature_rendered.as_ref()) {
            layouts.push(render_signature_help_popup(
                &mut batch, popup, rendered, editor,
            ));
        }
        layouts
    } else if let Some(popup) = hover_popup {
        render_hover_popup(
            &mut batch,
            popup,
            editor,
            size,
            cursor_x,
            cursor_y,
            content_height,
        )
        .into_iter()
        .collect()
    } else {
        render_sequence_discovery_popup(&mut batch, editor, size)
            .into_iter()
            .collect()
    };

    batch.set_cursor_shape(cursor_shape);
    batch.set_cursor_color(cursor_color(editor, cursor_shape), color_capability);

    // Position cursor after all content so overlays can decide whether it must hide.
    let cursor_covered_by_popup = picker_popup.is_none()
        && (progress_layout.is_some_and(|popup| popup.covers(cursor_x, cursor_y))
            || popup_layouts
                .iter()
                .any(|popup| popup.covers(cursor_x, cursor_y)));
    if cursor_covered_by_popup {
        *cursor_hidden_by_overlay = true;
    } else {
        // Restore the cursor after the full redraw, whether this frame hid it
        // proactively or a previous popup frame had left it hidden.
        if *cursor_hidden_by_overlay || cursor_was_visible {
            batch.show_cursor();
            *cursor_hidden_by_overlay = false;
        }
        batch.goto(cursor_x, cursor_y);
    }
    batch
}

/// Render the bottom-right LSP progress overlay and return its covered area.
fn render_lsp_progress_overlay(
    batch: &mut tui::TerminalBatch,
    editor: &EditorState,
    size: TerminalSize,
) -> Option<OverlayLayout> {
    let lines = lsp_progress_overlay_lines(
        editor.lsp_progress_lines(),
        size.width as usize,
        size.content_height(),
        editor.tab_width(),
    );
    let box_height = lines.len();
    if box_height == 0 {
        return None;
    }
    let content_bottom = size.height.saturating_sub(RESERVED_BOTTOM_ROWS);
    let start_y = content_bottom
        .saturating_sub(box_height as u16)
        .saturating_add(1);
    let popup_style = editor.theme().popup_style();
    let overlay_style = editor.theme().background_style().overlay(ThemeStyle {
        fg: popup_style.fg,
        bg: None,
        bold: popup_style.bold,
        underline: popup_style.underline,
        undercurl: false,
        reverse: false,
    });
    let mut rows = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        let width = line.chars().count() as u16;
        let start_x = size.width.saturating_sub(width).saturating_add(1);
        rows.push(OverlayRow {
            start_x,
            y: start_y + index as u16,
            width,
        });
        batch.write_styled_at(
            start_x,
            start_y + index as u16,
            overlay_style,
            editor.color_capability(),
            line,
        );
    }
    Some(OverlayLayout { rows })
}

/// Return the laid out completion popup for the current frame.
fn completion_popup_layout(
    popup: &CompletionPopup,
    editor: &EditorState,
    size: TerminalSize,
    layout: RenderLayout,
    content_height: usize,
) -> Option<CompletionPopupLayout> {
    let anchor_cursor = Cursor::from_char_index(
        editor.buffer(),
        popup.anchor_char_idx.min(editor.buffer().chars_count()),
    );
    // Keep horizontal placement tied to the first popup anchor so typing a
    // longer prefix does not shift the popup column.
    let (anchor_x, anchor_y) = buffer_screen_position(
        editor,
        layout,
        content_height,
        anchor_cursor.line(),
        anchor_cursor.column(),
    );
    // Vertical placement follows the live cursor row so above-cursor popups
    // stay close while the entry list shrinks.
    let (_, live_cursor_y) = cursor_screen_position(editor, layout, content_height, size);
    // Lock the side choice to the initial anchor row to avoid above/below side
    // flips while one completion session remains active.
    let preferred_side =
        completion_popup_preferred_side(popup.entries.len(), size, anchor_y.clamp(1, size.height))?;
    let rendered = layout_completion_popup(
        popup,
        size,
        anchor_x.clamp(1, size.width),
        live_cursor_y.clamp(1, size.height),
        Some(preferred_side),
    )?;
    Some(rendered)
}

/// Render one already laid out completion popup and return its covered area.
fn render_completion_popup(
    batch: &mut tui::TerminalBatch,
    rendered: &CompletionPopupLayout,
    editor: &EditorState,
) -> PopupLayout {
    let popup_style = editor.theme().popup_style();
    let selected_style = popup_style.overlay(editor.theme().selection_style());
    for (index, line) in rendered.lines.iter().enumerate() {
        batch.write_styled_at(
            rendered.layout.start_x,
            rendered.layout.start_y + index as u16,
            if line.selected {
                selected_style
            } else {
                popup_style
            },
            editor.color_capability(),
            &line.text,
        );
    }
    rendered.layout
}

/// Render the active command-completion popup above the prompt line.
fn render_command_completion_popup(
    batch: &mut tui::TerminalBatch,
    popup: &CommandCompletionPopup,
    editor: &EditorState,
    size: TerminalSize,
) -> Option<PopupLayout> {
    let anchor_y = size.height.saturating_sub(1);
    let rendered = layout_command_completion_popup(popup, size, anchor_y.clamp(1, size.height))?;
    let popup_style = editor.theme().popup_style();
    let highlight_style = popup_style.overlay(editor.theme().selection_style());
    for (index, line) in rendered.lines.iter().enumerate() {
        let y = rendered.layout.start_y + index as u16;
        write_highlighted_range(
            batch,
            (rendered.layout.start_x, y),
            &line.text,
            popup_style,
            highlight_style,
            line.highlight_range,
            editor.color_capability(),
        );
    }
    Some(rendered.layout)
}

/// Render the cursor-anchored hover popup and return its covered area.
fn render_hover_popup(
    batch: &mut tui::TerminalBatch,
    popup: &HoverPopup,
    editor: &EditorState,
    size: TerminalSize,
    cursor_x: u16,
    cursor_y: u16,
    content_height: usize,
) -> Option<PopupLayout> {
    let rendered = layout_hover_popup(popup, size, cursor_x, cursor_y, content_height)?;
    let popup_style = editor.theme().popup_style();
    for (index, line) in rendered.lines.iter().enumerate() {
        batch.write_styled_at(
            rendered.layout.start_x,
            rendered.layout.start_y + index as u16,
            popup_style,
            editor.color_capability(),
            &line.text,
        );
    }
    Some(rendered.layout)
}

/// Return the laid out signature-help popup for the current frame.
fn signature_help_popup_layout(
    popup: &SignatureHelpPopup,
    editor: &EditorState,
    size: TerminalSize,
    layout: RenderLayout,
    cursor_y: u16,
    content_height: usize,
    forced_side: Option<TextPopupSide>,
) -> Option<TextPopupLayout> {
    let anchor_cursor = Cursor::from_char_index(
        editor.buffer(),
        popup.anchor_char_idx.min(editor.buffer().chars_count()),
    );
    let (anchor_x, _) = buffer_screen_position(
        editor,
        layout,
        content_height,
        anchor_cursor.line(),
        anchor_cursor.column(),
    );
    layout_text_popup(
        &popup.title,
        signature_help_popup_line_iter(popup),
        size,
        anchor_x.clamp(1, size.width),
        cursor_y,
        content_height,
        forced_side,
    )
}

/// Render one already laid out signature-help popup and return its covered area.
fn render_signature_help_popup(
    batch: &mut tui::TerminalBatch,
    popup: &SignatureHelpPopup,
    rendered: &TextPopupLayout,
    editor: &EditorState,
) -> PopupLayout {
    let popup_style = editor.theme().popup_style();
    let highlight_style = popup_style.overlay(editor.theme().selection_style());
    for (index, line) in rendered.lines.iter().enumerate() {
        let y = rendered.layout.start_y + index as u16;
        // The border rows use the plain popup style. Only the wrapped signature
        // body rows may carry an active-parameter highlight.
        if line.source_line_index.is_none() {
            batch.write_styled_at(
                rendered.layout.start_x,
                y,
                popup_style,
                editor.color_capability(),
                &line.text,
            );
            continue;
        }
        // Signature help uses the same boxed text-popup layout as hover, but it
        // overlays the server-selected active parameter with a contrasting
        // background so the current argument stays visible while typing.
        let highlight_range = signature_help_highlight_range(popup, line);
        write_popup_highlighted_body_range(
            batch,
            (rendered.layout.start_x, y),
            &line.text,
            popup_style,
            highlight_style,
            highlight_range,
            editor.color_capability(),
        );
    }
    rendered.layout
}

/// Return the ordered signature-help body lines shown inside the popup.
fn signature_help_popup_line_iter<'a>(
    popup: &'a SignatureHelpPopup,
) -> impl Iterator<Item = TextPopupSourceLine<'a>> + 'a {
    std::iter::once(TextPopupSourceLine {
        text: popup.signature_line.as_str(),
        source_line_index: 0,
    })
    .chain(
        popup
            .documentation_lines
            .iter()
            .enumerate()
            .map(|(index, line)| TextPopupSourceLine {
                text: line.as_str(),
                source_line_index: index + 1,
            }),
    )
}

/// Return the highlighted character range inside one visible signature-help body line.
fn signature_help_highlight_range(
    popup: &SignatureHelpPopup,
    line: &TextPopupLine,
) -> Option<(usize, usize)> {
    if line.source_line_index != Some(0) {
        return None;
    }
    let (highlight_start, highlight_end) = popup.active_parameter_range?;
    let line_end = line.start_char.saturating_add(line.text.chars().count());
    let visible_start = highlight_start.max(line.start_char);
    let visible_end = highlight_end.min(line_end);
    (visible_start < visible_end).then_some((
        visible_start.saturating_sub(line.start_char),
        visible_end.saturating_sub(line.start_char),
    ))
}

/// Render one popup row with a highlighted character range inside its body text.
fn write_popup_highlighted_body_range(
    batch: &mut tui::TerminalBatch,
    position: (u16, u16),
    line: &str,
    popup_style: ThemeStyle,
    highlight_style: ThemeStyle,
    highlight_range: Option<(usize, usize)>,
    color_capability: crate::themes::ColorCapability,
) {
    let (start_x, y) = position;
    let Some((highlight_start, highlight_end)) = highlight_range else {
        batch.write_styled_at(start_x, y, popup_style, color_capability, line);
        return;
    };
    let Some(segments) = split_popup_border_segments(line) else {
        batch.write_styled_at(start_x, y, popup_style, color_capability, line);
        return;
    };
    let prefix = slice_display_width(segments.body, 0, highlight_start);
    let highlight = slice_display_width(
        segments.body,
        highlight_start,
        highlight_end - highlight_start,
    );
    let suffix_start = highlight_start + highlight.chars().count();
    let suffix = slice_display_width(
        segments.body,
        suffix_start,
        segments.body.chars().count().saturating_sub(suffix_start),
    );
    batch.write_styled_at(
        start_x,
        y,
        popup_style,
        color_capability,
        segments.left_border,
    );
    batch.write_styled_at(
        start_x + segments.left_border.chars().count() as u16,
        y,
        popup_style,
        color_capability,
        prefix,
    );
    batch.write_styled_at(
        start_x + segments.left_border.chars().count() as u16 + prefix.chars().count() as u16,
        y,
        highlight_style,
        color_capability,
        highlight,
    );
    batch.write_styled_at(
        start_x
            + segments.left_border.chars().count() as u16
            + prefix.chars().count() as u16
            + highlight.chars().count() as u16,
        y,
        popup_style,
        color_capability,
        suffix,
    );
    batch.write_styled_at(
        start_x
            + segments.left_border.chars().count() as u16
            + segments.body.chars().count() as u16,
        y,
        popup_style,
        color_capability,
        segments.right_border,
    );
}

/// Render one plain line with an optional highlighted character range.
fn write_highlighted_range(
    batch: &mut tui::TerminalBatch,
    position: (u16, u16),
    line: &str,
    base_style: ThemeStyle,
    highlight_style: ThemeStyle,
    highlight_range: Option<(usize, usize)>,
    color_capability: crate::themes::ColorCapability,
) {
    let (start_x, y) = position;
    let Some((highlight_start, highlight_end)) = highlight_range else {
        batch.write_styled_at(start_x, y, base_style, color_capability, line);
        return;
    };
    let prefix = slice_display_width(line, 0, highlight_start);
    let highlight = slice_display_width(line, highlight_start, highlight_end - highlight_start);
    let suffix_start = highlight_start + highlight.chars().count();
    let suffix = slice_display_width(
        line,
        suffix_start,
        line.chars().count().saturating_sub(suffix_start),
    );
    batch.write_styled_at(start_x, y, base_style, color_capability, prefix);
    batch.write_styled_at(
        start_x + prefix.chars().count() as u16,
        y,
        highlight_style,
        color_capability,
        highlight,
    );
    batch.write_styled_at(
        start_x + prefix.chars().count() as u16 + highlight.chars().count() as u16,
        y,
        base_style,
        color_capability,
        suffix,
    );
}

/// Render the themed status line that shows mode, file state, and cursor position.
/// Format the cursor position fragment shown on the right side of the status line.
fn format_status_bar_position(current_line: usize, total_lines: usize, column: usize) -> String {
    format!("{}/{total_lines}:{} ", current_line + 1, column + 1)
}

fn render_status_line(batch: &mut tui::TerminalBatch, editor: &EditorState, size: TerminalSize) {
    let status_y = size.height - 1;
    let mode_str = editor.mode_name();
    let pos_str = format_status_bar_position(
        editor.cursor_line(),
        editor.render_buffer_line_count(),
        editor.cursor_column(),
    );
    let file_state_segments = build_statusline_file_state_segments(editor);
    let file_state_width = file_state_segments
        .iter()
        .map(StatusLineSegment::display_width)
        .sum::<usize>();
    let diagnostic_segments = build_statusline_diagnostic_segments(editor);
    let diagnostic_width = diagnostic_segments
        .iter()
        .map(StatusLineSegment::display_width)
        .sum::<usize>();
    let theme = editor.theme();
    let color_capability = editor.color_capability();
    let width = size.width as usize;
    let mode_segment = format!(" {} ", mode_str);
    let mode_width = mode_segment.chars().count();
    let right_width = pos_str.chars().count().min(width);
    let show_right = width >= mode_width + diagnostic_width + 2 + right_width;

    batch.clear_to_eol_styled_at(1, status_y, theme.statusline_base_style(), color_capability);
    batch.write_styled_at(
        1,
        status_y,
        theme.statusline_mode_style(mode_str),
        color_capability,
        truncate_display_width(&mode_segment, width),
    );

    let mut left_rest_x = mode_segment.chars().count() as u16 + 1;
    let max_file_state_width = if show_right {
        let right_x = size.width.saturating_sub(right_width as u16) + 1;
        right_x
            .saturating_sub(left_rest_x)
            .saturating_sub(diagnostic_width as u16) as usize
    } else {
        width
            .saturating_sub(left_rest_x as usize)
            .saturating_sub(diagnostic_width)
            .saturating_add(1)
    };
    if left_rest_x <= size.width && max_file_state_width > 0 {
        left_rest_x = write_statusline_segments(
            batch,
            left_rest_x,
            status_y,
            size.width,
            max_file_state_width.min(file_state_width),
            &file_state_segments,
            color_capability,
        );
    }

    // Write the left-side counts after the filename so they stay on the left
    // side of the status line without interrupting the path label.
    if left_rest_x <= size.width {
        write_statusline_segments(
            batch,
            left_rest_x,
            status_y,
            size.width,
            diagnostic_width,
            &diagnostic_segments,
            color_capability,
        );
    }

    if show_right {
        let right_x = size.width.saturating_sub(right_width as u16) + 1;
        batch.write_styled_at(
            right_x,
            status_y,
            theme.statusline_base_style(),
            color_capability,
            truncate_display_width(&pos_str, right_width),
        );
    }
}

/// One styled status-line fragment written as an independent segment.
struct StatusLineSegment {
    text: String,
    style: ThemeStyle,
    display_width: usize,
    allow_truncation: bool,
}

impl StatusLineSegment {
    /// Build one segment whose display width matches its Unicode scalar count.
    fn new(text: String, style: ThemeStyle) -> Self {
        let display_width = text.chars().count();
        Self {
            text,
            style,
            display_width,
            allow_truncation: true,
        }
    }

    /// Build one non-truncating segment with an explicit terminal width.
    fn fixed_width(text: String, style: ThemeStyle, display_width: usize) -> Self {
        Self {
            text,
            style,
            display_width,
            allow_truncation: false,
        }
    }

    /// Return the number of terminal cells reserved for this segment.
    fn display_width(&self) -> usize {
        self.display_width
    }
}

/// Build the left-side file-state fragments for the status line.
fn build_statusline_file_state_segments(editor: &EditorState) -> Vec<StatusLineSegment> {
    const READ_ONLY_INDICATOR: &str = "🔒";
    const READ_ONLY_INDICATOR_WIDTH: usize = 2;

    let base_style = editor.theme().statusline_base_style();
    let mut segments = vec![StatusLineSegment::new(" ".to_string(), base_style)];
    if editor.is_modified() {
        segments.push(StatusLineSegment::new("[+] ".to_string(), base_style));
    }
    let full_path = editor.file_path().display().to_string();
    segments.push(StatusLineSegment::new(full_path, base_style));
    if editor.is_read_only() {
        segments.push(StatusLineSegment::new(" ".to_string(), base_style));
        segments.push(StatusLineSegment::fixed_width(
            READ_ONLY_INDICATOR.to_string(),
            editor.theme().statusline_readonly_style(),
            READ_ONLY_INDICATOR_WIDTH,
        ));
    }
    segments
}

/// Build the left-side diagnostic-count fragments for the status line.
fn build_statusline_diagnostic_segments(editor: &EditorState) -> Vec<StatusLineSegment> {
    let base_style = editor.theme().statusline_base_style();
    let counts = editor.active_diagnostic_counts();
    let mut segments = Vec::new();
    // Keep each piece separate so the dots can stay severity-colored without
    // changing the status-line styling of the adjacent numeric counts.
    for (severity, count) in [
        (crate::lsp::LspDiagnosticSeverity::Error, counts.errors),
        (crate::lsp::LspDiagnosticSeverity::Warning, counts.warnings),
    ] {
        if count == 0 {
            continue;
        }
        let count_text = format!(" {count}");
        segments.push(StatusLineSegment {
            text: DIAGNOSTIC_GUTTER_DOT.to_string(),
            style: statusline_diagnostic_dot_style(editor, severity),
            display_width: 1,
            allow_truncation: true,
        });
        segments.push(StatusLineSegment {
            text: count_text.clone(),
            style: base_style,
            display_width: count_text.chars().count(),
            allow_truncation: true,
        });
        segments.push(StatusLineSegment {
            text: " ".to_string(),
            style: base_style,
            display_width: 1,
            allow_truncation: true,
        });
    }
    if !segments.is_empty() {
        segments.insert(
            0,
            StatusLineSegment {
                text: " ".to_string(),
                style: base_style,
                display_width: 1,
                allow_truncation: true,
            },
        );
    }
    segments
}

/// Write status-line segments until `max_width` columns have been filled.
fn write_statusline_segments(
    batch: &mut tui::TerminalBatch,
    start_x: u16,
    y: u16,
    terminal_width: u16,
    max_width: usize,
    segments: &[StatusLineSegment],
    color_capability: crate::themes::ColorCapability,
) -> u16 {
    let mut x = start_x;
    let mut remaining = max_width;
    for segment in segments {
        if x > terminal_width || remaining == 0 {
            break;
        }
        let remaining_terminal_width = usize::from(terminal_width - x + 1).min(remaining);
        if remaining_terminal_width == 0 {
            break;
        }

        // Fixed-width Unicode markers either fit cleanly or stay hidden so the
        // rest of the status line keeps its column accounting.
        if segment.display_width() > remaining_terminal_width && !segment.allow_truncation {
            continue;
        }

        let visible = truncate_display_width(&segment.text, remaining_terminal_width);
        if visible.is_empty() {
            continue;
        }
        batch.write_styled_at(x, y, segment.style, color_capability, visible);
        let visible_width = visible.chars().count();
        x += visible_width as u16;
        remaining = remaining.saturating_sub(visible_width);
    }
    x
}

/// Return the status-line style for one severity dot.
fn statusline_diagnostic_dot_style(
    editor: &EditorState,
    severity: crate::lsp::LspDiagnosticSeverity,
) -> ThemeStyle {
    let accent = editor.theme().diagnostic_accent_style(severity);
    let base = editor.theme().statusline_base_style();
    ThemeStyle {
        fg: accent.fg,
        bg: base.bg,
        bold: accent.bold || base.bold,
        underline: false,
        undercurl: false,
        reverse: false,
    }
}

/// Render the top-right status and diagnostic overlays inside the buffer area.
fn render_top_right_overlays(
    batch: &mut tui::TerminalBatch,
    editor: &EditorState,
    size: TerminalSize,
    layout: RenderLayout,
) {
    let status_lines = editor
        .status_overlay_message()
        .map(|message| {
            top_right_overlay_visible_lines(message, layout.content_width, size.content_height())
        })
        .unwrap_or_default();
    let mut rows_used = 0usize;
    if !status_lines.is_empty() {
        let style = editor
            .theme()
            .diagnostic_message_style(crate::lsp::LspDiagnosticSeverity::Error);
        rows_used += render_right_aligned_overlay_lines(
            batch,
            editor,
            size,
            layout,
            rows_used,
            &status_lines,
            style,
        );
    }

    let Some(diagnostic) = editor.cursor_diagnostic() else {
        return;
    };
    let remaining_height = size.content_height().saturating_sub(rows_used);
    if remaining_height == 0 {
        return;
    }
    let diagnostic_lines = top_right_overlay_visible_lines(
        &diagnostic.message,
        layout.content_width,
        // Reserve one row for the separator only when a status overlay is
        // already using the rows above the diagnostic block.
        remaining_height.saturating_sub(usize::from(!status_lines.is_empty())),
    );
    if diagnostic_lines.is_empty() {
        return;
    }
    if !status_lines.is_empty() && rows_used < size.content_height() {
        let separator_width = status_lines
            .iter()
            .chain(diagnostic_lines.iter())
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0);
        let separator = "—".repeat(separator_width);
        batch.write_styled_at(
            (1 + layout.gutter_total_width + layout.content_width - separator_width) as u16,
            CONTENT_START_ROW + rows_used as u16,
            editor.theme().diagnostic_message_style(diagnostic.severity),
            editor.color_capability(),
            &separator,
        );
        rows_used += 1;
    }
    render_right_aligned_overlay_lines(
        batch,
        editor,
        size,
        layout,
        rows_used,
        &diagnostic_lines,
        editor.theme().diagnostic_message_style(diagnostic.severity),
    );
}

/// Return the visible right-aligned overlay lines capped to the current viewport.
fn top_right_overlay_visible_lines(
    message: &str,
    content_width: usize,
    content_height: usize,
) -> Vec<&str> {
    // Split first so embedded newlines do not skew the alignment math for the
    // later lines of a multi-line diagnostic message.
    message
        .lines()
        .take(content_height)
        .map(|line| truncate_right_display_width(line, content_width))
        .collect()
}

/// Render a block of right-aligned overlay lines and return the number of rows used.
fn render_right_aligned_overlay_lines(
    batch: &mut tui::TerminalBatch,
    editor: &EditorState,
    size: TerminalSize,
    layout: RenderLayout,
    row_offset: usize,
    lines: &[&str],
    style: ThemeStyle,
) -> usize {
    let overlay_right_edge = 1 + layout.gutter_total_width + layout.content_width;
    for (index, line) in lines.iter().enumerate() {
        // Every line anchors to the same right edge so varying line lengths still
        // read as one block instead of a ragged overlay staircase.
        let line_width = line.chars().count();
        let start_x = overlay_right_edge.saturating_sub(line_width) as u16;
        batch.write_styled_at(
            start_x.clamp(1, size.width),
            CONTENT_START_ROW + row_offset as u16 + index as u16,
            style,
            editor.color_capability(),
            line,
        );
    }
    lines.len()
}

/// Render only the command/message line while preserving the visible cursor.
pub(crate) fn render_message_line(
    term: &mut tui::Terminal,
    editor: &EditorState,
    size: TerminalSize,
    cursor_hidden_by_overlay: &mut bool,
) -> io::Result<()> {
    let mut batch = tui::TerminalBatch::new();
    let cursor_shape = editor.cursor_shape();
    let color_capability = editor.color_capability();
    if let (Some(prompt), Some(cursor_col)) = (editor.input_prompt(), editor.input_cursor_column())
    {
        write_message_line(&mut batch, editor, size);
        batch.set_cursor_shape(cursor_shape);
        batch.set_cursor_color(cursor_color(editor, cursor_shape), color_capability);
        if *cursor_hidden_by_overlay {
            batch.show_cursor();
            *cursor_hidden_by_overlay = false;
        }
        let input_x = 1 + prompt.len_utf8() + cursor_col.saturating_sub(1);
        batch.goto((input_x as u16).clamp(1, size.width), size.height);
        return term.write_batch(&batch);
    }

    // Message-only redraws can restore the editing cursor explicitly because the
    // viewport and cursor location are unchanged from the previous full render.
    // If an earlier popup frame hid the cursor, this redraw is also responsible
    // for making it visible again before repositioning it.
    write_message_line(&mut batch, editor, size);
    batch.set_cursor_shape(cursor_shape);
    batch.set_cursor_color(cursor_color(editor, cursor_shape), color_capability);
    if *cursor_hidden_by_overlay {
        batch.show_cursor();
        *cursor_hidden_by_overlay = false;
    }
    let content_height = size.content_height();
    let layout = RenderLayout::from_size(size, editor.render_buffer_line_count());
    let (cursor_x, cursor_y) = cursor_screen_position(editor, layout, content_height, size);
    batch.goto(
        cursor_x.clamp(1, size.width),
        cursor_y.clamp(1, size.height),
    );
    term.write_batch(&batch)
}

/// Queue the bottom command/message row into the current terminal batch.
fn write_message_line(batch: &mut tui::TerminalBatch, editor: &EditorState, size: TerminalSize) {
    let msg_y = size.height;
    let swap_prompt_active = editor.swap_recovery_prompt().is_some();
    let message_style = if swap_prompt_active {
        editor.theme().message_line_warning_style()
    } else {
        match editor.status_message_kind() {
            StatusMessageKind::Error => editor.theme().message_line_error_style(),
            StatusMessageKind::Warning => editor.theme().message_line_warning_style(),
            StatusMessageKind::Info => editor.theme().message_line_style(),
        }
    };

    let left_message = if let Some(prompt) = editor.swap_recovery_prompt() {
        prompt.to_string()
    } else if let Some(prompt) = editor.soft_read_only_save_prompt() {
        prompt
    } else if let Some(prompt) = editor.overwrite_prompt() {
        prompt
    } else if let Some(prompt) = editor.external_change_prompt() {
        prompt
    } else if let Some(prompt) = editor.quit_prompt() {
        prompt
    } else if let Some(prompt) = editor.session_open_prompt() {
        prompt
    } else if let Some(prompt) = editor.buffer_close_prompt() {
        prompt
    } else if let Some(prompt) = editor.reload_prompt() {
        prompt
    } else if let (Some(prompt), Some(input)) = (editor.input_prompt(), editor.input_line()) {
        format!("{}{}", prompt, input)
    } else if let Some(label) = editor.macro_recording_label() {
        label
    } else if let Some(msg) = editor
        .status_message()
        .filter(|message| !message.contains('\n'))
    {
        msg.to_string()
    } else {
        String::new()
    };

    // Search count label shown on the right side, simultaneously with any left message.
    let right_label = editor.search_count_label();
    let right_label_width = right_label
        .as_ref()
        .map(|label| label.chars().count())
        .unwrap_or(0);
    // Reserve one separator space between left content and the right label.
    let right_reservation = if right_label_width > 0 {
        right_label_width + 1
    } else {
        0
    };

    let pending_marker = editor.pending_prefix_label();
    let width = size.width as usize;
    batch.clear_to_eol_styled_at(1, msg_y, message_style, editor.color_capability());
    if let Some(marker) = pending_marker {
        const RIGHT_PADDING: usize = 10;
        let marker_len = marker.chars().count().min(width);
        // Position the marker to the left of the right label reservation.
        let available_right = width.saturating_sub(right_reservation);
        let marker_x = (available_right.saturating_sub(marker_len + RIGHT_PADDING) + 1) as u16;
        // `usize::from(!left_message.is_empty())` converts a bool to 0 or 1:
        // - 1 when left-side content exists (reserve one separator space),
        // - 0 when left-side content is empty (no separator needed).
        // This keeps marker spacing predictable without branching.
        let max_left_len = available_right
            .saturating_sub(marker_len + RIGHT_PADDING + usize::from(!left_message.is_empty()));
        let left_text = truncate_display_width(&left_message, max_left_len);
        if !left_text.is_empty() {
            batch.write_styled_at(
                1,
                msg_y,
                message_style,
                editor.color_capability(),
                left_text,
            );
        }

        let marker_text = truncate_right_display_width(&marker, marker_len);
        batch.write_styled_at(
            marker_x,
            msg_y,
            editor.theme().pending_prefix_style(),
            editor.color_capability(),
            marker_text,
        );
    } else if !left_message.is_empty() {
        let max_left_len = width.saturating_sub(right_reservation);
        batch.write_styled_at(
            1,
            msg_y,
            message_style,
            editor.color_capability(),
            truncate_display_width(&left_message, max_left_len),
        );
    }

    // Render the search count on the far right.
    if let Some(label) = right_label {
        let right_x = (width.saturating_sub(right_label_width) + 1) as u16;
        batch.write_styled_at(
            right_x,
            msg_y,
            message_style,
            editor.color_capability(),
            label,
        );
    }
}

/// Render the bottom-right shortcut discovery overlay when a sequence is pending.
fn render_sequence_discovery_popup(
    batch: &mut tui::TerminalBatch,
    editor: &EditorState,
    size: TerminalSize,
) -> Option<PopupLayout> {
    let Some(popup) = editor.sequence_discovery_popup() else {
        return None;
    };
    let content_height = size.content_height();
    let lines = sequence_discovery_popup_lines(&popup, size.width as usize, content_height);
    let Some(box_width) = lines.first().map(|line| line.chars().count()) else {
        return None;
    };

    // Anchor the popup to the bottom-right of the content area so it stays above
    // the status and message rows without affecting cursor placement logic.
    let start_x = (size.width as usize).saturating_sub(box_width) + 1;
    let start_y = content_height.saturating_sub(lines.len()) + CONTENT_START_ROW as usize;
    for (index, line) in lines.iter().enumerate() {
        batch.write_styled_at(
            start_x as u16,
            (start_y + index) as u16,
            editor.theme().popup_style(),
            editor.color_capability(),
            line,
        );
    }
    Some(PopupLayout {
        start_x: start_x as u16,
        start_y: start_y as u16,
        width: box_width as u16,
        height: lines.len() as u16,
    })
}

/// Render the centered picker overlay and return its covered area.
fn render_picker_popup(
    batch: &mut tui::TerminalBatch,
    popup: &PickerPopup,
    editor: &EditorState,
    size: TerminalSize,
) -> PopupLayout {
    let rendered = layout_picker_overlay(popup, size, editor.tab_width());
    let popup_style = editor.theme().popup_style();
    let selected_style = popup_style.overlay(editor.theme().selection_style());
    let active_style = popup_style.overlay(ThemeStyle {
        fg: editor
            .theme()
            .statusline_mode_style("NORMAL")
            .bg
            .or(editor.theme().selection_style().bg)
            .or(popup_style.fg),
        bg: None,
        bold: true,
        underline: false,
        undercurl: false,
        reverse: false,
    });
    for (index, line) in rendered.picker.lines.iter().enumerate() {
        let y = rendered.picker.layout.start_y + index as u16;
        if line.active && !line.selected {
            write_popup_active_line(
                batch,
                rendered.picker.layout.start_x,
                y,
                &line.text,
                popup_style,
                active_style,
                editor.color_capability(),
            );
            continue;
        }
        batch.write_styled_at(
            rendered.picker.layout.start_x,
            y,
            if line.selected {
                selected_style
            } else if line.active {
                active_style
            } else {
                popup_style
            },
            editor.color_capability(),
            &line.text,
        );
    }
    if let Some(preview) = &rendered.preview {
        for (index, line) in preview.lines.iter().enumerate() {
            let y = preview.layout.start_y + index as u16;
            render_picker_preview_line(batch, preview.layout.start_x, y, line, popup_style, editor);
        }
        return PopupLayout {
            start_x: rendered.picker.layout.start_x,
            start_y: rendered.picker.layout.start_y,
            width: rendered
                .picker
                .layout
                .width
                .saturating_add(preview.layout.width)
                .saturating_add(PICKER_PREVIEW_GAP as u16),
            height: rendered.picker.layout.height.max(preview.layout.height),
        };
    }
    rendered.picker.layout
}

/// Render one active popup row with unaccented borders and highlighted inner text.
fn write_popup_active_line(
    batch: &mut tui::TerminalBatch,
    start_x: u16,
    y: u16,
    line: &str,
    popup_style: ThemeStyle,
    active_style: ThemeStyle,
    color_capability: crate::themes::ColorCapability,
) {
    let Some(segments) = split_popup_border_segments(line) else {
        batch.write_styled_at(start_x, y, active_style, color_capability, line);
        return;
    };
    batch.write_styled_at(
        start_x,
        y,
        popup_style,
        color_capability,
        segments.left_border,
    );
    batch.write_styled_at(
        start_x + 1,
        y,
        active_style,
        color_capability,
        segments.body,
    );
    batch.write_styled_at(
        start_x + 1 + segments.body.chars().count() as u16,
        y,
        popup_style,
        color_capability,
        segments.right_border,
    );
}

/// Render one preview-pane row, including syntax-highlighted source content.
fn render_picker_preview_line(
    batch: &mut tui::TerminalBatch,
    start_x: u16,
    y: u16,
    line: &PickerPreviewLayoutLine,
    popup_style: ThemeStyle,
    editor: &EditorState,
) {
    match line {
        PickerPreviewLayoutLine::Plain(text) => {
            batch.write_styled_at(start_x, y, popup_style, editor.color_capability(), text);
        }
        PickerPreviewLayoutLine::Source(line) => {
            write_picker_preview_source_line(batch, start_x, y, line, popup_style, editor);
        }
    }
}

/// Render one preview source row with line numbers and syntax styling.
fn write_picker_preview_source_line(
    batch: &mut tui::TerminalBatch,
    start_x: u16,
    y: u16,
    line: &PickerPreviewRenderedLine,
    popup_style: ThemeStyle,
    editor: &EditorState,
) {
    let body_width = line.inner_width;
    let prefix = format!(
        "{:>width$} ",
        line.line_number,
        width = line.line_number_width
    );
    let prefix_width = prefix.chars().count();
    let content_width = body_width.saturating_sub(prefix_width);
    let mut body = String::new();
    let mut active_style = None;
    let theme = editor.theme();
    let color_capability = editor.color_capability();
    let base_style = tui::CellStyle::from_syntax(
        None,
        None,
        false,
        line.highlighted,
        tui::CellDecorations::default(),
    );

    // The preview keeps the body styled independently from the borders so target
    // line highlighting can accent the code without altering the popup frame.
    tui::push_styled_text(
        &mut body,
        &mut active_style,
        base_style,
        theme,
        color_capability,
        &prefix,
    );
    let expanded =
        display_columns::expand_display_window(&line.text, 0, content_width, editor.tab_width());
    for (display_column, ch) in expanded.chars().enumerate() {
        let source_column = display_columns::display_column_to_buffer_column(
            &line.text,
            display_column,
            editor.tab_width(),
        );
        let syntax_span = line.spans.iter().find(|span| span.covers(source_column));
        let style = tui::CellStyle::from_syntax(
            syntax_span.map(|span| span.class),
            syntax_span.and_then(|span| span.modifier),
            false,
            line.highlighted,
            tui::CellDecorations::default(),
        );
        let visible_char = sanitize_preview_render_char(ch);
        tui::push_styled_char(
            &mut body,
            &mut active_style,
            style,
            theme,
            color_capability,
            visible_char,
        );
    }
    let visible_content_width = expanded.chars().count();
    let trailing_padding = " ".repeat(content_width.saturating_sub(visible_content_width));
    if !trailing_padding.is_empty() {
        tui::push_styled_text(
            &mut body,
            &mut active_style,
            base_style,
            theme,
            color_capability,
            &trailing_padding,
        );
    }

    tui::finish_styled_output(&mut body, &mut active_style);
    batch.write_styled_at(start_x, y, popup_style, color_capability, POPUP_VERTICAL);
    batch.write_at(start_x + 1, y, &body);
    batch.write_styled_at(
        start_x + line.inner_width as u16 + 1,
        y,
        popup_style,
        color_capability,
        POPUP_VERTICAL,
    );
}

/// Return one preview character that is safe to emit in terminal output.
fn sanitize_preview_render_char(ch: char) -> char {
    // Terminals interpret control bytes (for example `\r` and `\t`) as cursor
    // movement, which can overwrite popup borders when emitted inside rows.
    // Replacing them with spaces keeps row width stable and borders intact.
    if ch.is_control() {
        return ' ';
    }
    ch
}

/// One fully laid out picker popup with cursor placement.
struct PickerPopupLayout {
    lines: Vec<PickerPopupLine>,
    layout: PopupLayout,
    cursor_x: u16,
    cursor_y: u16,
}

/// One fully laid out picker overlay with an optional preview pane.
struct PickerOverlayLayout {
    picker: PickerPopupLayout,
    preview: Option<PickerPreviewLayout>,
}

/// One fully laid out completion popup.
struct CompletionPopupLayout {
    lines: Vec<CompletionPopupLine>,
    layout: PopupLayout,
}

/// One fully laid out command-completion popup.
struct CommandCompletionPopupLayout {
    lines: Vec<CommandCompletionPopupLine>,
    layout: PopupLayout,
}

/// One visible wrapped source line inside a generic text popup.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TextPopupLine {
    text: String,
    /// Original unwrapped body-line index, or `None` for popup border rows.
    source_line_index: Option<usize>,
    start_char: usize,
}

/// One unwrapped source line consumed by the generic text-popup layout helper.
struct TextPopupSourceLine<'a> {
    text: &'a str,
    source_line_index: usize,
}

/// Preferred side for one cursor-anchored text popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextPopupSide {
    Above,
    Below,
}

/// One fully laid out generic text popup.
struct TextPopupLayout {
    lines: Vec<TextPopupLine>,
    layout: PopupLayout,
}

/// Visible completion-entry slice chosen for the current popup frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompletionPopupWindow {
    start_index: usize,
    visible_entry_count: usize,
}

/// One rendered picker popup row with its selected-state styling hint.
#[derive(Clone)]
struct PickerPopupLine {
    text: String,
    selected: bool,
    active: bool,
}

/// One fully laid out preview pane rendered beside the picker popup.
struct PickerPreviewLayout {
    lines: Vec<PickerPreviewLayoutLine>,
    layout: PopupLayout,
}

/// One rendered preview-pane row.
#[derive(Clone)]
enum PickerPreviewLayoutLine {
    Plain(String),
    Source(PickerPreviewRenderedLine),
}

/// One syntax-highlighted source row inside the preview pane.
#[derive(Clone)]
struct PickerPreviewRenderedLine {
    line_number: usize,
    line_number_width: usize,
    text: String,
    spans: Vec<crate::syntax::HighlightSpan>,
    highlighted: bool,
    inner_width: usize,
}

/// One rendered completion popup row with its selected-state styling hint.
#[derive(Clone)]
struct CompletionPopupLine {
    text: String,
    selected: bool,
}

/// One rendered command-completion popup row with an optional highlighted entry span.
#[derive(Clone)]
struct CommandCompletionPopupLine {
    text: String,
    highlight_range: Option<(usize, usize)>,
}

/// Borrowed slices for the left border, body, and right border of one popup row.
struct PopupBorderSegments<'a> {
    left_border: &'a str,
    body: &'a str,
    right_border: &'a str,
}

/// Split one boxed popup line into left border, body, and right border slices.
fn split_popup_border_segments(line: &str) -> Option<PopupBorderSegments<'_>> {
    let mut chars = line.char_indices();
    let (_, first) = chars.next()?;
    let (body_start, _) = chars.next()?;
    let (last_start, last) = line.char_indices().next_back()?;
    if first != POPUP_VERTICAL || last != POPUP_VERTICAL || body_start > last_start {
        return None;
    }
    Some(PopupBorderSegments {
        left_border: &line[..body_start],
        body: &line[body_start..last_start],
        right_border: &line[last_start..],
    })
}

/// Return the bounded popup height for a given terminal content height.
fn picker_popup_box_height(content_height: usize) -> usize {
    let available_height = content_height.saturating_sub(BUFFER_SWITCH_POPUP_VERTICAL_MARGIN * 2);
    available_height
        .clamp(1, BUFFER_SWITCH_POPUP_MAX_HEIGHT)
        .min(content_height.max(1))
}

/// Return the number of picker entries that fit in the current popup height.
fn picker_popup_entry_capacity(box_height: usize) -> usize {
    if box_height >= BUFFER_SWITCH_POPUP_MIN_HEIGHT {
        return box_height.saturating_sub(BUFFER_SWITCH_POPUP_NON_RESULT_ROWS);
    }
    if box_height >= BUFFER_SWITCH_POPUP_COMPACT_NON_RESULT_ROWS {
        return box_height.saturating_sub(BUFFER_SWITCH_POPUP_COMPACT_NON_RESULT_ROWS);
    }
    0
}

/// Return the PageUp/PageDown step for the current terminal content height.
pub(crate) fn picker_popup_page_step(content_height: usize) -> usize {
    let visible_entries = picker_popup_entry_capacity(picker_popup_box_height(content_height));
    visible_entries.saturating_sub(1).max(1)
}

/// Return the number of picker rows that can be shown for the current content height.
pub(crate) fn picker_popup_visible_entries(content_height: usize) -> usize {
    picker_popup_entry_capacity(picker_popup_box_height(content_height))
}

/// Build a centered fixed-size picker popup that keeps the query cursor visible.
fn layout_picker_popup(
    popup: &PickerPopup,
    size: TerminalSize,
    tab_width: usize,
) -> PickerPopupLayout {
    let max_width = size.width as usize;
    let max_height = size.content_height();
    let available_width = max_width.saturating_sub(BUFFER_SWITCH_POPUP_HORIZONTAL_MARGIN * 2);
    let box_width = available_width
        .clamp(POPUP_MIN_WIDTH, BUFFER_SWITCH_POPUP_MAX_WIDTH)
        .min(max_width.max(1));
    let box_height = picker_popup_box_height(max_height);
    let start_x = ((max_width.saturating_sub(box_width)) / 2 + 1) as u16;
    let start_y = ((max_height.saturating_sub(box_height)) / 2) as u16 + CONTENT_START_ROW;
    build_picker_popup_layout(popup, box_width, box_height, start_x, start_y, tab_width)
}

/// Build one picker overlay layout with an optional right-side preview pane.
fn layout_picker_overlay(
    popup: &PickerPopup,
    size: TerminalSize,
    tab_width: usize,
) -> PickerOverlayLayout {
    let picker = layout_picker_popup(popup, size, tab_width);
    let Some(preview) = popup.preview.as_ref() else {
        return PickerOverlayLayout {
            picker,
            preview: None,
        };
    };
    let max_width = size.width as usize;
    let available_width = max_width.saturating_sub(BUFFER_SWITCH_POPUP_HORIZONTAL_MARGIN * 2);
    if available_width
        < PICKER_SPLIT_PICKER_MIN_WIDTH + PICKER_PREVIEW_MIN_WIDTH + PICKER_PREVIEW_GAP
    {
        return PickerOverlayLayout {
            picker,
            preview: None,
        };
    }

    // Keep both panes balanced so long file paths stay readable in the picker.
    let group_width = available_width;
    let pane_width = group_width.saturating_sub(PICKER_PREVIEW_GAP);
    let picker_width = pane_width / 2;
    let preview_width = pane_width.saturating_sub(picker_width);
    let box_height = picker_popup_box_height(size.content_height());
    let start_x = ((max_width.saturating_sub(group_width)) / 2 + 1) as u16;
    let start_y =
        ((size.content_height().saturating_sub(box_height)) / 2) as u16 + CONTENT_START_ROW;
    let picker =
        build_picker_popup_layout(popup, picker_width, box_height, start_x, start_y, tab_width);
    let preview_start_x = start_x + picker_width as u16 + PICKER_PREVIEW_GAP as u16;
    let preview =
        build_picker_preview_layout(preview, preview_width, box_height, preview_start_x, start_y);
    PickerOverlayLayout {
        picker,
        preview: Some(preview),
    }
}

/// Build one picker popup layout using explicit dimensions and origin.
fn build_picker_popup_layout(
    popup: &PickerPopup,
    box_width: usize,
    box_height: usize,
    start_x: u16,
    start_y: u16,
    tab_width: usize,
) -> PickerPopupLayout {
    let inner_width = box_width.saturating_sub(POPUP_BORDER_INSET).max(1);
    let entry_capacity = picker_popup_entry_capacity(box_height);
    let show_separator = box_height >= BUFFER_SWITCH_POPUP_MIN_HEIGHT;
    let entry_lines = if popup.entries.is_empty() || entry_capacity == 0 {
        vec![PickerPopupLine {
            text: format_popup_line(
                &format!(
                    " {} ",
                    display_columns::expand_display_window(
                        &popup.empty_message,
                        0,
                        display_columns::line_display_width(&popup.empty_message, tab_width),
                        tab_width,
                    )
                ),
                inner_width,
            ),
            selected: false,
            active: false,
        }]
    } else {
        let trim_entries_from_start = picker_title_uses_path_suffix_trim(&popup.title);
        let trim_search_preview_first = popup.title == "Search Results";
        popup
            .entries
            .iter()
            .map(|entry| {
                format_picker_entry(
                    entry,
                    inner_width,
                    trim_entries_from_start,
                    trim_search_preview_first,
                    tab_width,
                )
            })
            .collect::<Vec<_>>()
    };
    let blank_row = PickerPopupLine {
        text: format_popup_line("", inner_width),
        selected: false,
        active: false,
    };
    let mut entry_lines = entry_lines;
    while entry_lines.len() < entry_capacity {
        entry_lines.push(blank_row.clone());
    }
    entry_lines.truncate(entry_capacity);

    // The query window follows the input cursor so long filters still keep the
    // active insertion point visible inside a fixed-width popup.
    let query_prefix_owned = display_columns::expand_display_window(
        &popup.query_label,
        0,
        display_columns::line_display_width(&popup.query_label, tab_width),
        tab_width,
    );
    let query_suffix_owned = display_columns::expand_display_window(
        &popup.query_suffix,
        0,
        display_columns::line_display_width(&popup.query_suffix, tab_width),
        tab_width,
    );
    let query_prefix = query_prefix_owned.as_str();
    let query_suffix = query_suffix_owned.as_str();
    let reserved_suffix_width = if query_suffix.is_empty() {
        0
    } else {
        query_suffix.chars().count() + 1
    };
    let available_query_width = inner_width
        .saturating_sub(query_prefix.chars().count() + reserved_suffix_width)
        .max(1);
    let query_window_start = popup
        .cursor_column
        .saturating_sub(available_query_width.saturating_sub(1));
    let expanded_query = display_columns::expand_display_window(
        &popup.query,
        0,
        display_columns::line_display_width(&popup.query, tab_width),
        tab_width,
    );
    let visible_query =
        slice_display_width(&expanded_query, query_window_start, available_query_width);
    let query_line =
        format_picker_query_line(query_prefix, visible_query, query_suffix, inner_width, true);

    let mut lines = Vec::with_capacity(box_height.max(1));
    let query_row_index = if box_height == 1 {
        lines.push(PickerPopupLine {
            text: format_picker_query_line(
                query_prefix,
                visible_query,
                query_suffix,
                box_width,
                false,
            ),
            selected: false,
            active: false,
        });
        0
    } else {
        lines.push(PickerPopupLine {
            text: popup_top_border(&popup.title, inner_width),
            selected: false,
            active: false,
        });
        lines.extend(entry_lines);
        if show_separator {
            lines.push(PickerPopupLine {
                text: popup_separator_line(inner_width),
                selected: false,
                active: false,
            });
        }

        // Compact layouts drop separator rows before the query row so filter
        // editing always remains available even on short terminals.
        let query_row_index = lines.len();
        lines.push(PickerPopupLine {
            text: query_line,
            selected: false,
            active: false,
        });
        if lines.len() < box_height {
            lines.push(PickerPopupLine {
                text: format!(
                    "{POPUP_BOTTOM_LEFT}{}{POPUP_BOTTOM_RIGHT}",
                    POPUP_HORIZONTAL.to_string().repeat(inner_width)
                ),
                selected: false,
                active: false,
            });
        }
        query_row_index
    };

    let visible_cursor_column = popup.cursor_column.saturating_sub(query_window_start);
    let mut raw_cursor_x = start_x + query_prefix.chars().count() as u16;
    // Boxed layouts place the query inside the left border, so the cursor needs
    // one extra column of offset before the visible query text begins.
    if box_height > 1 {
        raw_cursor_x += 1;
    }
    // The query cursor advances after the visible input characters inside the
    // current horizontal window rather than staying anchored to the full query.
    raw_cursor_x += visible_cursor_column as u16;
    let cursor_x = raw_cursor_x.min(start_x + box_width.saturating_sub(1) as u16);
    let cursor_y = start_y + query_row_index as u16;

    PickerPopupLayout {
        lines,
        layout: PopupLayout {
            start_x,
            start_y,
            width: box_width as u16,
            height: box_height as u16,
        },
        cursor_x,
        cursor_y,
    }
}

/// Build one preview-pane layout using explicit dimensions and origin.
fn build_picker_preview_layout(
    preview: &PickerPreviewPopup,
    box_width: usize,
    box_height: usize,
    start_x: u16,
    start_y: u16,
) -> PickerPreviewLayout {
    let inner_width = box_width.saturating_sub(POPUP_BORDER_INSET).max(1);
    // An empty preview keeps the pane visible as a plain rectangle so the
    // picker layout does not shift when no file is selected.
    if preview.is_empty() {
        let mut lines = Vec::with_capacity(box_height);
        if box_height >= 1 {
            lines.push(PickerPreviewLayoutLine::Plain(popup_top_border(
                "",
                inner_width,
            )));
        }
        // Fill the interior rows between the top and bottom borders.
        for _ in 2..box_height {
            lines.push(PickerPreviewLayoutLine::Plain(format_popup_line(
                "",
                inner_width,
            )));
        }
        if box_height >= 2 {
            lines.push(PickerPreviewLayoutLine::Plain(format!(
                "{POPUP_BOTTOM_LEFT}{}{POPUP_BOTTOM_RIGHT}",
                POPUP_HORIZONTAL.to_string().repeat(inner_width)
            )));
        }
        return PickerPreviewLayout {
            lines,
            layout: PopupLayout {
                start_x,
                start_y,
                width: box_width as u16,
                height: box_height as u16,
            },
        };
    }
    let path_row = format_preview_path_row(&preview.path_label, inner_width);
    if box_height <= 3 {
        let message = preview
            .status_message
            .as_deref()
            .unwrap_or(preview.path_label.as_str());
        let mut lines = Vec::with_capacity(box_height);
        if box_height >= 1 {
            lines.push(PickerPreviewLayoutLine::Plain(popup_top_border(
                &preview.title,
                inner_width,
            )));
        }
        if box_height >= 2 {
            lines.push(PickerPreviewLayoutLine::Plain(format_popup_line(
                &format!(" {} ", message),
                inner_width,
            )));
        }
        if box_height >= 3 {
            lines.push(PickerPreviewLayoutLine::Plain(format!(
                "{POPUP_BOTTOM_LEFT}{}{POPUP_BOTTOM_RIGHT}",
                POPUP_HORIZONTAL.to_string().repeat(inner_width)
            )));
        }
        return PickerPreviewLayout {
            lines,
            layout: PopupLayout {
                start_x,
                start_y,
                width: box_width as u16,
                height: box_height as u16,
            },
        };
    }

    // The preview uses one path row plus a separator so the content lines keep
    // as much vertical space as possible while still identifying the file.
    let content_capacity = box_height.saturating_sub(4);
    let line_number_width = preview
        .lines
        .iter()
        .map(|line| line.line_number.to_string().len())
        .max()
        .unwrap_or(1);
    let visible_window_start = picker_preview_visible_window_start(preview, content_capacity);
    let mut content_lines = if preview.lines.is_empty() {
        vec![PickerPreviewLayoutLine::Plain(format_popup_line(
            &format!(
                " {} ",
                preview
                    .status_message
                    .as_deref()
                    .unwrap_or("No preview available")
            ),
            inner_width,
        ))]
    } else {
        preview
            .lines
            .iter()
            .skip(visible_window_start)
            .take(content_capacity)
            .map(|line| {
                PickerPreviewLayoutLine::Source(PickerPreviewRenderedLine {
                    line_number: line.line_number,
                    line_number_width,
                    text: line.text.clone(),
                    spans: line.spans.clone(),
                    highlighted: line.highlighted,
                    inner_width,
                })
            })
            .collect::<Vec<_>>()
    };
    while content_lines.len() < content_capacity {
        content_lines.push(PickerPreviewLayoutLine::Plain(format_popup_line(
            "",
            inner_width,
        )));
    }
    content_lines.truncate(content_capacity);

    let mut lines = Vec::with_capacity(box_height);
    lines.push(PickerPreviewLayoutLine::Plain(popup_top_border(
        &preview.title,
        inner_width,
    )));
    lines.push(PickerPreviewLayoutLine::Plain(path_row));
    lines.push(PickerPreviewLayoutLine::Plain(popup_separator_line(
        inner_width,
    )));
    lines.extend(content_lines);
    lines.push(PickerPreviewLayoutLine::Plain(format!(
        "{POPUP_BOTTOM_LEFT}{}{POPUP_BOTTOM_RIGHT}",
        POPUP_HORIZONTAL.to_string().repeat(inner_width)
    )));
    PickerPreviewLayout {
        lines,
        layout: PopupLayout {
            start_x,
            start_y,
            width: box_width as u16,
            height: box_height as u16,
        },
    }
}

/// Return the first preview-line index that should be visible in the pane.
fn picker_preview_visible_window_start(
    preview: &PickerPreviewPopup,
    content_capacity: usize,
) -> usize {
    if content_capacity == 0 || preview.lines.len() <= content_capacity {
        return 0;
    }

    // Navigation-oriented previews keep the highlighted destination near the
    // middle of the visible pane even when the terminal is shorter than the
    // prepared preview snapshot.
    let Some(highlighted_index) = preview.lines.iter().position(|line| line.highlighted) else {
        return 0;
    };
    let centered_start = highlighted_index.saturating_sub(content_capacity / 2);
    centered_start.min(preview.lines.len().saturating_sub(content_capacity))
}

/// Build a compact completion popup anchored below the cursor, or above when needed.
fn layout_completion_popup(
    popup: &CompletionPopup,
    size: TerminalSize,
    cursor_x: u16,
    cursor_y: u16,
    forced_side: Option<TextPopupSide>,
) -> Option<CompletionPopupLayout> {
    if popup.entries.is_empty() {
        return None;
    }

    let entry_count = popup.entries.len();
    let content_bottom = size.height.saturating_sub(RESERVED_BOTTOM_ROWS);
    let rows_below = content_bottom.saturating_sub(cursor_y) as usize;
    let rows_above = cursor_y.saturating_sub(CONTENT_START_ROW) as usize;
    let below_entry_capacity = entry_count.min(completion_popup_entry_capacity(rows_below));
    let above_entry_capacity = entry_count.min(completion_popup_entry_capacity(rows_above));

    let (visible_entry_capacity, start_y) = match forced_side {
        Some(TextPopupSide::Below) => {
            if below_entry_capacity > 0 {
                (below_entry_capacity, cursor_y + 1)
            } else if above_entry_capacity > 0 {
                let box_height = completion_popup_box_height(above_entry_capacity);
                (
                    above_entry_capacity,
                    cursor_y.saturating_sub(box_height as u16),
                )
            } else {
                return None;
            }
        }
        Some(TextPopupSide::Above) => {
            if above_entry_capacity > 0 {
                let box_height = completion_popup_box_height(above_entry_capacity);
                (
                    above_entry_capacity,
                    cursor_y.saturating_sub(box_height as u16),
                )
            } else if below_entry_capacity > 0 {
                (below_entry_capacity, cursor_y + 1)
            } else {
                return None;
            }
        }
        None => {
            // Near the bottom edge, a cramped 1-3 entry popup reads better above
            // the cursor when the upper side can show at least as many suggestions.
            if below_entry_capacity > 0
                && below_entry_capacity < COMPLETION_POPUP_MIN_PREFERRED_BELOW_ENTRIES
                && above_entry_capacity >= below_entry_capacity
            {
                let box_height = completion_popup_box_height(above_entry_capacity);
                (
                    above_entry_capacity,
                    cursor_y.saturating_sub(box_height as u16),
                )
            } else if below_entry_capacity > 0 {
                (below_entry_capacity, cursor_y + 1)
            } else if above_entry_capacity > 0 {
                let box_height = completion_popup_box_height(above_entry_capacity);
                (
                    above_entry_capacity,
                    cursor_y.saturating_sub(box_height as u16),
                )
            } else {
                return None;
            }
        }
    };

    if visible_entry_capacity == 0 {
        return None;
    }

    let selected_index = popup.entries.iter().position(|entry| entry.selected);
    let window = completion_popup_window(entry_count, visible_entry_capacity, selected_index);
    // Width follows the widest candidate in the full session so horizontal size
    // stays stable while the visible entry window scrolls around the selection.
    let max_inner_width = COMPLETION_POPUP_MAX_WIDTH
        .saturating_sub(POPUP_BORDER_INSET)
        .min(size.width.saturating_sub(POPUP_BORDER_INSET as u16) as usize)
        .max(1);
    let detail_column = completion_popup_detail_column(&popup.entries);
    let inner_width = popup
        .entries
        .iter()
        .map(|entry| completion_popup_entry_width(entry, detail_column))
        .max()
        .unwrap_or(1)
        .min(max_inner_width)
        .max(1);
    let box_width = inner_width + POPUP_BORDER_INSET;
    let box_height = completion_popup_box_height(window.visible_entry_count);
    let max_start_x = size
        .width
        .saturating_sub(box_width as u16)
        .saturating_add(1);
    let start_x = cursor_x.min(max_start_x).max(1);

    let mut lines = Vec::with_capacity(box_height);
    lines.push(CompletionPopupLine {
        text: format!(
            "{POPUP_TOP_LEFT}{}{POPUP_TOP_RIGHT}",
            POPUP_HORIZONTAL.to_string().repeat(inner_width)
        ),
        selected: false,
    });
    for entry in popup
        .entries
        .iter()
        .skip(window.start_index)
        .take(window.visible_entry_count)
    {
        lines.push(format_completion_entry(entry, detail_column, inner_width));
    }
    while lines.len() < box_height.saturating_sub(1) {
        lines.push(CompletionPopupLine {
            text: format_popup_line("", inner_width),
            selected: false,
        });
    }
    lines.push(CompletionPopupLine {
        text: format!(
            "{POPUP_BOTTOM_LEFT}{}{POPUP_BOTTOM_RIGHT}",
            POPUP_HORIZONTAL.to_string().repeat(inner_width)
        ),
        selected: false,
    });

    Some(CompletionPopupLayout {
        lines,
        layout: PopupLayout {
            start_x,
            start_y,
            width: box_width as u16,
            height: box_height as u16,
        },
    })
}

/// Choose the preferred side for one completion popup at `cursor_y`.
///
/// Returns `Some(TextPopupSide::Below)` when below-cursor space can host at
/// least one entry and does not hit the bottom-edge cramped-case preference for
/// above placement. Returns `Some(TextPopupSide::Above)` when above space is
/// preferred or below has no room. Returns `None` when neither side can fit one
/// popup row plus borders.
fn completion_popup_preferred_side(
    entry_count: usize,
    size: TerminalSize,
    cursor_y: u16,
) -> Option<TextPopupSide> {
    // Match the normal auto-placement thresholds so the preferred side remains
    // consistent with the side chosen when the popup first appears.
    let content_bottom = size.height.saturating_sub(RESERVED_BOTTOM_ROWS);
    let rows_below = content_bottom.saturating_sub(cursor_y) as usize;
    let rows_above = cursor_y.saturating_sub(CONTENT_START_ROW) as usize;
    let below_entry_capacity = entry_count.min(completion_popup_entry_capacity(rows_below));
    let above_entry_capacity = entry_count.min(completion_popup_entry_capacity(rows_above));
    if below_entry_capacity > 0
        && below_entry_capacity < COMPLETION_POPUP_MIN_PREFERRED_BELOW_ENTRIES
        && above_entry_capacity >= below_entry_capacity
    {
        return Some(TextPopupSide::Above);
    }
    if below_entry_capacity > 0 {
        return Some(TextPopupSide::Below);
    }
    if above_entry_capacity > 0 {
        return Some(TextPopupSide::Above);
    }
    None
}

/// Build a borderless command-completion popup that spans the terminal width.
fn layout_command_completion_popup(
    popup: &CommandCompletionPopup,
    size: TerminalSize,
    cursor_y: u16,
) -> Option<CommandCompletionPopupLayout> {
    if popup.entries.is_empty() {
        return None;
    }

    let rows_above = cursor_y.saturating_sub(CONTENT_START_ROW) as usize;
    let visible_row_capacity = command_completion_popup_row_capacity(rows_above);
    if visible_row_capacity == 0 {
        return None;
    }

    let rows =
        command_completion_popup_rows(&popup.entries, size.width as usize, visible_row_capacity);
    if rows.is_empty() {
        return None;
    }

    // Command completion always renders directly above the bottom bars so the
    // prompt itself stays unobscured while suggestions remain close by.
    let visible_row_count = rows.len();
    let start_y = cursor_y.saturating_sub(visible_row_count as u16).max(1);

    let lines = rows
        .into_iter()
        .map(|row| CommandCompletionPopupLine {
            text: row.text,
            highlight_range: row.highlight_range,
        })
        .collect();
    Some(CommandCompletionPopupLayout {
        lines,
        layout: PopupLayout {
            start_x: 1,
            start_y,
            width: size.width,
            height: visible_row_count as u16,
        },
    })
}

/// Layout one cursor-anchored hover popup above or below the cursor.
fn layout_hover_popup(
    popup: &HoverPopup,
    size: TerminalSize,
    cursor_x: u16,
    cursor_y: u16,
    content_height: usize,
) -> Option<TextPopupLayout> {
    layout_text_popup(
        &popup.title,
        popup
            .lines
            .iter()
            .enumerate()
            .map(|(index, line)| TextPopupSourceLine {
                text: line.as_str(),
                source_line_index: index,
            }),
        size,
        cursor_x,
        cursor_y,
        content_height,
        None,
    )
}

/// Layout one boxed text popup above or below the cursor.
fn layout_text_popup<'a, I>(
    title: &str,
    popup_lines: I,
    size: TerminalSize,
    cursor_x: u16,
    cursor_y: u16,
    content_height: usize,
    forced_side: Option<TextPopupSide>,
) -> Option<TextPopupLayout>
where
    I: IntoIterator<Item = TextPopupSourceLine<'a>>,
{
    if (size.width as usize) < POPUP_MIN_WIDTH
        || content_height + POPUP_BORDER_INSET < POPUP_MIN_HEIGHT
    {
        return None;
    }

    let content_bottom = size.height.saturating_sub(RESERVED_BOTTOM_ROWS);
    let rows_below = content_bottom.saturating_sub(cursor_y) as usize;
    let rows_above = cursor_y.saturating_sub(CONTENT_START_ROW) as usize;
    // Hover can contain full signatures and doc blocks, so let it grow close to
    // the right edge instead of constraining it to the narrower completion width.
    let max_inner_width = TEXT_POPUP_MAX_WIDTH
        .saturating_sub(POPUP_BORDER_INSET)
        .min(
            size.width
                .saturating_sub(TEXT_POPUP_HORIZONTAL_MARGIN as u16)
                .saturating_sub(1) as usize,
        )
        .max(1);
    let wrapped_lines = wrap_text_popup_lines(popup_lines, max_inner_width);
    if wrapped_lines.is_empty() {
        return None;
    }

    let below_line_capacity = wrapped_lines
        .len()
        .min(text_popup_line_capacity(rows_below));
    let above_line_capacity = wrapped_lines
        .len()
        .min(text_popup_line_capacity(rows_above));
    let (visible_line_capacity, start_y) = match forced_side {
        Some(TextPopupSide::Above) if above_line_capacity > 0 => {
            let box_height = text_popup_box_height(above_line_capacity);
            (
                above_line_capacity,
                cursor_y.saturating_sub(box_height as u16),
            )
        }
        Some(TextPopupSide::Below) if below_line_capacity > 0 => {
            (below_line_capacity, cursor_y + 1)
        }
        Some(_) => return None,
        _ if below_line_capacity > 0
            && below_line_capacity < TEXT_POPUP_MIN_PREFERRED_BELOW_LINES
            && above_line_capacity >= below_line_capacity =>
        {
            let box_height = text_popup_box_height(above_line_capacity);
            (
                above_line_capacity,
                cursor_y.saturating_sub(box_height as u16),
            )
        }
        _ if below_line_capacity > 0 => (below_line_capacity, cursor_y + 1),
        _ if above_line_capacity > 0 => {
            let box_height = text_popup_box_height(above_line_capacity);
            (
                above_line_capacity,
                cursor_y.saturating_sub(box_height as u16),
            )
        }
        _ => return None,
    };
    if visible_line_capacity == 0 {
        return None;
    }

    // Only the visible prefix influences layout, so compute width directly from
    // the wrapped slice instead of allocating a second vector.
    let visible_line_count = wrapped_lines.len().min(visible_line_capacity);
    let inner_width = wrapped_lines
        .iter()
        .take(visible_line_count)
        .map(|line| line.text.chars().count())
        .max()
        .unwrap_or(0)
        .max(title.chars().count() + POPUP_TITLE_PADDING * 2)
        .min(max_inner_width)
        .max(1);
    let box_width = inner_width + POPUP_BORDER_INSET;
    let box_height = text_popup_box_height(visible_line_count);
    let max_start_x = size
        .width
        .saturating_sub(box_width as u16)
        .saturating_add(1);
    let start_x = cursor_x.min(max_start_x).max(1);

    let mut lines = Vec::with_capacity(box_height);
    lines.push(TextPopupLine {
        text: popup_top_border(title, inner_width),
        source_line_index: None,
        start_char: 0,
    });
    // Rendering reuses the wrapped iterator so the visible rows and measured
    // width stay in lockstep even when the popup is clipped by height.
    for line in wrapped_lines.into_iter().take(visible_line_count) {
        lines.push(TextPopupLine {
            text: format_popup_line(&line.text, inner_width),
            source_line_index: line.source_line_index,
            start_char: line.start_char,
        });
    }
    lines.push(TextPopupLine {
        text: format!(
            "{POPUP_BOTTOM_LEFT}{}{POPUP_BOTTOM_RIGHT}",
            POPUP_HORIZONTAL.to_string().repeat(inner_width)
        ),
        source_line_index: None,
        start_char: 0,
    });
    Some(TextPopupLayout {
        lines,
        layout: PopupLayout {
            start_x,
            start_y,
            width: box_width as u16,
            height: box_height as u16,
        },
    })
}

/// Return the capped number of completion entries that fit in `available_rows`.
fn completion_popup_entry_capacity(available_rows: usize) -> usize {
    if available_rows < POPUP_MIN_HEIGHT {
        return 0;
    }
    available_rows
        .saturating_sub(POPUP_BORDER_INSET)
        .min(COMPLETION_POPUP_MAX_HEIGHT.saturating_sub(POPUP_BORDER_INSET))
}

/// Return the number of command-completion rows that fit in `available_rows`.
fn command_completion_popup_row_capacity(available_rows: usize) -> usize {
    available_rows.min(COMMAND_COMPLETION_POPUP_MAX_HEIGHT)
}

/// Return the total boxed height for a completion popup body of `entry_count` rows.
fn completion_popup_box_height(entry_count: usize) -> usize {
    entry_count + POPUP_BORDER_INSET
}

/// Return the visible completion-entry window for the current selection.
fn completion_popup_window(
    entry_count: usize,
    visible_entry_capacity: usize,
    selected_index: Option<usize>,
) -> CompletionPopupWindow {
    let visible_entry_count = entry_count.min(visible_entry_capacity);
    let centered_start = selected_index
        .map(|index| index.saturating_sub(visible_entry_count.saturating_sub(1) / 2))
        .unwrap_or(0);
    let start_index = centered_start.min(entry_count.saturating_sub(visible_entry_count));
    CompletionPopupWindow {
        start_index,
        visible_entry_count,
    }
}

/// Format the picker query row with an optional right-aligned suffix.
fn format_picker_query_line(
    query_prefix: &str,
    visible_query: &str,
    query_suffix: &str,
    width: usize,
    boxed: bool,
) -> String {
    let left = format!("{query_prefix}{visible_query}");
    let suffix_width = query_suffix.chars().count();
    let left_width = left.chars().count();
    let body = if suffix_width > 0 && left_width + suffix_width < width {
        format!(
            "{left}{}{query_suffix}",
            " ".repeat(width - left_width - suffix_width)
        )
    } else {
        truncate_display_width(&left, width).to_string()
    };
    if boxed {
        format_popup_line(&body, width)
    } else {
        truncate_display_width(&body, width).to_string()
    }
}

/// Build a boxed shortcut-discovery popup, truncating to the visible terminal area.
fn sequence_discovery_popup_lines(
    popup: &SequenceDiscoveryPopup,
    max_width: usize,
    max_height: usize,
) -> Vec<String> {
    // The popup needs left/right borders plus at least one inner column, and it
    // also needs a top border, one body row, and a bottom border to stay legible.
    if max_width < POPUP_MIN_WIDTH || max_height < POPUP_MIN_HEIGHT {
        return Vec::new();
    }

    // The body lists only continuations because the typed prefix lives in the
    // top border title, which keeps the popup compact.
    let mut body_lines = Vec::new();
    body_lines.extend(
        popup
            .entries
            .iter()
            .map(|entry| format!(" {}{}{} ", entry.keys, POPUP_ENTRY_GAP, entry.action)),
    );
    let visible_body_height = body_lines
        .len()
        .min(max_height.saturating_sub(POPUP_BORDER_INSET));
    let inner_width = body_lines
        .iter()
        .take(visible_body_height)
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0)
        .max(popup.prefix.chars().count() + POPUP_TITLE_PADDING * 2)
        .min(max_width.saturating_sub(POPUP_BORDER_INSET));

    if inner_width == 0 {
        return Vec::new();
    }

    let mut lines = vec![popup_top_border(&popup.prefix, inner_width)];
    for line in body_lines.into_iter().take(visible_body_height) {
        let truncated = truncate_display_width(&line, inner_width);
        lines.push(format!(
            "{POPUP_VERTICAL}{truncated:<inner_width$}{POPUP_VERTICAL}"
        ));
    }
    lines.push(format!(
        "{POPUP_BOTTOM_LEFT}{}{POPUP_BOTTOM_RIGHT}",
        POPUP_HORIZONTAL.to_string().repeat(inner_width)
    ));
    lines
}

/// Build the borderless LSP progress overlay lines anchored above the bottom bars.
fn lsp_progress_overlay_lines(
    progress_lines: &[String],
    max_width: usize,
    max_height: usize,
    tab_width: usize,
) -> Vec<String> {
    if progress_lines.is_empty() || max_width == 0 || max_height == 0 {
        return Vec::new();
    }
    progress_lines
        .iter()
        .take(max_height)
        .map(|line| {
            let expanded = display_columns::expand_display_window(
                line,
                0,
                display_columns::line_display_width(line, tab_width),
                tab_width,
            );
            truncate_display_width(&expanded, max_width).to_string()
        })
        .collect()
}

/// Build the popup's titled top border using Unicode box-drawing characters.
fn popup_top_border(title: &str, inner_width: usize) -> String {
    let available_title_width = inner_width.saturating_sub(POPUP_TITLE_PADDING * 2);
    let visible_title = truncate_display_width(title, available_title_width);
    let title_width = visible_title.chars().count();
    let left_fill = POPUP_TITLE_PADDING;
    let right_fill = inner_width.saturating_sub(left_fill + title_width);
    format!(
        "{POPUP_TOP_LEFT}{}{visible_title}{}{POPUP_TOP_RIGHT}",
        POPUP_HORIZONTAL.to_string().repeat(left_fill),
        POPUP_HORIZONTAL.to_string().repeat(right_fill)
    )
}

/// Format one picker row and indicate whether it should use selected-row styling.
fn format_picker_entry(
    entry: &PickerPopupEntry,
    inner_width: usize,
    trim_label_from_start: bool,
    trim_search_preview_first: bool,
    tab_width: usize,
) -> PickerPopupLine {
    let active = if entry.primary_marker { '%' } else { ' ' };
    let modified = if entry.secondary_marker { '+' } else { ' ' };
    let sanitized_label = entry
        .label
        .chars()
        .map(sanitize_preview_render_char)
        .collect::<String>();
    let max_label_width = inner_width.saturating_sub(5);
    let text = if trim_label_from_start {
        if trim_search_preview_first {
            if let Some(parts) = &entry.search_result_parts {
                let sanitized_location = parts
                    .location_label
                    .chars()
                    .map(sanitize_preview_render_char)
                    .collect::<String>();
                let expanded_preview = display_columns::expand_display_window(
                    &parts.preview_label,
                    0,
                    display_columns::line_display_width(&parts.preview_label, tab_width),
                    tab_width,
                );
                let sanitized_preview = expanded_preview
                    .chars()
                    .map(sanitize_preview_render_char)
                    .collect::<String>();
                let label = format_search_result_label_for_width(
                    &sanitized_location,
                    &sanitized_preview,
                    max_label_width,
                );
                format_popup_line(&format!(" {active}{modified} {label} "), inner_width)
            } else {
                format_path_suffix_trimmed_entry_line(
                    active,
                    modified,
                    &sanitized_label,
                    max_label_width,
                    inner_width,
                )
            }
        } else {
            format_path_suffix_trimmed_entry_line(
                active,
                modified,
                &sanitized_label,
                max_label_width,
                inner_width,
            )
        }
    } else {
        format_popup_line(
            &format!(" {active}{modified} {sanitized_label} "),
            inner_width,
        )
    };
    PickerPopupLine {
        text,
        selected: entry.selected,
        active: entry.primary_marker,
    }
}

/// Format one picker row using path-suffix clipping and an ellipsis when clipping occurs.
fn format_path_suffix_trimmed_entry_line(
    active: char,
    modified: char,
    label: &str,
    max_label_width: usize,
    inner_width: usize,
) -> String {
    let (suffix, trimmed) = trim_path_suffix_for_width(label, max_label_width);
    if trimmed {
        return format_popup_line(&format!(" {active}{modified} …{suffix} "), inner_width);
    }
    format_popup_line(&format!(" {active}{modified} {suffix} "), inner_width)
}

/// Format one preview path row, preserving the file-name tail when clipping is needed.
fn format_preview_path_row(path_label: &str, inner_width: usize) -> String {
    if inner_width <= 2 {
        return format_popup_line("…", inner_width);
    }
    let (visible_suffix, trimmed) = trim_path_suffix_for_width(path_label, inner_width - 2);
    if trimmed {
        return format_popup_line(&format!(" …{visible_suffix} "), inner_width);
    }
    format_popup_line(&format!(" {visible_suffix} "), inner_width)
}

/// Return whether picker rows for `title` should clip from the start to keep path suffixes visible.
fn picker_title_uses_path_suffix_trim(title: &str) -> bool {
    matches!(
        title,
        "Files" | "Buffers" | "Search Results" | "References" | "Definitions"
    )
}

/// Format one completion row using the compact cursor-anchored popup style.
fn format_completion_entry(
    entry: &crate::completion::CompletionPopupEntry,
    detail_column: usize,
    inner_width: usize,
) -> CompletionPopupLine {
    CompletionPopupLine {
        text: format_popup_line(
            &completion_popup_entry_text(entry, detail_column),
            inner_width,
        ),
        selected: entry.selected,
    }
}

/// Return the inner popup width required to render `entry`.
fn completion_popup_entry_width(
    entry: &crate::completion::CompletionPopupEntry,
    detail_column: usize,
) -> usize {
    completion_popup_entry_text(entry, detail_column)
        .chars()
        .count()
}

/// Build the visible popup text for one completion entry.
fn completion_popup_entry_text(
    entry: &crate::completion::CompletionPopupEntry,
    detail_column: usize,
) -> String {
    if let Some(detail) = &entry.detail {
        return format!(" {:<detail_column$}  {} ", entry.label, detail);
    }
    format!(" {} ", entry.label)
}

/// Return the shared label width used to align popup details in one popup body.
fn completion_popup_detail_column(
    all_entries: &[crate::completion::CompletionPopupEntry],
) -> usize {
    all_entries
        .iter()
        .map(|entry| entry.label.chars().count())
        .max()
        .unwrap_or(0)
}

/// One compact row of packed command-completion entries.
struct CommandCompletionPackedRow {
    text: String,
    highlight_range: Option<(usize, usize)>,
}

/// Visible row window chosen for the current command-completion popup frame.
///
/// This window tracks which packed rows stay visible so long completion lists
/// can scroll without growing taller than the popup height limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CommandCompletionPopupWindow {
    start_row: usize,
    visible_row_count: usize,
}

/// Return the visible row window for the current command-completion selection.
fn command_completion_popup_window(
    row_count: usize,
    visible_row_capacity: usize,
    selected_row: Option<usize>,
) -> CommandCompletionPopupWindow {
    let visible_row_count = row_count.min(visible_row_capacity);
    let centered_start = selected_row
        .map(|row| row.saturating_sub(visible_row_count.saturating_sub(1) / 2))
        .unwrap_or(0);
    let start_row = centered_start.min(row_count.saturating_sub(visible_row_count));
    CommandCompletionPopupWindow {
        start_row,
        visible_row_count,
    }
}

/// Pack command-completion entries into aligned terminal-width rows.
fn command_completion_popup_rows(
    entries: &[crate::command_completion::CommandCompletionPopupEntry],
    row_width: usize,
    visible_row_capacity: usize,
) -> Vec<CommandCompletionPackedRow> {
    if entries.is_empty() || row_width == 0 || visible_row_capacity == 0 {
        return Vec::new();
    }

    let cell_width = command_completion_cell_width(entries, row_width);
    let column_span = cell_width + COMMAND_COMPLETION_POPUP_ENTRY_GAP.len();
    let column_count =
        ((row_width + COMMAND_COMPLETION_POPUP_ENTRY_GAP.len()) / column_span).max(1);
    let row_count = entries.len().div_ceil(column_count);
    let selected_row = entries
        .iter()
        .position(|entry| entry.selected)
        .map(|index| index / column_count);
    let window = command_completion_popup_window(row_count, visible_row_capacity, selected_row);
    let mut rows = Vec::with_capacity(window.visible_row_count);

    for row_index in window.start_row..window.start_row + window.visible_row_count {
        let start_index = row_index * column_count;
        let end_index = (start_index + column_count).min(entries.len());
        let row_entries = &entries[start_index..end_index];
        let mut text = String::new();
        let mut written_width = 0;
        let mut highlight_range = None;

        // Fixed-width cells keep the popup visually column-aligned while still
        // preserving the original candidate order left-to-right.
        for (index, entry) in row_entries.iter().enumerate() {
            if index > 0 {
                text.push_str(COMMAND_COMPLETION_POPUP_ENTRY_GAP);
                written_width += COMMAND_COMPLETION_POPUP_ENTRY_GAP.len();
            }
            let start = written_width;
            let cell = command_completion_entry_text(entry, cell_width);
            let cell_width = cell.chars().count();
            written_width += cell_width;
            if entry.selected {
                highlight_range = Some((start, start + cell_width));
            }
            text.push_str(&cell);
        }
        if written_width < row_width {
            text.push_str(&" ".repeat(row_width - written_width));
        }
        rows.push(CommandCompletionPackedRow {
            text,
            highlight_range,
        });
    }

    rows
}

/// Return the fixed cell width used for one borderless command-completion grid.
fn command_completion_cell_width(
    entries: &[crate::command_completion::CommandCompletionPopupEntry],
    row_width: usize,
) -> usize {
    entries
        .iter()
        .map(|entry| entry.label.chars().count())
        .max()
        .unwrap_or(1)
        .saturating_add(COMMAND_COMPLETION_POPUP_CELL_PADDING)
        .max(COMMAND_COMPLETION_POPUP_MIN_CELL_WIDTH.min(row_width))
        .min(row_width)
        .max(1)
}

/// Format one command-completion entry to fit within its fixed popup cell width.
fn command_completion_entry_text(
    entry: &crate::command_completion::CommandCompletionPopupEntry,
    cell_width: usize,
) -> String {
    if cell_width <= 2 {
        return format!(
            "{:<cell_width$}",
            truncate_display_width(&entry.label, cell_width)
        );
    }
    let label_width = cell_width.saturating_sub(2).max(1);
    let visible = truncate_display_width(&entry.label, label_width);
    format!(" {visible:<label_width$} ")
}

/// Build the separator line that visually splits the results from the query row.
fn popup_separator_line(inner_width: usize) -> String {
    format!(
        "{POPUP_LEFT_TEE}{}{POPUP_RIGHT_TEE}",
        POPUP_HORIZONTAL.to_string().repeat(inner_width)
    )
}

/// Wrap one popup body line with borders and right padding.
fn format_popup_line(content: &str, inner_width: usize) -> String {
    let truncated = truncate_display_width(content, inner_width);
    format!("{POPUP_VERTICAL}{truncated:<inner_width$}{POPUP_VERTICAL}")
}

/// Wrap generic text-popup lines into display-width chunks without allocating per character.
fn wrap_text_popup_lines<'a, I>(lines: I, max_chars: usize) -> Vec<TextPopupLine>
where
    I: IntoIterator<Item = TextPopupSourceLine<'a>>,
{
    if max_chars == 0 {
        return Vec::new();
    }
    let mut wrapped = Vec::new();
    for line in lines {
        // Preserve blank lines from the source popup so documentation spacing
        // survives wrapping and clipping unchanged.
        if line.text.is_empty() {
            wrapped.push(TextPopupLine {
                text: String::new(),
                source_line_index: Some(line.source_line_index),
                start_char: 0,
            });
            continue;
        }
        let char_count = line.text.chars().count();
        let mut start_char = 0;
        while start_char < char_count {
            // Record the starting character offset for each wrapped fragment so
            // render-time highlighting can map back into the original line.
            wrapped.push(TextPopupLine {
                text: slice_display_width(line.text, start_char, max_chars).to_string(),
                source_line_index: Some(line.source_line_index),
                start_char,
            });
            start_char = start_char.saturating_add(max_chars);
        }
    }
    wrapped
}

/// Return the capped number of generic text-popup body lines that fit in `available_rows`.
fn text_popup_line_capacity(available_rows: usize) -> usize {
    if available_rows < POPUP_MIN_HEIGHT {
        return 0;
    }
    available_rows
        .saturating_sub(POPUP_BORDER_INSET)
        .min(TEXT_POPUP_MAX_HEIGHT.saturating_sub(POPUP_BORDER_INSET))
}

/// Return the total boxed height for a generic text-popup body of `line_count` rows.
fn text_popup_box_height(line_count: usize) -> usize {
    line_count + POPUP_BORDER_INSET
}

/// Truncate a string to at most `max_chars` Unicode scalar values without allocating.
fn truncate_display_width(input: &str, max_chars: usize) -> &str {
    if input.chars().count() <= max_chars {
        return input;
    }

    let end = input
        .char_indices()
        .nth(max_chars)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(input.len());
    &input[..end]
}

/// Keep only the last `max_chars` Unicode scalar values without allocating.
fn truncate_right_display_width(input: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    if input.chars().count() <= max_chars {
        return input;
    }

    let start = input
        .char_indices()
        .nth_back(max_chars - 1)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(0);
    &input[start..]
}

/// Return the right-most visible path suffix and whether left-side characters were trimmed.
fn trim_path_suffix_for_width(input: &str, max_chars: usize) -> (&str, bool) {
    if max_chars == 0 {
        return ("", true);
    }
    if max_chars == 1 {
        return ("", true);
    }
    if input.chars().count() <= max_chars {
        return (input, false);
    }
    (truncate_right_display_width(input, max_chars - 1), true)
}

/// Return the `max_chars`-wide visible window of `input` starting at `start_char`.
fn slice_display_width(input: &str, start_char: usize, max_chars: usize) -> &str {
    let start = input
        .char_indices()
        .nth(start_char)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(input.len());
    let end = input[start..]
        .char_indices()
        .nth(max_chars)
        .map(|(byte_idx, _)| start + byte_idx)
        .unwrap_or(input.len());
    &input[start..end]
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::command_completion::{CommandCompletionPopup, CommandCompletionPopupEntry};
    use crate::completion::{CompletionPopup, CompletionPopupEntry};
    use crate::dialogs::{HoverPopup, PickerPopup, PickerPreviewPopup};
    use crate::lsp::{LspDiagnostic, LspDiagnosticSeverity};
    use crate::mode::Mode;
    use crate::text_buffer::TextBuffer;
    use std::path::PathBuf;
    use termion::event::Key;
    use test_utils::{CurrentDirectoryGuard, EnvVarGuard, TempTree, lock_process_environment};

    /// Build one editor with many named buffers for picker-layout tests.
    fn create_buffer_switch_test_editor(
        buffer_count: usize,
        terminal_height: usize,
    ) -> EditorState {
        let mut editor = EditorState::new(terminal_height);
        editor.set_startup_path("/tmp/buffer_00.rs");
        for index in 1..buffer_count {
            editor
                .open_buffer(format!("/tmp/buffer_{index:02}.rs"))
                .expect("open named buffer");
        }
        editor
    }

    /// Build one compact completion popup for render-layout tests.
    fn create_completion_popup(labels: &[&str], selected_index: Option<usize>) -> CompletionPopup {
        CompletionPopup {
            anchor_char_idx: 0,
            entries: labels
                .iter()
                .enumerate()
                .map(|(index, label)| CompletionPopupEntry {
                    label: (*label).to_string(),
                    detail: None,
                    selected: selected_index == Some(index),
                })
                .collect(),
        }
    }

    /// Build one command-completion popup for render-layout tests.
    fn create_command_completion_popup(
        labels: &[&str],
        selected_index: Option<usize>,
    ) -> CommandCompletionPopup {
        CommandCompletionPopup {
            entries: labels
                .iter()
                .enumerate()
                .map(|(index, label)| CommandCompletionPopupEntry {
                    label: label.to_string(),
                    selected: selected_index == Some(index),
                })
                .collect(),
        }
    }

    /// Apply one single-line diagnostic to `editor` for render tests.
    fn apply_render_test_diagnostic(
        editor: &mut EditorState,
        path: &str,
        start: usize,
        end: usize,
    ) {
        apply_render_test_diagnostics(
            editor,
            path,
            vec![(
                0,
                start,
                end,
                LspDiagnosticSeverity::Error,
                "render diagnostic",
            )],
        );
    }

    /// Apply the supplied diagnostics to `editor` for render tests.
    fn apply_render_test_diagnostics(
        editor: &mut EditorState,
        path: &str,
        diagnostics: Vec<(usize, usize, usize, LspDiagnosticSeverity, &str)>,
    ) {
        editor.set_startup_path(path);
        editor.apply_lsp_file_diagnostics(LspFileDiagnostics::new(
            PathBuf::from(path),
            Some(0),
            diagnostics
                .into_iter()
                .map(|(line, start, end, severity, message)| LspDiagnostic {
                    range: crate::lsp::protocol::LspRange {
                        start: crate::lsp::protocol::LspPosition {
                            line,
                            character: start,
                        },
                        end: crate::lsp::protocol::LspPosition {
                            line,
                            character: end,
                        },
                    },
                    severity,
                    message: message.to_string(),
                    source: None,
                    code: None,
                })
                .collect(),
        ));
    }

    /// Render the content of one row with the editor's current diagnostics.
    fn rendered_row(editor: &EditorState, row: &ScreenRow, content_width: usize) -> String {
        render_row_content(editor, editor.active_file_diagnostics(), row, content_width)
            .into_owned()
    }

    /// Strip ANSI control sequences so assertions can inspect visible text only.
    fn strip_terminal_escapes(input: &str) -> String {
        let mut stripped = String::new();
        let mut chars = input.chars();
        while let Some(ch) = chars.next() {
            if ch != '\u{1b}' {
                stripped.push(ch);
                continue;
            }
            match chars.next() {
                Some('[') => {
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    for next in chars.by_ref() {
                        if next == '\u{7}' {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        stripped
    }

    #[test]
    fn test_terminal_size_clamps_zero() {
        assert_eq!(
            TerminalSize::from_termion((0, 0)),
            TerminalSize {
                width: 1,
                height: 4
            }
        );
    }

    #[test]
    fn test_terminal_size_preserves_valid_dimensions() {
        assert_eq!(
            TerminalSize::from_termion((120, 40)),
            TerminalSize {
                width: 120,
                height: 40
            }
        );
    }

    #[test]
    fn test_terminal_size_clamps_small_height() {
        assert_eq!(
            TerminalSize::from_termion((80, 1)),
            TerminalSize {
                width: 80,
                height: 4
            }
        );
    }

    #[test]
    fn test_path_with_home_prefix_replaces_home_directory_with_tilde() {
        let lock = lock_process_environment();
        let tree = TempTree::new().expect("create temp tree");
        let home = tree.path().join("home");
        std::fs::create_dir_all(home.join("workspace")).expect("create workspace path");
        let _home_guard = EnvVarGuard::set(&lock, "HOME", home.clone().into_os_string());

        // Home paths should collapse to `~` while preserving relative suffixes.
        assert_eq!(path_with_home_prefix(&home), "~");
        assert_eq!(
            path_with_home_prefix(&home.join("workspace")),
            "~/workspace"
        );
    }

    #[test]
    fn test_terminal_window_title_uses_buffer_name_and_tilde_cwd() {
        let lock = lock_process_environment();
        let tree = TempTree::new().expect("create temp tree");
        let home = tree.path().join("home");
        let project = home.join("project");
        std::fs::create_dir_all(&project).expect("create project path");
        let _home_guard = EnvVarGuard::set(&lock, "HOME", home.into_os_string());
        let _cwd_guard = CurrentDirectoryGuard::change_to(&project);
        let mut editor = EditorState::new(24);
        editor.set_startup_path("src/main.rs");

        // Title format should match the agreed `<buffer> (<cwd>) - ordex` shape.
        assert_eq!(
            terminal_window_title(&editor),
            "main.rs (~/project) - ordex".to_string()
        );
    }

    #[test]
    fn test_terminal_window_title_includes_modified_marker_for_dirty_buffer() {
        let lock = lock_process_environment();
        let tree = TempTree::new().expect("create temp tree");
        let home = tree.path().join("home");
        let project = home.join("project");
        std::fs::create_dir_all(&project).expect("create project path");
        let _home_guard = EnvVarGuard::set(&lock, "HOME", home.into_os_string());
        let _cwd_guard = CurrentDirectoryGuard::change_to(&project);
        let mut editor = EditorState::new(24);
        editor.set_startup_path("src/main.rs");
        editor.buffer_mut().insert(0, "dirty");

        // Title should include + after filename for modified buffers.
        assert_eq!(
            terminal_window_title(&editor),
            "main.rs + (~/project) - ordex".to_string()
        );
    }

    #[test]
    fn test_terminal_window_title_uses_no_name_for_unnamed_buffer() {
        let lock = lock_process_environment();
        let tree = TempTree::new().expect("create temp tree");
        let home = tree.path().join("home");
        let project = home.join("project");
        std::fs::create_dir_all(&project).expect("create project path");
        let _home_guard = EnvVarGuard::set(&lock, "HOME", home.into_os_string());
        let _cwd_guard = CurrentDirectoryGuard::change_to(&project);
        let editor = EditorState::new(24);

        // Unnamed buffers should keep the standard `[No Name]` label in the title.
        assert_eq!(
            terminal_window_title(&editor),
            "[No Name] (~/project) - ordex".to_string()
        );
    }

    #[test]
    fn test_terminal_window_title_includes_modified_marker_for_unnamed_dirty_buffer() {
        let lock = lock_process_environment();
        let tree = TempTree::new().expect("create temp tree");
        let home = tree.path().join("home");
        let project = home.join("project");
        std::fs::create_dir_all(&project).expect("create project path");
        let _home_guard = EnvVarGuard::set(&lock, "HOME", home.into_os_string());
        let _cwd_guard = CurrentDirectoryGuard::change_to(&project);
        let mut editor = EditorState::new(24);
        editor.buffer_mut().insert(0, "dirty");

        // Unnamed dirty buffers should include + after [No Name].
        assert_eq!(
            terminal_window_title(&editor),
            "[No Name] + (~/project) - ordex".to_string()
        );
    }

    #[test]
    fn test_terminal_window_title_shows_modified_marker_for_read_only_file() {
        let lock = lock_process_environment();
        let tree = TempTree::new().expect("create temp tree");
        let home = tree.path().join("home");
        let project = home.join("project");
        std::fs::create_dir_all(&project).expect("create project path");
        let _home_guard = EnvVarGuard::set(&lock, "HOME", home.into_os_string());
        let _cwd_guard = CurrentDirectoryGuard::change_to(&project);
        let mut editor = EditorState::new(24);
        editor.set_startup_path("src/readme.txt");
        editor.buffer_mut().insert(0, "edit");

        // Modified read-only file should still show + marker.
        assert_eq!(
            terminal_window_title(&editor),
            "readme.txt + (~/project) - ordex".to_string()
        );
    }

    #[test]
    fn test_render_decision_full_for_sequence_popup_change() {
        let mut before = EditorState::new(24);
        before.set_startup_path("a.txt");
        let mut after = EditorState::new(24);
        after.set_startup_path("a.txt");
        after.set_mode(Mode::Normal);
        after.handle_key(termion::event::Key::Char('g'));

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_render_decision_message_only_for_quit_prompt_change() {
        let mut before = EditorState::new(24);
        before.buffer_mut().insert(0, "x");
        before.set_startup_path("a.txt");
        let mut after = EditorState::new(24);
        after.buffer_mut().insert(0, "x");
        after.set_startup_path("a.txt");
        after.set_mode(Mode::command_with_text("q"));
        after.handle_key(termion::event::Key::Char('\n'));

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::MessageOnly);
    }

    #[test]
    fn test_render_decision_none_for_noop_gg_when_already_at_top() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("hello");
        before.set_startup_path("a.txt");
        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("hello");
        after.set_startup_path("a.txt");
        after.handle_key(termion::event::Key::Char('g'));
        after.handle_key(termion::event::Key::Char('g'));

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::None);
    }

    #[test]
    fn test_render_decision_full_when_read_only_indicator_changes() {
        let file = test_utils::TempFile::with_suffix(".txt").expect("create temp file");
        std::fs::write(file.path(), "hello").expect("seed temp file");

        let mut before = EditorState::new(24);
        before.set_startup_path(file.path());

        let mut permissions = std::fs::metadata(file.path())
            .expect("stat temp file")
            .permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(file.path(), permissions).expect("mark temp file read-only");

        let mut after = EditorState::new(24);
        after.set_startup_path(file.path());

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_render_decision_cursor_only_when_cursor_moves_on_same_line() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("ab");
        before.set_startup_path("a.txt");
        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("ab");
        after.set_startup_path("a.txt");
        after.handle_key(termion::event::Key::Char('l'));

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::CursorOnly);
    }

    #[test]
    /// Verify marker-setting toggles force a full redraw decision.
    fn test_render_decision_full_when_visible_whitespace_setting_changes() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("a\tb");
        before.set_startup_path("a.txt");

        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("a\tb");
        after.set_startup_path("a.txt");
        after.apply_config(&crate::config::ConfigSettings {
            visible_whitespace: Some(crate::visible_whitespace::VisibleWhitespace {
                tab: true,
                ..crate::visible_whitespace::VisibleWhitespace::none()
            }),
            ..crate::config::ConfigSettings::default()
        });

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_render_decision_full_when_long_line_column_setting_changes() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("abcd");
        before.set_startup_path("a.txt");

        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("abcd");
        after.set_startup_path("a.txt");
        after.apply_config(&crate::config::ConfigSettings {
            long_line_column: Some(80),
            ..crate::config::ConfigSettings::default()
        });

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    /// Verify row content shows configured whitespace markers.
    fn test_build_screen_rows_with_visible_whitespace_markers() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("a\tb\u{00A0}c  ");
        editor.apply_config(&crate::config::ConfigSettings {
            visible_whitespace: Some(crate::visible_whitespace::VisibleWhitespace::all()),
            ..crate::config::ConfigSettings::default()
        });

        let rows = build_screen_rows(&editor, 1, 32);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].content, "a▸      b⍽c··");
    }

    #[test]
    fn test_render_decision_full_when_same_line_motion_must_clear_message_row() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("ab");
        before.set_startup_path("a.txt");
        before.show_status_message("Resolving definition...");
        before.finish_message_render();

        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("ab");
        after.set_startup_path("a.txt");
        after.show_status_message("Resolving definition...");
        after.finish_message_render();
        after.handle_key(termion::event::Key::Char('l'));

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    /// Clearing a rendered status overlay should force a full redraw.
    fn test_render_decision_full_when_clearing_status_overlay() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("ab");
        before.set_startup_path("a.txt");
        before.show_status_message("Invalid regex:\nregex parse error:");
        before.finish_full_render();

        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("ab");
        after.set_startup_path("a.txt");
        after.show_status_message("Invalid regex:\nregex parse error:");
        after.finish_full_render();
        // Any follow-up key should dismiss the stale overlay and therefore force
        // the renderer down the full-frame path that repaints buffer content.
        after.handle_key(termion::event::Key::Char('l'));

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    /// Verify that stable vertical motion uses the targeted gutter redraw path.
    #[test]
    fn test_render_decision_vertical_cursor_when_cursor_moves_lines_without_other_changes() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("a\nb");
        before.set_startup_path("a.txt");
        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("a\nb");
        after.set_startup_path("a.txt");

        // A plain `j` motion changes the active line but not the viewport.
        after.handle_key(termion::event::Key::Char('j'));

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::VerticalCursor);
    }

    /// Verify that relative line numbers still force a full redraw on vertical motion.
    #[test]
    fn test_render_decision_full_when_vertical_cursor_move_updates_relative_numbers() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("a\nb");
        before.set_startup_path("a.txt");
        before.apply_config(&crate::config::ConfigSettings {
            relative_line_numbers: Some(true),
            ..crate::config::ConfigSettings::default()
        });

        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("a\nb");
        after.set_startup_path("a.txt");
        after.apply_config(&crate::config::ConfigSettings {
            relative_line_numbers: Some(true),
            ..crate::config::ConfigSettings::default()
        });

        // Relative numbering changes every visible gutter when the cursor line moves.
        after.handle_key(termion::event::Key::Char('j'));

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_render_decision_full_when_visual_cursor_moves_on_same_line() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("ab");
        before.set_startup_path("a.txt");
        before.handle_key(termion::event::Key::Char('v'));

        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("ab");
        after.set_startup_path("a.txt");
        after.handle_key(termion::event::Key::Char('v'));
        after.handle_key(termion::event::Key::Char('l'));

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_render_decision_full_when_statusline_diagnostic_counts_change() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("first\nsecond");
        before.set_startup_path("/tmp/status_counts.rs");

        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("first\nsecond");
        after.set_startup_path("/tmp/status_counts.rs");
        apply_render_test_diagnostics(
            &mut after,
            "/tmp/status_counts.rs",
            vec![(1, 0, 6, LspDiagnosticSeverity::Warning, "warning")],
        );

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_render_decision_full_when_same_line_motion_clears_pending_prefix() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("abca");
        before.set_startup_path("a.txt");
        before.handle_key(termion::event::Key::Char('f'));

        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("abca");
        after.set_startup_path("a.txt");
        after.handle_key(termion::event::Key::Char('f'));
        after.handle_key(termion::event::Key::Char('a'));

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_buffer_switch_popup_cursor_stays_after_current_query_character() {
        let popup = PickerPopup {
            title: "Buffers".to_string(),
            query_label: " Filter: ".to_string(),
            query_suffix: String::new(),
            empty_message: "No matching buffers".to_string(),
            query: "alpha".to_string(),
            cursor_column: 5,
            entries: Vec::new(),
            preview: None,
        };

        let rendered = layout_picker_popup(
            &popup,
            TerminalSize {
                width: 100,
                height: 30,
            },
            8,
        );

        let query_row = &rendered.lines[rendered.lines.len() - 2].text;
        let expected_prefix = format!("{POPUP_VERTICAL} Filter: alpha");
        assert!(query_row.starts_with(&expected_prefix));
        assert_eq!(rendered.cursor_x, 24);
        assert_eq!(rendered.cursor_y, 23);
    }

    #[test]
    fn test_buffer_switch_popup_cursor_uses_query_row_on_small_terminal() {
        let popup = PickerPopup {
            title: "Buffers".to_string(),
            query_label: " Filter: ".to_string(),
            query_suffix: String::new(),
            empty_message: "No matching buffers".to_string(),
            query: "abc".to_string(),
            cursor_column: 3,
            entries: vec![PickerPopupEntry {
                label: "src/main.rs".to_string(),
                search_result_parts: None,
                selected: true,
                primary_marker: false,
                secondary_marker: false,
            }],
            preview: None,
        };

        let rendered = layout_picker_popup(
            &popup,
            TerminalSize {
                width: 30,
                height: 7,
            },
            8,
        );

        assert_eq!(rendered.lines.len(), 2);
        assert_eq!(rendered.lines[1].text, "│ Filter: abc        │");
        assert_eq!(rendered.cursor_x, 18);
        assert_eq!(rendered.cursor_y, 4);
    }

    #[test]
    fn test_picker_query_suffix_renders_on_right_side_of_query_row() {
        let popup = PickerPopup {
            title: "Files".to_string(),
            query_label: " Open: ".to_string(),
            query_suffix: "⠋".to_string(),
            empty_message: "No matching files".to_string(),
            query: "abc".to_string(),
            cursor_column: 3,
            entries: Vec::new(),
            preview: None,
        };

        let rendered = layout_picker_popup(
            &popup,
            TerminalSize {
                width: 30,
                height: 7,
            },
            8,
        );

        assert_eq!(rendered.lines[1].text, "│ Open: abc         ⠋│");
    }

    #[test]
    fn test_picker_preview_uses_split_layout_on_wide_terminal() {
        let popup = PickerPopup {
            title: "Files".to_string(),
            query_label: " Open: ".to_string(),
            query_suffix: String::new(),
            empty_message: "No matching files".to_string(),
            query: "main".to_string(),
            cursor_column: 4,
            entries: vec![PickerPopupEntry {
                label: "src/main.rs".to_string(),
                search_result_parts: None,
                selected: true,
                primary_marker: false,
                secondary_marker: false,
            }],
            preview: Some(PickerPreviewPopup::loading("src/main.rs".to_string())),
        };

        let rendered = layout_picker_overlay(
            &popup,
            TerminalSize {
                width: 120,
                height: 40,
            },
            8,
        );

        let preview = rendered.preview.expect("preview should be visible");
        let picker_width = rendered.picker.layout.width as isize;
        let preview_width = preview.layout.width as isize;
        assert!((picker_width - preview_width).abs() <= 1);
    }

    #[test]
    fn test_picker_preview_falls_back_on_narrow_terminal() {
        let popup = PickerPopup {
            title: "Files".to_string(),
            query_label: " Open: ".to_string(),
            query_suffix: String::new(),
            empty_message: "No matching files".to_string(),
            query: "main".to_string(),
            cursor_column: 4,
            entries: vec![PickerPopupEntry {
                label: "src/main.rs".to_string(),
                search_result_parts: None,
                selected: true,
                primary_marker: false,
                secondary_marker: false,
            }],
            preview: Some(PickerPreviewPopup::loading("src/main.rs".to_string())),
        };

        let rendered = layout_picker_overlay(
            &popup,
            TerminalSize {
                width: 50,
                height: 20,
            },
            8,
        );

        assert!(rendered.preview.is_none());
    }

    #[test]
    fn test_picker_preview_keeps_highlighted_line_visible_in_short_pane() {
        let preview = PickerPreviewPopup::ready(
            "src/main.rs".to_string(),
            (30..70)
                .map(|line_number| crate::dialogs::PickerPreviewLine {
                    line_number,
                    text: format!("line {line_number}"),
                    spans: Vec::new(),
                    highlighted: line_number == 50,
                })
                .collect(),
        );

        let rendered = build_picker_preview_layout(&preview, 40, 10, 1, CONTENT_START_ROW);
        let visible_line_numbers = rendered
            .lines
            .iter()
            .filter_map(|line| match line {
                PickerPreviewLayoutLine::Source(line) => Some(line.line_number),
                PickerPreviewLayoutLine::Plain(_) => None,
            })
            .collect::<Vec<_>>();

        assert!(visible_line_numbers.contains(&50));
    }

    /// Verify that an empty preview renders as a plain rectangle with no title,
    /// path row, separator, or status message.
    #[test]
    fn test_picker_preview_empty_popup_renders_plain_rectangle() {
        let preview = PickerPreviewPopup::empty();
        let rendered = build_picker_preview_layout(&preview, 30, 10, 1, CONTENT_START_ROW);

        assert_eq!(rendered.layout.width, 30);
        assert_eq!(rendered.layout.height, 10);
        // Top border plus bottom border plus 8 interior rows.
        assert_eq!(rendered.lines.len(), 10);
        // No source lines should appear in an empty preview.
        assert!(
            rendered
                .lines
                .iter()
                .all(|line| matches!(line, PickerPreviewLayoutLine::Plain(_)))
        );
        // The top border should have no title text.
        let top_border = match &rendered.lines[0] {
            PickerPreviewLayoutLine::Plain(text) => text,
            _ => unreachable!(),
        };
        assert!(!top_border.contains("Preview"));
        // No interior row should contain "No preview available".
        for line in &rendered.lines {
            if let PickerPreviewLayoutLine::Plain(text) = line {
                assert!(!text.contains("No preview available"));
            }
        }
    }

    #[test]
    /// Preview source rows should not emit carriage returns that can move the cursor.
    fn test_picker_preview_render_sanitizes_carriage_return_control_char() {
        let popup = PickerPopup {
            title: "Search Results".to_string(),
            query_label: " Filter: ".to_string(),
            query_suffix: String::new(),
            empty_message: "No matching results".to_string(),
            query: "_mm256".to_string(),
            cursor_column: 6,
            entries: vec![PickerPopupEntry {
                label: "tests/preview.h:1:1: value".to_string(),
                search_result_parts: None,
                selected: true,
                primary_marker: false,
                secondary_marker: false,
            }],
            preview: Some(PickerPreviewPopup::ready(
                "tests/preview.h".to_string(),
                vec![crate::dialogs::PickerPreviewLine {
                    line_number: 1,
                    text: "value\\\rcontinued".to_string(),
                    spans: Vec::new(),
                    highlighted: true,
                }],
            )),
        };
        let mut editor = EditorState::new(24);
        editor.set_startup_path("tests/preview.h");
        let mut batch = tui::TerminalBatch::new();

        render_picker_popup(
            &mut batch,
            &popup,
            &editor,
            TerminalSize {
                width: 120,
                height: 20,
            },
        );

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        let visible = strip_terminal_escapes(output);
        assert!(!output.contains('\r'));
        assert!(visible.contains("value\\ continued"));
    }

    #[test]
    /// Preview source rows should not emit tabs that can shift later border cells.
    fn test_picker_preview_render_sanitizes_tab_control_char() {
        let popup = PickerPopup {
            title: "Search Results".to_string(),
            query_label: " Filter: ".to_string(),
            query_suffix: String::new(),
            empty_message: "No matching results".to_string(),
            query: "_mm256".to_string(),
            cursor_column: 6,
            entries: vec![PickerPopupEntry {
                label: "tests/preview.h:1:1: value".to_string(),
                search_result_parts: None,
                selected: true,
                primary_marker: false,
                secondary_marker: false,
            }],
            preview: Some(PickerPreviewPopup::ready(
                "tests/preview.h".to_string(),
                vec![crate::dialogs::PickerPreviewLine {
                    line_number: 1,
                    text: "value\\\tcontinued".to_string(),
                    spans: Vec::new(),
                    highlighted: true,
                }],
            )),
        };
        let mut editor = EditorState::new(24);
        editor.set_startup_path("tests/preview.h");
        let mut batch = tui::TerminalBatch::new();

        render_picker_popup(
            &mut batch,
            &popup,
            &editor,
            TerminalSize {
                width: 120,
                height: 20,
            },
        );

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        let visible = strip_terminal_escapes(output);
        assert!(!output.contains('\t'));
        assert!(visible.contains("value\\  continued"));
    }

    #[test]
    /// Search-result rows should not emit carriage returns that can overwrite borders.
    fn test_picker_entry_render_sanitizes_carriage_return_control_char() {
        let popup = PickerPopup {
            title: "Search Results".to_string(),
            query_label: " Filter: ".to_string(),
            query_suffix: String::new(),
            empty_message: "No matching results".to_string(),
            query: "_mm256".to_string(),
            cursor_column: 6,
            entries: vec![PickerPopupEntry {
                label: "tests/preview.h:1:1: value\\\rcontinued".to_string(),
                search_result_parts: None,
                selected: true,
                primary_marker: false,
                secondary_marker: false,
            }],
            preview: None,
        };
        let mut editor = EditorState::new(24);
        editor.set_startup_path("tests/preview.h");
        let mut batch = tui::TerminalBatch::new();

        render_picker_popup(
            &mut batch,
            &popup,
            &editor,
            TerminalSize {
                width: 80,
                height: 20,
            },
        );

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        let visible = strip_terminal_escapes(output);
        assert!(!output.contains('\r'));
        assert!(visible.contains("value\\ continued"));
    }

    #[test]
    fn test_buffer_switch_popup_formats_active_entry_with_marker() {
        let line = format_picker_entry(
            &PickerPopupEntry {
                label: "src/main.rs".to_string(),
                search_result_parts: None,
                selected: false,
                primary_marker: true,
                secondary_marker: false,
            },
            24,
            false,
            false,
            8,
        );

        assert!(line.text.contains("%  src/main.rs"));
        assert!(line.active);
        assert!(!line.selected);
    }

    #[test]
    fn test_file_picker_entry_trims_from_start_with_ellipsis() {
        let line = format_picker_entry(
            &PickerPopupEntry {
                label: "very/long/path/to/some/file_name.rs".to_string(),
                search_result_parts: None,
                selected: false,
                primary_marker: false,
                secondary_marker: false,
            },
            26,
            true,
            false,
            8,
        );

        assert!(line.text.contains("…"));
        assert!(line.text.contains("file_name.rs"));
        assert!(!line.text.contains("very/long/path/to/some"));
    }

    #[test]
    fn test_preview_path_row_trims_from_start_with_ellipsis() {
        let row = format_preview_path_row("very/long/path/to/some/file_name.rs", 20);

        assert!(row.contains("…"));
        assert!(row.contains("file_name.rs"));
        assert!(!row.contains("very/long/path/to/some"));
    }

    #[test]
    fn test_references_picker_title_uses_path_suffix_trim() {
        assert!(picker_title_uses_path_suffix_trim("References"));
        assert!(picker_title_uses_path_suffix_trim("Definitions"));
        assert!(picker_title_uses_path_suffix_trim("Search Results"));
        assert!(picker_title_uses_path_suffix_trim("Buffers"));
        assert!(picker_title_uses_path_suffix_trim("Files"));
    }

    #[test]
    fn test_non_path_picker_title_does_not_use_path_suffix_trim() {
        assert!(!picker_title_uses_path_suffix_trim("Code Actions"));
        assert!(!picker_title_uses_path_suffix_trim("Diagnostics"));
    }

    #[test]
    /// Top-right overlays should keep the buffer background and right edge alignment.
    fn test_render_top_right_overlays_right_align_with_buffer_background() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("let broken = value;");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        apply_render_test_diagnostics(
            &mut editor,
            "/tmp/overlay_diag.rs",
            vec![(0, 0, 10, LspDiagnosticSeverity::Error, "warning")],
        );
        let size = TerminalSize {
            width: 30,
            height: 24,
        };
        let layout = RenderLayout::from_size(size, editor.render_buffer_line_count());
        let mut batch = tui::TerminalBatch::new();
        let background = termion::color::AnsiValue(
            editor
                .theme()
                .background_style()
                .bg
                .expect("background style should set a background")
                .ansi256_index(),
        )
        .bg_string();

        render_top_right_overlays(&mut batch, &editor, size, layout);

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        assert!(output.contains(&format!("{}", termion::cursor::Goto(24, CONTENT_START_ROW))));
        assert!(output.contains(&background));
        assert!(output.contains("warning"));
    }

    #[test]
    /// Multi-line top-right overlays should share the viewport's right edge.
    fn test_render_top_right_overlays_align_to_viewport_right_edge() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("cannot find value `garbage` in this scope");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        apply_render_test_diagnostics(
            &mut editor,
            "/tmp/overlay_align_diag.rs",
            vec![(
                0,
                0,
                26,
                LspDiagnosticSeverity::Error,
                "cannot find value `garbage` in this scope\nnot found in this scope",
            )],
        );
        let size = TerminalSize {
            width: 80,
            height: 24,
        };
        let layout = RenderLayout::from_size(size, editor.render_buffer_line_count());
        let expected_x = (1 + layout.gutter_total_width + layout.content_width
            - "not found in this scope".chars().count()) as u16;
        let mut batch = tui::TerminalBatch::new();

        render_top_right_overlays(&mut batch, &editor, size, layout);

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        assert!(output.contains(&format!(
            "{}",
            termion::cursor::Goto(expected_x, CONTENT_START_ROW + 1)
        )));
        assert!(output.contains("not found in this scope"));
    }

    #[test]
    /// Status overlays should stack above cursor diagnostics with a separator line.
    fn test_render_top_right_overlays_stack_status_above_diagnostic() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("let broken = value;");
        editor.show_status_message("Invalid regex:\nregex parse error:");
        apply_render_test_diagnostics(
            &mut editor,
            "/tmp/stacked_overlay_diag.rs",
            vec![(0, 0, 10, LspDiagnosticSeverity::Error, "diagnostic")],
        );
        let size = TerminalSize {
            width: 40,
            height: 24,
        };
        let layout = RenderLayout::from_size(size, editor.render_buffer_line_count());
        let overlay_right_edge = 1 + layout.gutter_total_width + layout.content_width;
        let separator = "—".repeat("regex parse error:".chars().count());
        let separator_x = (overlay_right_edge - separator.chars().count()) as u16;
        let diagnostic_x = (overlay_right_edge - "diagnostic".chars().count()) as u16;
        let mut batch = tui::TerminalBatch::new();

        render_top_right_overlays(&mut batch, &editor, size, layout);

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        // The separator consumes one row, so the diagnostic block starts after
        // the two-line status overlay plus that extra divider line.
        assert!(output.contains("Invalid regex:"));
        assert!(output.contains("regex parse error:"));
        assert!(output.contains(&separator));
        assert!(output.contains(&format!(
            "{}",
            termion::cursor::Goto(separator_x, CONTENT_START_ROW + 2)
        )));
        assert!(output.contains(&format!(
            "{}",
            termion::cursor::Goto(diagnostic_x, CONTENT_START_ROW + 3)
        )));
        assert!(output.contains("diagnostic"));
    }

    #[test]
    fn test_format_status_bar_position_uses_one_based_line_total_and_column() {
        assert_eq!(format_status_bar_position(0, 1, 0), "1/1:1 ");
        assert_eq!(format_status_bar_position(2, 3, 4), "3/3:5 ");
        assert_eq!(format_status_bar_position(99, 1000, 8), "100/1000:9 ");
    }

    #[test]
    fn test_render_status_line_shows_error_and_warning_counts() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("first\nsecond\nthird");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        apply_render_test_diagnostics(
            &mut editor,
            "/tmp/status_diag.rs",
            vec![
                (0, 0, 5, LspDiagnosticSeverity::Error, "error"),
                (1, 0, 6, LspDiagnosticSeverity::Warning, "warning"),
                (2, 0, 5, LspDiagnosticSeverity::Hint, "hint"),
            ],
        );
        let mut batch = tui::TerminalBatch::new();
        let error_color = termion::color::AnsiValue(
            editor
                .theme()
                .diagnostic_accent_style(LspDiagnosticSeverity::Error)
                .fg
                .expect("error accent should set a foreground")
                .ansi256_index(),
        )
        .fg_string();
        let warning_color = termion::color::AnsiValue(
            editor
                .theme()
                .diagnostic_accent_style(LspDiagnosticSeverity::Warning)
                .fg
                .expect("warning accent should set a foreground")
                .ansi256_index(),
        )
        .fg_string();

        render_status_line(
            &mut batch,
            &editor,
            TerminalSize {
                width: 80,
                height: 24,
            },
        );

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        let visible = strip_terminal_escapes(output);
        assert!(visible.contains("NORMAL"));
        assert!(visible.contains("status_diag.rs"));
        assert!(visible.contains("status_diag.rs ● 1 ● 1"));
        assert!(visible.contains("1/3:1 "));
        assert!(output.contains(&error_color));
        assert!(output.contains(&warning_color));
    }

    #[test]
    fn test_render_status_line_shows_colored_read_only_indicator() {
        let file = test_utils::TempFile::with_suffix(".rs").expect("create temp file");
        std::fs::write(file.path(), "first\nsecond\nthird").expect("seed temp file");
        let mut permissions = std::fs::metadata(file.path())
            .expect("stat temp file")
            .permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(file.path(), permissions).expect("mark temp file read-only");

        let mut editor = EditorState::new(24);
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.load_file(file.path()).expect("load temp file");
        let mut batch = tui::TerminalBatch::new();
        let readonly_color = termion::color::AnsiValue(
            editor
                .theme()
                .statusline_readonly_style()
                .fg
                .expect("read-only marker should set a foreground")
                .ansi256_index(),
        )
        .fg_string();

        render_status_line(
            &mut batch,
            &editor,
            TerminalSize {
                width: 120,
                height: 24,
            },
        );

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        let visible = strip_terminal_escapes(output);
        assert!(visible.contains(&format!(
            "{} 🔒",
            file.path().file_name().unwrap().to_str().unwrap()
        )));
        assert!(output.contains(&readonly_color));
    }

    #[test]
    fn test_write_message_line_highlights_swap_prompt() {
        let mut editor = EditorState::new(24);
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.set_swap_recovery_prompt_for_test(true);
        let mut batch = tui::TerminalBatch::new();
        let warning_style = editor.theme().message_line_warning_style();
        let warning_fg = termion::color::AnsiValue(
            warning_style
                .fg
                .expect("swap alert should set a foreground")
                .ansi256_index(),
        )
        .fg_string();
        let warning_bg = termion::color::AnsiValue(
            warning_style
                .bg
                .expect("swap alert should set a background")
                .ansi256_index(),
        )
        .bg_string();

        write_message_line(
            &mut batch,
            &editor,
            TerminalSize {
                width: 80,
                height: 24,
            },
        );

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        let visible = strip_terminal_escapes(output);
        assert!(visible.contains("swap prompt"));
        assert!(output.contains(&warning_fg));
        assert!(output.contains(&warning_bg));
    }

    #[test]
    fn test_write_message_line_applies_error_style() {
        let mut editor = EditorState::new(24);
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.show_error_message("No file name");
        let mut batch = tui::TerminalBatch::new();
        let error_style = editor.theme().message_line_error_style();
        let error_fg = termion::color::AnsiValue(
            error_style
                .fg
                .expect("error style should set a foreground")
                .ansi256_index(),
        )
        .fg_string();
        let error_bg = termion::color::AnsiValue(
            error_style
                .bg
                .expect("error style should set a background")
                .ansi256_index(),
        )
        .bg_string();

        write_message_line(
            &mut batch,
            &editor,
            TerminalSize {
                width: 80,
                height: 24,
            },
        );

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        let visible = strip_terminal_escapes(output);
        assert!(visible.contains("No file name"));
        assert!(output.contains(&error_fg));
        assert!(output.contains(&error_bg));
    }

    #[test]
    fn test_write_message_line_applies_warning_style() {
        let mut editor = EditorState::new(24);
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.show_warning_message("Opened without swap protection");
        let mut batch = tui::TerminalBatch::new();
        let warning_style = editor.theme().message_line_warning_style();
        let warning_fg = termion::color::AnsiValue(
            warning_style
                .fg
                .expect("warning style should set a foreground")
                .ansi256_index(),
        )
        .fg_string();
        let warning_bg = termion::color::AnsiValue(
            warning_style
                .bg
                .expect("warning style should set a background")
                .ansi256_index(),
        )
        .bg_string();

        write_message_line(
            &mut batch,
            &editor,
            TerminalSize {
                width: 80,
                height: 24,
            },
        );

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        let visible = strip_terminal_escapes(output);
        assert!(visible.contains("Opened without swap protection"));
        assert!(output.contains(&warning_fg));
        assert!(output.contains(&warning_bg));
    }

    #[test]
    fn test_render_status_line_keeps_mode_visible_during_macro_recording() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("first\nsecond");
        editor.handle_key(Key::Char('q'));
        editor.handle_key(Key::Char('a'));
        let mut batch = tui::TerminalBatch::new();

        render_status_line(
            &mut batch,
            &editor,
            TerminalSize {
                width: 80,
                height: 24,
            },
        );

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        let visible = strip_terminal_escapes(output);
        assert!(visible.contains("NORMAL"));
        assert!(visible.contains("1/2:1 "));
        assert!(!visible.contains("recording @a"));
    }

    #[test]
    fn test_macro_recording_label_uses_message_row_slot() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("first\nsecond");
        editor.handle_key(Key::Char('q'));
        editor.handle_key(Key::Char('a'));
        let mut batch = tui::TerminalBatch::new();

        write_message_line(
            &mut batch,
            &editor,
            TerminalSize {
                width: 80,
                height: 24,
            },
        );

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        let visible = strip_terminal_escapes(output);
        assert!(visible.contains("recording @a"));
    }

    #[test]
    fn test_macro_recording_label_overrides_transient_status_message() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("first\nsecond");
        editor.handle_key(Key::Char('q'));
        editor.handle_key(Key::Char('a'));
        editor.show_status_message("Nothing to repeat");
        let mut batch = tui::TerminalBatch::new();

        write_message_line(
            &mut batch,
            &editor,
            TerminalSize {
                width: 80,
                height: 24,
            },
        );

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        let visible = strip_terminal_escapes(output);
        assert!(visible.contains("recording @a"));
        assert!(!visible.contains("Nothing to repeat"));
    }

    #[test]
    fn test_buffer_switch_page_down_keeps_previous_last_visible_entry_on_screen() {
        let mut editor = create_buffer_switch_test_editor(10, 12);
        editor.handle_key(Key::Char(' '));
        editor.handle_key(Key::Char('b'));

        let initial_popup = editor.picker_popup().expect("picker popup");
        let initial_layout = layout_picker_popup(
            &initial_popup,
            TerminalSize {
                width: 80,
                height: 12,
            },
            8,
        );
        assert!(
            initial_layout
                .lines
                .iter()
                .any(|line| line.text.contains("buffer_09.rs"))
        );

        editor.handle_key(Key::PageDown);

        let paged_popup = editor.picker_popup().expect("paged picker popup");
        assert!(paged_popup.entries.iter().any(|entry| entry.selected));
        let paged_layout = layout_picker_popup(
            &paged_popup,
            TerminalSize {
                width: 80,
                height: 12,
            },
            8,
        );
        let previous_last_visible = initial_layout
            .lines
            .iter()
            .rev()
            .find_map(|line| line.text.contains("buffer_").then_some(line.text.clone()))
            .expect("initial popup should show one buffer row");
        assert!(
            paged_layout
                .lines
                .iter()
                .any(|line| line.text == previous_last_visible),
            "page-down popup should keep the previous last visible entry on screen"
        );

        editor.handle_key(Key::PageUp);

        let unpaged_popup = editor.picker_popup().expect("unpged picker popup");
        assert!(unpaged_popup.entries.iter().any(|entry| entry.selected));
    }

    #[test]
    fn test_render_decision_full_when_relative_line_numbers_change() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("a\nb");
        before.set_startup_path("a.txt");
        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("a\nb");
        after.set_startup_path("a.txt");
        after.apply_config(&crate::config::ConfigSettings {
            relative_line_numbers: Some(true),
            ..crate::config::ConfigSettings::default()
        });

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_render_decision_full_when_soft_wrap_changes() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() =
            crate::text_buffer::TextBuffer::from_str("abcdefghijklmnopqrstuvwxyz");
        before.set_startup_path("a.txt");
        let mut after = EditorState::new(24);
        *after.buffer_mut() =
            crate::text_buffer::TextBuffer::from_str("abcdefghijklmnopqrstuvwxyz");
        after.set_startup_path("a.txt");
        after.apply_config(&crate::config::ConfigSettings {
            soft_wrap: Some(false),
            ..crate::config::ConfigSettings::default()
        });

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_render_decision_full_when_lsp_progress_changes() {
        let mut before = EditorState::new(24);
        before.set_startup_path("a.txt");
        let mut after = EditorState::new(24);
        after.set_startup_path("a.txt");
        after.set_lsp_progress_lines(vec!["Indexing (5%)".to_string()]);

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_render_decision_full_when_hover_popup_changes() {
        let mut before = EditorState::new(24);
        before.set_startup_path("a.txt");
        let mut after = EditorState::new(24);
        after.set_startup_path("a.txt");
        after.handle_key(Key::Char('K'));
        after.apply_hover_lookup_result(crate::lsp::HoverLookupResult {
            buffer_id: after.active_buffer_id(),
            lookup_token: 1,
            document_version: 0,
            outcome: crate::lsp::HoverLookupOutcome::Found("fn helper()".to_string()),
        });

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_command_completion_popup_layout_packs_multiple_entries_on_one_row() {
        let popup = create_command_completion_popup(&["write", "wall", "wq", "wq!"], Some(1));
        let layout = layout_command_completion_popup(
            &popup,
            TerminalSize {
                width: 40,
                height: 12,
            },
            11,
        )
        .expect("popup should fit above the prompt");

        assert_eq!(layout.layout.start_x, 1);
        assert_eq!(layout.layout.width, 40);
        assert!(layout.lines[0].text.contains(" write "));
        assert!(layout.lines[0].text.contains(" wall "));
        assert!(!layout.lines[0].text.contains("┌"));
    }

    #[test]
    fn test_command_completion_popup_layout_caps_height() {
        let labels = (0..80)
            .map(|index| format!("entry-{index}"))
            .collect::<Vec<_>>();
        let label_refs = labels.iter().map(String::as_str).collect::<Vec<_>>();
        let popup = create_command_completion_popup(&label_refs, Some(79));
        let layout = layout_command_completion_popup(
            &popup,
            TerminalSize {
                width: 20,
                height: 40,
            },
            39,
        )
        .expect("popup should fit above the prompt");

        assert_eq!(
            layout.layout.height,
            COMMAND_COMPLETION_POPUP_MAX_HEIGHT as u16
        );
    }

    #[test]
    fn test_render_decision_full_when_command_completion_popup_changes() {
        let mut before = EditorState::new(24);
        before.set_startup_path("a.txt");
        let mut after = EditorState::new(24);
        after.set_startup_path("a.txt");
        after.handle_key(Key::Char(':'));
        after.handle_key(Key::Char('w'));

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_render_decision_full_when_only_syntax_generation_changes() {
        let mut before = EditorState::new(24);
        *before.buffer_mut() = crate::text_buffer::TextBuffer::from_str("fn main() {}\n");
        before.set_startup_path("sample.rs");

        let mut after = EditorState::new(24);
        *after.buffer_mut() = crate::text_buffer::TextBuffer::from_str("fn main() {}\n");
        after.set_startup_path("sample.rs");
        after.refresh_syntax();

        let decision = RenderSnapshot::decide(
            &RenderSnapshot::capture(&before),
            &RenderSnapshot::capture(&after),
        );
        assert_eq!(decision, RenderDecision::Full);
    }

    #[test]
    fn test_render_decision_full_when_visual_anchor_moves_without_cursor_move() {
        // Regression: the final `"` key of `vi"`, processed while already in
        // visual mode with a pending text-object prefix, must trigger a full
        // redraw even when the cursor char index does not change.
        //
        // Snapshot is taken between the `i` key (pending prefix set) and the
        // `"` key (text object resolved).  Buffer: `"hello"`.  Cursor on `o`
        // (index 5, last inner char before the closing `"`).  After `"` the
        // anchor jumps from `o` to `h` (index 1); the cursor stays on `o`.
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("\"hello\"");
        editor.set_startup_path("a.txt");
        // Place cursor on `o` (index 5): five moves right from the opening `"`.
        editor.handle_key(termion::event::Key::Char('l'));
        editor.handle_key(termion::event::Key::Char('l'));
        editor.handle_key(termion::event::Key::Char('l'));
        editor.handle_key(termion::event::Key::Char('l'));
        editor.handle_key(termion::event::Key::Char('l'));
        // Enter visual mode and press `i` to set the pending text-object prefix.
        editor.handle_key(termion::event::Key::Char('v'));
        editor.handle_key(termion::event::Key::Char('i'));

        let before = RenderSnapshot::capture(&editor);
        // Complete the text object — cursor stays on `o`, anchor jumps to `h`.
        editor.handle_key(termion::event::Key::Char('"'));
        let after = RenderSnapshot::capture(&editor);

        assert_eq!(
            RenderSnapshot::decide(&before, &after),
            RenderDecision::Full,
            "completing vi\" when the cursor does not move must still request a full \
             redraw because the visual anchor changed"
        );
    }

    #[test]
    fn test_render_decision_none_when_vi_quote_leaves_selection_unchanged_in_single_char_string() {
        // When `vi"` is applied to `"x"` with cursor already on `x`, the inner
        // span resolves to just `x` — identical to the existing single-cell
        // visual selection.  The anchor and cursor both remain at index 1, so
        // the `visual_selection_range` is unchanged and `None` is correct.
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("\"x\"");
        editor.set_startup_path("a.txt");
        // Place cursor on `x` (index 1).
        editor.handle_key(termion::event::Key::Char('l'));
        // Enter visual mode — anchor and cursor both on index 1.
        editor.handle_key(termion::event::Key::Char('v'));
        // Press `i` to set the pending prefix.
        editor.handle_key(termion::event::Key::Char('i'));

        let before = RenderSnapshot::capture(&editor);
        // Complete the text object — anchor and cursor both remain on index 1.
        editor.handle_key(termion::event::Key::Char('"'));
        let after = RenderSnapshot::capture(&editor);

        // Selection is already correct; no redraw required.
        assert_eq!(
            RenderSnapshot::decide(&before, &after),
            RenderDecision::None,
            "vi\" on a single-char string with cursor on that char produces no \
             visible change and must not request a redraw"
        );
    }

    #[test]
    fn test_sequence_discovery_popup_lines_format_entries() {
        let popup = SequenceDiscoveryPopup {
            prefix: "g".to_string(),
            entries: vec![
                crate::editor_state::SequenceDiscoveryEntry {
                    keys: "g".to_string(),
                    action: "Move to first line".to_string(),
                },
                crate::editor_state::SequenceDiscoveryEntry {
                    keys: "$".to_string(),
                    action: "Move line end".to_string(),
                },
            ],
        };

        let lines = sequence_discovery_popup_lines(&popup, 80, 10);
        assert_eq!(lines.len(), 4);
        assert!(lines[0].starts_with("┌─g"));
        assert!(lines[0].ends_with('┐'));
        assert!(lines[1].contains("g  Move to first line"));
        assert!(lines[2].contains("$  Move line end"));
        assert!(lines[3].starts_with('└'));
        assert!(lines[3].ends_with('┘'));
    }

    #[test]
    fn test_sequence_discovery_popup_lines_respect_small_terminal_height() {
        let popup = SequenceDiscoveryPopup {
            prefix: "d".to_string(),
            entries: vec![
                crate::editor_state::SequenceDiscoveryEntry {
                    keys: "iw".to_string(),
                    action: "Delete inner word".to_string(),
                },
                crate::editor_state::SequenceDiscoveryEntry {
                    keys: "a(".to_string(),
                    action: "Delete around paren".to_string(),
                },
            ],
        };

        let lines = sequence_discovery_popup_lines(&popup, 40, 4);
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains('d'));
        assert!(lines[1].contains("iw  Delete inner word"));
    }

    #[test]
    fn test_popup_layout_covers_cells_inside_box() {
        let popup = PopupLayout {
            start_x: 10,
            start_y: 5,
            width: 8,
            height: 4,
        };

        assert!(popup.covers(10, 5));
        assert!(popup.covers(17, 8));
        assert!(!popup.covers(9, 5));
        assert!(!popup.covers(18, 8));
    }

    #[test]
    fn test_completion_popup_layout_prefers_space_below_cursor() {
        let popup = create_completion_popup(&["alphabet", "alpha_num"], Some(0));
        let size = TerminalSize {
            width: 40,
            height: 12,
        };

        let layout = layout_completion_popup(&popup, size, 10, 4, None)
            .expect("popup should fit below cursor");

        assert_eq!(layout.layout.start_y, 5);
        assert_eq!(layout.layout.height, 4);
    }

    #[test]
    /// Confirm cramped bottom-edge layouts prefer showing the popup above the cursor.
    fn test_completion_popup_layout_prefers_above_when_below_would_show_one_entry() {
        let popup = create_completion_popup(&["alpha0", "alpha1", "alpha2"], Some(0));
        let size = TerminalSize {
            width: 40,
            height: 11,
        };

        // This cursor position leaves room for one boxed entry below but more above.
        let layout = layout_completion_popup(&popup, size, 10, 6, None)
            .expect("popup should fit above cursor");

        assert_eq!(layout.layout.start_y, 2);
        assert_eq!(layout.layout.height, 4);
    }

    #[test]
    /// Confirm a 3-entry bottom-edge popup also moves above when more space is available there.
    fn test_completion_popup_layout_prefers_above_when_below_would_show_three_entries() {
        let popup =
            create_completion_popup(&["alpha0", "alpha1", "alpha2", "alpha3", "alpha4"], Some(0));
        let size = TerminalSize {
            width: 40,
            height: 15,
        };

        // This cursor position leaves room for three entries below and four above.
        let layout = layout_completion_popup(&popup, size, 10, 8, None)
            .expect("popup should fit above cursor");

        assert_eq!(layout.layout.start_y, 2);
        assert_eq!(layout.layout.height, 6);
    }

    #[test]
    fn test_completion_popup_layout_moves_above_when_below_has_no_room() {
        let popup = create_completion_popup(&["alphabet"], Some(0));
        let size = TerminalSize {
            width: 40,
            height: 8,
        };

        let layout = layout_completion_popup(&popup, size, 10, 5, None)
            .expect("popup should fit above cursor");

        assert_eq!(layout.layout.start_y, 2);
        assert_eq!(layout.layout.height, 3);
    }

    #[test]
    fn test_completion_popup_layout_uses_variable_height_for_few_entries() {
        let popup = create_completion_popup(&["alphabet"], Some(0));
        let size = TerminalSize {
            width: 40,
            height: 12,
        };

        let layout = layout_completion_popup(&popup, size, 10, 4, None)
            .expect("popup should fit below cursor");

        assert_eq!(layout.lines.len(), 3);
        assert_eq!(layout.layout.height, 3);
    }

    #[test]
    fn test_hover_popup_layout_wraps_long_lines() {
        let popup = HoverPopup::new(
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijklmnop",
        );
        let size = TerminalSize {
            width: 28,
            height: 12,
        };

        let layout =
            layout_hover_popup(&popup, size, 10, 4, size.content_height()).expect("hover popup");

        assert_eq!(layout.layout.start_y, 5);
        assert_eq!(layout.layout.width, 28);
        assert_eq!(layout.layout.height, 5);
        assert_eq!(layout.lines.len(), 5);
        assert_eq!(layout.lines[1].text, "│abcdefghijklmnopqrstuvwxyz│");
        assert_eq!(layout.lines[2].text, "│ABCDEFGHIJKLMNOPQRSTUVWXYZ│");
        assert_eq!(layout.lines[3].text, "│0123456789abcdefghijklmnop│");
    }

    #[test]
    /// Confirm large completion lists stop growing once they hit the popup height cap.
    fn test_completion_popup_layout_caps_height() {
        let labels = (0..20)
            .map(|index| format!("alpha{index}"))
            .collect::<Vec<_>>();
        let label_refs = labels.iter().map(String::as_str).collect::<Vec<_>>();
        let popup = create_completion_popup(&label_refs, Some(0));
        let size = TerminalSize {
            width: 80,
            height: 30,
        };

        // The terminal has more than enough space, so the cap should be the limiting factor.
        let layout = layout_completion_popup(&popup, size, 10, 4, None)
            .expect("popup should fit below cursor");

        assert_eq!(layout.layout.height, COMPLETION_POPUP_MAX_HEIGHT as u16);
    }

    #[test]
    /// Confirm the popup width stays fixed while the visible entry window scrolls.
    fn test_completion_popup_layout_keeps_width_stable_while_scrolling() {
        let labels = [
            "a0",
            "a1",
            "a2",
            "a3",
            "a4",
            "candidate_name_that_is_far_wider_than_the_rest_of_the_list",
        ];
        let initial_popup = create_completion_popup(&labels, Some(0));
        // The wide candidate stays off-screen in this first layout.
        let initial_layout = layout_completion_popup(
            &initial_popup,
            TerminalSize {
                width: 80,
                height: 9,
            },
            10,
            2,
            None,
        )
        .expect("initial popup should fit below cursor");
        let scrolled_popup = create_completion_popup(&labels, Some(5));
        // Scrolling to the wide candidate should not change the popup width.
        let scrolled_layout = layout_completion_popup(
            &scrolled_popup,
            TerminalSize {
                width: 80,
                height: 9,
            },
            10,
            2,
            None,
        )
        .expect("scrolled popup should fit below cursor");

        assert_eq!(initial_layout.layout.width, scrolled_layout.layout.width);
        assert_eq!(
            initial_layout.layout.width,
            COMPLETION_POPUP_MAX_WIDTH as u16
        );
    }

    #[test]
    /// Confirm above-cursor popups shrink toward the cursor while remaining above it.
    fn test_completion_popup_layout_shrinks_above_popup_toward_cursor() {
        let previous_popup = create_completion_popup(
            &[
                "candidate_name_that_is_far_wider_than_the_rest",
                "alpha1",
                "alpha2",
                "alpha3",
                "alpha4",
            ],
            Some(0),
        );
        let refreshed_popup = create_completion_popup(&["alpha"], Some(0));
        let size = TerminalSize {
            width: 24,
            height: 15,
        };

        let previous_layout =
            layout_completion_popup(&previous_popup, size, 22, 12, Some(TextPopupSide::Above))
                .expect("previous popup should fit");
        let refreshed_layout =
            layout_completion_popup(&refreshed_popup, size, 22, 12, Some(TextPopupSide::Above))
                .expect("refreshed popup should fit");

        assert!(refreshed_layout.layout.width < previous_layout.layout.width);
        assert!(refreshed_layout.layout.height < previous_layout.layout.height);
        assert!(refreshed_layout.layout.start_y > previous_layout.layout.start_y);
        assert!(refreshed_layout.layout.start_y + refreshed_layout.layout.height <= 12);
    }

    #[test]
    /// Confirm forced side selection keeps one popup above even when auto-placement prefers below.
    fn test_completion_popup_layout_forced_side_stays_above() {
        let popup =
            create_completion_popup(&["alpha0", "alpha1", "alpha2", "alpha3", "alpha4"], Some(0));
        let size = TerminalSize {
            width: 40,
            height: 15,
        };
        let forced_above = layout_completion_popup(&popup, size, 10, 5, Some(TextPopupSide::Above))
            .expect("forced-above popup should fit");
        let automatic =
            layout_completion_popup(&popup, size, 10, 5, None).expect("auto popup should fit");

        assert!(forced_above.layout.start_y < 5);
        assert!(automatic.layout.start_y > 5);
    }

    #[test]
    fn test_completion_popup_layout_scrolls_selected_entry_into_view() {
        let popup =
            create_completion_popup(&["alpha0", "alpha1", "alpha2", "alpha3", "alpha4"], Some(4));
        let size = TerminalSize {
            width: 40,
            height: 9,
        };

        let layout = layout_completion_popup(&popup, size, 10, 2, None)
            .expect("popup should fit below cursor");

        assert!(layout.lines[1].text.contains("alpha2"));
        assert!(layout.lines[2].text.contains("alpha3"));
        assert!(layout.lines[3].text.contains("alpha4"));
        assert!(layout.lines[3].selected);
    }

    #[test]
    fn test_truncate_display_width_returns_borrowed_prefix() {
        let input = "héllo";

        assert_eq!(truncate_display_width(input, 3), "hél");
        assert!(std::ptr::eq(
            truncate_display_width(input, 3).as_ptr(),
            input.as_ptr()
        ));
    }

    #[test]
    fn test_trim_path_suffix_for_width_preserves_suffix() {
        let (visible, trimmed) = trim_path_suffix_for_width("src/deep/dir/main.rs", 12);

        assert_eq!(visible, "dir/main.rs");
        assert!(trimmed);
        assert!(!visible.contains("src/deep"));
    }

    #[test]
    fn test_search_result_label_trims_preview_before_location() {
        let visible = format_search_result_label_for_width(
            "src/main.rs:12:7",
            "preview_token_that_should_be_hidden",
            16,
        );

        assert_eq!(visible, "src/main.rs:12:7");
        assert!(!visible.contains("preview_token_that_should_be_hidden"));
    }

    #[test]
    fn test_search_result_label_trims_location_only_after_preview_is_removed() {
        let visible = format_search_result_label_for_width(
            "very/long/path/to/module/main.rs:245:19",
            "preview_tail",
            19,
        );

        assert_eq!(visible, "…ule/main.rs:245:19");
        assert!(!visible.contains("preview_tail"));
    }

    #[test]
    fn test_trim_path_suffix_for_width_keeps_exact_fit() {
        let (visible, trimmed) = trim_path_suffix_for_width("src/main.rs", 11);

        assert_eq!(visible, "src/main.rs");
        assert!(!trimmed);
    }

    #[test]
    fn test_trim_path_suffix_for_width_uses_empty_suffix_for_tiny_width() {
        let (visible_one, trimmed_one) = trim_path_suffix_for_width("src/main.rs", 1);
        let (visible_zero, trimmed_zero) = trim_path_suffix_for_width("src/main.rs", 0);

        assert_eq!(visible_one, "");
        assert_eq!(visible_zero, "");
        assert!(trimmed_one);
        assert!(trimmed_zero);
    }

    #[test]
    fn test_preview_path_row_uses_ellipsis_for_tiny_width() {
        assert_eq!(format_preview_path_row("src/deep/dir/main.rs", 1), "│…│");
    }

    #[test]
    fn test_trim_tab_path_label_preserves_file_name_and_initials() {
        assert_eq!(
            trim_tab_path_label("/src/tests/module.rs"),
            "/s/t/module.rs"
        );
    }

    #[test]
    fn test_trim_tab_path_label_preserves_special_buffer_labels() {
        assert_eq!(trim_tab_path_label("[No Name]"), "[No Name]");
    }

    #[test]
    fn test_trim_tab_path_label_preserves_leading_dots_in_directories() {
        assert_eq!(
            trim_tab_path_label(".github/workflows/ci.yml"),
            ".g/w/ci.yml"
        );
    }

    #[test]
    fn test_trim_tab_path_label_preserves_leading_dots_single_directory() {
        assert_eq!(trim_tab_path_label(".git/config"), ".g/config");
    }

    #[test]
    fn test_trim_tab_path_label_handles_multiple_dot_directories() {
        assert_eq!(
            trim_tab_path_label(".github/workflows/.hidden/file.txt"),
            ".g/w/.h/file.txt"
        );
    }

    #[test]
    fn test_trim_tab_path_label_handles_mixed_dot_and_regular_directories() {
        assert_eq!(trim_tab_path_label("src/.github/file.rs"), "s/.g/file.rs");
        assert_eq!(trim_tab_path_label(".github/src/main.rs"), ".g/s/main.rs");
    }

    #[test]
    fn test_trim_tab_path_label_handles_single_character_dot_directory() {
        assert_eq!(trim_tab_path_label(".a/file.txt"), ".a/file.txt");
    }

    #[test]
    fn test_trim_tab_path_label_handles_dot_directory_at_root() {
        assert_eq!(trim_tab_path_label("/.github/file.txt"), "/.g/file.txt");
    }

    #[test]
    fn test_trim_tab_path_label_handles_directory_with_two_leading_dots() {
        // A directory starting with two dots but not exactly ".." (parent dir)
        assert_eq!(trim_tab_path_label("..dockerfile/file.txt"), "..d/file.txt");
    }

    #[test]
    fn test_trim_tab_path_label_handles_directory_with_three_leading_dots() {
        // A directory starting with three dots keeps all dots plus first non-dot
        assert_eq!(trim_tab_path_label("...docker/file.txt"), "...d/file.txt");
    }

    #[test]
    fn test_trim_tab_path_label_handles_directory_with_many_leading_dots() {
        // A directory starting with many dots keeps all dots plus first non-dot
        assert_eq!(
            trim_tab_path_label(".....config/file.txt"),
            ".....c/file.txt"
        );
    }

    #[test]
    fn test_trim_tab_path_label_preserves_regular_directory_behavior() {
        assert_eq!(trim_tab_path_label("src/tests/module.rs"), "s/t/module.rs");
    }

    #[test]
    fn test_render_layout_uses_minimum_gutter_digits() {
        let size = TerminalSize {
            width: 80,
            height: 24,
        };
        let layout = RenderLayout::from_size(size, 9);
        assert_eq!(layout.gutter_digits, 3);
        assert_eq!(layout.gutter_total_width, 5);
        assert_eq!(layout.content_width, 75);
    }

    #[test]
    fn test_render_layout_expands_for_large_line_counts() {
        let size = TerminalSize {
            width: 80,
            height: 24,
        };
        let layout = RenderLayout::from_size(size, 12_345);
        assert_eq!(layout.gutter_digits, 5);
        assert_eq!(layout.gutter_total_width, 7);
        assert_eq!(layout.content_width, 73);
    }

    #[test]
    fn test_trailing_cursor_cell_offset_reports_empty_cursor_cell() {
        let editor = EditorState::new(24);
        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: String::new(),
        };
        assert_eq!(trailing_cursor_cell_offset(&editor, &row, 10), Some(0));
    }

    #[test]
    fn test_trailing_cursor_cell_offset_ignores_real_content_cells() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("abc");
        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "abc".to_string(),
        };
        assert_eq!(trailing_cursor_cell_offset(&editor, &row, 10), None);
    }

    #[test]
    fn test_render_layout_clamps_content_width_to_zero() {
        let size = TerminalSize {
            width: 2,
            height: 24,
        };
        let layout = RenderLayout::from_size(size, 100);
        assert_eq!(layout.gutter_digits, 3);
        assert_eq!(layout.gutter_total_width, 5);
        assert_eq!(layout.content_width, 0);
    }

    /// Verify that insert-like modes map to the beam cursor.
    #[test]
    fn test_editor_cursor_shape_uses_beam_for_insert_like_modes() {
        let mut editor = EditorState::new(24);
        editor.handle_key(Key::Char('i'));
        assert_eq!(editor.cursor_shape(), tui::CursorShape::Beam);

        let mut command_editor = EditorState::new(24);
        command_editor.handle_key(Key::Char(':'));
        assert_eq!(command_editor.cursor_shape(), tui::CursorShape::Beam);

        let mut search_editor = EditorState::new(24);
        search_editor.handle_key(Key::Char('/'));
        assert_eq!(search_editor.cursor_shape(), tui::CursorShape::Beam);
    }

    /// Verify that normal and visual modes map to the block cursor.
    #[test]
    fn test_editor_cursor_shape_uses_block_for_normal_and_visual_modes() {
        let editor = EditorState::new(24);
        assert_eq!(editor.cursor_shape(), tui::CursorShape::Block);

        let mut visual_editor = EditorState::new(24);
        visual_editor.handle_key(Key::Char('v'));
        assert_eq!(visual_editor.cursor_shape(), tui::CursorShape::Block);
    }

    #[test]
    fn test_cursor_color_uses_search_highlight_foreground_on_search_match() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("alpha beta");
        editor.handle_key(Key::Char('/'));
        editor.handle_key(Key::Char('a'));
        editor.handle_key(Key::Char('l'));
        editor.handle_key(Key::Char('p'));
        editor.handle_key(Key::Char('h'));
        editor.handle_key(Key::Char('a'));
        editor.handle_key(Key::Char('\n'));
        editor.prepare_syntax_view(1);

        assert_eq!(
            cursor_color(&editor, tui::CursorShape::Block),
            editor.theme().search_match_style().fg
        );
    }

    #[test]
    fn test_render_row_content_visual_mode_uses_selection_background_for_cursor_cell() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("XYZ");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.handle_key(termion::event::Key::Char('v'));
        editor.handle_key(termion::event::Key::Char('l'));
        let selection_bg = termion::color::AnsiValue(
            editor
                .theme()
                .selection_style()
                .bg
                .expect("selection style should set a background")
                .ansi256_index(),
        )
        .bg_string();

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "XYZ".to_string(),
        };

        let rendered = rendered_row(&editor, &row, 10);
        let underline_escape: &str = termion::style::Underline.as_ref();
        assert!(rendered.contains("\u{1b}["));
        assert!(rendered.contains("XY"));
        assert!(
            rendered.contains(&selection_bg),
            "visual selections should still paint the configured selection background"
        );
        assert!(
            !rendered.contains(underline_escape),
            "visual selections should not underline the cursor cell anymore"
        );
    }

    #[test]
    fn test_render_row_content_visual_entry_selects_the_initial_cursor_cell() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("XYZ");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.handle_key(termion::event::Key::Char('v'));
        let selection_bg = termion::color::AnsiValue(
            editor
                .theme()
                .selection_style()
                .bg
                .expect("selection style should set a background")
                .ansi256_index(),
        )
        .bg_string();

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "XYZ".to_string(),
        };

        let rendered = rendered_row(&editor, &row, 10);
        let underline_escape: &str = termion::style::Underline.as_ref();
        assert!(rendered.contains("\u{1b}["));
        assert!(rendered.contains('X'));
        assert!(
            rendered.contains(&selection_bg),
            "visual entry should immediately paint the configured selection background"
        );
        assert!(
            !rendered.contains(underline_escape),
            "single-cell visual selections should not introduce underline styling"
        );
    }

    #[test]
    fn test_render_row_content_uses_undercurl_for_diagnostics() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("let broken = missing_name;");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        apply_render_test_diagnostic(&mut editor, "/tmp/render_diag.rs", 13, 25);

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "let broken = missing_name;".to_string(),
        };

        let rendered = rendered_row(&editor, &row, 80);
        assert!(rendered.contains("\u{1b}[4:3m"));
    }

    #[test]
    fn test_format_screen_row_gutter_marks_diagnostic_lines() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("let broken = missing_name;");
        apply_render_test_diagnostic(&mut editor, "/tmp/render_diag.rs", 13, 25);
        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "let broken = missing_name;".to_string(),
        };

        let gutter = format_screen_row_gutter(&editor, editor.active_file_diagnostics(), &row, 2);
        assert_eq!(gutter.marker, '●');
        assert_eq!(gutter.number_text, " 1 ");
    }

    #[test]
    fn test_render_row_content_highlights_visible_matching_delimiters() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("(ab)");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.set_cursor(crate::cursor::Cursor::new(0, 0));
        editor.prepare_syntax_view(1);
        let bold_escape: &str = termion::style::Bold.as_ref();
        let reverse_escape = "\u{1b}[7m";

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "(ab)".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 10);
        let bold_count = rendered.matches(bold_escape).count();

        assert!(
            rendered.contains(reverse_escape),
            "visible match target should enable reverse video"
        );
        assert!(
            bold_count >= 2,
            "both visible match endpoints should render in bold"
        );
    }

    #[test]
    fn test_render_row_content_highlights_search_preview_matches() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("alpha beta alpha");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.handle_key(termion::event::Key::Char('/'));
        editor.handle_key(termion::event::Key::Char('a'));
        editor.handle_key(termion::event::Key::Char('l'));
        editor.handle_key(termion::event::Key::Char('p'));
        editor.handle_key(termion::event::Key::Char('h'));
        editor.handle_key(termion::event::Key::Char('a'));
        editor.prepare_syntax_view(1);
        let search_match_bg = termion::color::AnsiValue(
            editor
                .theme()
                .search_match_style()
                .bg
                .expect("search match style should set a background")
                .ansi256_index(),
        )
        .bg_string();

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "alpha beta alpha".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 20);

        assert_eq!(editor.search_highlight_snapshot(), vec![(0, 5), (11, 16)]);
        assert!(
            rendered.matches(&search_match_bg).count() >= 2,
            "each search preview match should paint the configured highlight background"
        );
    }

    #[test]
    fn test_render_row_content_highlights_incomplete_substitute_pattern() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("alpha beta alpha");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.handle_key(termion::event::Key::Char(':'));
        for ch in "s/alpha".chars() {
            editor.handle_key(termion::event::Key::Char(ch));
        }
        editor.prepare_syntax_view(1);
        let search_match_bg = termion::color::AnsiValue(
            editor
                .theme()
                .search_match_style()
                .bg
                .expect("search match style should set a background")
                .ansi256_index(),
        )
        .bg_string();

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "alpha beta alpha".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 20);

        assert!(
            rendered.matches(&search_match_bg).count() >= 2,
            "typed substitute patterns should highlight matches before replacement is complete"
        );
    }

    #[test]
    fn test_render_row_content_keeps_syntax_during_substitute_preview() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() =
            crate::text_buffer::TextBuffer::from_str("fn foo() { let foo = 1; }\n");
        editor.set_startup_path("sample.rs");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.handle_key(termion::event::Key::Char(':'));
        for ch in "%s/foo/bar".chars() {
            editor.handle_key(termion::event::Key::Char(ch));
        }
        editor.prepare_syntax_view(1);

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "fn bar() { let bar = 1; }".to_string(),
        };
        let plain = render_plain_row_content(&editor, &row.content, true).into_owned();
        let rendered = rendered_row(&editor, &row, 40);

        assert_ne!(
            rendered, plain,
            "replacement preview should keep syntax-driven styling instead of falling back to plain text"
        );
    }

    #[test]
    fn test_render_row_content_highlights_replacement_preview_spans() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("foo foo\n");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.handle_key(termion::event::Key::Char(':'));
        for ch in "s/foo/bar".chars() {
            editor.handle_key(termion::event::Key::Char(ch));
        }
        editor.prepare_syntax_view(1);
        let search_match_bg = termion::color::AnsiValue(
            editor
                .theme()
                .search_match_style()
                .bg
                .expect("search match style should set a background")
                .ansi256_index(),
        )
        .bg_string();

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "bar bar".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 20);

        assert!(
            rendered.matches(&search_match_bg).count() >= 2,
            "previewed replacement text should stay temporarily highlighted until the command finishes"
        );
    }

    #[test]
    fn test_render_row_content_keeps_selected_match_target_bold_without_passive_background() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("(ab)");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.set_cursor(crate::cursor::Cursor::new(0, 3));
        editor.handle_key(termion::event::Key::Char('v'));
        editor.handle_key(termion::event::Key::Char('h'));
        editor.handle_key(termion::event::Key::Char('h'));
        editor.handle_key(termion::event::Key::Char('h'));
        editor.prepare_syntax_view(1);
        let selection_bg = termion::color::AnsiValue(
            editor
                .theme()
                .selection_style()
                .bg
                .expect("selection style should set a background")
                .ansi256_index(),
        )
        .bg_string();
        let bold_escape: &str = termion::style::Bold.as_ref();
        let reverse_escape = "\u{1b}[7m";

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "(ab)".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 10);

        assert!(
            rendered.contains(&selection_bg),
            "visual selection should still paint the configured selection background"
        );
        assert!(
            !rendered.contains(reverse_escape),
            "selected match targets should not enable passive-match reverse video"
        );
        assert!(
            rendered.contains(bold_escape),
            "selected match targets should still render with bold emphasis"
        );
    }

    #[test]
    fn test_render_row_content_plain_text_uses_theme_background_style() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("    .viewport");
        editor.apply_config(&crate::config::ConfigSettings {
            theme: Some("catppuccin-latte".to_string()),
            ..crate::config::ConfigSettings::default()
        });
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "    .viewport".to_string(),
        };

        let rendered = rendered_row(&editor, &row, 20);
        assert!(rendered.contains("\u{1b}["));
        assert!(rendered.contains(".viewport"));
    }

    #[test]
    fn test_row_background_style_uses_current_line_background_for_active_row() {
        let editor = EditorState::new(24);
        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "alpha".to_string(),
        };

        assert_eq!(
            row_background_style(&editor, &row).bg,
            editor.theme().current_line_style().bg
        );
    }

    #[test]
    fn test_render_row_content_current_line_uses_theme_current_line_background() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("alpha\nbeta");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.set_cursor(crate::cursor::Cursor::new(1, 0));
        let current_line_bg = termion::color::AnsiValue(
            editor
                .theme()
                .current_line_style()
                .bg
                .expect("current-line style should set a background")
                .ansi256_index(),
        )
        .bg_string();

        let row = ScreenRow {
            line_idx: Some(1),
            row_offset: 0,
            content: "beta".to_string(),
        };

        let rendered = rendered_row(&editor, &row, 20);
        assert!(rendered.contains(&current_line_bg));
    }

    #[test]
    fn test_render_row_content_long_line_overflow_starts_after_threshold() {
        let mut editor_limit_three = EditorState::new(24);
        *editor_limit_three.buffer_mut() = crate::text_buffer::TextBuffer::from_str("abcd\n");
        editor_limit_three.apply_config(&crate::config::ConfigSettings {
            long_line_column: Some(3),
            ..crate::config::ConfigSettings::default()
        });
        editor_limit_three.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor_limit_three.set_cursor(crate::cursor::Cursor::new(1, 0));
        let overflow_bg = termion::color::AnsiValue(
            editor_limit_three
                .theme()
                .long_line_overflow_style()
                .bg
                .expect("long-line overflow style should set a background")
                .ansi256_index(),
        )
        .bg_string();
        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "abcd".to_string(),
        };
        let rendered_limit_three = rendered_row(&editor_limit_three, &row, 20);
        let limit_three_count = rendered_limit_three.matches(&overflow_bg).count();

        let mut editor_limit_four = EditorState::new(24);
        *editor_limit_four.buffer_mut() = crate::text_buffer::TextBuffer::from_str("abcd\n");
        editor_limit_four.apply_config(&crate::config::ConfigSettings {
            long_line_column: Some(4),
            ..crate::config::ConfigSettings::default()
        });
        editor_limit_four.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor_limit_four.set_cursor(crate::cursor::Cursor::new(1, 0));
        let rendered_limit_four = rendered_row(&editor_limit_four, &row, 20);
        let limit_four_count = rendered_limit_four.matches(&overflow_bg).count();

        assert!(
            limit_three_count > limit_four_count,
            "lowering the threshold should increase overflow-highlighted cells"
        );
    }

    #[test]
    fn test_render_row_content_long_line_overflow_applies_on_wrapped_rows() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("abcdefghij");
        editor.apply_config(&crate::config::ConfigSettings {
            long_line_column: Some(3),
            ..crate::config::ConfigSettings::default()
        });
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        let overflow_bg = termion::color::AnsiValue(
            editor
                .theme()
                .long_line_overflow_style()
                .bg
                .expect("long-line overflow style should set a background")
                .ansi256_index(),
        )
        .bg_string();

        let rows = build_screen_rows(&editor, 3, 4);
        let wrapped_row = rows.get(1).expect("wrapped continuation row should exist");
        let rendered = rendered_row(&editor, wrapped_row, 4);
        assert!(
            rendered.contains(&overflow_bg),
            "wrapped continuation rows should keep overflow highlighting"
        );
    }

    #[test]
    fn test_render_row_content_long_line_overflow_respects_tab_expansion() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str("a\tbc");
        editor.apply_config(&crate::config::ConfigSettings {
            tab_width: Some(4),
            long_line_column: Some(3),
            ..crate::config::ConfigSettings::default()
        });
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        let overflow_bg = termion::color::AnsiValue(
            editor
                .theme()
                .long_line_overflow_style()
                .bg
                .expect("long-line overflow style should set a background")
                .ansi256_index(),
        )
        .bg_string();

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "a   bc".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 20);
        assert!(
            rendered.contains(&overflow_bg),
            "overflow highlighting should account for tab-expanded display columns"
        );
    }

    #[test]
    fn test_render_screen_row_paints_overflow_background_without_overflow_characters() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("ab\ncd");
        editor.apply_config(&crate::config::ConfigSettings {
            long_line_column: Some(1),
            theme: Some("catppuccin-latte".to_string()),
            ..crate::config::ConfigSettings::default()
        });
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.set_cursor(crate::cursor::Cursor::new(0, 0));
        let overflow_bg = termion::color::AnsiValue(
            editor
                .theme()
                .long_line_overflow_style()
                .bg
                .expect("long-line overflow style should set a background")
                .ansi256_index(),
        )
        .bg_string();
        let row = ScreenRow {
            line_idx: Some(1),
            row_offset: 0,
            content: "cd".to_string(),
        };
        let layout = RenderLayout {
            gutter_digits: 3,
            gutter_total_width: 5,
            content_width: 8,
        };
        let mut batch = tui::TerminalBatch::new();

        render_screen_row(&mut batch, &editor, None, layout, &row, CONTENT_START_ROW);

        let output = std::str::from_utf8(batch.as_bytes()).expect("batch output should be UTF-8");
        assert!(
            output.contains(&overflow_bg),
            "overflow background should be painted even when no rendered glyph occupies overflow cells"
        );
    }

    /// Verify that rendered rows keep syntax styling after many vertical scroll steps.
    #[test]
    fn test_render_row_content_keeps_multiline_comment_highlighting_after_scroll() {
        let mut source = String::from("/* open comment\n");

        // Match the integration test's long comment body so the viewport shifts
        // through several prepared syntax windows before reaching the target row.
        for _ in 0..199 {
            source.push_str("comment body\n");
        }
        source.push_str("*/\nlet value = 1;\n");
        let mut editor = EditorState::new(8);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str(&source);
        editor.set_startup_path("sample.rs");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.handle_key(Key::Ctrl('f'));
        for _ in 7..=47 {
            editor.handle_key(Key::Char('j'));
        }

        editor.prepare_syntax_view(6);
        let row = ScreenRow {
            line_idx: Some(44),
            row_offset: 0,
            content: "comment body".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 76);

        assert!(
            rendered.contains("\u{1b}[38;5;249m"),
            "scrolled comment rows should keep comment coloring"
        );
    }

    /// Verify that cached visible spans still match a direct replay after repeated paging.
    #[test]
    fn test_main_rs_cached_comment_spans_match_direct_replay_after_ctrl_f() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str(include_str!(
            "../tests/fixtures/syntax/main_scroll_fixture.rs"
        ));
        editor.set_startup_path("main_scroll_fixture.rs");

        // Match the user's repro: opening `src/main.rs` and paging down four times.
        for _ in 0..4 {
            editor.handle_key(Key::Ctrl('f'));
        }
        editor.prepare_syntax_view(
            TerminalSize {
                width: 80,
                height: 24,
            }
            .content_height(),
        );

        let cached = editor.cached_syntax_spans_for_line(85);
        let direct = editor.compute_syntax_spans_for_line(85);
        assert_eq!(
            cached, direct,
            "cached spans for the visible comment line should match a direct replay"
        );
    }

    /// Verify that paging still renders built screen rows with comment styling.
    #[test]
    fn test_main_rs_built_screen_rows_keep_comment_style_after_ctrl_f() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str(include_str!(
            "../tests/fixtures/syntax/main_scroll_fixture.rs"
        ));
        editor.set_startup_path("main_scroll_fixture.rs");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        let size = TerminalSize {
            width: 80,
            height: 24,
        };
        let content_height = size.content_height();
        let _ = prepare_viewport_for_render(&mut editor, size);
        editor.prepare_syntax_view(content_height);

        for _ in 0..4 {
            editor.handle_key(Key::Ctrl('f'));
            let _ = prepare_viewport_for_render(&mut editor, size);
            editor.prepare_syntax_view(content_height);
        }
        let layout = prepare_viewport_for_render(&mut editor, size);
        editor.prepare_syntax_view(content_height);
        let screen_rows = build_screen_rows(&editor, content_height, layout.content_width);
        let row = screen_rows
            .iter()
            .find(|row| {
                row.line_idx.is_some_and(|line_idx| {
                    editor
                        .compute_syntax_spans_for_line(line_idx)
                        .iter()
                        .any(|span| span.class == crate::syntax::SyntaxClass::Comment)
                })
            })
            .expect("one visible syntax-comment row should remain after paging");
        let plain = render_plain_row_content(&editor, &row.content, false).into_owned();
        let rendered = rendered_row(&editor, row, layout.content_width);

        assert!(
            rendered != plain,
            "paged comment row should render with syntax-specific styling"
        );
    }

    /// Verify that every visible cached line matches a direct replay after paging.
    #[test]
    fn test_main_rs_visible_cached_spans_match_direct_replay_after_four_ctrl_f() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str(include_str!(
            "../tests/fixtures/syntax/main_scroll_fixture.rs"
        ));
        editor.set_startup_path("main_scroll_fixture.rs");
        let size = TerminalSize {
            width: 80,
            height: 24,
        };
        let content_height = size.content_height();

        // Mirror the real render loop so page-downs rebuild the same prepared
        // windows and viewport layout that the interactive editor uses.
        let _ = prepare_viewport_for_render(&mut editor, size);
        editor.prepare_syntax_view(content_height);
        for _ in 0..4 {
            editor.handle_key(Key::Ctrl('f'));
            let _ = prepare_viewport_for_render(&mut editor, size);
            editor.prepare_syntax_view(content_height);
        }

        // Comparing every visible logical line catches a stale saved lexer mode
        // anywhere in the viewport instead of only on the known comment row.
        let layout = prepare_viewport_for_render(&mut editor, size);
        let screen_rows = build_screen_rows(&editor, content_height, layout.content_width);
        for line_idx in screen_rows.into_iter().filter_map(|row| row.line_idx) {
            let cached = editor.cached_syntax_spans_for_line(line_idx);
            let direct = editor.compute_syntax_spans_for_line(line_idx);
            assert_eq!(
                cached,
                direct,
                "visible line {} cached spans diverged from direct replay after four ctrl-f",
                line_idx + 1
            );
        }
    }

    /// Verify that scrolling past an inserted block-comment close keeps visible comment spans.
    #[test]
    fn test_inserted_block_comment_keeps_comment_spans_while_scrolling() {
        let mut editor = EditorState::new(8);
        *editor.buffer_mut() = crate::text_buffer::TextBuffer::from_str(include_str!(
            "../tests/fixtures/syntax/editor_state_mod_scroll_fixture.rs"
        ));
        editor.set_startup_path("editor_state_mod_scroll_fixture.rs");
        let size = TerminalSize {
            width: 80,
            height: 8,
        };
        let content_height = size.content_height();

        // Prime the original buffer so the inserted delimiters follow the
        // incremental edit path that regressed during later scrolling.
        editor.handle_resize(size.width as usize, size.height as usize);
        let _ = prepare_viewport_for_render(&mut editor, size);
        editor.prepare_syntax_view(content_height);

        // Insert the opening delimiter above the original first line.
        editor.handle_key(Key::Char('O'));
        for _ in 0..4 {
            editor.handle_key(Key::Backspace);
        }
        editor.handle_key(Key::Char('/'));
        editor.handle_key(Key::Char('*'));
        editor.handle_key(Key::Esc);

        // Close the block comment on the blank line before the impl block.
        editor.set_cursor(crate::cursor::Cursor::new(163, 0));
        editor.handle_resize(size.width as usize, size.height as usize);
        editor.handle_key(Key::Char('i'));
        editor.handle_key(Key::Char('*'));
        editor.handle_key(Key::Char('/'));
        editor.handle_key(Key::Esc);

        // Scroll a few lines through the comment/code boundary and keep every
        // visible comment line aligned with a direct syntax replay.
        editor.set_cursor(crate::cursor::Cursor::new(155, 0));
        editor.handle_resize(size.width as usize, size.height as usize);
        for _ in 0..7 {
            editor.handle_key(Key::Char('j'));
            let _ = prepare_viewport_for_render(&mut editor, size);
            editor.prepare_syntax_view(content_height);
            let first_visible = editor.first_visible_line();
            let last_visible = first_visible + content_height.saturating_sub(1);

            for line_idx in first_visible..=last_visible.min(163) {
                let cached = editor.cached_syntax_spans_for_line(line_idx);
                let direct = editor.compute_syntax_spans_for_line(line_idx);
                assert_eq!(
                    cached,
                    direct,
                    "visible comment line {} should keep cached spans in sync",
                    line_idx + 1
                );
                assert!(
                    cached
                        .iter()
                        .any(|span| span.class == crate::syntax::SyntaxClass::Comment),
                    "visible comment line {} should keep comment highlighting",
                    line_idx + 1
                );
            }
        }
    }

    #[test]
    fn test_lsp_progress_overlay_lines_formats_borderless_overlay() {
        let lines = lsp_progress_overlay_lines(
            &[
                "Indexing: crate graph (5%)".to_string(),
                "Diagnostics: macros (73%)".to_string(),
                "rust-analyzer ⠋".to_string(),
            ],
            80,
            10,
            8,
        );

        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "Indexing: crate graph (5%)");
        assert_eq!(lines[1], "Diagnostics: macros (73%)");
        assert_eq!(lines[2], "rust-analyzer ⠋");
    }

    /// Build a helper that returns the ANSI-256 foreground escape for a theme
    /// color, or panics with a descriptive message when the style has no fg.
    fn ansi256_fg_escape(color: crate::themes::ThemeColor) -> String {
        termion::color::AnsiValue(color.ansi256_index()).fg_string()
    }

    /// Build a helper that returns the ANSI-256 background escape for a theme
    /// color, or panics with a descriptive message when the style has no bg.
    fn ansi256_bg_escape(color: crate::themes::ThemeColor) -> String {
        termion::color::AnsiValue(color.ansi256_index()).bg_string()
    }

    /// Set up an editor with a search preview active for the given pattern and
    /// an LSP diagnostic of the given severity covering the matched region.
    fn editor_with_search_and_diagnostic(
        text: &str,
        search_term: &str,
        diag_start: usize,
        diag_end: usize,
        severity: LspDiagnosticSeverity,
    ) -> EditorState {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str(text);
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        // Activate a search preview so search_match spans are populated.
        editor.handle_key(termion::event::Key::Char('/'));
        for ch in search_term.chars() {
            editor.handle_key(termion::event::Key::Char(ch));
        }
        apply_render_test_diagnostics(
            &mut editor,
            "/tmp/render_search_diag.rs",
            vec![(0, diag_start, diag_end, severity, "test diagnostic")],
        );
        editor.prepare_syntax_view(1);
        editor
    }

    #[test]
    fn test_search_match_with_warning_preserves_search_fg_over_diagnostic_fg() {
        // Regression: a warning diagnostic overlapping a search match used to
        // replace the dark search-match foreground with the warning color,
        // producing yellow-on-yellow invisible text. After the fix the dark
        // search-match foreground must remain, while the undercurl still signals
        // the diagnostic.
        let editor = editor_with_search_and_diagnostic(
            "missing_name foo",
            "missing",
            0,
            7,
            LspDiagnosticSeverity::Warning,
        );
        let theme = editor.theme();
        let search_match_fg = theme
            .search_match_style()
            .fg
            .expect("search match style must set a foreground");
        let search_match_bg = theme
            .search_match_style()
            .bg
            .expect("search match style must set a background");
        let warning_fg = theme
            .diagnostic_accent_style(LspDiagnosticSeverity::Warning)
            .fg
            .expect("warning style must set a foreground");

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "missing_name foo".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 40);

        // The search match background must be present to confirm overlap.
        assert!(
            rendered.contains(&ansi256_bg_escape(search_match_bg)),
            "search match background must appear when search and diagnostic overlap"
        );
        // The undercurl escape must still mark the diagnostic region.
        assert!(
            rendered.contains("\u{1b}[4:3m"),
            "undercurl must remain visible when search match and diagnostic overlap"
        );
        // The dark search-match foreground must be used for text readability.
        assert!(
            rendered.contains(&ansi256_fg_escape(search_match_fg)),
            "search match foreground must be preserved over the diagnostic foreground"
        );
        // The warning foreground must not override the search match text color.
        assert!(
            !rendered.contains(&ansi256_fg_escape(warning_fg)),
            "warning foreground must not replace the search match foreground (yellow-on-yellow)"
        );
    }

    #[test]
    fn test_search_match_with_error_preserves_search_fg_over_diagnostic_fg() {
        // Error-severity diagnostics on a search-highlighted region must also
        // preserve the search-match foreground to keep text visible.
        let editor = editor_with_search_and_diagnostic(
            "broken_call foo",
            "broken",
            0,
            6,
            LspDiagnosticSeverity::Error,
        );
        let theme = editor.theme();
        let search_match_fg = theme
            .search_match_style()
            .fg
            .expect("search match style must set a foreground");
        let error_fg = theme
            .diagnostic_accent_style(LspDiagnosticSeverity::Error)
            .fg
            .expect("error style must set a foreground");

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "broken_call foo".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 40);

        assert!(
            rendered.contains("\u{1b}[4:3m"),
            "undercurl must remain when error diagnostic overlaps a search match"
        );
        assert!(
            rendered.contains(&ansi256_fg_escape(search_match_fg)),
            "search match foreground must be kept over the error diagnostic foreground"
        );
        assert!(
            !rendered.contains(&ansi256_fg_escape(error_fg)),
            "error foreground must not replace the search match foreground"
        );
    }

    #[test]
    fn test_search_match_with_hint_preserves_search_fg() {
        // Hint-severity diagnostics overlapping a search match must keep the
        // search match foreground for readability.
        let editor = editor_with_search_and_diagnostic(
            "some_hint_target bar",
            "some_hint",
            0,
            9,
            LspDiagnosticSeverity::Hint,
        );
        let theme = editor.theme();
        let search_match_fg = theme
            .search_match_style()
            .fg
            .expect("search match style must set a foreground");

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "some_hint_target bar".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 40);

        assert!(
            rendered.contains("\u{1b}[4:3m"),
            "undercurl must remain when hint diagnostic overlaps a search match"
        );
        assert!(
            rendered.contains(&ansi256_fg_escape(search_match_fg)),
            "search match foreground must be kept over a hint diagnostic foreground"
        );
    }

    #[test]
    fn test_search_match_with_information_preserves_search_fg() {
        // Information-severity diagnostics overlapping a search match must keep
        // the search match foreground for readability.
        let editor = editor_with_search_and_diagnostic(
            "info_symbol baz",
            "info_symbol",
            0,
            11,
            LspDiagnosticSeverity::Information,
        );
        let theme = editor.theme();
        let search_match_fg = theme
            .search_match_style()
            .fg
            .expect("search match style must set a foreground");

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "info_symbol baz".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 40);

        assert!(
            rendered.contains("\u{1b}[4:3m"),
            "undercurl must remain when information diagnostic overlaps a search match"
        );
        assert!(
            rendered.contains(&ansi256_fg_escape(search_match_fg)),
            "search match foreground must be kept over an information diagnostic foreground"
        );
    }

    #[test]
    fn test_diagnostic_without_search_still_applies_diagnostic_fg() {
        // A diagnostic with no active search match must continue to render the
        // diagnostic foreground color normally (regression guard for the fix).
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("let broken = missing_name;");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        apply_render_test_diagnostics(
            &mut editor,
            "/tmp/render_no_search.rs",
            vec![(0, 13, 25, LspDiagnosticSeverity::Warning, "test warning")],
        );
        editor.prepare_syntax_view(1);

        let theme = editor.theme();
        let warning_fg = theme
            .diagnostic_accent_style(LspDiagnosticSeverity::Warning)
            .fg
            .expect("warning style must set a foreground");

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "let broken = missing_name;".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 40);

        assert!(
            rendered.contains("\u{1b}[4:3m"),
            "undercurl must appear for a diagnostic with no active search match"
        );
        assert!(
            rendered.contains(&ansi256_fg_escape(warning_fg)),
            "diagnostic foreground must be applied when no search match is active"
        );
    }

    /// Verify a plain row in the middle of a multi-line diagnostic is underlined like the first.
    #[test]
    fn test_multi_line_diagnostic_underlines_its_later_rows() {
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("first\nsecond\nthird");
        editor.set_startup_path("/tmp/multi_line_diagnostic.txt");
        editor.apply_lsp_file_diagnostics(LspFileDiagnostics::new(
            PathBuf::from("/tmp/multi_line_diagnostic.txt"),
            Some(0),
            vec![LspDiagnostic {
                range: crate::lsp::protocol::LspRange {
                    start: crate::lsp::protocol::LspPosition {
                        line: 0,
                        character: 2,
                    },
                    end: crate::lsp::protocol::LspPosition {
                        line: 1,
                        character: 3,
                    },
                },
                severity: LspDiagnosticSeverity::Warning,
                message: "too long".to_string(),
                source: None,
                code: None,
            }],
        ));

        let underlined = ["first", "second", "third"]
            .iter()
            .enumerate()
            .map(|(line, content)| {
                let row = ScreenRow {
                    line_idx: Some(line),
                    row_offset: 0,
                    content: content.to_string(),
                };
                rendered_row(&editor, &row, 40).contains("\u{1b}[4:3m")
            })
            .collect::<Vec<_>>();
        assert_eq!(underlined, [true, true, false]);
    }

    #[test]
    fn test_search_match_without_diagnostic_uses_search_style_unchanged() {
        // A search match with no diagnostic must render exactly as before: dark
        // foreground on the configured highlight background, no undercurl.
        let mut editor = EditorState::new(24);
        *editor.buffer_mut() = TextBuffer::from_str("alpha beta");
        editor.set_color_capability(crate::themes::ColorCapability::Ansi256);
        editor.handle_key(termion::event::Key::Char('/'));
        for ch in "alpha".chars() {
            editor.handle_key(termion::event::Key::Char(ch));
        }
        editor.prepare_syntax_view(1);

        let theme = editor.theme();
        let search_match_bg = theme
            .search_match_style()
            .bg
            .expect("search match style must set a background");
        let search_match_fg = theme
            .search_match_style()
            .fg
            .expect("search match style must set a foreground");

        let row = ScreenRow {
            line_idx: Some(0),
            row_offset: 0,
            content: "alpha beta".to_string(),
        };
        let rendered = rendered_row(&editor, &row, 20);

        assert!(
            rendered.contains(&ansi256_bg_escape(search_match_bg)),
            "search match background must be present with no diagnostic"
        );
        assert!(
            rendered.contains(&ansi256_fg_escape(search_match_fg)),
            "search match foreground must be present with no diagnostic"
        );
        assert!(
            !rendered.contains("\u{1b}[4:3m"),
            "undercurl must not appear for a plain search match with no diagnostic"
        );
    }

    /// Count the canonical path lookups of one full frame that shows `line_count` lines.
    fn path_lookups_per_frame(line_count: usize, prepare: fn(&mut EditorState)) -> usize {
        let size = TerminalSize {
            width: 100,
            height: 40,
        };
        let mut editor = EditorState::new(size.content_height());
        *editor.buffer_mut() =
            TextBuffer::from_str(&"let value = compute(1); // note\n".repeat(line_count));
        editor.set_startup_path("/tmp/render_path_lookups.rs");
        prepare(&mut editor);
        crate::editor_state::tests::take_path_lookups();
        let _ = compose_editor_frame(&mut editor, size, &mut false);
        crate::editor_state::tests::take_path_lookups()
    }

    /// Require that drawing more rows does not look up more paths.
    fn assert_path_lookups_do_not_grow(prepare: fn(&mut EditorState)) {
        let one_line = path_lookups_per_frame(1, prepare);
        let full_screen = path_lookups_per_frame(100, prepare);
        assert_eq!(
            one_line, full_screen,
            "path lookups grow with the drawn text"
        );
        assert!(full_screen <= 4, "{full_screen} path lookups in one frame");
    }

    /// Verify that a highlighted frame looks up paths a fixed number of times.
    #[test]
    fn test_frame_path_lookups_do_not_grow_with_highlighted_text() {
        assert_path_lookups_do_not_grow(|_| {});
    }

    /// Verify that a Visual selection does not add path lookups per character.
    #[test]
    fn test_frame_path_lookups_do_not_grow_with_visual_selection() {
        assert_path_lookups_do_not_grow(|editor| {
            for character in "VG".chars() {
                editor.handle_key(Key::Char(character));
            }
        });
    }

    /// Verify that visible diagnostics do not add path lookups per character.
    #[test]
    fn test_frame_path_lookups_do_not_grow_with_diagnostics() {
        assert_path_lookups_do_not_grow(|editor| {
            let diagnostics = (0..30)
                .map(|line| (line, 4, 9, LspDiagnosticSeverity::Warning, "unused"))
                .collect();
            apply_render_test_diagnostics(editor, "/tmp/render_path_lookups.rs", diagnostics);
        });
    }

    /// Verify that settings which style plain text do not add path lookups per character.
    #[test]
    fn test_frame_path_lookups_do_not_grow_with_line_settings() {
        assert_path_lookups_do_not_grow(|editor| {
            editor.set_startup_path("/tmp/render_path_lookups.txt");
            editor.apply_config(&crate::config::ConfigSettings {
                long_line_column: Some(20),
                relative_line_numbers: Some(true),
                ..Default::default()
            });
        });
    }

    /// Hand named durations over to the performance gate, or check them against `ceiling`.
    #[cfg(all(target_os = "linux", feature = "perf-gates"))]
    pub(crate) fn report_perf_measurements(
        measurements: &[(&str, std::time::Duration)],
        ceiling: std::time::Duration,
    ) {
        match std::env::var_os("ORDEX_PERF_OUTPUT") {
            // CI measures twice on one machine, once per commit under comparison, so the
            // verdict comes from the ratio and the speed of the machine cancels out.
            Some(output_path) => {
                let mut output = json::JsonValue::new_object();
                for (metric, duration) in measurements {
                    output[*metric] = (duration.as_secs_f64() * 1000.0).into();
                }
                std::fs::write(output_path, output.dump()).expect("write perf measurements");
            }
            // A standalone run has nothing to compare against.
            None => {
                for (metric, duration) in measurements {
                    assert!(*duration <= ceiling, "{metric} took {duration:?}");
                }
            }
        }
    }

    /// Return the median time that a key and its full frame take in a file of 20,000 lines.
    ///
    /// Each sample times the frame of `measured`, then types `between` and draws without timing.
    #[cfg(all(target_os = "linux", feature = "perf-gates"))]
    fn median_frame_time(
        prepare: fn(&mut EditorState),
        measured: Key,
        between: &[Key],
    ) -> std::time::Duration {
        let size = TerminalSize {
            width: 160,
            height: 50,
        };
        let mut editor = EditorState::new(size.content_height());
        *editor.buffer_mut() =
            TextBuffer::from_str(&"let value = compute(\"text\", 1); // note\n".repeat(20_000));
        editor.set_startup_path("/tmp/frame_perf_gate.rs");
        editor.set_color_capability(crate::themes::ColorCapability::TrueColor);

        // Start below the first screen, so that moving down scrolls on every key.
        for character in "100Gzb".chars() {
            editor.handle_key(Key::Char(character));
        }
        prepare(&mut editor);
        let _ = compose_editor_frame(&mut editor, size, &mut false);
        let mut durations = (0..101)
            .map(|_| {
                let started_at = std::time::Instant::now();
                editor.handle_key(measured);
                let frame = compose_editor_frame(&mut editor, size, &mut false);
                let duration = started_at.elapsed();
                assert!(!frame.as_bytes().is_empty());
                for key in between {
                    editor.handle_key(*key);
                    let _ = compose_editor_frame(&mut editor, size, &mut false);
                }
                duration
            })
            .collect::<Vec<_>>();
        durations.sort_unstable();
        durations[durations.len() / 2]
    }

    /// Measure the frames that a user waits for while scrolling and typing.
    #[test]
    #[cfg(all(target_os = "linux", feature = "perf-gates"))]
    fn test_frame_perf_gate() {
        if cfg!(debug_assertions) {
            panic!("performance gate must run in release mode");
        }
        let down = Key::Char('j');
        let measurements = [
            (
                "frame_scroll_highlighted_ms",
                median_frame_time(|_| {}, down, &[]),
            ),
            (
                "frame_scroll_visual_selection_ms",
                median_frame_time(
                    |editor| {
                        editor.handle_key(Key::Char('V'));
                    },
                    down,
                    &[],
                ),
            ),
            (
                "frame_scroll_3000_diagnostics_ms",
                median_frame_time(
                    |editor| {
                        let diagnostics = (0..3_000)
                            .map(|line| (line, 4, 9, LspDiagnosticSeverity::Warning, "unused"))
                            .collect();
                        apply_render_test_diagnostics(
                            editor,
                            "/tmp/frame_perf_gate.rs",
                            diagnostics,
                        );
                    },
                    down,
                    &[],
                ),
            ),
            (
                "frame_move_with_relative_numbers_ms",
                median_frame_time(
                    |editor| {
                        editor.apply_config(&crate::config::ConfigSettings {
                            relative_line_numbers: Some(true),
                            ..Default::default()
                        });
                    },
                    Key::Char('k'),
                    &[down],
                ),
            ),
            (
                "frame_type_quote_ms",
                median_frame_time(
                    |editor| {
                        editor.handle_key(Key::Char('O'));
                    },
                    Key::Char('"'),
                    &[Key::Backspace],
                ),
            ),
        ];
        report_perf_measurements(&measurements, std::time::Duration::from_millis(50));
    }
}
