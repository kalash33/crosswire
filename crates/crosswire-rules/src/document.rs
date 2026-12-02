//! The persisted rules document, version 1 (spec §4.2): the `match_replace`
//! settings value and the import/export file.
//!
//! ```json
//! { "format": "crosswire.match-replace", "version": 1, "enabled": true,
//!   "rules": [ { "id": "01JD…", "name": "Strip CSP", "enabled": true,
//!                "target": "response-header",
//!                "match": { "type": "regex", "pattern": "^Content-Security-Policy:.*$", "case_insensitive": true },
//!                "replace": "", "applies_to": "in-scope", "comment": "" } ] }
//! ```
//!
//! - Codes are kebab-case. Unknown fields are ignored.
//! - `version` is required; any value other than 1 is refused before the rest
//!   of the document is read, so the caller can keep the stored value as is.
//! - `format` may be omitted; when present it must be
//!   `crosswire.match-replace`.
//! - A rule with an unknown `target` or `match.type` loads **disabled** and
//!   keeps its codes verbatim, so the document still loads and round-trips.
//! - Defaults for absent fields: `enabled` false (both the master switch and a
//!   rule), `name`, `replace` and `comment` empty, `case_insensitive` false,
//!   `applies_to` `in-scope`.
//!
//! Loading does not validate; call [`crate::validate`] or
//! [`RuleSet::compile`] on the result.

use core::fmt;

use serde::{Deserialize, Serialize};
use ulid::Ulid;

use crate::model::{AppliesTo, Matcher, Rule, RuleSet, Target};

/// The `format` value of a rules document.
pub const DOCUMENT_FORMAT: &str = "crosswire.match-replace";
/// The only document version this build reads and writes.
pub const DOCUMENT_VERSION: u64 = 1;

/// Why a document was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentError {
    /// Not JSON, or not the v1 shape (the serde message, with position).
    Json(String),
    /// `format` names a different document.
    WrongFormat(String),
    /// `version` is not 1.
    UnsupportedVersion(u64),
    /// A rule's `id` is not a ULID.
    BadId {
        /// The rule's position in `rules`.
        index: usize,
        /// The value as written.
        value: String,
    },
}

impl fmt::Display for DocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DocumentError::Json(e) => write!(f, "not a rules document: {e}"),
            DocumentError::WrongFormat(s) => {
                write!(f, "format is {s:?}, expected {DOCUMENT_FORMAT:?}")
            }
            DocumentError::UnsupportedVersion(v) => write!(
                f,
                "rules document version {v} is not supported (this build reads version {DOCUMENT_VERSION})"
            ),
            DocumentError::BadId { index, value } => {
                write!(f, "rule {index}: id {value:?} is not a ULID")
            }
        }
    }
}

impl std::error::Error for DocumentError {}

#[derive(Deserialize)]
struct HeadIn {
    #[serde(default)]
    format: Option<String>,
    version: u64,
}

#[derive(Deserialize)]
struct DocIn {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    rules: Vec<RuleIn>,
}

#[derive(Deserialize)]
struct RuleIn {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    enabled: bool,
    target: String,
    #[serde(rename = "match")]
    matcher: MatchIn,
    #[serde(default)]
    replace: String,
    #[serde(default)]
    applies_to: AppliesTo,
    #[serde(default)]
    comment: String,
}

#[derive(Deserialize)]
struct MatchIn {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    pattern: String,
    #[serde(default)]
    case_insensitive: bool,
}

#[derive(Serialize)]
struct DocOut<'a> {
    format: &'static str,
    version: u64,
    enabled: bool,
    rules: Vec<RuleOut<'a>>,
}

#[derive(Serialize)]
struct RuleOut<'a> {
    id: String,
    name: &'a str,
    enabled: bool,
    target: &'a str,
    #[serde(rename = "match")]
    matcher: MatchOut<'a>,
    replace: &'a str,
    applies_to: AppliesTo,
    comment: &'a str,
}

#[derive(Serialize)]
struct MatchOut<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    pattern: &'a str,
    case_insensitive: bool,
}

/// Reads a v1 rules document.
pub fn parse_document(json: &[u8]) -> Result<RuleSet, DocumentError> {
    let head: HeadIn =
        serde_json::from_slice(json).map_err(|e| DocumentError::Json(e.to_string()))?;
    if let Some(format) = head.format.filter(|f| f != DOCUMENT_FORMAT) {
        return Err(DocumentError::WrongFormat(format));
    }
    if head.version != DOCUMENT_VERSION {
        return Err(DocumentError::UnsupportedVersion(head.version));
    }
    let doc: DocIn =
        serde_json::from_slice(json).map_err(|e| DocumentError::Json(e.to_string()))?;
    let rules = doc
        .rules
        .into_iter()
        .enumerate()
        .map(|(index, r)| {
            let id = Ulid::from_string(&r.id).map_err(|_| DocumentError::BadId {
                index,
                value: r.id.clone(),
            })?;
            let matcher = match r.matcher.kind.as_str() {
                "literal" => Matcher::Literal {
                    text: r.matcher.pattern,
                    case_insensitive: r.matcher.case_insensitive,
                },
                "regex" => Matcher::Regex {
                    pattern: r.matcher.pattern,
                    case_insensitive: r.matcher.case_insensitive,
                },
                _ => Matcher::Unsupported {
                    kind: r.matcher.kind,
                    pattern: r.matcher.pattern,
                    case_insensitive: r.matcher.case_insensitive,
                },
            };
            let mut rule = Rule {
                id,
                name: r.name,
                enabled: r.enabled,
                target: Target::from_code(&r.target),
                matcher,
                replace: r.replace,
                applies_to: r.applies_to,
                comment: r.comment,
            };
            if rule.unsupported().is_some() {
                rule.enabled = false;
            }
            Ok(rule)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RuleSet {
        enabled: doc.enabled,
        rules,
    })
}

/// Writes a set as a v1 rules document (compact JSON).
pub fn document_to_string(set: &RuleSet) -> String {
    let doc = DocOut {
        format: DOCUMENT_FORMAT,
        version: DOCUMENT_VERSION,
        enabled: set.enabled,
        rules: set
            .rules
            .iter()
            .map(|r| RuleOut {
                id: r.id.to_string(),
                name: &r.name,
                enabled: r.enabled,
                target: r.target.code(),
                matcher: MatchOut {
                    kind: r.matcher.kind(),
                    pattern: r.matcher.pattern(),
                    case_insensitive: r.matcher.case_insensitive(),
                },
                replace: &r.replace,
                applies_to: r.applies_to,
                comment: &r.comment,
            })
            .collect(),
    };
    // Only strings, bools and integers: serialising cannot fail.
    serde_json::to_string(&doc).unwrap_or_default()
}
