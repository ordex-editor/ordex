//! Styling of the cells of one screen row.

use crate::editor_state::{EditorState, MatchColumns, SearchHighlightSpan};
use crate::lsp::{LineDiagnostics, LspFileDiagnostics};
use crate::syntax::HighlightSpan;
use crate::tui::{CellDecorations, CellStyle};
use std::borrow::Cow;
use std::ops::Range;

/// Everything that styles the cells of one line, looked up once for the whole row.
///
/// It keeps no reference to the editor, so styling a cell cannot look anything up in it.
pub(super) struct RowStyles<'a> {
    /// Whether the row belongs to the cursor's line.
    current_line: bool,
    /// Columns inside the Visual selection.
    selection: Option<Range<usize>>,
    /// Columns of the visible matching delimiters.
    matches: Vec<MatchColumns>,
    /// Diagnostics that touch the line.
    diagnostics: LineDiagnostics<'a>,
    /// Display column after which text counts as too long.
    long_line_column: Option<usize>,
    /// Syntax highlighting.
    syntax: Spans<'a, HighlightSpan>,
    /// Visible search results.
    search: Spans<'a, SearchHighlightSpan>,
    /// Highlights of the substitution being typed.
    preview: Spans<'a, SearchHighlightSpan>,
}

impl<'a> RowStyles<'a> {
    /// Look up what styles the cells of `line_idx`.
    pub(super) fn new(
        editor: &'a EditorState,
        diagnostics: Option<&'a LspFileDiagnostics>,
        line_idx: usize,
        current_line: bool,
    ) -> Self {
        Self {
            current_line,
            selection: editor.selection_columns_on_line(line_idx),
            matches: editor.visible_match_on_line(line_idx),
            diagnostics: diagnostics
                .map(|diagnostics| diagnostics.on_line(line_idx))
                .unwrap_or_default(),
            long_line_column: editor.long_line_column(),
            syntax: Spans::new(editor.render_syntax_spans_for_line(line_idx)),
            search: Spans::new(editor.visible_search_match_spans(line_idx).into()),
            preview: Spans::new(editor.visible_substitute_preview_spans(line_idx).into()),
        }
    }

    /// Return whether every cell of the row has the same plain style.
    ///
    /// Returns `true` when nothing styles single cells, so the row can be drawn as
    /// one run of text, and `false` when each cell has to ask for its own style.
    pub(super) fn is_plain(&self) -> bool {
        self.selection.is_none()
            && self.matches.is_empty()
            && self.diagnostics.is_empty()
            && self.long_line_column.is_none()
            && self.syntax.spans.is_empty()
            && self.search.spans.is_empty()
            && self.preview.spans.is_empty()
    }

    /// Return whether the selection includes `column`.
    ///
    /// Returns `true` for a selected cell, and for column zero of an empty line whose
    /// line break is selected. Returns `false` for every other cell.
    pub(super) fn selects(&self, column: usize) -> bool {
        self.selection
            .as_ref()
            .is_some_and(|columns| columns.contains(&column))
    }

    /// Return the style of the cell that shows `column` of the line at `display_column`.
    ///
    /// Cells must be asked for from left to right.
    pub(super) fn style_at(&mut self, column: usize, display_column: usize) -> CellStyle {
        let match_role = self
            .matches
            .iter()
            .find(|matched| matched.columns.contains(&column))
            .map(|matched| matched.role);
        // Both lists have to advance, so neither lookup may be skipped.
        let search_match = self.search.covering(column).is_some();
        let preview_match = self.preview.covering(column).is_some();
        let decorations = CellDecorations::new(
            match_role,
            search_match || preview_match,
            self.long_line_column
                .is_some_and(|limit| display_column >= limit),
            self.diagnostics.severity_at(column),
        );
        let selected = self.selects(column);
        let syntax_span = self.syntax.covering(column);
        CellStyle::from_syntax(
            syntax_span.map(|span| span.class),
            syntax_span.and_then(|span| span.modifier),
            selected,
            self.current_line,
            decorations,
        )
    }
}

/// A range of columns that styles text.
trait ColumnSpan: Clone {
    /// Return the columns that the span covers.
    fn columns(&self) -> Range<usize>;
}

impl ColumnSpan for HighlightSpan {
    /// Return the highlighted columns.
    fn columns(&self) -> Range<usize> {
        self.start_col..self.end_col
    }
}

impl ColumnSpan for SearchHighlightSpan {
    /// Return the columns of the search result.
    fn columns(&self) -> Range<usize> {
        self.start_col..self.end_col
    }
}

/// Spans in column order, read from left to right.
struct Spans<'a, Span: ColumnSpan> {
    /// Every span of the line.
    spans: Cow<'a, [Span]>,
    /// Index of the first span that ends after the last requested column.
    next: usize,
}

impl<'a, Span: ColumnSpan> Spans<'a, Span> {
    /// Start reading `spans` from the first column.
    fn new(spans: Cow<'a, [Span]>) -> Self {
        Self { spans, next: 0 }
    }

    /// Return the span that covers `column`, which must not be left of an earlier request.
    fn covering(&mut self, column: usize) -> Option<&Span> {
        // A span that ends at or before this column cannot cover a later one either.
        while self
            .spans
            .get(self.next)
            .is_some_and(|span| span.columns().end <= column)
        {
            self.next += 1;
        }
        self.spans
            .get(self.next)
            .filter(|span| span.columns().contains(&column))
    }
}
