//! Helpers shared by the apply, property and limit tests.
#![allow(dead_code)]

use bytes::Bytes;
use crosswire_h1::{Parser, ParserConfig, Progress, RawMessage, ResponseContext};
use crosswire_rules::{AppliesTo, Compiled, Matcher, Rule, RuleLimits, RuleSet, Target};
use ulid::Ulid;

/// A rule with a literal matcher.
pub fn lit(n: u128, target: Target, text: &str, replace: &str) -> Rule {
    Rule {
        id: Ulid(n),
        name: format!("r{n}"),
        enabled: true,
        target,
        matcher: Matcher::Literal {
            text: text.to_owned(),
            case_insensitive: false,
        },
        replace: replace.to_owned(),
        applies_to: AppliesTo::All,
        comment: String::new(),
    }
}

/// A rule with a regex matcher.
pub fn re(n: u128, target: Target, pattern: &str, replace: &str) -> Rule {
    Rule {
        matcher: Matcher::Regex {
            pattern: pattern.to_owned(),
            case_insensitive: false,
        },
        ..lit(n, target, "", replace)
    }
}

/// Compiles an enabled set under the default limits.
pub fn set(rules: Vec<Rule>) -> Compiled {
    set_with(rules, &RuleLimits::default())
}

/// Compiles an enabled set under `limits`.
pub fn set_with(rules: Vec<Rule>, limits: &RuleLimits) -> Compiled {
    RuleSet {
        enabled: true,
        rules,
    }
    .compile(limits)
    .unwrap_or_else(|e| panic!("set compiles: {e:?}"))
}

/// Parses a request; bytes after the head become the inline body.
pub fn req(bytes: &[u8]) -> RawMessage {
    parse(Parser::request(&ParserConfig::default()), bytes)
}

/// Parses a response to a GET; bytes after the head become the inline body.
pub fn resp(bytes: &[u8]) -> RawMessage {
    parse(Parser::response(&ParserConfig::default(), get_ctx()), bytes)
}

/// The response context of a GET.
pub fn get_ctx() -> ResponseContext {
    ResponseContext::for_method(b"GET")
}

/// Feeds `bytes` to `p` and returns the head, with the rest as inline body.
pub fn parse(mut p: Parser, bytes: &[u8]) -> RawMessage {
    let step = p.feed(bytes).expect("parses");
    match step.event {
        Progress::Head(m) if step.consumed < bytes.len() => {
            m.with_inline_body(Bytes::copy_from_slice(&bytes[step.consumed..]))
        }
        Progress::Head(m) => m,
        other => panic!("no head: {other:?}"),
    }
}

/// `head ++ body` of a message.
pub fn whole(msg: &RawMessage) -> Vec<u8> {
    let mut v = msg.bytes().to_vec();
    if let Some(b) = msg.body() {
        v.extend_from_slice(b);
    }
    v
}
