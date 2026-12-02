//! The replacement template (D6).
//!
//! | Text | Meaning |
//! |---|---|
//! | `$$` | a literal `$` |
//! | `$N`, `$NN` | capture group *N* (at most two digits: `$123` is group 12 then `3`) |
//! | `${N}` | capture group *N*, 0 to 99 (above 99 is refused) |
//! | `${ident}` | **reserved** for v0.3 variables; refused with `variables_not_supported` |
//! | any other `$` | a literal `$` (a trailing `$`, `$a`, `${`, `${x`, `${x-y}`) |
//!
//! The same parser serves literal and regex rules (a literal rule has only
//! `$0`), so a template written today keeps its meaning when variables arrive.
//! Named-group references are not supported: in the `regex` crate `${name}`
//! would mean a named capture, and the product spec reserves that syntax for
//! session variables.

use core::fmt;

use regex::bytes::Captures;

/// The highest group number a template may reference.
pub const MAX_GROUP: u32 = 99;

/// One piece of a parsed template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
    /// Bytes copied as they are.
    Literal(Vec<u8>),
    /// The bytes of capture group *N* (empty when the group did not
    /// participate in the match).
    Group(u8),
}

/// Why a template was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplateError {
    /// `${ident}`: reserved for v0.3 variables.
    VariablesNotSupported {
        /// The identifier inside the braces.
        name: String,
    },
    /// `${N}` with *N* above 99.
    GroupOutOfRange {
        /// The group number as written (saturated at `u32::MAX`).
        group: u32,
    },
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TemplateError::VariablesNotSupported { name } => write!(
                f,
                "${{{name}}} is reserved for variables, which this version does not support; write $${{{name}}} for the literal text"
            ),
            TemplateError::GroupOutOfRange { group } => {
                write!(f, "group {group} is out of range (0 to {MAX_GROUP})")
            }
        }
    }
}

impl std::error::Error for TemplateError {}

/// A parsed replacement template.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Template {
    pieces: Vec<Piece>,
}

impl Template {
    /// Parses a template.
    pub fn parse(text: &str) -> Result<Template, TemplateError> {
        let s = text.as_bytes();
        let mut pieces = Vec::new();
        let mut lit: Vec<u8> = Vec::new();
        let mut i = 0;
        while i < s.len() {
            let b = s[i];
            if b != b'$' {
                lit.push(b);
                i += 1;
                continue;
            }
            match s.get(i + 1) {
                Some(b'$') => {
                    lit.push(b'$');
                    i += 2;
                }
                Some(d) if d.is_ascii_digit() => {
                    let mut n = u32::from(d - b'0');
                    let mut j = i + 2;
                    if let Some(d2) = s.get(j).filter(|c| c.is_ascii_digit()) {
                        n = n * 10 + u32::from(d2 - b'0');
                        j += 1;
                    }
                    flush(&mut pieces, &mut lit);
                    pieces.push(Piece::Group(n as u8));
                    i = j;
                }
                Some(b'{') => match braced(&s[i + 2..])? {
                    Some((group, used)) => {
                        flush(&mut pieces, &mut lit);
                        pieces.push(Piece::Group(group));
                        i += 2 + used;
                    }
                    None => {
                        lit.push(b'$');
                        i += 1;
                    }
                },
                _ => {
                    lit.push(b'$');
                    i += 1;
                }
            }
        }
        flush(&mut pieces, &mut lit);
        Ok(Template { pieces })
    }

    /// The parsed pieces, in order. Adjacent literal bytes are merged.
    pub fn pieces(&self) -> &[Piece] {
        &self.pieces
    }

    /// Whether the template expands to nothing for every match.
    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// The highest group referenced, or `None` when there is none.
    pub fn max_group(&self) -> Option<u8> {
        self.pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Group(g) => Some(*g),
                Piece::Literal(_) => None,
            })
            .max()
    }

    /// The length of [`expand`](Self::expand)'s output for one match,
    /// computed without writing it.
    pub fn expanded_len(&self, caps: &Captures<'_>) -> usize {
        self.pieces
            .iter()
            .map(|p| match p {
                Piece::Literal(b) => b.len(),
                Piece::Group(g) => caps.get(usize::from(*g)).map_or(0, |m| m.len()),
            })
            .fold(0usize, usize::saturating_add)
    }

    /// Appends the expansion for one match to `out`. A group that did not
    /// participate in the match, or that the pattern does not have, expands
    /// to nothing (validation refuses the latter up front).
    pub fn expand(&self, caps: &Captures<'_>, out: &mut Vec<u8>) {
        for p in &self.pieces {
            match p {
                Piece::Literal(b) => out.extend_from_slice(b),
                Piece::Group(g) => {
                    if let Some(m) = caps.get(usize::from(*g)) {
                        out.extend_from_slice(m.as_bytes());
                    }
                }
            }
        }
    }
}

fn flush(pieces: &mut Vec<Piece>, lit: &mut Vec<u8>) {
    if !lit.is_empty() {
        pieces.push(Piece::Literal(core::mem::take(lit)));
    }
}

/// Parses the text after `${`. `Ok(Some((group, used)))` for `N}` with
/// `used` counting the digits and the brace; `Ok(None)` when the `$` is
/// literal.
fn braced(rest: &[u8]) -> Result<Option<(u8, usize)>, TemplateError> {
    let Some(close) = rest.iter().position(|&c| c == b'}') else {
        return Ok(None);
    };
    let inner = &rest[..close];
    if inner.is_empty() {
        return Ok(None);
    }
    if inner.iter().all(u8::is_ascii_digit) {
        let group = inner.iter().fold(0u32, |n, d| {
            n.saturating_mul(10).saturating_add(u32::from(d - b'0'))
        });
        if group > MAX_GROUP {
            return Err(TemplateError::GroupOutOfRange { group });
        }
        return Ok(Some((group as u8, close + 1)));
    }
    let ident_start = inner[0].is_ascii_alphabetic() || inner[0] == b'_';
    if ident_start
        && inner
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_')
    {
        // `inner` is ASCII, so this cannot fail.
        let name = String::from_utf8_lossy(inner).into_owned();
        return Err(TemplateError::VariablesNotSupported { name });
    }
    Ok(None)
}
