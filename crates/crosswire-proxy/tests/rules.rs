//! Match-and-replace in the relay (spec §3.1-§3.4, §8 "Rules"): the fast
//! path, head and body rules on both sides, framing fix-ups, buffering
//! exclusions, scope, framing-header rules, and the recorded diffs.

mod common;

use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};

use common::relay::{body_bytes, head_bytes, wait_for};
use common::upstream::{spawn_raw, RawUpstream};
use common::{
    connect_raw, loopback_config, read_until, read_until_close, ProxyHarness, TestSink,
    UpstreamWiring,
};
use crosswire_core::{Change, ChangeReason};
use crosswire_model::{Diff, Exchange, ExchangeSink, Message, ScopeState};
use crosswire_proxy::{Budget, Handler, Intercept, InterceptRules, ProxyLimits, RulesHandle};
use crosswire_rules::{
    undo_reverse, AppliesTo, Compiled, Matcher, Rule, RuleLimits, RuleSet, StatsSnapshot, Target,
};
use crosswire_scope::{Compiled as Scope, HostPattern, Rule as ScopeRule};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use ulid::Ulid;

/// A running proxy with a real [`Intercept`] and a rules handle, reaching a
/// plain upstream recorded as `u.test`.
struct Rig {
    h: ProxyHarness,
    intercept: Arc<Intercept>,
    upstream: RawUpstream,
    rules: Arc<RulesHandle>,
}

fn rule(n: u128, target: Target, matcher: Matcher, replace: &str, applies_to: AppliesTo) -> Rule {
    Rule {
        id: Ulid(n),
        name: format!("rule {n}"),
        enabled: true,
        target,
        matcher,
        replace: replace.to_owned(),
        applies_to,
        comment: String::new(),
    }
}

/// An in-scope regex rule.
fn re(n: u128, target: Target, pattern: &str, replace: &str) -> Rule {
    let m = Matcher::Regex {
        pattern: pattern.to_owned(),
        case_insensitive: false,
    };
    rule(n, target, m, replace, AppliesTo::InScope)
}

/// An in-scope literal rule.
fn lit(n: u128, target: Target, text: &str, replace: &str) -> Rule {
    let m = Matcher::Literal {
        text: text.to_owned(),
        case_insensitive: false,
    };
    rule(n, target, m, replace, AppliesTo::InScope)
}

fn compile(enabled: bool, rules: Vec<Rule>) -> Compiled {
    RuleSet { enabled, rules }
        .compile(&RuleLimits::default())
        .expect("valid rules")
}

fn empty_scope() -> Arc<RwLock<Scope>> {
    Arc::new(RwLock::new(
        crosswire_scope::Scope::default().compile().unwrap(),
    ))
}

/// A scope whose only include rule is an exact host.
fn scope_including(host: &str) -> Arc<RwLock<Scope>> {
    let scope = crosswire_scope::Scope {
        include: vec![ScopeRule {
            host: HostPattern::Exact(host.to_string()),
            ports: None,
            scheme: None,
            path: None,
        }],
        exclude: Vec::new(),
    };
    Arc::new(RwLock::new(scope.compile().unwrap()))
}

async fn rig_with(
    limits: ProxyLimits,
    rules: Compiled,
    scope: Arc<RwLock<Scope>>,
    script: Vec<Vec<u8>>,
    intercept_on: bool,
    intercept_rules: InterceptRules,
) -> Rig {
    let upstream = spawn_raw(script, None).await;
    let intercept = Arc::new(Intercept::new(
        &limits,
        Arc::clone(&scope),
        intercept_rules,
        Arc::new(Budget::new(limits.body_budget)),
        Arc::new(TestSink::default()) as Arc<dyn ExchangeSink>,
    ));
    intercept.set_enabled(intercept_on);
    let mut cfg = loopback_config();
    cfg.limits = limits;
    let wiring = UpstreamWiring {
        extra_roots: Vec::new(),
        allow: vec![("127.0.0.1".to_string(), upstream.port())],
        resolve: vec![("u.test".to_string(), IpAddr::from([127, 0, 0, 1]))],
        deny_unknown: false,
    };
    let rules = Arc::new(RulesHandle::new(rules));
    let handler: Arc<dyn Handler> = Arc::clone(&intercept) as Arc<dyn Handler>;
    let h = ProxyHarness::start_ruled(cfg, handler, wiring, scope, Arc::clone(&rules)).await;
    Rig {
        h,
        intercept,
        upstream,
        rules,
    }
}

async fn rig(rules: Compiled, script: Vec<Vec<u8>>) -> Rig {
    rig_with(
        ProxyLimits::default(),
        rules,
        empty_scope(),
        script,
        false,
        InterceptRules::default(),
    )
    .await
}

impl Rig {
    fn port(&self) -> u16 {
        self.upstream.port()
    }

    async fn open(&self, req: &[u8]) -> TcpStream {
        let mut c = connect_raw(self.h.addr).await;
        c.write_all(req).await.unwrap();
        c.flush().await.unwrap();
        c
    }

    /// Sends `req` on a new connection and reads until the proxy closes it.
    async fn send(&self, req: &[u8]) -> Vec<u8> {
        let mut c = self.open(req).await;
        read_until_close(&mut c).await
    }

    fn upstream_bytes(&self) -> Vec<u8> {
        self.upstream.received.lock().unwrap().clone()
    }

    async fn wait_upstream(&self, n: usize) -> Vec<u8> {
        let up = Arc::clone(&self.upstream.received);
        wait_for(&format!("{n} bytes at the upstream"), move || {
            up.lock().unwrap().len() >= n
        })
        .await;
        self.upstream_bytes()
    }

    async fn recorded(&self, n: usize) -> Vec<Exchange> {
        let sink = Arc::clone(&self.h.sink);
        wait_for(&format!("{n} recorded exchanges"), move || {
            sink.exchanges.lock().unwrap().len() >= n
        })
        .await;
        self.h.sink.exchanges.lock().unwrap().clone()
    }

    fn reservations(&self) -> u64 {
        self.h
            .counters
            .rules_buffer_reservations
            .load(Ordering::Relaxed)
    }

    fn stats(&self, n: u128) -> StatsSnapshot {
        self.rules
            .load()
            .stats_of(Ulid(n))
            .expect("an enabled rule")
    }
}

/// A `200 OK` with `Connection: close`.
fn resp(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// A keep-alive `200 OK`.
fn ka(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// The head (through the empty line) and the rest of a message.
fn split(msg: &[u8]) -> (&[u8], &[u8]) {
    let end = msg
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(msg.len(), |i| i + 4);
    msg.split_at(end)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// The canonical bytes of a recorded message: its head then its body.
fn canonical(m: &Message) -> Vec<u8> {
    let mut out = head_bytes(m).to_vec();
    out.extend_from_slice(&body_bytes(m));
    out
}

/// A recorded message's diffs as the rules crate's changes.
fn changes(diffs: &[Diff]) -> Vec<Change> {
    diffs
        .iter()
        .map(|d| {
            Change::new(
                d.op(),
                d.span(),
                d.before().clone(),
                d.after().clone(),
                d.reason().clone(),
            )
        })
        .collect()
}

fn rule_reason(n: u128) -> ChangeReason {
    ChangeReason::MatchReplace {
        rule: Ulid(n).to_string(),
    }
}

// -- the fast path ----------------------------------------------------------

/// Master switch off: the rules are compiled but nothing runs, nothing is
/// buffered (no reservation), and the request goes upstream as without rules.
#[tokio::test]
async fn master_off_takes_fast_path() {
    let rules = compile(
        false,
        vec![
            lit(1, Target::RequestBody, "secret", "public"),
            lit(2, Target::RequestHeader, "X-A: 1", "X-A: 2"),
            lit(3, Target::ResponseBody, "hi", "yo"),
        ],
    );
    let r = rig(rules, vec![resp("hi")]).await;
    let port = r.port();
    let req = format!(
        "POST http://u.test:{port}/p HTTP/1.1\r\nHost: u.test\r\nX-A: 1\r\nContent-Length: 6\r\n\r\nsecret"
    );
    let got = r.send(req.as_bytes()).await;
    assert_eq!(split(&got).1, b"hi", "the response is untouched");
    let want = b"POST /p HTTP/1.1\r\nHost: u.test\r\nX-A: 1\r\nContent-Length: 6\r\n\r\nsecret";
    assert_eq!(r.wait_upstream(want.len()).await, want);
    assert_eq!(r.reservations(), 0, "the fast path reserves nothing");
    let ex = r.recorded(1).await;
    assert!(ex[0]
        .request()
        .diffs()
        .iter()
        .all(|d| !matches!(d.reason(), ChangeReason::MatchReplace { .. })));
    assert!(ex[0].response().unwrap().diffs().is_empty());
}

// -- request head and body rules -------------------------------------------

/// Header rules on a request: an empty pattern adds a line, a match is
/// replaced, an empty result removes the whole line.
#[tokio::test]
async fn request_header_add_replace_remove() {
    let rules = compile(
        true,
        vec![
            re(1, Target::RequestHeader, "", "X-Added: 1"),
            re(
                2,
                Target::RequestHeader,
                "^User-Agent: .*$",
                "User-Agent: crosswire",
            ),
            re(3, Target::RequestHeader, "^X-Drop:.*$", ""),
        ],
    );
    let r = rig(rules, vec![resp("ok")]).await;
    let port = r.port();
    let req = format!(
        "GET http://u.test:{port}/h HTTP/1.1\r\nHost: u.test\r\nUser-Agent: curl/8\r\nX-Drop: yes\r\n\r\n"
    );
    r.send(req.as_bytes()).await;
    let want = b"GET /h HTTP/1.1\r\nHost: u.test\r\nUser-Agent: crosswire\r\nX-Added: 1\r\n\r\n";
    assert_eq!(r.wait_upstream(want.len()).await, want);
    for n in 1..=3 {
        assert_eq!(r.stats(n).messages, 1, "rule {n} applied once");
    }
    assert_eq!(r.reservations(), 0, "head rules buffer nothing");
}

/// A request body rule under `Content-Length`: the body is rewritten and the
/// length fixed up; the canonical request is what went upstream.
#[tokio::test]
async fn request_body_rule_fixes_content_length() {
    let rules = compile(
        true,
        vec![lit(1, Target::RequestBody, "world", "there, world")],
    );
    let r = rig(rules, vec![resp("ok")]).await;
    let port = r.port();
    let req = format!(
        "POST http://u.test:{port}/b HTTP/1.1\r\nHost: u.test\r\nContent-Length: 11\r\n\r\nhello world"
    );
    r.send(req.as_bytes()).await;
    let want = b"POST /b HTTP/1.1\r\nHost: u.test\r\nContent-Length: 18\r\n\r\nhello there, world";
    assert_eq!(r.wait_upstream(want.len()).await, want);
    assert_eq!(r.reservations(), 1);
    let ex = r.recorded(1).await;
    let request = ex[0].request();
    assert_eq!(canonical(request), want, "canonical = what went upstream");
    let reasons: Vec<_> = request.diffs().iter().map(|d| d.reason().clone()).collect();
    assert!(reasons.contains(&rule_reason(1)), "{reasons:?}");
    assert!(
        reasons.contains(&ChangeReason::ContentLength),
        "{reasons:?}"
    );
}

/// Undoing a request's diffs in reverse over its canonical bytes gives the
/// bytes the browser sent (spec correction 1, end to end).
#[tokio::test]
async fn request_diff_reverse_equals_browser_bytes() {
    let rules = compile(
        true,
        vec![
            re(1, Target::RequestFirstLine, "^POST /old", "POST /new"),
            re(
                2,
                Target::RequestHeader,
                "^Cookie: .*$",
                "Cookie: replaced=1",
            ),
            re(3, Target::RequestHeader, "", "X-Added: yes"),
            lit(4, Target::RequestBody, "role=user", "role=admin&x=1"),
        ],
    );
    let r = rig(rules, vec![resp("ok")]).await;
    let port = r.port();
    let body = "a=1&role=user&b=2";
    let sent = format!(
        "POST http://u.test:{port}/old?q=1 HTTP/1.1\r\nHost: u.test\r\nCookie: s=abc\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    r.send(sent.as_bytes()).await;
    let ex = r.recorded(1).await;
    let request = ex[0].request();
    let canon = canonical(request);
    assert!(contains(&canon, b"POST /new?q=1 HTTP/1.1\r\n"));
    assert!(contains(&canon, b"role=admin&x=1"));
    let browser = undo_reverse(&canon, &changes(request.diffs())).expect("the diffs fit");
    assert_eq!(
        String::from_utf8_lossy(&browser),
        sent,
        "undoing the diffs gives the bytes the browser sent"
    );
}

/// `Expect: 100-continue`: the body is never buffered, so body rules skip it
/// (counted), and it goes upstream unchanged.
#[tokio::test]
async fn expect_continue_skips_body_rules() {
    let rules = compile(true, vec![lit(1, Target::RequestBody, "abc", "xyz")]);
    let r = rig(rules, vec![resp("ok")]).await;
    let port = r.port();
    let req = format!(
        "POST http://u.test:{port}/e HTTP/1.1\r\nHost: u.test\r\nExpect: 100-continue\r\nContent-Length: 3\r\n\r\nabc"
    );
    let got = r.send(req.as_bytes()).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    let up = r.upstream_bytes();
    assert!(
        up.ends_with(b"\r\n\r\nabc"),
        "{}",
        String::from_utf8_lossy(&up)
    );
    assert_eq!(r.stats(1).skipped.expect_continue, 1);
    assert_eq!(r.stats(1).messages, 0);
    assert_eq!(r.reservations(), 0);
}

/// A chunked request streams in 0.2: body rules skip it as streaming.
#[tokio::test]
async fn chunked_request_skips_body_rules() {
    let rules = compile(true, vec![lit(1, Target::RequestBody, "abc", "xyz")]);
    let r = rig(rules, vec![resp("ok")]).await;
    let port = r.port();
    let req = format!(
        "POST http://u.test:{port}/c HTTP/1.1\r\nHost: u.test\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n"
    );
    r.send(req.as_bytes()).await;
    let up = r.upstream_bytes();
    assert!(up.ends_with(b"3\r\nabc\r\n0\r\n\r\n"));
    assert_eq!(r.stats(1).skipped.streaming, 1);
    assert_eq!(r.reservations(), 0);
}

/// An `in-scope` rule does not apply to an out-of-scope exchange; an `all`
/// rule does.
#[tokio::test]
async fn out_of_scope_in_scope_rule_not_applied() {
    let mut all = re(2, Target::RequestHeader, "^X-B: 1$", "X-B: 2");
    all.applies_to = AppliesTo::All;
    let rules = compile(
        true,
        vec![
            re(1, Target::RequestHeader, "^X-A: 1$", "X-A: 2"),
            all,
            lit(3, Target::RequestBody, "zzz", "yyy"),
        ],
    );
    let r = rig_with(
        ProxyLimits::default(),
        rules,
        scope_including("elsewhere.test"),
        vec![resp("ok")],
        false,
        InterceptRules::default(),
    )
    .await;
    let port = r.port();
    let req = format!(
        "POST http://u.test:{port}/s HTTP/1.1\r\nHost: u.test\r\nX-A: 1\r\nX-B: 1\r\nContent-Length: 3\r\n\r\nzzz"
    );
    r.send(req.as_bytes()).await;
    let want =
        b"POST /s HTTP/1.1\r\nHost: u.test\r\nX-A: 1\r\nX-B: 2\r\nContent-Length: 3\r\n\r\nzzz";
    assert_eq!(r.wait_upstream(want.len()).await, want);
    assert_eq!(r.reservations(), 0, "no in-scope body rule applies");
    let ex = r.recorded(1).await;
    assert_eq!(ex[0].scope_state(), ScopeState::Out);
}

/// A rule that rewrites `Host` changes neither the scope verdict (decided
/// from the client's head, before the rules) nor where the request goes
/// (fixed by the absolute-form target).
#[tokio::test]
async fn host_rule_changes_neither_scope_nor_destination() {
    let rules = compile(
        true,
        vec![
            re(
                1,
                Target::RequestHeader,
                "^Host: .*$",
                "Host: elsewhere.test",
            ),
            // In-scope: still applies, since the verdict is the client's.
            re(2, Target::RequestHeader, "^X-A: 1$", "X-A: 2"),
        ],
    );
    let r = rig_with(
        ProxyLimits::default(),
        rules,
        scope_including("u.test"),
        vec![resp("ok")],
        false,
        InterceptRules::default(),
    )
    .await;
    let port = r.port();
    let req = format!("GET http://u.test:{port}/x HTTP/1.1\r\nHost: u.test\r\nX-A: 1\r\n\r\n");
    let got = r.send(req.as_bytes()).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    let want = b"GET /x HTTP/1.1\r\nHost: elsewhere.test\r\nX-A: 2\r\n\r\n";
    assert_eq!(
        r.wait_upstream(want.len()).await,
        want,
        "the request reached the same upstream"
    );
    let ex = r.recorded(1).await;
    assert_eq!(ex[0].scope_state(), ScopeState::In);
}

/// A request rule that touches a framing header (`Connection` here): the
/// upstream connection is not reused for the next exchange.
#[tokio::test]
async fn framing_rule_request_drops_upstream() {
    async fn run(enabled: bool) -> usize {
        let rules = compile(
            enabled,
            vec![re(
                1,
                Target::RequestHeader,
                "^Connection: keep-alive$",
                "Connection: Keep-Alive",
            )],
        );
        let r = rig(rules, vec![ka("one"), ka("two")]).await;
        let port = r.port();
        let one = format!(
            "GET http://u.test:{port}/1 HTTP/1.1\r\nHost: u.test\r\nConnection: keep-alive\r\n\r\n"
        );
        let mut c = r.open(one.as_bytes()).await;
        read_until(&mut c, b"one").await;
        let two = format!("GET http://u.test:{port}/2 HTTP/1.1\r\nHost: u.test\r\n\r\n");
        c.write_all(two.as_bytes()).await.unwrap();
        read_until(&mut c, b"two").await;
        r.upstream.connections.load(Ordering::SeqCst)
    }
    assert_eq!(
        run(false).await,
        1,
        "without the rule the upstream is reused"
    );
    assert_eq!(run(true).await, 2, "after a framing edit it is not");
}

/// A held request shows the post-rule bytes (the operator edits what goes
/// upstream), and forwarding it unchanged sends them.
#[tokio::test]
async fn held_request_shows_post_rule_bytes() {
    let rules = compile(
        true,
        vec![
            re(1, Target::RequestHeader, "^X-A: 1$", "X-A: 2"),
            lit(2, Target::RequestBody, "abc", "abcdef"),
        ],
    );
    let r = rig_with(
        ProxyLimits::default(),
        rules,
        empty_scope(),
        vec![resp("ok")],
        true,
        InterceptRules::default(),
    )
    .await;
    let port = r.port();
    let req = format!(
        "POST http://u.test:{port}/h HTTP/1.1\r\nHost: u.test\r\nX-A: 1\r\nContent-Length: 3\r\n\r\nabc"
    );
    let mut c = r.open(req.as_bytes()).await;
    let i = Arc::clone(&r.intercept);
    wait_for("a held request", move || i.held().len() == 1).await;
    let held = r.intercept.held();
    let bytes = r.intercept.held_bytes(held[0].id).unwrap();
    assert_eq!(
        &bytes.head[..],
        b"POST /h HTTP/1.1\r\nHost: u.test\r\nX-A: 2\r\nContent-Length: 6\r\n\r\n"
    );
    assert_eq!(bytes.body.as_deref(), Some(&b"abcdef"[..]));
    r.intercept.forward(held[0].id, None, false).unwrap();
    read_until_close(&mut c).await;
    let want = b"POST /h HTTP/1.1\r\nHost: u.test\r\nX-A: 2\r\nContent-Length: 6\r\n\r\nabcdef";
    assert_eq!(r.wait_upstream(want.len()).await, want);
}
