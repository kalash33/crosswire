//! Validation: size limits, templates and regex compile limits (spec §5.1,
//! §7.2-§7.3, D11).

use core::fmt;
use std::collections::HashSet;

use ulid::Ulid;

use crate::compile::{build_regex, BuildError};
use crate::model::{Part, Rule, RuleSet};
use crate::template::{Template, TemplateError};

/// The limits a rule set is validated and applied against. The defaults are
/// the documented constants (format.md "Match-and-replace rules document");
/// fields exist so tests can tighten them, never to loosen them in a build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleLimits {
    /// Rules per document.
    pub max_rules: usize,
    /// `match.pattern` length in bytes.
    pub max_pattern: usize,
    /// `replace` length in bytes.
    pub max_replacement: usize,
    /// `name` length in bytes.
    pub max_name: usize,
    /// `comment` length in bytes.
    pub max_comment: usize,
    /// `RegexBuilder::size_limit` per rule.
    pub regex_size_limit: usize,
    /// `RegexBuilder::dfa_size_limit` per rule.
    pub regex_dfa_size_limit: usize,
    /// `RegexBuilder::nest_limit` per rule.
    pub regex_nest_limit: u32,
    /// Compiled size of every enabled rule's regex together.
    pub set_size_limit: usize,
    /// Hits per rule per message.
    pub max_hits: u32,
    /// Extra bytes a body may grow by, on top of `max(input, hold limit)`.
    pub body_growth: usize,
    /// `before` plus `after` bytes recorded per message (D8).
    pub max_diff_bytes: usize,
}

impl RuleLimits {
    /// Rules per document.
    pub const MAX_RULES: usize = 256;
    /// Pattern length (4 KiB).
    pub const MAX_PATTERN: usize = 4 * 1024;
    /// Replacement length (64 KiB).
    pub const MAX_REPLACEMENT: usize = 64 * 1024;
    /// Name length (128 bytes).
    pub const MAX_NAME: usize = 128;
    /// Comment length (1 KiB).
    pub const MAX_COMMENT: usize = 1024;
    /// Compiled size per regex (1 MiB).
    pub const REGEX_SIZE_LIMIT: usize = 1 << 20;
    /// Lazy-DFA cache per regex (2 MiB).
    pub const REGEX_DFA_SIZE_LIMIT: usize = 2 << 20;
    /// Regex nesting depth.
    pub const REGEX_NEST_LIMIT: u32 = 64;
    /// Compiled size of the whole set (16 MiB).
    pub const SET_SIZE_LIMIT: usize = 16 << 20;
    /// Hits per rule per message.
    pub const MAX_HITS: u32 = 10_000;
    /// Body growth allowance (1 MiB).
    pub const BODY_GROWTH: usize = 1 << 20;
    /// Diff bytes per message (1 MiB).
    pub const MAX_DIFF_BYTES: usize = 1 << 20;
}

impl Default for RuleLimits {
    fn default() -> Self {
        RuleLimits {
            max_rules: Self::MAX_RULES,
            max_pattern: Self::MAX_PATTERN,
            max_replacement: Self::MAX_REPLACEMENT,
            max_name: Self::MAX_NAME,
            max_comment: Self::MAX_COMMENT,
            regex_size_limit: Self::REGEX_SIZE_LIMIT,
            regex_dfa_size_limit: Self::REGEX_DFA_SIZE_LIMIT,
            regex_nest_limit: Self::REGEX_NEST_LIMIT,
            set_size_limit: Self::SET_SIZE_LIMIT,
            max_hits: Self::MAX_HITS,
            body_growth: Self::BODY_GROWTH,
            max_diff_bytes: Self::MAX_DIFF_BYTES,
        }
    }
}

/// A stable validation error code (the API's `422 rules_invalid` list).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
    /// More than [`RuleLimits::MAX_RULES`] rules.
    TooManyRules,
    /// `name` too long.
    NameTooLong,
    /// `comment` too long.
    CommentTooLong,
    /// `match.pattern` too long.
    PatternTooLong,
    /// `replace` too long.
    ReplacementTooLong,
    /// The pattern does not parse (including nesting past the limit,
    /// look-around and backreferences).
    RegexInvalid,
    /// The pattern compiles past the per-rule limit, or the set past its limit.
    RegexTooBig,
    /// A head-target replacement contains CR or LF.
    CrlfInHeadReplacement,
    /// A first-line rule with an empty replacement.
    EmptyFirstLine,
    /// `${ident}` in the replacement.
    VariablesNotSupported,
    /// The replacement names a group the pattern does not have, or above 99.
    BadGroupRef,
    /// An enabled rule with a `target` or `match.type` this build does not support.
    UnknownTarget,
    /// Two rules share an id.
    DuplicateId,
}

impl ErrorCode {
    /// The snake_case wire code.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::TooManyRules => "too_many_rules",
            ErrorCode::NameTooLong => "name_too_long",
            ErrorCode::CommentTooLong => "comment_too_long",
            ErrorCode::PatternTooLong => "pattern_too_long",
            ErrorCode::ReplacementTooLong => "replacement_too_long",
            ErrorCode::RegexInvalid => "regex_invalid",
            ErrorCode::RegexTooBig => "regex_too_big",
            ErrorCode::CrlfInHeadReplacement => "crlf_in_head_replacement",
            ErrorCode::EmptyFirstLine => "empty_first_line",
            ErrorCode::VariablesNotSupported => "variables_not_supported",
            ErrorCode::BadGroupRef => "bad_group_ref",
            ErrorCode::UnknownTarget => "unknown_target",
            ErrorCode::DuplicateId => "duplicate_id",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One validation error. A `message` may quote part of the pattern (regex
/// syntax errors do), so callers return it to the requester but never log it
/// or put it in audit detail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleError {
    /// The rule, or `None` for a set-level error.
    pub rule_id: Option<Ulid>,
    /// The document field: `rules`, `id`, `name`, `comment`, `target`,
    /// `match.type`, `match.pattern` or `replace`.
    pub field: &'static str,
    /// The stable code.
    pub code: ErrorCode,
    /// A human-readable explanation.
    pub message: String,
}

impl fmt::Display for RuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.rule_id {
            Some(id) => write!(f, "rule {id}: {}: {}", self.field, self.message),
            None => write!(f, "{}: {}", self.field, self.message),
        }
    }
}

impl std::error::Error for RuleError {}

/// Validates a rule set without keeping the compiled form. Equivalent to
/// `set.compile(limits).map(drop)`.
pub fn validate(set: &RuleSet, limits: &RuleLimits) -> Result<(), Vec<RuleError>> {
    set.compile(limits).map(drop)
}

/// A rule that passed its own checks, with its regex and template built.
pub(crate) struct Checked {
    pub regex: regex::bytes::Regex,
    pub template: Template,
    /// The compiled-size charge against the set budget.
    pub charge: usize,
}

/// Checks the set-level limit. Returns the error that stops validation early
/// (more rules than allowed are never compiled).
pub(crate) fn check_count(set: &RuleSet, limits: &RuleLimits) -> Result<(), RuleError> {
    if set.rules.len() > limits.max_rules {
        return Err(RuleError {
            rule_id: None,
            field: "rules",
            code: ErrorCode::TooManyRules,
            message: format!(
                "{} rules, at most {} are allowed",
                set.rules.len(),
                limits.max_rules
            ),
        });
    }
    Ok(())
}

/// Every rule-level check, in document order. Returns the checked form of
/// each rule that can run (`None` for an unsupported or invalid one).
pub(crate) fn check_rules(
    set: &RuleSet,
    limits: &RuleLimits,
    errors: &mut Vec<RuleError>,
) -> Vec<Option<Checked>> {
    let mut seen = HashSet::with_capacity(set.rules.len());
    set.rules
        .iter()
        .map(|rule| {
            if !seen.insert(rule.id) {
                errors.push(err(
                    rule,
                    "id",
                    ErrorCode::DuplicateId,
                    format!("id {} is used by an earlier rule", rule.id),
                ));
            }
            check_rule(rule, limits, errors)
        })
        .collect()
}

fn err(rule: &Rule, field: &'static str, code: ErrorCode, message: String) -> RuleError {
    RuleError {
        rule_id: Some(rule.id),
        field,
        code,
        message,
    }
}

fn check_rule(rule: &Rule, limits: &RuleLimits, errors: &mut Vec<RuleError>) -> Option<Checked> {
    let before = errors.len();
    if rule.name.len() > limits.max_name {
        errors.push(err(
            rule,
            "name",
            ErrorCode::NameTooLong,
            format!(
                "name is {} bytes, at most {}",
                rule.name.len(),
                limits.max_name
            ),
        ));
    }
    if rule.comment.len() > limits.max_comment {
        errors.push(err(
            rule,
            "comment",
            ErrorCode::CommentTooLong,
            format!(
                "comment is {} bytes, at most {}",
                rule.comment.len(),
                limits.max_comment
            ),
        ));
    }
    if let Some(field) = rule.unsupported() {
        if rule.enabled {
            errors.push(err(
                rule,
                field,
                ErrorCode::UnknownTarget,
                format!("{field} is not supported by this version; the rule must stay disabled"),
            ));
        }
        return None;
    }

    let template = check_replace(rule, limits, errors);
    let pattern = rule.matcher.pattern();
    let built = if pattern.len() > limits.max_pattern {
        errors.push(err(
            rule,
            "match.pattern",
            ErrorCode::PatternTooLong,
            format!(
                "pattern is {} bytes, at most {}",
                pattern.len(),
                limits.max_pattern
            ),
        ));
        None
    } else {
        match build_regex(&rule.matcher, limits) {
            Ok(built) => Some(built),
            Err(BuildError::Invalid(why)) => {
                errors.push(err(rule, "match.pattern", ErrorCode::RegexInvalid, why));
                None
            }
            Err(BuildError::TooBig) => {
                errors.push(err(
                    rule,
                    "match.pattern",
                    ErrorCode::RegexTooBig,
                    format!(
                        "pattern compiles past the {} KiB limit",
                        limits.regex_size_limit / 1024
                    ),
                ));
                None
            }
        }
    };

    if let (Some(t), Some((regex, _))) = (&template, &built) {
        // captures_len counts group 0.
        let groups = regex.captures_len() - 1;
        if let Some(g) = t.max_group().filter(|g| usize::from(*g) > groups) {
            let message = if matches!(rule.matcher, crate::Matcher::Literal { .. }) {
                format!("${g} is not available: a literal rule has only $0")
            } else {
                format!("${g} is not available: the pattern has {groups} group(s)")
            };
            errors.push(err(rule, "replace", ErrorCode::BadGroupRef, message));
        }
    }

    match (template, built) {
        (Some(template), Some((regex, charge))) if errors.len() == before => Some(Checked {
            regex,
            template,
            charge,
        }),
        _ => None,
    }
}

fn check_replace(
    rule: &Rule,
    limits: &RuleLimits,
    errors: &mut Vec<RuleError>,
) -> Option<Template> {
    let replace = &rule.replace;
    if replace.len() > limits.max_replacement {
        errors.push(err(
            rule,
            "replace",
            ErrorCode::ReplacementTooLong,
            format!(
                "replacement is {} bytes, at most {}",
                replace.len(),
                limits.max_replacement
            ),
        ));
        return None;
    }
    let mut ok = true;
    if rule.target.is_head() && replace.bytes().any(|b| b == b'\r' || b == b'\n') {
        errors.push(err(
            rule,
            "replace",
            ErrorCode::CrlfInHeadReplacement,
            "a start-line or header replacement may not contain CR or LF; use one rule per added line"
                .to_owned(),
        ));
        ok = false;
    }
    if rule.target.part() == Some(Part::FirstLine) && replace.is_empty() {
        errors.push(err(
            rule,
            "replace",
            ErrorCode::EmptyFirstLine,
            "a start-line rule needs a non-empty replacement (use groups such as $1$2 to cut text out)"
                .to_owned(),
        ));
        ok = false;
    }
    match Template::parse(replace) {
        Ok(t) => ok.then_some(t),
        Err(e) => {
            let code = match e {
                TemplateError::VariablesNotSupported { .. } => ErrorCode::VariablesNotSupported,
                TemplateError::GroupOutOfRange { .. } => ErrorCode::BadGroupRef,
            };
            errors.push(err(rule, "replace", code, e.to_string()));
            None
        }
    }
}
