//! Burp Suite match-and-replace import (D10): reads the
//! `proxy.match_replace_rules` list of a Burp user- or project-options JSON
//! file and maps each entry onto a native [`Rule`].
//!
//! The list is found at `proxy.match_replace_rules`, or under a top-level
//! `user_options` or `project_options` object. Each entry is read field by
//! field; unknown fields are ignored.
//!
//! | Burp field | Native rule |
//! |---|---|
//! | `rule_type` `request_first_line` | `target` `request-first-line` |
//! | `rule_type` `request_header` | `target` `request-header` |
//! | `rule_type` `request_body` | `target` `request-body` |
//! | `rule_type` `response_first_line` | `target` `response-first-line` |
//! | `rule_type` `response_header` | `target` `response-header` |
//! | `rule_type` `response_body` | `target` `response-body` |
//! | any other `rule_type` (`request_param_name`, `request_param_value`, WebSocket types, …) | skipped: `unsupported rule type` |
//! | `is_simple_match` `true` | `match.type` `literal`, case-sensitive |
//! | `is_simple_match` `false` or absent | `match.type` `regex`, case-sensitive (an inline `(?i)` still works) |
//! | `string_match` | `match.pattern` (absent: empty, which on a header target adds a header line, as in Burp) |
//! | `string_replace` | `replace`, rewritten for the native template (below) |
//! | `comment` | `comment`, and `name` (cut to 128 bytes; empty: `Burp rule N`) |
//! | `enabled` | read and dropped: every imported rule arrives **disabled** (D4) |
//! | — | `applies_to` `in-scope` (the native default; Burp has no per-rule scope) |
//! | — | `id`: a fresh ULID from the caller |
//!
//! **Replacement text.** A literal (`is_simple_match`) replacement is taken
//! as is, so each `$` becomes `$$` in the native template. A regex
//! replacement uses Java's syntax: `$N` names group *N* (kept as is),
//! `\x` stands for the character `x` (so `\$` becomes `$$` and `\\` a
//! backslash), and `${name}` names a named group, which the native template
//! reserves (the rule is skipped with `variables_not_supported`).
//!
//! **Validation.** Each mapped rule is validated on its own against the
//! given [`RuleLimits`]. A rule that fails (most often a Java-only regex
//! construct such as a look-around or a backreference, `regex_invalid`) is
//! skipped with the code and field as its reason, so one bad entry does not
//! refuse the rest. The caller still validates the whole resulting set.

use serde_json::Value;
use ulid::Ulid;

use crate::model::{AppliesTo, Matcher, Rule, RuleSet, Target};
use crate::validate::{validate, RuleLimits};

/// The rules read from a Burp options file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BurpImport {
    /// The mapped rules, in file order, all disabled.
    pub rules: Vec<Rule>,
    /// The entries that were not mapped, in file order.
    pub skipped: Vec<BurpSkip>,
}

/// One Burp entry that was not imported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BurpSkip {
    /// The entry's position in `match_replace_rules`.
    pub index: usize,
    /// Why it was skipped (no rule text: a code, a field or a Burp type).
    pub reason: String,
}

/// The `match_replace_rules` list of a Burp options file, or `None` when the
/// value does not have that shape.
fn rule_list(value: &Value) -> Option<&Vec<Value>> {
    list_at(value)
        .or_else(|| value.get("user_options").and_then(list_at))
        .or_else(|| value.get("project_options").and_then(list_at))
}

/// `root.proxy.match_replace_rules`, when it is a list.
fn list_at(root: &Value) -> Option<&Vec<Value>> {
    root.get("proxy")?.get("match_replace_rules")?.as_array()
}

/// Whether `value` looks like a Burp options file carrying match-and-replace
/// rules (a `proxy.match_replace_rules` list, at the top level or under
/// `user_options` or `project_options`).
pub fn is_burp_options(value: &Value) -> bool {
    rule_list(value).is_some()
}

/// Maps the match-and-replace rules of a Burp options file onto native
/// rules (see the module documentation for the table). `new_id` supplies
/// each mapped rule's id. Returns `None` when `value` is not a Burp options
/// file ([`is_burp_options`]).
pub fn from_burp(
    value: &Value,
    mut new_id: impl FnMut() -> Ulid,
    limits: &RuleLimits,
) -> Option<BurpImport> {
    let list = rule_list(value)?;
    let mut out = BurpImport {
        rules: Vec::new(),
        skipped: Vec::new(),
    };
    for (index, entry) in list.iter().enumerate() {
        match map_entry(index, entry, &mut new_id, limits) {
            Ok(rule) => out.rules.push(rule),
            Err(reason) => out.skipped.push(BurpSkip { index, reason }),
        }
    }
    Some(out)
}

fn map_entry(
    index: usize,
    entry: &Value,
    new_id: &mut impl FnMut() -> Ulid,
    limits: &RuleLimits,
) -> Result<Rule, String> {
    if !entry.is_object() {
        return Err("not a rule object".to_owned());
    }
    let text = |field: &str| -> Result<String, String> {
        match entry.get(field) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(_) => Err(format!("{field} is not a string")),
        }
    };
    let rule_type = match entry.get("rule_type") {
        Some(Value::String(s)) => s.as_str(),
        _ => return Err("no rule_type".to_owned()),
    };
    let target = match rule_type {
        "request_first_line" => Target::RequestFirstLine,
        "request_header" => Target::RequestHeader,
        "request_body" => Target::RequestBody,
        "response_first_line" => Target::ResponseFirstLine,
        "response_header" => Target::ResponseHeader,
        "response_body" => Target::ResponseBody,
        other => return Err(unsupported_type(other)),
    };
    let simple = match entry.get("is_simple_match") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("is_simple_match is not a boolean".to_owned()),
    };
    let pattern = text("string_match")?;
    let replacement = text("string_replace")?;
    let comment = text("comment")?;
    let (matcher, replace) = if simple {
        (
            Matcher::Literal {
                text: pattern,
                case_insensitive: false,
            },
            replacement.replace('$', "$$"),
        )
    } else {
        (
            Matcher::Regex {
                pattern,
                case_insensitive: false,
            },
            java_replacement(&replacement),
        )
    };
    let name = if comment.is_empty() {
        format!("Burp rule {}", index + 1)
    } else {
        cut(&comment, limits.max_name).to_owned()
    };
    let rule = Rule {
        id: new_id(),
        name,
        enabled: false,
        target,
        matcher,
        replace,
        applies_to: AppliesTo::InScope,
        comment,
    };
    let one = RuleSet {
        enabled: false,
        rules: vec![rule.clone()],
    };
    match validate(&one, limits) {
        Ok(()) => Ok(rule),
        Err(errors) => Err(errors
            .iter()
            .map(|e| format!("{} ({})", e.code, e.field))
            .collect::<Vec<_>>()
            .join(", ")),
    }
}

/// The reason for an unknown `rule_type`. The type is echoed only when it
/// looks like a Burp type code, so the reason never carries arbitrary text.
fn unsupported_type(rule_type: &str) -> String {
    let code_like = !rule_type.is_empty()
        && rule_type.len() <= 64
        && rule_type
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if code_like {
        format!("unsupported rule type {rule_type}")
    } else {
        "unsupported rule type".to_owned()
    }
}

/// Rewrites a Java regex replacement into the native template: `$N` and
/// `${…}` are kept, `\x` becomes the character `x` (a `$` doubled), and a
/// trailing lone backslash is kept as a backslash.
fn java_replacement(java: &str) -> String {
    let mut out = String::with_capacity(java.len());
    let mut chars = java.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('$') => out.push_str("$$"),
                Some(next) => out.push(next),
                None => out.push('\\'),
            },
            other => out.push(other),
        }
    }
    out
}

/// The longest prefix of `s` that is at most `max` bytes and ends on a
/// character boundary.
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
