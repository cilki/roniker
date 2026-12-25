//! The rules a field's value has to satisfy beyond fitting its type, as
//! [garde](https://github.com/jprochazk/garde) attributes declare them.

use serde::{Deserialize, Serialize};
use std::fmt;

/// One rule on a field's value. Its [`Display`](fmt::Display) form completes a
/// sentence about the value: `must be at least 1024`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rule {
    /// `range(min = 1, max = 10)`: a number within these bounds, inclusive.
    Range {
        min: Option<Bound>,
        max: Option<Bound>,
    },
    /// `length(chars, min = 1, max = 10)`: a string or a collection whose
    /// length is within these bounds, inclusive.
    Length {
        mode: LengthMode,
        min: Option<Bound>,
        max: Option<Bound>,
    },
    /// `ascii`
    Ascii,
    /// `alphanumeric`
    Alphanumeric,
    /// `prefix("...")`
    Prefix(String),
    /// `suffix("...")`
    Suffix(String),
    /// `contains("...")`
    Contains(String),
    /// `inner(...)`: rules on each element of a `Vec` or an array, or on what
    /// an `Option` holds.
    Inner(Vec<Rule>),
    /// A rule the server shows but can't check, as the source spells it:
    /// `custom(is_reachable)`.
    Unchecked(String),
}

/// One end of a [`Rule::Range`] or a [`Rule::Length`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Bound {
    /// A number in plain decimal: `1024`, `-0.5`. Kept as text, since the type
    /// it is compared as is the field's.
    Literal(String),
    /// Any other expression, such as the name of a constant. It is shown, but
    /// the analyzer doesn't evaluate Rust, so nothing is held to it.
    Expression(String),
}

/// What a [`Rule::Length`] counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LengthMode {
    /// The bytes of a string, or the elements of a collection.
    #[default]
    Simple,
    Bytes,
    Chars,
    /// Shown but not checked, as telling graphemes apart takes Unicode's
    /// segmentation tables.
    Graphemes,
    Utf16,
}

impl fmt::Display for Bound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Literal(text) | Self::Expression(text) => f.write_str(text),
        }
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Range { min, max } => {
                f.write_str("must be ")?;
                write_bounds(f, min.as_ref(), max.as_ref())
            }
            Self::Length { mode, min, max } => {
                f.write_str(match mode {
                    LengthMode::Simple => "must have a length of ",
                    LengthMode::Bytes => "must have a length in bytes of ",
                    LengthMode::Chars => "must have a length in characters of ",
                    LengthMode::Graphemes => "must have a length in graphemes of ",
                    LengthMode::Utf16 => "must have a length in UTF-16 code units of ",
                })?;
                write_bounds(f, min.as_ref(), max.as_ref())
            }
            Self::Ascii => f.write_str("must be ASCII"),
            Self::Alphanumeric => f.write_str("must be alphanumeric"),
            Self::Prefix(prefix) => write!(f, "must start with {prefix:?}"),
            Self::Suffix(suffix) => write!(f, "must end with {suffix:?}"),
            Self::Contains(part) => write!(f, "must contain {part:?}"),
            Self::Inner(rules) => {
                for (i, rule) in rules.iter().enumerate() {
                    let separator = if i == 0 { "" } else { "; " };
                    write!(f, "{separator}each value inside {rule}")?;
                }
                Ok(())
            }
            Self::Unchecked(source) => {
                write!(f, "must satisfy `{source}` (checked by the application)")
            }
        }
    }
}

fn write_bounds(
    f: &mut fmt::Formatter<'_>,
    min: Option<&Bound>,
    max: Option<&Bound>,
) -> fmt::Result {
    match (min, max) {
        (Some(min), Some(max)) if min == max => write!(f, "exactly {min}"),
        (Some(min), Some(max)) => write!(f, "between {min} and {max}"),
        (Some(min), None) => write!(f, "at least {min}"),
        (None, Some(max)) => write!(f, "at most {max}"),
        (None, None) => f.write_str("anything"),
    }
}
