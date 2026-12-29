//! Syntax-highlighting subsystem entry points.
//!
//! This module wires together the shared profile metadata, helper predicates,
//! incremental highlighting engine, shared markup lexers, and built-in language
//! profiles.

pub(crate) mod engine;
mod entry_states;
pub(crate) mod helpers;
pub(crate) mod markup;
pub(crate) mod profile;
pub(crate) mod profiles;
pub(crate) mod todo;

#[cfg(test)]
mod literal_tests;

#[cfg(test)]
mod profile_tests;

pub(crate) use engine::{BufferEdit, HighlightSpan, ReplayedLine, SyntaxEngine};
pub(crate) use profile::{CommentStyleKind, SyntaxClass, SyntaxModifier};
