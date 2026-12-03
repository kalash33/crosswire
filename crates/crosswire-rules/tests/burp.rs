//! Burp user-options import (D10): the mapping table, the skipped entries
//! and shape detection, on a hand-written fixture.

use crosswire_h1::ParserConfig;
use crosswire_model::ScopeState;
use crosswire_rules::{
    from_burp, is_burp_options, AppliesTo, BurpImport, BurpSkip, Matcher, PreviewInput, RuleLimits,
    RuleSet, Side, Target,
};
use serde_json::{json, Value};
use ulid::Ulid;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/burp-user-options.json")).unwrap()
}

/// Ids 1, 2, 3, … in call order.
fn counter() -> impl FnMut() -> Ulid {
    let mut n = 0u128;
    move || {
        n += 1;
        Ulid(n)
    }
}

fn import(value: &Value) -> BurpImport {
    from_burp(value, counter(), &RuleLimits::default()).expect("a Burp options file")
}

fn lit(text: &str) -> Matcher {
    Matcher::Literal {
        text: text.to_owned(),
        case_insensitive: false,
    }
}

fn re(pattern: &str) -> Matcher {
    Matcher::Regex {
        pattern: pattern.to_owned(),
        case_insensitive: false,
    }
}

#[test]
fn mapping_table() {
    let got = import(&fixture());
    let expect: [(Target, Matcher, &str, &str, &str); 7] = [
        (
            Target::RequestHeader,
            re("^User-Agent: .*$"),
            "User-Agent: crosswire-test",
            "Swap the user agent",
            "Swap the user agent",
        ),
        (
            Target::RequestHeader,
            lit(""),
            "X-Added: 1",
            "Burp rule 2",
            "",
        ),
        (
            Target::ResponseBody,
            lit("price="),
            "price=$$5",
            "Price in dollars",
            "Price in dollars",
        ),
        (
            Target::ResponseHeader,
            re(r"^Server: (\w+)/.*$"),
            r"Server: $1 $$ \x",
            "Keep the version",
            "Keep the version",
        ),
        (
            Target::RequestFirstLine,
            re("HTTP/2"),
            "HTTP/1.1",
            "Downgrade",
            "Downgrade",
        ),
        (
            Target::ResponseFirstLine,
            lit("403 Forbidden"),
            "200 OK",
            "Status",
            "Status",
        ),
        (
            Target::RequestBody,
            lit("token=old"),
            "token=new",
            "Request body token",
            "Request body token",
        ),
    ];
    assert_eq!(got.rules.len(), expect.len(), "{:#?}", got.rules);
    for (i, (rule, (target, matcher, replace, name, comment))) in
        got.rules.iter().zip(expect).enumerate()
    {
        assert_eq!(rule.target, target, "rule {i}");
        assert_eq!(rule.matcher, matcher, "rule {i}");
        assert_eq!(rule.replace, replace, "rule {i}");
        assert_eq!(rule.name, name, "rule {i}");
        assert_eq!(rule.comment, comment, "rule {i}");
        assert!(!rule.enabled, "rule {i} arrives disabled");
        assert_eq!(rule.applies_to, AppliesTo::InScope, "rule {i}");
    }
    // Ids come from the caller, in order, one per mapped rule.
    let ids: Vec<u128> = got.rules.iter().map(|r| r.id.0).collect();
    assert_eq!(ids, [1, 2, 3, 4, 5, 6, 7]);

    // The mapped set validates as a whole.
    RuleSet {
        enabled: true,
        rules: got.rules,
    }
    .compile(&RuleLimits::default())
    .expect("the mapped set compiles");
}

#[test]
fn unsupported_types_skipped() {
    let got = import(&fixture());
    let skip = |index: usize, reason: &str| BurpSkip {
        index,
        reason: reason.to_owned(),
    };
    assert_eq!(
        got.skipped,
        [
            skip(7, "unsupported rule type request_param_name"),
            skip(8, "unsupported rule type request_param_value"),
            skip(9, "regex_invalid (match.pattern)"),
            skip(10, "variables_not_supported (replace)"),
            skip(11, "no rule_type"),
        ]
    );
    // A reason never echoes a type that does not look like a Burp code.
    let odd = json!({ "proxy": { "match_replace_rules": [
        { "rule_type": "<script>alert(1)</script>", "string_match": "a" },
        "not an object",
        { "rule_type": "request_body", "string_match": 5 },
    ] } });
    let got = import(&odd);
    assert!(got.rules.is_empty());
    assert_eq!(
        got.skipped,
        [
            skip(0, "unsupported rule type"),
            skip(1, "not a rule object"),
            skip(2, "string_match is not a string"),
        ]
    );
}

#[test]
fn long_comment_is_cut_for_the_name() {
    let comment = "é".repeat(100); // 200 bytes
    let v = json!({ "project_options": { "proxy": { "match_replace_rules": [
        { "rule_type": "request_body", "is_simple_match": true, "string_match": "a",
          "string_replace": "b", "comment": comment },
    ] } } });
    let got = import(&v);
    assert_eq!(got.rules[0].name, "é".repeat(64));
    assert_eq!(got.rules[0].comment, comment);
}

#[test]
fn shape_detection() {
    assert!(is_burp_options(&fixture()));
    assert!(is_burp_options(
        &json!({ "proxy": { "match_replace_rules": [] } })
    ));
    assert!(is_burp_options(
        &json!({ "project_options": { "proxy": { "match_replace_rules": [] } } })
    ));
    for not in [
        json!({ "format": "crosswire.match-replace", "version": 1, "rules": [] }),
        json!({ "proxy": {} }),
        json!({ "proxy": { "match_replace_rules": {} } }),
        json!([]),
    ] {
        assert!(!is_burp_options(&not), "{not}");
        assert!(from_burp(&not, counter(), &RuleLimits::default()).is_none());
    }
}

/// The literal and Java replacement rewrites mean what they meant in Burp.
#[test]
fn replacements_behave_as_in_burp() {
    let mut rules = import(&fixture()).rules;
    for r in &mut rules {
        r.enabled = true;
        r.applies_to = AppliesTo::All;
    }
    let set = RuleSet {
        enabled: true,
        rules,
    }
    .compile(&RuleLimits::default())
    .unwrap();
    let message = b"HTTP/1.1 200 OK\r\nServer: nginx/1.25\r\nContent-Length: 7\r\n\r\nprice=1";
    let out = set
        .preview(
            &PreviewInput {
                message,
                side: Side::Response,
                scope: ScopeState::In,
                request_method: b"GET",
                body_cut: false,
                hold_limit: 1 << 20,
            },
            &ParserConfig::default(),
        )
        .unwrap();
    let text = String::from_utf8_lossy(&out.output).into_owned();
    assert!(text.contains("\r\nServer: nginx $ \\x\r\n"), "{text}");
    assert!(text.ends_with("\r\n\r\nprice=$51"), "{text}");
}
