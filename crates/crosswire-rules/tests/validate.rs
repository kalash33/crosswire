//! Validation: one test per error code (spec §5.1), plus the compile limits
//! (spec §7.2-§7.3, D11).

use crosswire_rules::{
    validate, AppliesTo, ErrorCode, Matcher, Rule, RuleError, RuleLimits, RuleSet, Target,
};
use ulid::Ulid;

/// Compiles in Unicode mode to well over 1 MiB (`\w` is a large class).
const HUGE: &str = r"\w{100}";
/// Compiles under the 1 MiB per-rule limit but not under 512 KiB, so the set
/// accounting charges it a full 1 MiB.
const BIG: &str = r"\w{16}";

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

fn rule(n: u128, target: Target, matcher: Matcher, replace: &str) -> Rule {
    Rule {
        id: Ulid(n),
        name: "r".to_owned(),
        enabled: true,
        target,
        matcher,
        replace: replace.to_owned(),
        applies_to: AppliesTo::InScope,
        comment: String::new(),
    }
}

fn check(rules: Vec<Rule>) -> Result<(), Vec<RuleError>> {
    validate(
        &RuleSet {
            enabled: true,
            rules,
        },
        &RuleLimits::default(),
    )
}

fn codes(rules: Vec<Rule>) -> Vec<ErrorCode> {
    check(rules)
        .expect_err("invalid")
        .into_iter()
        .map(|e| e.code)
        .collect()
}

fn only(rules: Vec<Rule>, code: ErrorCode) -> RuleError {
    let errs = check(rules).expect_err("invalid");
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].code, code, "{errs:?}");
    errs.into_iter().next().unwrap()
}

#[test]
fn valid_rules_pass() {
    check(vec![
        rule(1, Target::RequestHeader, lit("a"), "b"),
        rule(2, Target::ResponseBody, re(r"(a)(b)"), "$2$1\r\n"),
        rule(3, Target::RequestFirstLine, re(r"^GET"), "POST"),
        rule(4, Target::ResponseHeader, re("^X-Debug:.*$"), ""),
        rule(5, Target::RequestHeader, lit(""), "X-Added: 1"),
    ])
    .expect("valid");
}

#[test]
fn codes_are_snake_case_strings() {
    assert_eq!(ErrorCode::TooManyRules.as_str(), "too_many_rules");
    assert_eq!(
        ErrorCode::CrlfInHeadReplacement.as_str(),
        "crlf_in_head_replacement"
    );
    assert_eq!(
        ErrorCode::VariablesNotSupported.as_str(),
        "variables_not_supported"
    );
}

#[test]
fn too_many_rules_rejected() {
    let limits = RuleLimits::default();
    let ok: Vec<Rule> = (0..limits.max_rules as u128)
        .map(|n| rule(n + 1, Target::RequestBody, lit("a"), "b"))
        .collect();
    check(ok.clone()).expect("exactly the limit is fine");
    let mut over = ok;
    over.push(rule(100_000, Target::RequestBody, lit("a"), "b"));
    let e = only(over, ErrorCode::TooManyRules);
    assert_eq!(e.rule_id, None);
    assert_eq!(e.field, "rules");
}

#[test]
fn name_too_long_rejected() {
    let mut r = rule(1, Target::RequestBody, lit("a"), "b");
    r.name = "n".repeat(128);
    check(vec![r.clone()]).expect("128 bytes is fine");
    r.name = "n".repeat(129);
    let e = only(vec![r], ErrorCode::NameTooLong);
    assert_eq!(e.rule_id, Some(Ulid(1)));
    assert_eq!(e.field, "name");
}

#[test]
fn comment_too_long_rejected() {
    let mut r = rule(1, Target::RequestBody, lit("a"), "b");
    r.comment = "c".repeat(1024);
    check(vec![r.clone()]).expect("1 KiB is fine");
    r.comment = "c".repeat(1025);
    assert_eq!(only(vec![r], ErrorCode::CommentTooLong).field, "comment");
}

#[test]
fn pattern_too_long_rejected() {
    let ok = "a".repeat(4096);
    check(vec![rule(1, Target::RequestBody, lit(&ok), "b")]).expect("4 KiB is fine");
    let long = "a".repeat(4097);
    let e = only(
        vec![rule(1, Target::RequestBody, re(&long), "b")],
        ErrorCode::PatternTooLong,
    );
    assert_eq!(e.field, "match.pattern");
}

#[test]
fn replacement_too_long_rejected() {
    let ok = "a".repeat(64 * 1024);
    check(vec![rule(1, Target::RequestBody, lit("a"), &ok)]).expect("64 KiB is fine");
    let long = "a".repeat(64 * 1024 + 1);
    assert_eq!(
        only(
            vec![rule(1, Target::RequestBody, lit("a"), &long)],
            ErrorCode::ReplacementTooLong
        )
        .field,
        "replace"
    );
}

#[test]
fn regex_invalid_rejected() {
    let e = only(
        vec![rule(1, Target::RequestBody, re("a("), "b")],
        ErrorCode::RegexInvalid,
    );
    assert_eq!(e.field, "match.pattern");
    // No look-around or backreferences, by construction of the regex crate.
    only(
        vec![rule(1, Target::RequestBody, re(r"(a)\1"), "b")],
        ErrorCode::RegexInvalid,
    );
    only(
        vec![rule(1, Target::RequestBody, re(r"a(?=b)"), "b")],
        ErrorCode::RegexInvalid,
    );
}

#[test]
fn regex_nesting_past_64_rejected() {
    let deep = format!("{}a{}", "(".repeat(65), ")".repeat(65));
    only(
        vec![rule(1, Target::RequestBody, re(&deep), "b")],
        ErrorCode::RegexInvalid,
    );
    let ok = format!("{}a{}", "(?:".repeat(60), ")".repeat(60));
    check(vec![rule(1, Target::RequestBody, re(&ok), "b")]).expect("60 levels is fine");
}

#[test]
fn regex_too_big_rejected() {
    let e = only(
        vec![rule(1, Target::RequestBody, re(HUGE), "b")],
        ErrorCode::RegexTooBig,
    );
    assert_eq!(e.field, "match.pattern");
    check(vec![rule(1, Target::RequestBody, re(BIG), "b")]).expect("under 1 MiB is fine");
}

#[test]
fn set_compiled_size_capped() {
    // 16 rules charged 1 MiB each fill the 16 MiB set budget exactly.
    let mut rules: Vec<Rule> = (1..=16)
        .map(|n| rule(n, Target::RequestBody, re(BIG), "b"))
        .collect();
    check(rules.clone()).expect("16 MiB is the limit, not past it");
    rules.push(rule(17, Target::RequestBody, re(BIG), "b"));
    let e = only(rules.clone(), ErrorCode::RegexTooBig);
    assert_eq!(e.rule_id, Some(Ulid(17)));
    // Disabled rules are checked one by one but are not charged to the set.
    rules[16].enabled = false;
    check(rules).expect("a disabled rule does not count");
}

#[test]
fn crlf_in_head_replacement_rejected() {
    for target in [
        Target::RequestFirstLine,
        Target::RequestHeader,
        Target::ResponseFirstLine,
        Target::ResponseHeader,
    ] {
        for bad in ["a\r\nX: 1", "a\nb", "a\rb"] {
            let e = only(
                vec![rule(1, target.clone(), lit("a"), bad)],
                ErrorCode::CrlfInHeadReplacement,
            );
            assert_eq!(e.field, "replace");
        }
    }
    // Body replacements may contain any bytes.
    check(vec![
        rule(1, Target::RequestBody, lit("a"), "\r\n"),
        rule(2, Target::ResponseBody, lit("a"), "\n"),
    ])
    .expect("CRLF is fine in a body");
}

#[test]
fn empty_first_line_rejected() {
    for target in [Target::RequestFirstLine, Target::ResponseFirstLine] {
        let e = only(
            vec![rule(1, target, re("^.*$"), "")],
            ErrorCode::EmptyFirstLine,
        );
        assert_eq!(e.field, "replace");
    }
    // An empty replacement is fine elsewhere: it removes a header line or
    // empties the body.
    check(vec![
        rule(1, Target::RequestHeader, re("^X-A:.*$"), ""),
        rule(2, Target::ResponseBody, lit("secret"), ""),
    ])
    .expect("valid");
}

#[test]
fn variables_not_supported_rejected() {
    let e = only(
        vec![rule(1, Target::RequestBody, lit("a"), "${token}")],
        ErrorCode::VariablesNotSupported,
    );
    assert_eq!(e.field, "replace");
}

#[test]
fn bad_group_ref_rejected() {
    // A regex with one group has $0 and $1 only.
    check(vec![rule(1, Target::RequestBody, re("(a)"), "$0$1")]).expect("valid");
    let e = only(
        vec![rule(1, Target::RequestBody, re("(a)"), "$2")],
        ErrorCode::BadGroupRef,
    );
    assert_eq!(e.field, "replace");
    // A literal rule has $0 only.
    check(vec![rule(1, Target::RequestBody, lit("(a)"), "[$0]")]).expect("valid");
    only(
        vec![rule(1, Target::RequestBody, lit("(a)"), "$1")],
        ErrorCode::BadGroupRef,
    );
    // Past 99 is refused whatever the pattern.
    only(
        vec![rule(1, Target::RequestBody, re("(a)"), "${100}")],
        ErrorCode::BadGroupRef,
    );
}

#[test]
fn unknown_target_rejected_when_enabled() {
    let mut r = rule(
        1,
        Target::Unsupported("websocket-frame".to_owned()),
        lit("a"),
        "b",
    );
    let e = only(vec![r.clone()], ErrorCode::UnknownTarget);
    assert_eq!(e.field, "target");
    r.enabled = false;
    check(vec![r]).expect("a disabled unsupported rule is kept as is");

    let mut r = rule(
        2,
        Target::RequestBody,
        Matcher::Unsupported {
            kind: "glob".to_owned(),
            pattern: "*".to_owned(),
            case_insensitive: false,
        },
        "b",
    );
    assert_eq!(
        only(vec![r.clone()], ErrorCode::UnknownTarget).field,
        "match.type"
    );
    r.enabled = false;
    check(vec![r]).expect("valid");
}

#[test]
fn duplicate_id_rejected() {
    let e = only(
        vec![
            rule(1, Target::RequestBody, lit("a"), "b"),
            rule(2, Target::RequestBody, lit("a"), "b"),
            rule(1, Target::ResponseBody, lit("a"), "b"),
        ],
        ErrorCode::DuplicateId,
    );
    assert_eq!(e.rule_id, Some(Ulid(1)));
    assert_eq!(e.field, "id");
}

#[test]
fn every_error_is_reported() {
    let mut r = rule(1, Target::RequestHeader, re("a("), "x\r\n${v}");
    r.name = "n".repeat(200);
    let mut got = codes(vec![r, rule(2, Target::RequestBody, re("(a)"), "$5")]);
    got.sort_by_key(|c| c.as_str());
    let mut want = vec![
        ErrorCode::NameTooLong,
        ErrorCode::RegexInvalid,
        ErrorCode::CrlfInHeadReplacement,
        ErrorCode::VariablesNotSupported,
        ErrorCode::BadGroupRef,
    ];
    want.sort_by_key(|c| c.as_str());
    assert_eq!(got, want);
}

#[test]
fn compile_reports_the_same_errors() {
    let set = RuleSet {
        enabled: true,
        rules: vec![rule(1, Target::RequestBody, re("a("), "b")],
    };
    let errs = set.compile(&RuleLimits::default()).expect_err("invalid");
    assert_eq!(errs[0].code, ErrorCode::RegexInvalid);
}

#[test]
fn literal_case_insensitive_folds_ascii_only() {
    let set = RuleSet {
        enabled: true,
        rules: vec![rule(
            1,
            Target::RequestBody,
            Matcher::Literal {
                text: "Héllo.*".to_owned(),
                case_insensitive: true,
            },
            "x",
        )],
    };
    let c = set.compile(&RuleLimits::default()).expect("compiles");
    let r = c.rules_for(&Target::RequestBody).next().unwrap();
    assert!(
        !r.regex().is_match("hÉllo.*".as_bytes()),
        "non-ASCII is not folded"
    );
    assert!(r.regex().is_match("HéLLO.*".as_bytes()));
    assert!(
        !r.regex().is_match("Héllo-x".as_bytes()),
        "literal, not a regex"
    );
}

#[test]
fn limits_are_the_documented_constants() {
    let l = RuleLimits::default();
    assert_eq!(l.max_rules, 256);
    assert_eq!(l.max_pattern, 4 * 1024);
    assert_eq!(l.max_replacement, 64 * 1024);
    assert_eq!(l.max_name, 128);
    assert_eq!(l.max_comment, 1024);
    assert_eq!(l.regex_size_limit, 1 << 20);
    assert_eq!(l.regex_dfa_size_limit, 2 << 20);
    assert_eq!(l.regex_nest_limit, 64);
    assert_eq!(l.set_size_limit, 16 << 20);
    assert_eq!(l.max_hits, 10_000);
}
