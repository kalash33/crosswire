//! Apply semantics (spec §3.1-§3.3): start-line, header and body targets,
//! list order, scope, counters, fix-ups and diff replay.
mod common;

use bytes::Bytes;
use common::{get_ctx, lit, re, req, resp, set, set_with, whole};
use crosswire_core::{ChangeOp, ChangeReason};
use crosswire_h1::{
    BodyFraming, ParseLimits, Parser, ParserConfig, Progress, RawMessage, ResponseContext,
};
use crosswire_model::ScopeState;
use crosswire_rules::{
    body_rules_apply, content_length_fixup, offset_changes, rechunk_single, replay_forward,
    undo_reverse, AppliesTo, RuleLimits, RuleOutcome, RuleSet, Side, SkipReason, Target,
};
use ulid::Ulid;

const REQ: &[u8] =
    b"GET /a?x=1 HTTP/1.1\r\nHost: example.com\r\nUser-Agent: curl/8\r\nAccept: */*\r\n\r\n";
const RESP: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 11\r\nX-Frame-Options: DENY\r\n\r\nhello world";

fn cfg() -> ParserConfig {
    ParserConfig::default()
}

fn outcome(per_rule: &[crosswire_rules::RuleReport], n: u128) -> RuleOutcome {
    per_rule
        .iter()
        .find(|r| r.rule == Ulid(n))
        .map(|r| r.outcome.clone())
        .unwrap_or_else(|| panic!("no report for rule {n}"))
}

#[test]
fn first_line_rule_rewrites_request_line() {
    let c = set(vec![re(1, Target::RequestFirstLine, r"^GET /a", "GET /b")]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert!(out.message.bytes().starts_with(b"GET /b?x=1 HTTP/1.1\r\n"));
    assert_eq!(outcome(&out.per_rule, 1), RuleOutcome::Applied { hits: 1 });
    assert_eq!(out.changes.len(), 1);
    assert_eq!(
        out.changes[0].reason(),
        &ChangeReason::MatchReplace {
            rule: Ulid(1).to_string()
        }
    );
}

#[test]
fn first_line_rule_sees_only_the_start_line() {
    // `$` anchors the end of the start line, not of the head.
    let c = set(vec![re(
        1,
        Target::RequestFirstLine,
        r"HTTP/1\.1$",
        "HTTP/1.0",
    )]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert!(out
        .message
        .bytes()
        .starts_with(b"GET /a?x=1 HTTP/1.0\r\nHost:"));
    // A header text does not match a first-line rule.
    let c = set(vec![lit(1, Target::RequestFirstLine, "curl", "wget")]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert_eq!(outcome(&out.per_rule, 1), RuleOutcome::NoMatch);
    assert_eq!(whole(&out.message), REQ);
}

#[test]
fn response_first_line_rule() {
    let c = set(vec![lit(
        1,
        Target::ResponseFirstLine,
        "200 OK",
        "201 Created",
    )]);
    let out = c.apply_head(
        &resp(RESP),
        Side::Response,
        ScopeState::In,
        &cfg(),
        Some(get_ctx()),
    );
    assert!(out.message.bytes().starts_with(b"HTTP/1.1 201 Created\r\n"));
    // The body is untouched.
    assert_eq!(
        out.message.body().map(|b| &b[..]),
        Some(&b"hello world"[..])
    );
}

#[test]
fn header_rule_replaces_value() {
    let c = set(vec![lit(1, Target::RequestHeader, "curl/8", "Mozilla/5.0")]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    let text = String::from_utf8(whole(&out.message)).unwrap();
    assert!(text.contains("\r\nUser-Agent: Mozilla/5.0\r\n"), "{text}");
    assert_eq!(out.changes.len(), 1);
    assert_eq!(out.changes[0].op(), ChangeOp::Replace);
    assert_eq!(&out.changes[0].before()[..], b"curl/8");
    assert_eq!(&out.changes[0].after()[..], b"Mozilla/5.0");
}

#[test]
fn header_anchors_are_per_line() {
    // `^Accept:` matches the start of the Accept line only; `$` its end.
    let c = set(vec![re(
        1,
        Target::RequestHeader,
        r"^Accept: .*$",
        "Accept: text/plain",
    )]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    let text = String::from_utf8(whole(&out.message)).unwrap();
    assert!(text.contains("\r\nAccept: text/plain\r\n\r\n"), "{text}");
    // `^` never matches inside a line.
    let c = set(vec![re(1, Target::RequestHeader, r"^example", "x")]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert_eq!(outcome(&out.per_rule, 1), RuleOutcome::NoMatch);
}

#[test]
fn header_line_has_no_terminator() {
    // `\r` and `\n` are not part of the matched text.
    let c = set(vec![re(1, Target::RequestHeader, r"\r|\n", "X")]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert_eq!(outcome(&out.per_rule, 1), RuleOutcome::NoMatch);
    assert_eq!(whole(&out.message), REQ);
}

#[test]
fn header_empty_pattern_adds_a_line() {
    let c = set(vec![lit(1, Target::RequestHeader, "", "X-Added: 1")]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert!(
        out.message
            .bytes()
            .ends_with(b"Accept: */*\r\nX-Added: 1\r\n\r\n"),
        "{:?}",
        out.message.bytes()
    );
    assert_eq!(outcome(&out.per_rule, 1), RuleOutcome::Applied { hits: 1 });
    assert_eq!(out.changes.len(), 1);
    assert_eq!(out.changes[0].op(), ChangeOp::Insert);
    // The regex form of an empty pattern behaves the same.
    let c = set(vec![re(1, Target::RequestHeader, "", "X-Added: 1")]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert!(out.message.bytes().ends_with(b"X-Added: 1\r\n\r\n"));
    assert_eq!(out.message.head().headers().len(), 4);
}

#[test]
fn header_empty_result_removes_the_line() {
    let c = set(vec![re(
        1,
        Target::ResponseHeader,
        r"(?i)^x-frame-options:.*$",
        "",
    )]);
    let out = c.apply_head(
        &resp(RESP),
        Side::Response,
        ScopeState::In,
        &cfg(),
        Some(get_ctx()),
    );
    let text = String::from_utf8(whole(&out.message)).unwrap();
    assert_eq!(
        text,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 11\r\n\r\nhello world"
    );
    assert_eq!(out.changes.len(), 1);
    assert_eq!(out.changes[0].op(), ChangeOp::Delete);
    assert_eq!(&out.changes[0].before()[..], b"X-Frame-Options: DENY\r\n");
}

#[test]
fn header_obs_fold_is_one_line() {
    let msg = req(b"GET / HTTP/1.1\r\nHost: x\r\nX-Long: a\r\n b\r\n\r\n");
    // The folded continuation belongs to the X-Long line: removing it
    // removes both physical lines.
    let c = set(vec![re(1, Target::RequestHeader, r"^X-Long:[\s\S]*$", "")]);
    let out = c.apply_head(&msg, Side::Request, ScopeState::In, &cfg(), None);
    assert_eq!(whole(&out.message), b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
}

#[test]
fn literal_case_insensitive_matches_any_case() {
    let mut r = lit(1, Target::RequestHeader, "user-agent", "UA");
    r.matcher = crosswire_rules::Matcher::Literal {
        text: "user-agent".to_owned(),
        case_insensitive: true,
    };
    let c = set(vec![r]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert!(String::from_utf8(whole(&out.message))
        .unwrap()
        .contains("\r\nUA: curl/8\r\n"));
}

#[test]
fn capture_groups_expand() {
    let c = set(vec![re(
        1,
        Target::RequestHeader,
        r"^(Host): (\S+)$",
        "$1: staging.$2 $$${0}",
    )]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert!(String::from_utf8(whole(&out.message))
        .unwrap()
        .contains("\r\nHost: staging.example.com $Host: example.com\r\n"));
}

#[test]
fn head_rules_never_touch_the_body() {
    // The body contains the same text as the header; only the header changes.
    let c = set(vec![lit(1, Target::ResponseHeader, "text/html", "X")]);
    let msg =
        resp(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 9\r\n\r\ntext/html");
    let out = c.apply_head(
        &msg,
        Side::Response,
        ScopeState::In,
        &cfg(),
        Some(get_ctx()),
    );
    assert_eq!(out.message.body().map(|b| &b[..]), Some(&b"text/html"[..]));
    assert!(out
        .message
        .bytes()
        .starts_with(b"HTTP/1.1 200 OK\r\nContent-Type: X\r\n"));
}

#[test]
fn a_head_that_no_longer_parses_is_failed_and_discarded() {
    let small = ParserConfig::builder()
        .limits(ParseLimits::builder().head_size(128).build())
        .build();
    let c = set(vec![
        lit(1, Target::RequestHeader, "curl/8", &"x".repeat(200)),
        lit(2, Target::RequestHeader, "*/*", "text/html"),
    ]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &small, None);
    assert!(matches!(outcome(&out.per_rule, 1), RuleOutcome::Failed(_)));
    // The pipeline continues with the previous output.
    assert_eq!(outcome(&out.per_rule, 2), RuleOutcome::Applied { hits: 1 });
    assert!(String::from_utf8(whole(&out.message))
        .unwrap()
        .contains("User-Agent: curl/8\r\nAccept: text/html\r\n"));
    let s = c.stats_of(Ulid(1)).unwrap();
    assert_eq!((s.failed, s.messages, s.hits), (1, 0, 0));
}

#[test]
fn a_head_rule_that_moves_the_head_end_is_failed() {
    // Cutting `X: a\r` out of a folded line leaves `\r\n\n b`: an early
    // empty line that would turn the rest of the head into body bytes.
    let msg = req(b"GET / HTTP/1.1\r\nHost: x\r\nX: a\r\n b\r\nY: 1\r\n\r\n");
    let c = set(vec![lit(1, Target::RequestHeader, "X: a\r", "")]);
    let out = c.apply_head(&msg, Side::Request, ScopeState::In, &cfg(), None);
    assert!(
        matches!(outcome(&out.per_rule, 1), RuleOutcome::Failed(_)),
        "{:?}",
        out.per_rule
    );
    assert_eq!(whole(&out.message), whole(&msg));
    assert!(out.changes.is_empty());
}

#[test]
fn framing_header_rule_sets_the_flag() {
    let c = set(vec![lit(
        1,
        Target::ResponseHeader,
        "Content-Length: 11",
        "Content-Length: 5",
    )]);
    let out = c.apply_head(
        &resp(RESP),
        Side::Response,
        ScopeState::In,
        &cfg(),
        Some(get_ctx()),
    );
    assert!(out.framing_touched);
    for (text, replace) in [
        ("X-Frame-Options: DENY", "Transfer-Encoding: chunked"),
        ("X-Frame-Options: DENY", "Connection: close"),
        ("Content-Length: 11", ""),
    ] {
        let c = set(vec![lit(1, Target::ResponseHeader, text, replace)]);
        let out = c.apply_head(
            &resp(RESP),
            Side::Response,
            ScopeState::In,
            &cfg(),
            Some(get_ctx()),
        );
        assert!(out.framing_touched, "{text} -> {replace}");
    }
    // An added Connection line touches framing as well.
    let c = set(vec![lit(
        1,
        Target::ResponseHeader,
        "",
        "Connection: close",
    )]);
    let out = c.apply_head(
        &resp(RESP),
        Side::Response,
        ScopeState::In,
        &cfg(),
        Some(get_ctx()),
    );
    assert!(out.framing_touched);
    // Other headers do not.
    let c = set(vec![lit(1, Target::ResponseHeader, "DENY", "SAMEORIGIN")]);
    let out = c.apply_head(
        &resp(RESP),
        Side::Response,
        ScopeState::In,
        &cfg(),
        Some(get_ctx()),
    );
    assert!(!out.framing_touched);
    assert!(!out.changes.is_empty());
}

#[test]
fn a_status_change_that_changes_framing_sets_the_flag() {
    // 204 has no body: the parsed framing changes, so the relay must close.
    let c = set(vec![lit(
        1,
        Target::ResponseFirstLine,
        "200 OK",
        "204 No Content",
    )]);
    let out = c.apply_head(
        &resp(RESP),
        Side::Response,
        ScopeState::In,
        &cfg(),
        Some(get_ctx()),
    );
    assert!(out.framing_touched);
}

#[test]
fn rule_never_reapplies_to_own_output() {
    let c = set(vec![lit(1, Target::RequestHeader, "a", "aa")]);
    let msg = req(b"GET / HTTP/1.1\r\nHost: x\r\nX: a\r\n\r\n");
    let out = c.apply_head(&msg, Side::Request, ScopeState::In, &cfg(), None);
    assert!(out.message.bytes().ends_with(b"X: aa\r\n\r\n"));
    let body = c.apply_body(
        &Bytes::from_static(b"aaa"),
        Side::Request,
        ScopeState::In,
        0,
    );
    // No request-body rule: nothing ran.
    assert_eq!(&body.body[..], b"aaa");

    let c = set(vec![lit(1, Target::ResponseBody, "a", "aa")]);
    let body = c.apply_body(
        &Bytes::from_static(b"aba"),
        Side::Response,
        ScopeState::In,
        0,
    );
    assert_eq!(&body.body[..], b"aabaa");
    assert_eq!(outcome(&body.per_rule, 1), RuleOutcome::Applied { hits: 2 });
}

#[test]
fn rules_run_in_list_order() {
    let ab = set(vec![
        lit(1, Target::ResponseBody, "a", "b"),
        lit(2, Target::ResponseBody, "b", "c"),
    ]);
    let ba = set(vec![
        lit(2, Target::ResponseBody, "b", "c"),
        lit(1, Target::ResponseBody, "a", "b"),
    ]);
    let input = Bytes::from_static(b"ab");
    assert_eq!(
        &ab.apply_body(&input, Side::Response, ScopeState::In, 0)
            .body[..],
        b"cc"
    );
    assert_eq!(
        &ba.apply_body(&input, Side::Response, ScopeState::In, 0)
            .body[..],
        b"bc"
    );
    // Head rules interleave start-line and header targets in list order.
    let c = set(vec![
        lit(1, Target::RequestHeader, "example.com", "one"),
        lit(2, Target::RequestFirstLine, "/a", "/b"),
        lit(3, Target::RequestHeader, "one", "two"),
    ]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    let text = String::from_utf8(whole(&out.message)).unwrap();
    assert!(
        text.starts_with("GET /b?x=1") && text.contains("Host: two\r\n"),
        "{text}"
    );
    let ids: Vec<_> = out.per_rule.iter().map(|r| r.rule).collect();
    assert_eq!(ids, vec![Ulid(1), Ulid(2), Ulid(3)]);
}

#[test]
fn scope_filters_in_scope_rules() {
    let mut in_scope = lit(1, Target::RequestHeader, "curl/8", "a");
    in_scope.applies_to = AppliesTo::InScope;
    let all = lit(2, Target::RequestHeader, "*/*", "b");
    let c = set(vec![in_scope, all]);
    for (scope, want_first) in [
        (ScopeState::In, true),
        (ScopeState::Empty, true),
        (ScopeState::Out, false),
        (ScopeState::HostMismatch, false),
        (ScopeState::Unknown, false),
    ] {
        let out = c.apply_head(&req(REQ), Side::Request, scope, &cfg(), None);
        let text = String::from_utf8(whole(&out.message)).unwrap();
        assert_eq!(text.contains("User-Agent: a\r\n"), want_first, "{scope:?}");
        assert!(text.contains("Accept: b\r\n"), "{scope:?}");
        // A rule that does not apply to the scope is not reported.
        assert_eq!(
            out.per_rule.iter().any(|r| r.rule == Ulid(1)),
            want_first,
            "{scope:?}"
        );
    }
}

#[test]
fn master_off_and_disabled_rules_do_nothing() {
    let off = RuleSet {
        enabled: false,
        rules: vec![lit(1, Target::RequestHeader, "curl", "x")],
    }
    .compile(&RuleLimits::default())
    .unwrap();
    let out = off.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert_eq!(whole(&out.message), REQ);
    assert!(out.changes.is_empty() && out.per_rule.is_empty());

    let mut r = lit(1, Target::RequestHeader, "curl", "x");
    r.enabled = false;
    let c = set(vec![r]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert_eq!(whole(&out.message), REQ);
    assert!(out.per_rule.is_empty());
}

#[test]
fn an_identical_replacement_is_no_change() {
    let c = set(vec![lit(1, Target::RequestHeader, "curl", "curl")]);
    let out = c.apply_head(&req(REQ), Side::Request, ScopeState::In, &cfg(), None);
    assert_eq!(outcome(&out.per_rule, 1), RuleOutcome::NoMatch);
    assert!(out.changes.is_empty());
    assert_eq!(c.stats_of(Ulid(1)).unwrap().messages, 0);
}

#[test]
fn counters_follow_outcomes() {
    let c = set(vec![lit(1, Target::ResponseBody, "o", "0")]);
    let input = Bytes::from_static(b"foo boo");
    c.apply_body(&input, Side::Response, ScopeState::In, 0);
    c.apply_body(&input, Side::Response, ScopeState::In, 0);
    c.apply_body(
        &Bytes::from_static(b"xyz"),
        Side::Response,
        ScopeState::In,
        0,
    );
    let s = c.stats_of(Ulid(1)).unwrap();
    assert_eq!((s.hits, s.messages), (8, 2));
    let reports = c.skip_body(Side::Response, ScopeState::In, SkipReason::Encoded);
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].outcome,
        RuleOutcome::Skipped(SkipReason::Encoded)
    );
    assert_eq!(c.stats_of(Ulid(1)).unwrap().skipped.encoded, 1);
    // No body rule on the request side: nothing is skipped or counted.
    assert!(c
        .skip_body(Side::Request, ScopeState::In, SkipReason::Budget)
        .is_empty());
}

#[test]
fn body_changes_are_per_hit_in_output_coordinates() {
    let c = set(vec![re(1, Target::ResponseBody, r"(\w+)=(\w+)", "$2=$1")]);
    let out = c.apply_body(
        &Bytes::from_static(b"a=bb&ccc=d"),
        Side::Response,
        ScopeState::In,
        0,
    );
    assert_eq!(&out.body[..], b"bb=a&d=ccc");
    assert_eq!(out.changes.len(), 2);
    assert_eq!(out.changes[1].span().range(), 5..10);
    assert_eq!(&out.changes[1].after()[..], b"d=ccc");
    assert_eq!(&out.changes[1].before()[..], b"ccc=d");
}

#[test]
fn body_can_become_empty() {
    let c = set(vec![re(1, Target::RequestBody, r"(?s).+", "")]);
    let out = c.apply_body(
        &Bytes::from_static(b"secret"),
        Side::Request,
        ScopeState::In,
        0,
    );
    assert!(out.body.is_empty());
    assert_eq!(out.changes.len(), 1);
    assert_eq!(out.changes[0].op(), ChangeOp::Delete);
}

#[test]
fn content_length_fixup_tracks_the_body() {
    let c = set(vec![lit(1, Target::ResponseBody, "world", "there, world")]);
    let msg = resp(RESP);
    let body = c.apply_body(msg.body().unwrap(), Side::Response, ScopeState::In, 0);
    let rebuilt = msg.clone().with_inline_body(body.body.clone());
    let fixed = content_length_fixup(&rebuilt, &cfg(), Some(get_ctx()))
        .unwrap()
        .expect("a fix-up");
    assert_eq!(
        fixed.message.head().framing(),
        &BodyFraming::ContentLength(18)
    );
    assert_eq!(fixed.changes.len(), 1);
    assert_eq!(fixed.changes[0].reason(), &ChangeReason::ContentLength);
    // Nothing to do when the length already fits.
    assert!(content_length_fixup(&msg, &cfg(), Some(get_ctx()))
        .unwrap()
        .is_none());
}

#[test]
fn no_content_length_fixup_with_transfer_encoding_or_conflicts() {
    let chunked = resp(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
    let chunked = chunked.with_inline_body(Bytes::from_static(b"abc"));
    assert!(content_length_fixup(&chunked, &cfg(), Some(get_ctx()))
        .unwrap()
        .is_none());
    let both = req(
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n",
    )
    .with_inline_body(Bytes::from_static(b"abcd"));
    assert!(content_length_fixup(&both, &cfg(), None).unwrap().is_none());
    let differing =
        req(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\n")
            .with_inline_body(Bytes::from_static(b"abcde"));
    assert!(content_length_fixup(&differing, &cfg(), None)
        .unwrap()
        .is_none());
    let duplicate =
        req(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\n")
            .with_inline_body(Bytes::from_static(b"abcde"));
    assert!(content_length_fixup(&duplicate, &cfg(), None)
        .unwrap()
        .is_none());
}

#[test]
fn body_rules_apply_only_to_plain_framing() {
    let yes: [&[u8]; 3] = [
        b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
        b"HTTP/1.1 200 OK\r\n\r\n",
    ];
    for m in yes {
        assert!(
            body_rules_apply(&resp(m)),
            "{:?}",
            String::from_utf8_lossy(m)
        );
    }
    let no: [&[u8]; 5] = [
        b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n",
        b"HTTP/1.1 204 No Content\r\n\r\n",
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n",
    ];
    for m in no {
        assert!(
            !body_rules_apply(&resp(m)),
            "{:?}",
            String::from_utf8_lossy(m)
        );
    }
    // A response to HEAD has no body.
    let head = common::parse(
        Parser::response(&cfg(), ResponseContext::for_method(b"HEAD")),
        b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n",
    );
    assert!(!body_rules_apply(&head));
    // A request without a body has none to rewrite.
    assert!(!body_rules_apply(&req(REQ)));
}

#[test]
fn rechunk_single_keeps_trailers() {
    let wire = rechunk_single(b"hello world", b"X-T: 1\r\nX-U: 2\r\n");
    assert_eq!(
        &wire[..],
        b"b\r\nhello world\r\n0\r\nX-T: 1\r\nX-U: 2\r\n\r\n"
    );
    assert_eq!(&rechunk_single(b"", b"")[..], b"0\r\n\r\n");
    // It decodes as a chunked body.
    let mut bytes = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    bytes.extend_from_slice(&wire);
    let mut p = Parser::response(&cfg(), get_ctx());
    let mut at = 0;
    let mut data = Vec::new();
    loop {
        let step = p.feed(&bytes[at..]).unwrap();
        let input = &bytes[at..];
        if let Progress::BodyData { data: d, .. } = &step.event {
            data.extend_from_slice(&input[d.range()]);
        }
        let done = matches!(step.event, Progress::Done);
        at += step.consumed;
        if done {
            break;
        }
    }
    assert_eq!(data, b"hello world");
    assert_eq!(at, bytes.len());
}

#[test]
fn response_diffs_replay_forward() {
    let c = set(vec![
        lit(1, Target::ResponseHeader, "DENY", "SAMEORIGIN"),
        lit(2, Target::ResponseBody, "hello", "goodbye"),
    ]);
    let msg = resp(RESP);
    let (out, changes) = full_pipeline(&c, &msg, Side::Response, Some(get_ctx()));
    assert_eq!(replay_forward(&whole(&msg), &changes).unwrap(), whole(&out));
    assert_ne!(whole(&out), whole(&msg));
}

#[test]
fn request_diffs_undo_in_reverse() {
    let c = set(vec![
        lit(1, Target::RequestFirstLine, "/a", "/admin"),
        lit(2, Target::RequestBody, "x", "yy"),
    ]);
    let msg = req(b"POST /a HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\n\r\nxax");
    let (out, changes) = full_pipeline(&c, &msg, Side::Request, None);
    // The canonical request is what went upstream: the output.
    assert_eq!(undo_reverse(&whole(&out), &changes).unwrap(), whole(&msg));
}

#[test]
fn replay_refuses_a_mismatch() {
    let c = set(vec![lit(1, Target::ResponseBody, "hello", "bye")]);
    let msg = resp(RESP);
    let (_, changes) = full_pipeline(&c, &msg, Side::Response, Some(get_ctx()));
    assert!(replay_forward(b"HTTP/1.1 200 OK\r\n\r\n", &changes).is_none());
    assert!(undo_reverse(b"", &changes).is_none());
}

/// Head rules, body rules (spans moved past the head), then the
/// `Content-Length` fix-up: the relay's pipeline for one message.
fn full_pipeline(
    c: &crosswire_rules::Compiled,
    msg: &RawMessage,
    side: Side,
    ctx: Option<ResponseContext>,
) -> (RawMessage, Vec<crosswire_core::Change>) {
    let head = c.apply_head(msg, side, ScopeState::In, &cfg(), ctx);
    let mut changes = head.changes;
    let body = c.apply_body(head.message.body().unwrap(), side, ScopeState::In, 4 << 20);
    if body.changes.is_empty() {
        return (head.message, changes);
    }
    changes.extend(offset_changes(body.changes, head.message.bytes().len()));
    let mut out = head.message.with_inline_body(body.body);
    if let Some(fixed) = content_length_fixup(&out, &cfg(), ctx).unwrap() {
        changes.extend(fixed.changes);
        out = fixed.message;
    }
    (out, changes)
}

#[test]
fn compiled_limits_are_kept() {
    let limits = RuleLimits {
        max_hits: 2,
        ..RuleLimits::default()
    };
    let c = set_with(vec![lit(1, Target::ResponseBody, "a", "b")], &limits);
    let out = c.apply_body(
        &Bytes::from_static(b"aaa"),
        Side::Response,
        ScopeState::In,
        0,
    );
    assert_eq!(outcome(&out.per_rule, 1), RuleOutcome::Capped);
    assert_eq!(&out.body[..], b"aaa");
}

/// Each head change addresses its own rule's output: a later rule that
/// shrinks the head can leave an earlier span past the final head's end,
/// and replaying the changes in order still rebuilds the output (the case
/// proptest P4 found).
#[test]
fn head_spans_address_each_rules_own_output() {
    const R: &[u8] = b"HTTP/1.1 200 A Very Long Reason Phrase\r\nX-A: 1\r\n\r\n";
    let c = set(vec![
        lit(1, Target::ResponseHeader, "X-A: 1", "X-A: 1111111111"),
        lit(
            2,
            Target::ResponseFirstLine,
            "A Very Long Reason Phrase",
            "R",
        ),
    ]);
    let out = c.apply_head(
        &resp(R),
        Side::Response,
        ScopeState::In,
        &cfg(),
        Some(get_ctx()),
    );
    assert_eq!(
        out.message.bytes().as_ref(),
        b"HTTP/1.1 200 R\r\nX-A: 1111111111\r\n\r\n"
    );
    assert_eq!(out.changes.len(), 2);
    // Rule 1's span ends past the final head, which rule 2 shrank.
    assert!(out.changes[0].span().end() as usize > out.message.bytes().len());
    assert_eq!(
        replay_forward(R, &out.changes).as_deref(),
        Some(out.message.bytes().as_ref())
    );
}
