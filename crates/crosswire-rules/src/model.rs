//! The rule model: an ordered, switchable list of match-and-replace rules.

use crosswire_model::ScopeState;
use ulid::Ulid;

/// The message a rule applies to.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    /// The request, as it travels from the client to the upstream.
    Request,
    /// The response, as it travels from the upstream to the client.
    Response,
}

impl Side {
    /// `0` for the request side, `1` for the response side.
    pub const fn index(self) -> usize {
        match self {
            Side::Request => 0,
            Side::Response => 1,
        }
    }
}

/// The part of a message a rule matches against.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    /// The start line, without its terminator.
    FirstLine,
    /// Each header field line separately, without its terminator.
    Header,
    /// The whole body, de-chunked.
    Body,
}

/// What a rule rewrites.
///
/// [`Target::Unsupported`] keeps a target code this build does not know (one
/// written by a newer version). Such a rule always loads disabled and is never
/// compiled; it round-trips through the document unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    /// `request-first-line`.
    RequestFirstLine,
    /// `request-header`.
    RequestHeader,
    /// `request-body`.
    RequestBody,
    /// `response-first-line`.
    ResponseFirstLine,
    /// `response-header`.
    ResponseHeader,
    /// `response-body`.
    ResponseBody,
    /// A target code this build does not support, kept verbatim.
    Unsupported(String),
}

impl Target {
    /// Every supported target, in index order.
    pub const ALL: [Target; 6] = [
        Target::RequestFirstLine,
        Target::RequestHeader,
        Target::RequestBody,
        Target::ResponseFirstLine,
        Target::ResponseHeader,
        Target::ResponseBody,
    ];

    /// Parses a kebab-case target code. An unknown code gives
    /// [`Target::Unsupported`].
    pub fn from_code(code: &str) -> Target {
        match code {
            "request-first-line" => Target::RequestFirstLine,
            "request-header" => Target::RequestHeader,
            "request-body" => Target::RequestBody,
            "response-first-line" => Target::ResponseFirstLine,
            "response-header" => Target::ResponseHeader,
            "response-body" => Target::ResponseBody,
            other => Target::Unsupported(other.to_owned()),
        }
    }

    /// The kebab-case code of this target.
    pub fn code(&self) -> &str {
        match self {
            Target::RequestFirstLine => "request-first-line",
            Target::RequestHeader => "request-header",
            Target::RequestBody => "request-body",
            Target::ResponseFirstLine => "response-first-line",
            Target::ResponseHeader => "response-header",
            Target::ResponseBody => "response-body",
            Target::Unsupported(code) => code,
        }
    }

    /// The side this target applies to, or `None` when unsupported.
    pub fn side(&self) -> Option<Side> {
        match self {
            Target::RequestFirstLine | Target::RequestHeader | Target::RequestBody => {
                Some(Side::Request)
            }
            Target::ResponseFirstLine | Target::ResponseHeader | Target::ResponseBody => {
                Some(Side::Response)
            }
            Target::Unsupported(_) => None,
        }
    }

    /// The message part this target matches, or `None` when unsupported.
    pub fn part(&self) -> Option<Part> {
        match self {
            Target::RequestFirstLine | Target::ResponseFirstLine => Some(Part::FirstLine),
            Target::RequestHeader | Target::ResponseHeader => Some(Part::Header),
            Target::RequestBody | Target::ResponseBody => Some(Part::Body),
            Target::Unsupported(_) => None,
        }
    }

    /// The position of this target in [`Target::ALL`], or `None` when
    /// unsupported.
    pub fn index(&self) -> Option<usize> {
        Target::ALL.iter().position(|t| t == self)
    }

    /// Whether this target rewrites the head (start line or a header line).
    pub fn is_head(&self) -> bool {
        matches!(self.part(), Some(Part::FirstLine | Part::Header))
    }
}

/// How a rule finds the bytes to replace.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Matcher {
    /// The UTF-8 bytes of `text`, optionally ASCII-case-insensitive.
    Literal {
        /// The text to find.
        text: String,
        /// Fold ASCII letters only.
        case_insensitive: bool,
    },
    /// A `regex::bytes` pattern (Unicode mode on), optionally
    /// case-insensitive.
    Regex {
        /// The pattern.
        pattern: String,
        /// Compile with the `i` flag.
        case_insensitive: bool,
    },
    /// A `match.type` this build does not support, kept verbatim. Such a rule
    /// always loads disabled and is never compiled.
    Unsupported {
        /// The unknown `match.type` code.
        kind: String,
        /// The `match.pattern` as written.
        pattern: String,
        /// The `match.case_insensitive` flag as written.
        case_insensitive: bool,
    },
}

impl Matcher {
    /// The `match.type` code.
    pub fn kind(&self) -> &str {
        match self {
            Matcher::Literal { .. } => "literal",
            Matcher::Regex { .. } => "regex",
            Matcher::Unsupported { kind, .. } => kind,
        }
    }

    /// The `match.pattern` text (the literal text or the regex pattern).
    pub fn pattern(&self) -> &str {
        match self {
            Matcher::Literal { text, .. } => text,
            Matcher::Regex { pattern, .. } | Matcher::Unsupported { pattern, .. } => pattern,
        }
    }

    /// The `match.case_insensitive` flag.
    pub fn case_insensitive(&self) -> bool {
        match self {
            Matcher::Literal {
                case_insensitive, ..
            }
            | Matcher::Regex {
                case_insensitive, ..
            }
            | Matcher::Unsupported {
                case_insensitive, ..
            } => *case_insensitive,
        }
    }
}

/// Which exchanges a rule applies to (D14).
#[derive(
    Copy, Clone, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum AppliesTo {
    /// Scope state `In`, or `Empty` (no scope configured counts as in-scope).
    /// `Out`, `HostMismatch` and `Unknown` do not match.
    #[default]
    InScope,
    /// Every exchange, whatever its scope state.
    All,
}

impl AppliesTo {
    /// Whether an exchange with this scope state is covered.
    pub fn matches(self, scope: ScopeState) -> bool {
        match self {
            AppliesTo::All => true,
            AppliesTo::InScope => matches!(scope, ScopeState::In | ScopeState::Empty),
        }
    }
}

/// One match-and-replace rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    /// Stable id, recorded as `ChangeReason::MatchReplace { rule }`.
    pub id: Ulid,
    /// Display name (at most 128 bytes).
    pub name: String,
    /// Whether the rule runs.
    pub enabled: bool,
    /// What the rule rewrites.
    pub target: Target,
    /// How the rule finds the bytes to replace.
    pub matcher: Matcher,
    /// The replacement template (see [`crate::Template`]).
    pub replace: String,
    /// Which exchanges the rule applies to.
    pub applies_to: AppliesTo,
    /// Free-form note (at most 1 KiB).
    pub comment: String,
}

impl Rule {
    /// The field that makes this rule unsupported (`"target"` or
    /// `"match.type"`), or `None` when this build can run it.
    pub fn unsupported(&self) -> Option<&'static str> {
        if matches!(self.target, Target::Unsupported(_)) {
            Some("target")
        } else if matches!(self.matcher, Matcher::Unsupported { .. }) {
            Some("match.type")
        } else {
            None
        }
    }
}

/// The ordered rule list plus the master switch. Order is priority: rule *k*
/// sees the output of rule *k-1*.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuleSet {
    /// The master switch.
    pub enabled: bool,
    /// The rules, in application order.
    pub rules: Vec<Rule>,
}
