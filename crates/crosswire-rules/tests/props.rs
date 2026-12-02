//! Properties P1-P8 (spec §8) over the golden corpus (`corpus/h1/cases`) and
//! generated messages and rules.
mod common;

use std::sync::OnceLock;

use bytes::Bytes;
use common::{get_ctx, lit, parse, re, resp, whole};
use crosswire_core::Change;
use crosswire_h1::{BodyFraming, Parser, ParserConfig, Progress, RawMessage, ResponseContext};
use crosswire_model::ScopeState;
use crosswire_rules::{
    body_rules_apply, content_length_fixup, offset_changes, rechunk_single, replay_forward,
    undo_reverse, Compiled, Rule, RuleLimits, RuleOutcome, RuleSet, Side, Target,
};
use proptest::prelude::*;
use proptest::sample::Index;

/// One parsed corpus message.
#[derive(Clone, Debug)]
struct Case {
    name: String,
    side: Side,
    ctx: Option<ResponseContext>,
    msg: RawMessage,
}

fn corpus() -> &'static [Case] {
    static CASES: OnceLock<Vec<Case>> = OnceLock::new();
    CASES.get_or_init(|| {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/h1/cases");
        let mut out = Vec::new();
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("cannot read {dir:?}: {e}"))
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            let file = path.file_name().unwrap().to_string_lossy().into_owned();
            let Some(name) = file.strip_suffix(".msg") else {
                continue;
            };
            let input = std::fs::read(&path).unwrap();
            let json = std::fs::read_to_string(dir.join(format!("{name}.expect.json"))).unwrap();
            let expect: serde_json::Value = serde_json::from_str(&json).unwrap();
            if expect.get("error").is_some() || expect.get("limits").is_some() {
                continue;
            }
            let (side, ctx, parser) = match expect["kind"].as_str() {
                Some("request") => (
                    Side::Request,
                    None,
                    Parser::request(&ParserConfig::default()),
                ),
                Some("response") => {
                    let c = &expect["ctx"];
                    let mut ctx =
                        ResponseContext::for_method(c["method"].as_str().unwrap().as_bytes());
                    ctx.is_connect = c["is_connect"].as_bool().unwrap_or(false);
                    (
                        Side::Response,
                        Some(ctx),
                        Parser::response(&ParserConfig::default(), ctx),
                    )
                }
                other => panic!("case {name}: kind {other:?}"),
            };
            let mut p = parser;
            let Ok(step) = p.feed(&input) else { continue };
            let Progress::Head(m) = step.event else {
                continue;
            };
            // Bytes after the head are the inline body (wire form).
            let msg = m.with_inline_body(Bytes::copy_from_slice(&input[step.consumed..]));
            out.push(Case {
                name: name.to_owned(),
                side,
                ctx,
                msg,
            });
        }
        assert!(out.len() > 50, "only {} corpus cases loaded", out.len());
        out
    })
}

fn case() -> impl Strategy<Value = Case> {
    prop::sample::select(corpus().to_vec())
}

/// A regex matching exactly `bytes`, whatever they are.
fn bytes_pattern(bytes: &[u8]) -> String {
    let mut p = String::from("(?-u:");
    for b in bytes {
        p.push_str(&format!("\\x{b:02X}"));
    }
    p.push(')');
    p
}

/// Bytes `[start, start + len)` of `buf`, picked by two indexes, at most
/// `max` long and never empty when `buf` is not.
fn pick<'a>(buf: &'a [u8], start: &Index, len: &Index, max: usize) -> &'a [u8] {
    if buf.is_empty() {
        return buf;
    }
    let s = start.index(buf.len());
    let room = (buf.len() - s).min(max);
    let n = 1 + len.index(room);
    &buf[s..s + n]
}

/// A replacement without `$` (no templates) and without CR or LF.
fn plain_replacement(min: usize) -> impl Strategy<Value = String> {
    proptest::string::string_regex(&format!("[ -#%-~]{{{min},12}}")).unwrap()
}

fn head_target(side: Side, first_line: bool) -> Target {
    match (side, first_line) {
        (Side::Request, true) => Target::RequestFirstLine,
        (Side::Request, false) => Target::RequestHeader,
        (Side::Response, true) => Target::ResponseFirstLine,
        (Side::Response, false) => Target::ResponseHeader,
    }
}

fn body_target(side: Side) -> Target {
    match side {
        Side::Request => Target::RequestBody,
        Side::Response => Target::ResponseBody,
    }
}

fn compile(rules: Vec<Rule>) -> Compiled {
    RuleSet {
        enabled: true,
        rules,
    }
    .compile(&RuleLimits::default())
    .expect("compiles")
}

/// A head rule built from a substring of the message's head.
#[derive(Clone, Debug)]
struct HeadRuleSpec {
    first_line: bool,
    start: Index,
    len: Index,
    replace: String,
}

fn head_rule_spec() -> impl Strategy<Value = HeadRuleSpec> {
    (
        any::<bool>(),
        any::<Index>(),
        any::<Index>(),
        plain_replacement(1),
    )
        .prop_map(|(first_line, start, len, replace)| HeadRuleSpec {
            first_line,
            start,
            len,
            replace,
        })
}

fn head_rule(n: u128, case: &Case, spec: &HeadRuleSpec) -> Rule {
    let text = pick(case.msg.bytes(), &spec.start, &spec.len, 24);
    re(
        n,
        head_target(case.side, spec.first_line),
        &bytes_pattern(text),
        &spec.replace,
    )
}

/// The relay's pipeline on one message: head rules, body rules when the
/// message is framed by a plain `Content-Length`, then the fix-up.
fn pipeline(c: &Compiled, case: &Case) -> (RawMessage, Vec<Change>) {
    let cfg = ParserConfig::default();
    let head = c.apply_head(&case.msg, case.side, ScopeState::In, &cfg, case.ctx);
    let mut changes = head.changes;
    let mut out = head.message;
    let cl_framed = matches!(out.head().framing(), BodyFraming::ContentLength(_));
    if cl_framed && body_rules_apply(&out) {
        let body = c.apply_body(out.body().unwrap(), case.side, ScopeState::In, 4 << 20);
        if body.changes.is_empty() {
            // The fix-up runs only after a body rule changed the body.
            return (out, changes);
        }
        changes.extend(offset_changes(body.changes, out.bytes().len()));
        out = out.with_inline_body(body.body);
        if let Some(fixed) = content_length_fixup(&out, &cfg, case.ctx).unwrap() {
            changes.extend(fixed.changes);
            out = fixed.message;
        }
    }
    (out, changes)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// P1 identity: no match, or every rule disabled, gives byte-identical
    /// output and no changes.
    #[test]
    fn p1_identity(case in case(), spec in head_rule_spec(), body_text in "[a-z]{1,8}") {
        let never = "\u{1}never-in-a-message\u{1}";
        let nomatch = compile(vec![
            lit(1, head_target(case.side, true), never, "x"),
            lit(2, head_target(case.side, false), never, "x"),
            lit(3, body_target(case.side), never, "x"),
        ]);
        let (out, changes) = pipeline(&nomatch, &case);
        prop_assert_eq!(whole(&out), whole(&case.msg));
        prop_assert!(changes.is_empty());

        let mut rules = vec![
            head_rule(1, &case, &spec),
            lit(2, body_target(case.side), &body_text, "x"),
        ];
        for r in &mut rules {
            r.enabled = false;
        }
        let disabled = compile(rules.clone());
        let (out, changes) = pipeline(&disabled, &case);
        prop_assert_eq!(whole(&out), whole(&case.msg));
        prop_assert!(changes.is_empty());

        for r in &mut rules {
            r.enabled = true;
        }
        let master_off = RuleSet { enabled: false, rules }.compile(&RuleLimits::default()).unwrap();
        let (out, changes) = pipeline(&master_off, &case);
        prop_assert_eq!(whole(&out), whole(&case.msg));
        prop_assert!(changes.is_empty());
    }

    /// P2 diff replay, both directions (spec correction 1): the changes
    /// replayed forward from the input give the output (a response, whose
    /// canonical bytes are the input), and undone in reverse from the output
    /// give the input (a request, whose canonical bytes are the output).
    #[test]
    fn p2_diff_replay(
        case in case(),
        specs in prop::collection::vec(head_rule_spec(), 1..4),
        body_start in any::<Index>(),
        body_len in any::<Index>(),
        body_replace in "[ -#%-~\r\n]{0,12}",
    ) {
        let mut rules: Vec<Rule> = specs.iter().enumerate()
            .map(|(i, s)| head_rule(i as u128 + 1, &case, s))
            .collect();
        if let Some(body) = case.msg.body().filter(|b| !b.is_empty()) {
            let text = pick(body, &body_start, &body_len, 16);
            rules.push(re(9, body_target(case.side), &bytes_pattern(text), &body_replace));
        }
        let c = compile(rules);
        let (out, changes) = pipeline(&c, &case);
        let input = whole(&case.msg);
        let output = whole(&out);
        prop_assert_eq!(replay_forward(&input, &changes), Some(output.clone()), "{}", case.name);
        prop_assert_eq!(undo_reverse(&output, &changes), Some(input), "{}", case.name);
    }

    /// P3 bounds: the body output stays under max(input, hold) + growth,
    /// hits never pass the cap, and a capped rule leaves its input.
    #[test]
    fn p3_bounds(
        body in prop::collection::vec(prop::sample::select(b"aab=x\n".to_vec()), 0..400),
        pattern in prop::sample::select(vec!["a", "a+", "x*", "", "b|=", "(?s).", "^", "$"]),
        replace in "[a-c]{0,40}",
        max_hits in 1u32..50,
        body_growth in 0usize..200,
        hold in 0usize..500,
    ) {
        let limits = RuleLimits { max_hits, body_growth, ..RuleLimits::default() };
        let c = RuleSet { enabled: true, rules: vec![re(1, Target::ResponseBody, pattern, &replace)] }
            .compile(&limits).unwrap();
        let input = Bytes::from(body);
        let out = c.apply_body(&input, Side::Response, ScopeState::In, hold);
        prop_assert!(out.body.len() <= input.len().max(hold) + body_growth);
        match &out.per_rule[0].outcome {
            RuleOutcome::Applied { hits } => prop_assert!(*hits <= max_hits),
            RuleOutcome::Capped | RuleOutcome::NoMatch => {
                prop_assert_eq!(&out.body, &input);
                prop_assert!(out.changes.is_empty());
            }
            other => prop_assert!(false, "unexpected {:?}", other),
        }
        prop_assert_eq!(replay_forward(&input, &out.changes), Some(out.body.to_vec()));
    }

    /// P4 isolation: head targets never touch body bytes, and body changes
    /// (moved past the head) never address head bytes.
    #[test]
    fn p4_isolation(
        case in case(),
        specs in prop::collection::vec(head_rule_spec(), 1..4),
        replace in "[ -#%-~]{0,8}",
    ) {
        let rules: Vec<Rule> = specs.iter().enumerate()
            .map(|(i, s)| head_rule(i as u128 + 1, &case, s))
            .collect();
        let c = compile(rules);
        let out = c.apply_head(&case.msg, case.side, ScopeState::In, &ParserConfig::default(), case.ctx);
        prop_assert_eq!(out.message.body(), case.msg.body(), "{}", case.name);
        // Each change addresses its own rule's output (a later rule can
        // shrink the head below an earlier span), so the spans are checked
        // step by step while replaying them over the head alone.
        let mut cur = case.msg.bytes().to_vec();
        for ch in &out.changes {
            let next = replay_forward(&cur, core::slice::from_ref(ch));
            prop_assert!(next.is_some(), "{}: a head change does not fit the head", case.name);
            cur = next.unwrap();
            prop_assert!(ch.span().range().end <= cur.len());
        }
        prop_assert_eq!(cur, out.message.bytes().to_vec(), "{}", case.name);

        let c = compile(vec![re(1, body_target(case.side), "(?s).", &replace)]);
        let body = case.msg.body().unwrap();
        let b = c.apply_body(body, case.side, ScopeState::In, 4 << 20);
        let head_len = case.msg.bytes().len();
        for ch in offset_changes(b.changes, head_len) {
            prop_assert!(ch.span().start() as usize >= head_len);
        }
    }

    /// P5 re-parse or refuse: every applied head rule leaves a message that
    /// parses to the same head; a failed one leaves its input untouched.
    #[test]
    fn p5_reparse_or_refuse(case in case(), spec in head_rule_spec(), cut in any::<bool>()) {
        let mut rule = head_rule(1, &case, &spec);
        if cut && !spec.first_line {
            // Empty results remove whole lines; mix those in.
            rule.replace.clear();
        }
        let c = compile(vec![rule]);
        let cfg = ParserConfig::default();
        let out = c.apply_head(&case.msg, case.side, ScopeState::In, &cfg, case.ctx);
        match &out.per_rule[0].outcome {
            RuleOutcome::Applied { .. } => {
                let bytes = whole(&out.message);
                let parser = match case.side {
                    Side::Request => Parser::request(&cfg),
                    Side::Response => Parser::response(&cfg, case.ctx.unwrap()),
                };
                let again = parse(parser, &bytes);
                prop_assert_eq!(again.bytes(), out.message.bytes(), "{}", case.name);
                prop_assert_eq!(again.head(), out.message.head());
                prop_assert_eq!(out.message.body(), case.msg.body());
            }
            RuleOutcome::Failed(_) | RuleOutcome::NoMatch => {
                prop_assert_eq!(whole(&out.message), whole(&case.msg));
                prop_assert!(out.changes.is_empty());
            }
            other => prop_assert!(false, "unexpected {:?}", other),
        }
    }

    /// P6 length fix-up: after a body change under `Content-Length`, the
    /// parsed length equals the body length.
    #[test]
    fn p6_length_fixup(
        body in "[a-d]{0,64}",
        pattern in prop::sample::select(vec!["a", "b+", "c*", "(?s).", "d"]),
        replace in "[a-z]{0,6}",
    ) {
        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n", body.len());
        let msg = resp(format!("{head}{body}").as_bytes());
        let msg = if body.is_empty() { msg.with_inline_body(Bytes::new()) } else { msg };
        let c = compile(vec![re(1, Target::ResponseBody, pattern, &replace)]);
        let b = c.apply_body(msg.body().unwrap(), Side::Response, ScopeState::In, 4 << 20);
        let out = msg.clone().with_inline_body(b.body.clone());
        let fixed = content_length_fixup(&out, &ParserConfig::default(), Some(get_ctx())).unwrap();
        let final_msg = fixed.map(|f| f.message).unwrap_or(out);
        prop_assert_eq!(
            final_msg.head().framing(),
            &BodyFraming::ContentLength(b.body.len() as u64)
        );
        prop_assert_eq!(final_msg.body().map(|b| b.to_vec()), Some(b.body.to_vec()));
    }

    /// P7 chunk re-emit: the single-chunk output decodes to the rewritten
    /// body, and the trailers come back byte for byte.
    #[test]
    fn p7_chunk_reemit(
        body in prop::collection::vec(any::<u8>(), 0..300),
        trailers in prop::collection::vec(("[A-Za-z][A-Za-z0-9-]{0,8}", "[ -~]{0,10}"), 0..3),
    ) {
        let mut raw = Vec::new();
        for (n, v) in &trailers {
            raw.extend_from_slice(format!("{n}: {}\r\n", v.trim()).as_bytes());
        }
        let wire = rechunk_single(&body, &raw);
        let mut bytes = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        let head_len = bytes.len();
        bytes.extend_from_slice(&wire);
        let mut p = Parser::response(&ParserConfig::default(), get_ctx());
        let mut at = 0;
        let mut data = Vec::new();
        let mut got_trailers = Vec::new();
        loop {
            let step = p.feed(&bytes[at..]).unwrap();
            let input = &bytes[at..];
            match &step.event {
                Progress::BodyData { data: d, .. } => data.extend_from_slice(&input[d.range()]),
                Progress::Trailers(fields) => {
                    for f in fields {
                        got_trailers.extend_from_slice(&input[f.line().range()]);
                    }
                }
                Progress::NeedMore => prop_assert!(false, "incomplete at {}", at),
                _ => {}
            }
            let done = matches!(step.event, Progress::Done);
            at += step.consumed;
            if done {
                break;
            }
        }
        prop_assert_eq!(data, body);
        prop_assert_eq!(got_trailers, raw);
        prop_assert_eq!(at, bytes.len());
        prop_assert!(head_len < at);
    }

    /// P8 determinism and order: the same input gives the same output; two
    /// rules on disjoint bytes commute; an interacting pair follows list
    /// order.
    #[test]
    fn p8_order(body in "[a-d]{0,64}", r1 in "[xy]{0,3}", r2 in "[uv]{0,3}") {
        let input = Bytes::from(body.clone());
        let a = lit(1, Target::ResponseBody, "a", &r1);
        let c = lit(2, Target::ResponseBody, "c", &r2);
        let ac = compile(vec![a.clone(), c.clone()]);
        let ca = compile(vec![c, a]);
        let one = ac.apply_body(&input, Side::Response, ScopeState::In, 0).body;
        let two = ac.apply_body(&input, Side::Response, ScopeState::In, 0).body;
        prop_assert_eq!(&one, &two);
        prop_assert_eq!(&one, &ca.apply_body(&input, Side::Response, ScopeState::In, 0).body);

        // a -> b then b -> c turns every a and b into c; the other order
        // keeps the a's as b's.
        let ab_bc = compile(vec![lit(1, Target::ResponseBody, "a", "b"), lit(2, Target::ResponseBody, "b", "c")]);
        let bc_ab = compile(vec![lit(2, Target::ResponseBody, "b", "c"), lit(1, Target::ResponseBody, "a", "b")]);
        let first = ab_bc.apply_body(&input, Side::Response, ScopeState::In, 0).body;
        let second = bc_ab.apply_body(&input, Side::Response, ScopeState::In, 0).body;
        prop_assert_eq!(first.to_vec(), body.replace(['a', 'b'], "c").into_bytes());
        prop_assert_eq!(second.to_vec(), body.replace('b', "c").replace('a', "b").into_bytes());
    }
}
