//! Normalized LSP diagnostics used by transport, state, and rendering code.

use super::protocol::LspRange;
use std::path::PathBuf;

/// One normalized LSP diagnostic severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum LspDiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

impl LspDiagnosticSeverity {
    /// Return the stable lowercase label used in UI surfaces.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Information => "info",
            Self::Hint => "hint",
        }
    }

    /// Return the sort rank where smaller values are more severe.
    pub(crate) fn sort_rank(self) -> u8 {
        match self {
            Self::Error => 0,
            Self::Warning => 1,
            Self::Information => 2,
            Self::Hint => 3,
        }
    }
}

/// Transport path that delivered one diagnostics snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum DiagnosticTransport {
    Push,
    Pull,
}

/// One normalized diagnostic for one document range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LspDiagnostic {
    /// Zero-based diagnostic range in LSP coordinates.
    pub(crate) range: LspRange,
    /// Normalized severity used for sorting and rendering.
    pub(crate) severity: LspDiagnosticSeverity,
    /// Main human-readable diagnostic message.
    pub(crate) message: String,
    /// Optional language-server diagnostic source such as `rustc`.
    pub(crate) source: Option<String>,
    /// Optional machine-readable diagnostic code.
    pub(crate) code: Option<String>,
}

impl LspDiagnostic {
    /// Return the stable display label used by the diagnostics picker.
    pub(crate) fn display_label(&self) -> String {
        let mut label = format!(
            "{}:{} [{}] {}",
            self.range.start.line.saturating_add(1),
            self.range.start.character.saturating_add(1),
            self.severity.label(),
            self.message
        );
        if let Some(source) = &self.source {
            label.push_str(" · ");
            label.push_str(source);
        }
        if let Some(code) = &self.code {
            label.push_str(" (");
            label.push_str(code);
            label.push(')');
        }
        label
    }

    /// Return whether this diagnostic covers `line` and `character`.
    ///
    /// Returns `true` when the supplied zero-based LSP position falls within the
    /// diagnostic range, and `false` when the position lies outside the range.
    pub(crate) fn covers_position(&self, line: usize, character: usize) -> bool {
        let start = self.range.start;
        let end = self.range.end;
        if line < start.line || line > end.line {
            return false;
        }
        if start.line == end.line {
            let end_character = end.character.max(start.character.saturating_add(1));
            return line == start.line && (start.character..end_character).contains(&character);
        }
        if line == start.line {
            return character >= start.character;
        }
        if line == end.line {
            return character < end.character.max(1);
        }
        true
    }
}

/// One document-local diagnostics snapshot published by the language server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LspFileDiagnostics {
    /// Canonical filesystem path for the document.
    pub(crate) file_path: PathBuf,
    /// Transport path that produced this snapshot.
    pub(crate) transport: DiagnosticTransport,
    /// Optional document version attached to the publish event.
    pub(crate) version: Option<i32>,
    /// Ordered diagnostics for the document.
    pub(crate) diagnostics: Vec<LspDiagnostic>,
}

impl LspFileDiagnostics {
    /// Create one sorted diagnostics snapshot for a file.
    pub(crate) fn new(
        file_path: PathBuf,
        version: Option<i32>,
        diagnostics: Vec<LspDiagnostic>,
    ) -> Self {
        Self::with_transport(file_path, version, diagnostics, DiagnosticTransport::Push)
    }

    /// Create one sorted diagnostics snapshot for a file and transport path.
    pub(crate) fn with_transport(
        file_path: PathBuf,
        version: Option<i32>,
        mut diagnostics: Vec<LspDiagnostic>,
        transport: DiagnosticTransport,
    ) -> Self {
        diagnostics.sort_by_key(|diagnostic| {
            (
                diagnostic.range.start.line,
                diagnostic.range.start.character,
                diagnostic.severity.sort_rank(),
                diagnostic.message.clone(),
            )
        });
        Self {
            file_path,
            transport,
            version,
            diagnostics,
        }
    }

    /// Return whether this file currently has no diagnostics.
    ///
    /// Returns `true` when the diagnostics list is empty, and `false` when the
    /// file still has at least one active diagnostic.
    pub(crate) fn is_empty(&self) -> bool {
        self.diagnostics.is_empty()
    }

    /// Return the most severe diagnostic that starts on `line`, if any.
    pub(crate) fn line_severity(&self, line: usize) -> Option<LspDiagnosticSeverity> {
        self.diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.range.start.line == line)
            .map(|diagnostic| diagnostic.severity)
            .min()
    }

    /// Return the diagnostics whose range includes a part of `line`.
    pub(crate) fn on_line(&self, line: usize) -> LineDiagnostics<'_> {
        let diagnostics = self
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                (diagnostic.range.start.line..=diagnostic.range.end.line).contains(&line)
            })
            .collect();
        LineDiagnostics { line, diagnostics }
    }

    /// Return the next diagnostic index after `line` and `character`, if any.
    pub(crate) fn next_index_after(&self, line: usize, character: usize) -> Option<usize> {
        self.diagnostics.iter().position(|diagnostic| {
            diagnostic.range.start.line > line
                || (diagnostic.range.start.line == line
                    && diagnostic.range.start.character > character)
        })
    }

    /// Return the previous diagnostic index before `line` and `character`, if any.
    pub(crate) fn previous_index_before(&self, line: usize, character: usize) -> Option<usize> {
        self.diagnostics
            .iter()
            .enumerate()
            .rev()
            .find(|(_, diagnostic)| {
                diagnostic.range.start.line < line
                    || (diagnostic.range.start.line == line
                        && diagnostic.range.start.character < character)
            })
            .map(|(index, _)| index)
    }
}

/// The diagnostics that touch one line, so that asking about its cells skips all the others.
#[derive(Debug, Default)]
pub(crate) struct LineDiagnostics<'a> {
    /// Zero-based line that the diagnostics touch.
    line: usize,
    /// Diagnostics that start on, end on or span the line.
    diagnostics: Vec<&'a LspDiagnostic>,
}

impl LineDiagnostics<'_> {
    /// Return whether no diagnostic touches the line.
    ///
    /// Returns `true` when every cell of the line is free of diagnostics, and
    /// `false` when at least one diagnostic touches the line.
    pub(crate) fn is_empty(&self) -> bool {
        self.diagnostics.is_empty()
    }

    /// Return the most severe diagnostic covering `character` on the line, if any.
    pub(crate) fn severity_at(&self, character: usize) -> Option<LspDiagnosticSeverity> {
        self.diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.covers_position(self.line, character))
            .map(|diagnostic| diagnostic.severity)
            .min()
    }
}

/// Return whether one incoming diagnostics update should be ignored.
///
/// Returns `true` when the incoming snapshot is older than the stored snapshot or
/// would clear the stored snapshot with an empty mixed-transport or unversioned
/// update that is not newer, and `false` when the update should replace the
/// stored snapshot.
pub(crate) fn should_ignore_update(
    existing: &LspFileDiagnostics,
    update: &LspFileDiagnostics,
) -> bool {
    // Older snapshots must never replace a newer stored view of the same file.
    matches!((update.version, existing.version), (Some(new), Some(old)) if new < old)
        // Empty diagnostics that arrive through a different transport can race a
        // still-valid snapshot, so only let that clear win when it is explicitly
        // newer than the diagnostics already stored for the document.
        || (existing.transport != update.transport
            && update.is_empty()
            && !matches!((update.version, existing.version), (Some(new), Some(old)) if new > old))
        // Unversioned empty clears are too ambiguous once a versioned snapshot is
        // present, because the client cannot prove they belong to the latest text.
        || (update.version.is_none() && existing.version.is_some() && update.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::protocol::LspPosition;

    /// Build one diagnostic with the supplied start and end coordinates.
    fn diagnostic(
        line: usize,
        start: usize,
        end: usize,
        severity: LspDiagnosticSeverity,
    ) -> LspDiagnostic {
        LspDiagnostic {
            range: LspRange {
                start: LspPosition {
                    line,
                    character: start,
                },
                end: LspPosition {
                    line,
                    character: end,
                },
            },
            severity,
            message: format!("diagnostic-{line}-{start}"),
            source: None,
            code: None,
        }
    }

    /// Verify coverage queries respect the diagnostic range and severity ordering.
    #[test]
    fn test_file_diagnostics_report_line_and_position_severity() {
        let diagnostics = LspFileDiagnostics::new(
            PathBuf::from("/tmp/main.rs"),
            None,
            vec![
                diagnostic(1, 4, 9, LspDiagnosticSeverity::Warning),
                diagnostic(1, 4, 7, LspDiagnosticSeverity::Error),
            ],
        );

        assert_eq!(
            diagnostics.line_severity(1),
            Some(LspDiagnosticSeverity::Error)
        );
        let line = diagnostics.on_line(1);
        assert_eq!(line.severity_at(5), Some(LspDiagnosticSeverity::Error));
        assert_eq!(line.severity_at(8), Some(LspDiagnosticSeverity::Warning));
        assert_eq!(line.severity_at(12), None);
        assert!(diagnostics.on_line(0).is_empty());
    }

    /// Verify a diagnostic that spans several lines covers the right cells of each of them.
    #[test]
    fn test_line_diagnostics_cover_every_line_of_a_multi_line_range() {
        let mut spanning = diagnostic(1, 4, 2, LspDiagnosticSeverity::Warning);
        spanning.range.end.line = 3;
        let diagnostics = LspFileDiagnostics::new(
            PathBuf::from("/tmp/main.rs"),
            None,
            vec![spanning, diagnostic(3, 1, 5, LspDiagnosticSeverity::Error)],
        );

        // Build one text row per line, with the initial of the severity of each cell.
        let covered = |line: usize| -> String {
            let line = diagnostics.on_line(line);
            (0..6)
                .map(|character| match line.severity_at(character) {
                    Some(LspDiagnosticSeverity::Error) => 'E',
                    Some(LspDiagnosticSeverity::Warning) => 'W',
                    Some(LspDiagnosticSeverity::Information | LspDiagnosticSeverity::Hint)
                    | None => '.',
                })
                .collect()
        };
        assert_eq!(covered(0), "......");
        assert_eq!(covered(1), "....WW");
        assert_eq!(covered(2), "WWWWWW");
        assert_eq!(covered(3), "WEEEE.");
        assert_eq!(covered(4), "......");
    }

    /// Verify next and previous navigation use the sorted diagnostic order.
    #[test]
    fn test_file_diagnostics_find_next_and_previous_indices() {
        let diagnostics = LspFileDiagnostics::new(
            PathBuf::from("/tmp/main.rs"),
            None,
            vec![
                diagnostic(2, 3, 8, LspDiagnosticSeverity::Hint),
                diagnostic(0, 5, 8, LspDiagnosticSeverity::Error),
                diagnostic(1, 2, 6, LspDiagnosticSeverity::Warning),
            ],
        );

        assert_eq!(diagnostics.next_index_after(0, 0), Some(0));
        assert_eq!(diagnostics.next_index_after(0, 5), Some(1));
        assert_eq!(diagnostics.next_index_after(2, 3), None);
        assert_eq!(diagnostics.previous_index_before(2, 3), Some(1));
        assert_eq!(diagnostics.previous_index_before(1, 2), Some(0));
        assert_eq!(diagnostics.previous_index_before(0, 5), None);
    }

    /// Verify same-version empty mixed-transport updates are rejected.
    #[test]
    fn test_should_ignore_update_rejects_same_version_empty_mixed_transport_clear() {
        let existing = LspFileDiagnostics::new(
            PathBuf::from("/tmp/main.rs"),
            Some(3),
            vec![diagnostic(0, 1, 2, LspDiagnosticSeverity::Error)],
        );
        // Same-version empty pull results may race a still-valid push snapshot.
        let update = LspFileDiagnostics::with_transport(
            PathBuf::from("/tmp/main.rs"),
            Some(3),
            Vec::new(),
            DiagnosticTransport::Pull,
        );

        assert!(should_ignore_update(&existing, &update));
    }

    /// Verify newer empty mixed-transport updates may clear older diagnostics.
    #[test]
    fn test_should_ignore_update_allows_newer_mixed_transport_clear() {
        let existing = LspFileDiagnostics::new(
            PathBuf::from("/tmp/main.rs"),
            Some(3),
            vec![diagnostic(0, 1, 2, LspDiagnosticSeverity::Error)],
        );
        // A newer saved version must be allowed to clear an older mixed-transport snapshot.
        let update = LspFileDiagnostics::with_transport(
            PathBuf::from("/tmp/main.rs"),
            Some(4),
            Vec::new(),
            DiagnosticTransport::Pull,
        );

        assert!(!should_ignore_update(&existing, &update));
    }
}
