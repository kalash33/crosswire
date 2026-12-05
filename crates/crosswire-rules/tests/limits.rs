//! Apply-time limits (spec §7.2-§7.3): hit caps, output caps and linear
//! time on pathological patterns. Timings here are debug-mode smoke checks
//! with generous bounds; `benches/apply.rs` holds the tight numbers.
mod common;

use std::time::{Duration, Instant};

use bytes::Bytes;
use common::{lit, re, req, set, set_with, whole};
use crosswire_h1::ParserConfig;
use crosswire_model::ScopeState;
use crosswire_rules::{RuleLimits, RuleOutcome, Side, Target};
use ulid::Ulid;

const MIB: usize = 1 << 20;

#[test]
fn empty_match_hits_capped() {
    // `x*` matches the empty string at every position: 20,001 hits on a
    // 20,000-byte body, past the 10,000 cap.
    let c = set(vec![re(1, Target::ResponseBody, "x*", "y")]);
    let input = Bytes::from(vec![b'a'; 20_000]);
    let out = c.apply_body(&input, Side::Response, ScopeState::In, 4 * MIB);
    assert_eq!(out.per_rule[0].outcome, RuleOutcome::Capped);
    assert_eq!(out.body, input, "a capped rule leaves its input");
    assert!(out.changes.is_empty());
    let s = c.stats_of(Ulid(1)).unwrap();
    assert_eq!((s.capped, s.hits, s.messages), (1, 0, 0));

    // Exactly at the cap is allowed.
    let input = Bytes::from(vec![b'a'; 9_999]);
    let out = c.apply_body(&input, Side::Response, ScopeState::In, 4 * MIB);
    assert_eq!(
        out.per_rule[0].outcome,
        RuleOutcome::Applied { hits: 10_000 }
    );
    assert_eq!(out.body.len(), 9_999 + 10_000);
}

#[test]
fn head_hits_capped() {
    let limits = RuleLimits {
        max_hits: 3,
        ..RuleLimits::default()
    };
    let c = set_with(vec![lit(1, Target::RequestHeader, "a", "b")], &limits);
    let msg = req(b"GET / HTTP/1.1\r\nHost: x\r\nX: aa\r\nY: aa\r\n\r\n");
    let out = c.apply_head(
        &msg,
        Side::Request,
        ScopeState::In,
        &ParserConfig::default(),
        None,
    );
    assert_eq!(out.per_rule[0].outcome, RuleOutcome::Capped);
    assert_eq!(whole(&out.message), whole(&msg));
}

#[test]
fn body_output_capped_leaves_input() {
    let limits = RuleLimits {
        body_growth: 1024,
        ..RuleLimits::default()
    };
    let c = set_with(
        vec![
            lit(1, Target::ResponseBody, "a", &"b".repeat(100)),
            lit(2, Target::ResponseBody, "a", "c"),
        ],
        &limits,
    );
    // 100 hits x 99 extra bytes is 9,900 bytes of growth, past
    // max(100, 2048) + 1024.
    let input = Bytes::from(vec![b'a'; 100]);
    let out = c.apply_body(&input, Side::Response, ScopeState::In, 2048);
    assert_eq!(out.per_rule[0].outcome, RuleOutcome::Capped);
    // The next rule runs on the unchanged input.
    assert_eq!(out.per_rule[1].outcome, RuleOutcome::Applied { hits: 100 });
    assert_eq!(&out.body[..], &[b'c'; 100][..]);
    // With room under the hold limit, the same rule applies.
    let out = c.apply_body(&input, Side::Response, ScopeState::In, 16 * 1024);
    assert_eq!(out.per_rule[0].outcome, RuleOutcome::Applied { hits: 100 });
    assert_eq!(out.body.len(), 10_000);
}

#[test]
fn growth_does_not_compound_across_rules() {
    // Each rule alone fits the cap, but the stage as a whole may not grow
    // past max(input, hold) + growth of the original input.
    let limits = RuleLimits {
        body_growth: 1000,
        ..RuleLimits::default()
    };
    let c = set_with(
        vec![
            lit(1, Target::ResponseBody, "a", "aaaaaa"),
            lit(2, Target::ResponseBody, "b", "bbbbbb"),
        ],
        &limits,
    );
    let mut input = vec![b'a'; 150];
    input.extend_from_slice(&[b'b'; 150]);
    let out = c.apply_body(&Bytes::from(input), Side::Response, ScopeState::In, 0);
    // Rule 1 grows by 750 (fits 300 + 1000), rule 2 by another 750 (does not).
    assert_eq!(out.per_rule[0].outcome, RuleOutcome::Applied { hits: 150 });
    assert_eq!(out.per_rule[1].outcome, RuleOutcome::Capped);
    assert!(out.body.len() <= 300 + 1000);
}

#[test]
fn default_bounds_hold() {
    // A 64 KiB replacement on every byte cannot run away: it is capped at
    // max(input, hold) + 1 MiB and the input comes back.
    let c = set(vec![lit(
        1,
        Target::ResponseBody,
        "a",
        &"z".repeat(64 * 1024),
    )]);
    let input = Bytes::from(vec![b'a'; 64]);
    let out = c.apply_body(&input, Side::Response, ScopeState::In, 1024);
    assert_eq!(out.per_rule[0].outcome, RuleOutcome::Capped);
    assert_eq!(out.body, input);
    let lim = RuleLimits::default();
    assert_eq!(lim.max_hits, 10_000);
    assert_eq!(lim.body_growth, MIB);
}

/// `before` plus `after` bytes held by a stage's changes.
fn diff_bytes(changes: &[crosswire_core::Change]) -> usize {
    changes
        .iter()
        .map(|c| c.before().len() + c.after().len())
        .sum()
}

#[test]
fn body_diff_copies_charged_to_the_diff_budget() {
    // 1,000 hits of 2 bytes each is 2,000 diff bytes; the budget is 100.
    let limits = RuleLimits {
        max_diff_bytes: 100,
        ..RuleLimits::default()
    };
    let c = set_with(
        vec![
            lit(1, Target::ResponseBody, "a", "b"),
            lit(2, Target::ResponseBody, "b", "c"),
        ],
        &limits,
    );
    let input = Bytes::from(vec![b'a'; 1000]);
    let out = c.apply_body(&input, Side::Response, ScopeState::In, 4 * MIB);
    // The rules still run in full: the output does not depend on the budget.
    assert_eq!(out.per_rule[0].outcome, RuleOutcome::Applied { hits: 1000 });
    assert_eq!(out.per_rule[1].outcome, RuleOutcome::Applied { hits: 1000 });
    assert_eq!(&out.body[..], &[b'c'; 1000][..]);
    // 50 changes carry their bytes, then one marker, then the rest carry
    // positions only (the rule test lists them; the recorder drops them).
    assert!(diff_bytes(&out.changes) <= 100);
    let markers: Vec<usize> = out
        .changes
        .iter()
        .enumerate()
        .filter(|(_, ch)| crosswire_rules::is_diffs_truncated(ch.reason()))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(markers, vec![50], "one marker, where the budget ran out");
    assert_eq!(out.changes.len(), 2000 + 1);
    assert!(out.changes[..50]
        .iter()
        .all(|ch| ch.before().as_ref() == b"a" && ch.after().as_ref() == b"b"));
    assert!(out.changes[51..]
        .iter()
        .all(|ch| ch.before().is_empty() && ch.after().is_empty()));
    // Replay is refused past a marker: the bytes are not all there.
    assert_eq!(crosswire_rules::replay_forward(&input, &out.changes), None);
}

#[test]
fn whole_body_rules_copy_nothing_past_the_default_budget() {
    // 256 rules each matching a whole 4 MiB body would copy ~2 GiB of
    // diffs; with the default 1 MiB budget the first copy is refused.
    let rules = (1..=8)
        .map(|n| re(n, Target::ResponseBody, "(?s).+", "x$0"))
        .collect();
    let c = set(rules);
    let input = Bytes::from(vec![b'a'; 4 * MIB]);
    let out = c.apply_body(&input, Side::Response, ScopeState::In, 4 * MIB);
    assert!(out
        .per_rule
        .iter()
        .all(|r| r.outcome == RuleOutcome::Applied { hits: 1 }));
    assert_eq!(out.body.len(), 4 * MIB + 8);
    assert_eq!(diff_bytes(&out.changes), 0);
    assert!(crosswire_rules::is_diffs_truncated(out.changes[0].reason()));
    assert_eq!(out.changes.len(), 8 + 1);
    assert_eq!(RuleLimits::default().max_diff_bytes, MIB);
}

#[test]
fn change_list_bounded_past_the_diff_budget() {
    // 4 rules x 10,000 hits after a budget of 10 bytes: the change list
    // keeps the copied changes, one marker and at most
    // MAX_POSITION_ONLY_CHANGES more, not 40,000 records.
    let limits = RuleLimits {
        max_diff_bytes: 10,
        ..RuleLimits::default()
    };
    let c = set_with(
        vec![
            lit(1, Target::ResponseBody, "a", "b"),
            lit(2, Target::ResponseBody, "b", "c"),
            lit(3, Target::ResponseBody, "c", "d"),
            lit(4, Target::ResponseBody, "d", "e"),
        ],
        &limits,
    );
    let input = Bytes::from(vec![b'a'; 10_000]);
    let out = c.apply_body(&input, Side::Response, ScopeState::In, 4 * MIB);
    assert!(out
        .per_rule
        .iter()
        .all(|r| r.outcome == RuleOutcome::Applied { hits: 10_000 }));
    assert_eq!(&out.body[..], &[b'e'; 10_000][..]);
    assert_eq!(
        out.changes.len(),
        5 + 1 + crosswire_rules::MAX_POSITION_ONLY_CHANGES
    );
}

/// The best of three runs of one body pass.
fn time_pass(c: &crosswire_rules::Compiled, body: &Bytes) -> Duration {
    (0..3)
        .map(|_| {
            let t = Instant::now();
            let out = c.apply_body(body, Side::Response, ScopeState::In, 4 * MIB);
            std::hint::black_box(out);
            t.elapsed()
        })
        .min()
        .unwrap()
}

#[test]
fn pathological_patterns_are_linear() {
    let one = Bytes::from(vec![b'a'; MIB]);
    let four = Bytes::from(vec![b'a'; 4 * MIB]);
    for pattern in ["(a|aa)*c", ".*.*.*=", "x*"] {
        let c = set(vec![re(1, Target::ResponseBody, pattern, "-")]);
        let t1 = time_pass(&c, &one);
        let t4 = time_pass(&c, &four);
        // Debug build: generous absolute bound; the ratio is what shows a
        // super-linear blow-up (a backtracking engine would be quadratic or
        // exponential here).
        assert!(t4 < Duration::from_secs(20), "{pattern}: {t4:?} on 4 MiB");
        let ratio = t4.as_secs_f64() / t1.as_secs_f64().max(1e-6);
        // Linear is 4.0. macOS CI measured 5.2 and 5.9 because a 4 MiB body
        // falls out of the CPU cache; quadratic would be about 16, so 8.0
        // still catches any super-linear pass.
        assert!(
            ratio <= 8.0 || t4 < Duration::from_millis(5),
            "{pattern}: 4 MiB {t4:?} vs 1 MiB {t1:?} (ratio {ratio:.2})"
        );
    }
}

/// The body charge sums the enabled body rules of one side: plain
/// patterns are cheap, a counted repetition that passes the compile limits
/// is charged as the large automaton it is (the relay sends such passes to
/// the blocking pool).
#[test]
fn body_charge_flags_large_automata() {
    let plain = set(vec![
        lit(1, Target::ResponseBody, "foo", "bar"),
        re(2, Target::ResponseBody, "q{2,}", "r"),
        re(3, Target::RequestHeader, "a{4096}", "b"),
    ]);
    assert_eq!(plain.body_charge(Side::Response), 8 << 10);
    // Head rules are not charged here, whatever their size.
    assert_eq!(plain.body_charge(Side::Request), 0);

    let heavy = set(vec![re(1, Target::RequestBody, "a{4096}", "b")]);
    assert!(heavy.body_charge(Side::Request) >= 64 << 10);
    assert_eq!(heavy.body_charge(Side::Response), 0);
}

/// A template that repeats a group (`$0` 32,768 times fits the 64 KiB
/// replacement limit) is checked against the output bound before it is
/// expanded: one match of 1 MiB would otherwise expand to 32 GiB before
/// any check ran. The rule is capped and leaves its input.
#[test]
fn group_amplification_capped_before_expansion() {
    let amplify = "$0".repeat(32 << 10);
    let c = set(vec![
        re(1, Target::ResponseBody, "(?s).+", &amplify),
        re(
            2,
            Target::ResponseBody,
            "(?s)(.+)",
            &"${1}".repeat(16 << 10),
        ),
    ]);
    let body = Bytes::from(vec![b'a'; 1 << 20]);
    let out = c.apply_body(&body, Side::Response, ScopeState::In, 4 << 20);
    assert_eq!(out.body, body);
    assert!(out.changes.is_empty());
    for r in &out.per_rule {
        assert_eq!(r.outcome, RuleOutcome::Capped, "{:?}", r.rule);
    }

    // The same on a head line: the head stage stays within its own bound.
    let c = set(vec![re(
        1,
        Target::RequestHeader,
        "^User-Agent: .+$",
        &"$0".repeat(4 << 10),
    )]);
    let msg = req(b"GET / HTTP/1.1\r\nHost: a\r\nUser-Agent: curl/8.0 with a long tail\r\n\r\n");
    let out = c.apply_head(
        &msg,
        Side::Request,
        ScopeState::In,
        &ParserConfig::default(),
        None,
    );
    assert_eq!(whole(&out.message), whole(&msg));
    assert!(out.changes.is_empty());
    assert_ne!(
        out.per_rule[0].outcome,
        RuleOutcome::Applied { hits: 1 },
        "{:?}",
        out.per_rule
    );
}
