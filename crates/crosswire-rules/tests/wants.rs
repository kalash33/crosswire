//! `Compiled::wants`: the per-message fast-path mask, over the scope matrix
//! (D14: `in-scope` covers `In` and `Empty` only).

use crosswire_model::ScopeState;
use crosswire_rules::{
    AppliesTo, Compiled, Matcher, Rule, RuleLimits, RuleSet, Side, Target, TargetMask,
};
use ulid::Ulid;

const SCOPES: [ScopeState; 5] = [
    ScopeState::In,
    ScopeState::Out,
    ScopeState::Empty,
    ScopeState::HostMismatch,
    ScopeState::Unknown,
];

fn rule(n: u128, target: Target, applies_to: AppliesTo, enabled: bool) -> Rule {
    Rule {
        id: Ulid(n),
        name: String::new(),
        enabled,
        target,
        matcher: Matcher::Literal {
            text: "x".to_owned(),
            case_insensitive: false,
        },
        replace: "y".to_owned(),
        applies_to,
        comment: String::new(),
    }
}

fn compile(enabled: bool, rules: Vec<Rule>) -> Compiled {
    RuleSet { enabled, rules }
        .compile(&RuleLimits::default())
        .expect("compiles")
}

fn in_scope(s: ScopeState) -> bool {
    matches!(s, ScopeState::In | ScopeState::Empty)
}

#[test]
fn empty_set_wants_nothing() {
    let c = compile(true, vec![]);
    for s in SCOPES {
        assert!(c.wants(Side::Request, s).is_empty());
        assert!(c.wants(Side::Response, s).is_empty());
    }
    assert!(Compiled::default()
        .wants(Side::Request, ScopeState::In)
        .is_empty());
}

#[test]
fn in_scope_rule_matches_in_and_empty_only() {
    let c = compile(
        true,
        vec![rule(1, Target::RequestHeader, AppliesTo::InScope, true)],
    );
    for s in SCOPES {
        let m = c.wants(Side::Request, s);
        assert_eq!(m.contains(TargetMask::HEADER), in_scope(s), "{s:?}");
        assert!(!m.contains(TargetMask::FIRST_LINE));
        assert!(!m.contains(TargetMask::BODY));
        assert!(c.wants(Side::Response, s).is_empty(), "{s:?}");
    }
}

#[test]
fn all_rule_matches_every_scope_state() {
    let c = compile(
        true,
        vec![rule(1, Target::ResponseBody, AppliesTo::All, true)],
    );
    for s in SCOPES {
        assert_eq!(c.wants(Side::Response, s), TargetMask::BODY, "{s:?}");
        assert!(c.wants(Side::Request, s).is_empty());
    }
}

#[test]
fn full_matrix() {
    let c = compile(
        true,
        vec![
            rule(1, Target::RequestFirstLine, AppliesTo::All, true),
            rule(2, Target::RequestBody, AppliesTo::InScope, true),
            rule(3, Target::ResponseHeader, AppliesTo::InScope, true),
            rule(4, Target::ResponseFirstLine, AppliesTo::All, true),
            // Disabled rules never show in the mask.
            rule(5, Target::RequestHeader, AppliesTo::All, false),
            rule(6, Target::ResponseBody, AppliesTo::All, false),
        ],
    );
    for s in SCOPES {
        let req = c.wants(Side::Request, s);
        let resp = c.wants(Side::Response, s);
        assert!(req.contains(TargetMask::FIRST_LINE), "{s:?}");
        assert_eq!(req.contains(TargetMask::BODY), in_scope(s), "{s:?}");
        assert!(!req.contains(TargetMask::HEADER), "{s:?}");
        assert!(resp.contains(TargetMask::FIRST_LINE), "{s:?}");
        assert_eq!(resp.contains(TargetMask::HEADER), in_scope(s), "{s:?}");
        assert!(!resp.contains(TargetMask::BODY), "{s:?}");
        assert!(req.wants_head());
        assert_eq!(req.wants_body(), in_scope(s));
        assert!(!resp.wants_body());
    }
}

#[test]
fn master_switch_off_wants_nothing() {
    let c = compile(
        false,
        vec![
            rule(1, Target::RequestFirstLine, AppliesTo::All, true),
            rule(2, Target::ResponseBody, AppliesTo::All, true),
        ],
    );
    for s in SCOPES {
        assert!(c.wants(Side::Request, s).is_empty());
        assert!(c.wants(Side::Response, s).is_empty());
    }
}

#[test]
fn per_target_index_keeps_list_order() {
    let c = compile(
        true,
        vec![
            rule(1, Target::RequestHeader, AppliesTo::All, true),
            rule(2, Target::ResponseHeader, AppliesTo::All, true),
            rule(3, Target::RequestHeader, AppliesTo::All, false),
            rule(4, Target::RequestHeader, AppliesTo::InScope, true),
        ],
    );
    let ids: Vec<u128> = c
        .rules_for(&Target::RequestHeader)
        .map(|r| r.id().0)
        .collect();
    assert_eq!(ids, vec![1, 4]);
    assert_eq!(c.rules_for(&Target::RequestBody).count(), 0);
}

#[test]
fn counters_start_at_zero_and_count() {
    let c = compile(
        true,
        vec![rule(7, Target::RequestHeader, AppliesTo::All, true)],
    );
    let r = c.rules_for(&Target::RequestHeader).next().unwrap();
    r.stats().record_applied(3);
    r.stats().record_applied(2);
    r.stats().record_failed();
    r.stats().record_capped();
    r.stats()
        .record_skipped(crosswire_rules::SkipReason::Encoded);
    let snap = c.stats_of(Ulid(7)).expect("stats for an enabled rule");
    assert_eq!(snap.hits, 5);
    assert_eq!(snap.messages, 2);
    assert_eq!(snap.failed, 1);
    assert_eq!(snap.capped, 1);
    assert_eq!(snap.skipped.encoded, 1);
    assert_eq!(snap.skipped.too_large, 0);
    assert!(c.stats_of(Ulid(8)).is_none());
}
