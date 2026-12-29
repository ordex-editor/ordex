//! Sparse record of the lexer mode in which the lines of a document start.

use super::engine::{BufferEdit, LineLexMode};
use std::collections::{BTreeMap, BTreeSet};

/// Lines between saved modes, which bounds what a lookup lexes to reach its line.
const SAVE_INTERVAL: usize = 16;

/// One line and the lexer mode in which it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LineEntry {
    /// Zero-based logical line.
    pub(super) line: usize,
    /// Mode inherited from the line above.
    pub(super) mode: LineLexMode,
}

/// Entry modes saved for some lines, and the lines where edits made them doubtful.
///
/// An edit leaves the modes saved below it in place. When lexing arrives at one of
/// them in the same mode, the text up to the next mark needs no lexing at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EntryStates {
    /// Saved entry mode by line. Line zero is always present.
    saved: BTreeMap<usize, LineLexMode>,
    /// Lines whose entry mode an edit may have changed. Every mode saved at or below the
    /// first mark is unverified.
    marks: BTreeSet<usize>,
}

impl Default for EntryStates {
    /// Build the record of a document that has nothing left to verify.
    fn default() -> Self {
        Self {
            saved: BTreeMap::from([(0, LineLexMode::Plain)]),
            marks: BTreeSet::new(),
        }
    }
}

impl EntryStates {
    /// Build the record of a document that has not been lexed.
    pub(super) fn unlexed() -> Self {
        Self {
            marks: BTreeSet::from([1]),
            ..Self::default()
        }
    }

    /// Return the first line whose entry mode is unverified, if any.
    pub(super) fn first_unverified(&self) -> Option<usize> {
        self.marks.first().copied()
    }

    /// Return the last verified entry at or before `line`.
    pub(super) fn verified_at_or_before(&self, line: usize) -> LineEntry {
        let last_verified = self
            .first_unverified()
            .map_or(line, |mark| line.min(mark.saturating_sub(1)));
        self.saved
            .range(..=last_verified)
            .next_back()
            .map(|(line, mode)| LineEntry {
                line: *line,
                mode: *mode,
            })
            .expect("line zero is always saved")
    }

    /// Return the next line below `line` whose entry mode has to be passed to `learn`.
    ///
    /// Lexing may skip the lines before it, which makes long walks cheap.
    pub(super) fn next_stop(&self, line: usize) -> usize {
        let last_saved = self.saved.range(..=line).next_back();
        let interval_end = last_saved.map_or(0, |(saved, _)| *saved) + SAVE_INTERVAL;
        self.saved
            .range(line + 1..)
            .next()
            .map_or(interval_end, |(saved, _)| interval_end.min(*saved))
    }

    /// Record an entry that was learned by lexing down to it from a verified one.
    pub(super) fn learn(&mut self, entry: LineEntry, line_count: usize) {
        let LineEntry { line, mode } = entry;
        if line >= line_count {
            // The whole document was lexed, so marks can only be past its end.
            self.marks.clear();
            return;
        }

        let known = self.saved.get(&line).copied();
        if self.first_unverified().is_some_and(|mark| mark <= line) {
            self.marks = self.marks.split_off(&(line + 1));
            // The text is unchanged down to the next mark, so an equal mode proves the rest.
            if known != Some(mode) && line + 1 < line_count {
                self.marks.insert(line + 1);
            }
        }
        let last_saved = self.saved.range(..line).next_back();
        let gap = line - last_saved.map_or(0, |(saved, _)| *saved);
        if known.is_some() || gap >= SAVE_INTERVAL {
            self.saved.insert(line, mode);
        }
    }

    /// Save a verified entry so that lookups near it can start there.
    pub(super) fn pin(&mut self, entry: LineEntry) {
        self.saved.insert(entry.line, entry.mode);
    }

    /// Move the saved modes along with their lines, and mark where `edit` made them doubtful.
    pub(super) fn apply_edit(&mut self, edit: BufferEdit) {
        let first_below = edit.new_end_line + 1;
        if edit.start_line == edit.old_end_line && edit.old_end_line == edit.new_end_line {
            // No line moves, which is the case for nearly every typed key.
            if edit.may_change_later_line_state || self.has_mark_through(edit.start_line) {
                self.marks.insert(first_below);
            }
            return;
        }

        // An entry inside the replaced lines describes text that is gone.
        let moved = |line: usize| line - edit.old_end_line + edit.new_end_line;
        let saved_below = self.saved.split_off(&(edit.start_line + 1));
        self.saved.extend(
            saved_below
                .into_iter()
                .filter(|(line, _)| *line > edit.old_end_line)
                .map(|(line, mode)| (moved(line), mode)),
        );

        // Below a mark, the edit compared exit modes that were themselves unverified.
        let doubtful = edit.may_change_later_line_state || self.has_mark_through(edit.old_end_line);
        let marks_below = self.marks.split_off(&(edit.start_line + 1));
        self.marks.extend(
            marks_below
                .into_iter()
                .filter(|line| *line > edit.old_end_line)
                .map(moved),
        );
        if doubtful {
            self.marks.insert(first_below);
        }
    }

    /// Return whether an edit marked `line` or a line above it.
    ///
    /// Returns `true` when the entry mode of `line` is unverified, and `false` when it is exact.
    fn has_mark_through(&self, line: usize) -> bool {
        self.first_unverified().is_some_and(|mark| mark <= line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify that an edit in unverified lines stays doubtful even if it reports no change.
    #[test]
    fn test_edit_below_a_mark_leaves_its_own_mark() {
        for new_end_line in [40, 41] {
            let mut states = EntryStates::unlexed();
            states.apply_edit(BufferEdit {
                start_line: 40,
                old_end_line: 40,
                new_end_line,
                may_change_later_line_state: false,
            });
            assert_eq!(
                states.marks,
                BTreeSet::from([1, new_end_line + 1]),
                "an equal mode above the edit must not prove the lines below it"
            );
        }
    }
}
