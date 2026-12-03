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
use crosswire_proxy::{
    Budget, Handler, HeldKind, Intercept, InterceptRules, NoopHandler, ProxyLimits, RulesHandle,
};
use crosswire_rules::{
    replay_forward, undo_reverse, AppliesTo, Compiled, Matcher, Rule, RuleLimits, RuleSet,
    StatsSnapshot, Target,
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

/// An absolute-form GET to `u.test:{port}{path}` that closes after it.
fn get(port: u16, path: &str) -> Vec<u8> {
    format!("GET http://u.test:{port}{path} HTTP/1.1\r\nHost: u.test\r\nConnection: close\r\n\r\n")
        .into_bytes()
}

/// As [`get`], keep-alive.
fn get_ka(port: u16, path: &str) -> Vec<u8> {
    format!("GET http://u.test:{port}{path} HTTP/1.1\r\nHost: u.test\r\n\r\n").into_bytes()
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

// -- response head and body rules ------------------------------------------

/// Header rules on a response: add, replace, remove.
#[tokio::test]
async fn response_header_add_replace_remove() {
    let rules = compile(
        true,
        vec![
            re(1, Target::ResponseHeader, "", "X-Added: 1"),
            re(
                2,
                Target::ResponseHeader,
                "^Server: .*$",
                "Server: crosswire",
            ),
            re(
                3,
                Target::ResponseHeader,
                "^Content-Security-Policy:.*$",
                "",
            ),
        ],
    );
    let upstream = b"HTTP/1.1 200 OK\r\nServer: nginx\r\nContent-Security-Policy: default-src 'none'\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    let r = rig(rules, vec![upstream.to_vec()]).await;
    let got = r.send(&get(r.port(), "/r")).await;
    assert_eq!(
        String::from_utf8_lossy(&got),
        "HTTP/1.1 200 OK\r\nServer: crosswire\r\nContent-Length: 2\r\nConnection: close\r\nX-Added: 1\r\n\r\nok"
    );
    let ex = r.recorded(1).await;
    let response = ex[0].response().unwrap();
    assert_eq!(
        canonical(response),
        upstream,
        "canonical = the upstream bytes"
    );
    assert_eq!(r.reservations(), 0, "head rules buffer nothing");
}

/// A response body rule under `Content-Length`: rewritten, length fixed up,
/// one reservation, and the canonical response is the upstream bytes.
#[tokio::test]
async fn cl_fixup_after_body_rule() {
    let rules = compile(
        true,
        vec![lit(1, Target::ResponseBody, "user", "administrator")],
    );
    let upstream = resp(r#"{"role":"user"}"#);
    let r = rig(rules, vec![upstream.clone()]).await;
    let got = r.send(&get(r.port(), "/b")).await;
    let body = br#"{"role":"administrator"}"#;
    let (head, rest) = split(&got);
    assert_eq!(rest, body);
    assert!(contains(
        head,
        format!("Content-Length: {}\r\n", body.len()).as_bytes()
    ));
    assert_eq!(r.reservations(), 1);
    assert_eq!(r.stats(1).messages, 1);
    let ex = r.recorded(1).await;
    let response = ex[0].response().unwrap();
    assert_eq!(canonical(response), upstream);
    let reasons: Vec<_> = response
        .diffs()
        .iter()
        .map(|d| d.reason().clone())
        .collect();
    assert!(reasons.contains(&rule_reason(1)), "{reasons:?}");
    assert!(
        reasons.contains(&ChangeReason::ContentLength),
        "{reasons:?}"
    );
}

const CHUNKED_UP: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTrailer: X-T\r\nConnection: close\r\n\r\n3\r\nabc\r\n4;ext=1\r\ndefg\r\n0\r\nX-T: 1\r\n\r\n";

/// A chunked response rewritten by a body rule goes out as one chunk with
/// the original trailers; `Transfer-Encoding` stays and no `Content-Length`
/// is added. The recorded diff is one whole-body replace (D5).
#[tokio::test]
async fn chunked_rewritten_single_chunk_trailers_kept() {
    let rules = compile(true, vec![lit(1, Target::ResponseBody, "cd", "CCDD")]);
    let r = rig(rules, vec![CHUNKED_UP.to_vec()]).await;
    let got = r.send(&get(r.port(), "/c")).await;
    let (head, rest) = split(&got);
    assert_eq!(head, split(CHUNKED_UP).0, "the head is unchanged");
    assert_eq!(rest, b"9\r\nabCCDDefg\r\n0\r\nX-T: 1\r\n\r\n");
    let ex = r.recorded(1).await;
    let response = ex[0].response().unwrap();
    assert_eq!(canonical(response), CHUNKED_UP);
    let diffs = response.diffs();
    assert_eq!(diffs.len(), 1, "{diffs:?}");
    assert_eq!(diffs[0].reason(), &rule_reason(1));
    assert_eq!(&diffs[0].before()[..], split(CHUNKED_UP).1);
}

/// No `Content-Length` fix-up when the message is framed by
/// `Transfer-Encoding`: the head goes out as read.
#[tokio::test]
async fn no_cl_fixup_with_transfer_encoding() {
    let rules = compile(true, vec![lit(1, Target::ResponseBody, "abc", "a")]);
    let r = rig(rules, vec![CHUNKED_UP.to_vec()]).await;
    let got = r.send(&get(r.port(), "/c")).await;
    let (head, rest) = split(&got);
    assert!(!contains(head, b"Content-Length"));
    assert!(contains(head, b"Transfer-Encoding: chunked\r\n"));
    assert_eq!(rest, b"5\r\nadefg\r\n0\r\nX-T: 1\r\n\r\n");
    let ex = r.recorded(1).await;
    assert!(ex[0]
        .response()
        .unwrap()
        .diffs()
        .iter()
        .all(|d| d.reason() != &ChangeReason::ContentLength));
}

/// A response read until the upstream closes is buffered to the end,
/// rewritten, and the client connection closes after it.
#[tokio::test]
async fn until_close_buffered_then_closed() {
    let rules = compile(true, vec![lit(1, Target::ResponseBody, "old", "new")]);
    let upstream =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nthe old text"
            .to_vec();
    let r = rig(rules, vec![upstream.clone()]).await;
    let got = r.send(&get(r.port(), "/u")).await;
    assert_eq!(split(&got).1, b"the new text");
    let ex = r.recorded(1).await;
    assert_eq!(canonical(ex[0].response().unwrap()), upstream);
}

/// A chunked response over the buffer limit spills: the client gets the
/// upstream bytes unmodified, the rule counts `too_large`.
#[tokio::test]
async fn over_cap_chunked_spills_unmodified() {
    let rules = compile(true, vec![lit(1, Target::ResponseBody, "a", "b")]);
    let mut upstream =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
    for _ in 0..16 {
        upstream.extend_from_slice(b"400\r\n");
        upstream.extend_from_slice(&[b'a'; 0x400]);
        upstream.extend_from_slice(b"\r\n");
    }
    upstream.extend_from_slice(b"0\r\n\r\n");
    let limits = ProxyLimits::builder().intercept_hold(4096).build();
    let r = rig_with(
        limits,
        rules,
        empty_scope(),
        vec![upstream.clone()],
        false,
        InterceptRules::default(),
    )
    .await;
    let got = r.send(&get(r.port(), "/big")).await;
    assert_eq!(got, upstream, "spilled bytes are the upstream bytes");
    assert_eq!(
        r.reservations(),
        1,
        "the reservation of a body that spilled is counted"
    );
    assert_eq!(r.stats(1).skipped.too_large, 1);
    assert_eq!(r.stats(1).messages, 0);
    let ex = r.recorded(1).await;
    assert!(ex[0].response().unwrap().diffs().is_empty());
}

/// An event stream is never buffered: its first event reaches the client
/// while the upstream is still open, and the body rules count `streaming`.
#[tokio::test]
async fn sse_streams_first_bytes_early() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut buf = [0u8; 4096];
        while !contains(&head, b"\r\n\r\n") {
            let n = tcp.read(&mut buf).await.unwrap();
            head.extend_from_slice(&buf[..n]);
        }
        tcp.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\nb\r\ndata: one\n\n\r\n",
        )
        .await
        .unwrap();
        let _ = released.await;
        let _ = tcp.write_all(b"0\r\n\r\n").await;
    });
    let rules = compile(true, vec![lit(1, Target::ResponseBody, "one", "two")]);
    let scope = empty_scope();
    let wiring = UpstreamWiring {
        extra_roots: Vec::new(),
        allow: vec![("127.0.0.1".to_string(), port)],
        resolve: vec![("u.test".to_string(), IpAddr::from([127, 0, 0, 1]))],
        deny_unknown: false,
    };
    let handle = Arc::new(RulesHandle::new(rules));
    let h = ProxyHarness::start_ruled(
        loopback_config(),
        Arc::new(NoopHandler) as Arc<dyn Handler>,
        wiring,
        scope,
        Arc::clone(&handle),
    )
    .await;
    let mut c = connect_raw(h.addr).await;
    c.write_all(&get(port, "/events")).await.unwrap();
    let got = read_until(&mut c, b"data: one").await;
    assert!(
        contains(&got, b"data: one"),
        "the first event arrives unmodified"
    );
    let stats = handle.load().stats_of(Ulid(1)).unwrap();
    assert_eq!(stats.skipped.streaming, 1);
    assert_eq!(stats.messages, 0);
    let _ = release.send(());
}

/// A `Content-Encoding: gzip` body is never rewritten (D3); the skip is
/// counted.
#[tokio::test]
async fn gzip_skipped_counted() {
    let rules = compile(true, vec![lit(1, Target::ResponseBody, "zz", "yy")]);
    let upstream =
        b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 4\r\nConnection: close\r\n\r\nzzzz"
            .to_vec();
    let r = rig(rules, vec![upstream.clone()]).await;
    let got = r.send(&get(r.port(), "/g")).await;
    assert_eq!(got, upstream);
    assert_eq!(r.stats(1).skipped.encoded, 1);
    assert_eq!(r.reservations(), 0);
}

/// Conflicting framing (`Content-Length` with `Transfer-Encoding`) gets no
/// body rules at all: nothing buffered, nothing rewritten.
#[tokio::test]
async fn conflicting_framing_skips_body_rules() {
    let rules = compile(true, vec![lit(1, Target::ResponseBody, "abc", "xyz")]);
    let upstream = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n0\r\n\r\n".to_vec();
    let r = rig(rules, vec![upstream]).await;
    let got = r.send(&get(r.port(), "/x")).await;
    assert!(
        contains(&got, b"3\r\nabc\r\n"),
        "{}",
        String::from_utf8_lossy(&got)
    );
    assert!(!contains(&got, b"xyz"));
    assert_eq!(r.stats(1), StatsSnapshot::default(), "not run, not counted");
    assert_eq!(r.reservations(), 0);
}

/// A response rule that touches a framing header closes the client after
/// the response, even on a keep-alive connection.
#[tokio::test]
async fn framing_rule_closes_client() {
    let rules = compile(
        true,
        vec![re(1, Target::ResponseHeader, "", "Connection: keep-alive")],
    );
    let r = rig(rules, vec![ka("hi"), ka("again")]).await;
    let mut c = r.open(&get_ka(r.port(), "/1")).await;
    let got = read_until_close(&mut c).await;
    assert!(got.ends_with(b"hi"), "{}", String::from_utf8_lossy(&got));
    assert!(contains(&got, b"Connection: keep-alive\r\n"));
}

/// Head rules apply to the upgrade request and to the `101` head (D18); the
/// tunnel after it is opaque, so a body rule never touches its bytes.
#[tokio::test]
async fn upgrade_head_rewritten_tunnel_opaque() {
    let rules = compile(
        true,
        vec![
            re(1, Target::RequestHeader, "", "X-Up: 1"),
            re(2, Target::ResponseHeader, "^X-Srv: a$", "X-Srv: b"),
            lit(3, Target::ResponseBody, "frame", "FRAME"),
        ],
    );
    let upstream = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nX-Srv: a\r\n\r\nframe bytes".to_vec();
    let r = rig(rules, vec![upstream]).await;
    let port = r.port();
    let req = format!(
        "GET http://u.test:{port}/ws HTTP/1.1\r\nHost: u.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
    );
    let mut c = r.open(req.as_bytes()).await;
    let got = read_until(&mut c, b"frame bytes").await;
    assert_eq!(
        String::from_utf8_lossy(&got),
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nX-Srv: b\r\n\r\nframe bytes"
    );
    let up = r.upstream_bytes();
    assert!(
        contains(&up, b"X-Up: 1\r\n\r\n"),
        "{}",
        String::from_utf8_lossy(&up)
    );
    assert_eq!(r.stats(3), StatsSnapshot::default());
    let ex = r.recorded(1).await;
    assert!(ex[0]
        .response()
        .unwrap()
        .diffs()
        .iter()
        .any(|d| d.reason() == &rule_reason(2)));
}

/// Interim (1xx) heads are forwarded as read; only the final head is
/// rewritten.
#[tokio::test]
async fn interim_1xx_untouched() {
    let rules = compile(
        true,
        vec![re(1, Target::ResponseHeader, "^X-I: a$", "X-I: b")],
    );
    let upstream = b"HTTP/1.1 103 Early Hints\r\nX-I: a\r\n\r\nHTTP/1.1 200 OK\r\nX-I: a\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec();
    let r = rig(rules, vec![upstream]).await;
    let got = r.send(&get(r.port(), "/i")).await;
    assert_eq!(
        String::from_utf8_lossy(&got),
        "HTTP/1.1 103 Early Hints\r\nX-I: a\r\n\r\nHTTP/1.1 200 OK\r\nX-I: b\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
    );
}

/// Replaying a response's diffs forward over its canonical (upstream)
/// bytes gives exactly the bytes the client received (spec correction 1,
/// end to end), for a `Content-Length` and a chunked body.
#[tokio::test]
async fn response_diff_replay_equals_client_bytes() {
    fn rules() -> Compiled {
        compile(
            true,
            vec![
                re(1, Target::ResponseFirstLine, " OK$", " Fine"),
                re(2, Target::ResponseHeader, "", "X-Added: 1"),
                re(3, Target::ResponseHeader, "^Server: .*$", ""),
                re(4, Target::ResponseBody, "b+", "B"),
                lit(5, Target::ResponseBody, "c", "cc"),
            ],
        )
    }
    let cl = b"HTTP/1.1 200 OK\r\nServer: x\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabbbcabbbc".to_vec();
    let mut chunked =
        b"HTTP/1.1 200 OK\r\nServer: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            .to_vec();
    chunked.extend_from_slice(b"5\r\nabbbc\r\n5\r\nabbbc\r\n0\r\n\r\n");
    for upstream in [cl, chunked] {
        let r = rig(rules(), vec![upstream.clone()]).await;
        let got = r.send(&get(r.port(), "/d")).await;
        assert!(contains(&got, b"HTTP/1.1 200 Fine\r\n"));
        assert!(contains(&got, b"aBccaBcc"));
        let ex = r.recorded(1).await;
        let response = ex[0].response().unwrap();
        assert_eq!(canonical(response), upstream);
        let replayed = replay_forward(&canonical(response), &changes(response.diffs()))
            .expect("the diffs fit");
        assert_eq!(
            String::from_utf8_lossy(&replayed),
            String::from_utf8_lossy(&got),
            "replaying the diffs gives the client's bytes"
        );
    }
}

/// A held response shows the post-rule bytes; forwarding it unchanged sends
/// them.
#[tokio::test]
async fn held_response_is_post_rule() {
    let rules = compile(
        true,
        vec![
            re(1, Target::ResponseHeader, "^X-A: 1$", "X-A: 2"),
            lit(2, Target::ResponseBody, "abc", "abcdef"),
        ],
    );
    let upstream =
        b"HTTP/1.1 200 OK\r\nX-A: 1\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc".to_vec();
    let hold = InterceptRules {
        hold_responses: true,
        ..InterceptRules::default()
    };
    let r = rig_with(
        ProxyLimits::default(),
        rules,
        empty_scope(),
        vec![upstream],
        true,
        hold,
    )
    .await;
    let mut c = r.open(&get(r.port(), "/h")).await;
    let i = Arc::clone(&r.intercept);
    wait_for("the held request", move || i.held().len() == 1).await;
    let req = r.intercept.held()[0].id;
    r.intercept.forward(req, None, false).unwrap();
    let i = Arc::clone(&r.intercept);
    wait_for("the held response", move || {
        i.held().iter().any(|h| h.kind == HeldKind::Response)
    })
    .await;
    let held = r.intercept.held()[0].id;
    let bytes = r.intercept.held_bytes(held).unwrap();
    assert_eq!(
        &bytes.head[..],
        b"HTTP/1.1 200 OK\r\nX-A: 2\r\nContent-Length: 6\r\nConnection: close\r\n\r\n"
    );
    assert_eq!(bytes.body.as_deref(), Some(&b"abcdef"[..]));
    r.intercept.forward(held, None, false).unwrap();
    let got = read_until_close(&mut c).await;
    assert_eq!(
        String::from_utf8_lossy(&got),
        "HTTP/1.1 200 OK\r\nX-A: 2\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef"
    );
}

/// A body rule on a keep-alive connection: each response is buffered,
/// rewritten and sent, and the connection carries the next exchange.
#[tokio::test]
async fn keep_alive_body_rule_serves_next_exchange() {
    let rules = compile(true, vec![lit(1, Target::ResponseBody, "one", "ONE")]);
    let r = rig(rules, vec![ka("one"), ka("one")]).await;
    let mut c = r.open(&get_ka(r.port(), "/1")).await;
    read_until(&mut c, b"ONE").await;
    c.write_all(&get_ka(r.port(), "/2")).await.unwrap();
    let got = read_until(&mut c, b"ONE").await;
    assert!(contains(&got, b"ONE"));
    assert_eq!(r.stats(1).messages, 2);
}

/// A body rule with a large automaton (a counted repetition that passes
/// the compile limits but costs O(n·m) on a matching body) runs off the
/// reactor even on a small body: on this single-threaded runtime, which
/// the proxy shares, another exchange completes while the slow pass is
/// still running. Inline, the second exchange would wait for it.
#[tokio::test]
async fn heavy_body_rule_does_not_stall_other_exchanges() {
    let rules = compile(true, vec![re(1, Target::ResponseBody, "a{2048}", "b")]);
    let slow_body = "a".repeat(6 << 10);
    let r = rig(rules, vec![ka(&slow_body), resp("ok")]).await;

    let mut slow = r.open(&get_ka(r.port(), "/slow")).await;
    let slow_task = tokio::spawn(async move {
        // The slow pass takes seconds in a debug build on a loaded machine,
        // so this read has a longer limit than the shared five seconds. The
        // ordering assertion below is what the test checks.
        use tokio::io::AsyncReadExt;
        let mut seen = Vec::new();
        let mut buf = [0u8; 8192];
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                match slow.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
            }
        })
        .await
        .expect("slow response head in time");
        tokio::time::Instant::now()
    });
    // Wait until the slow body's buffer is reserved. Its bytes are already
    // sent, so on this one thread the relay reads them and starts the pass
    // as soon as this task next yields (sending /fast): inline, the pass
    // would block /fast.
    let counters = Arc::clone(&r.h.counters);
    wait_for("the slow body buffered", move || {
        counters.rules_buffer_reservations.load(Ordering::Relaxed) >= 1
    })
    .await;
    let fast = r.send(&get(r.port(), "/fast")).await;
    let fast_done = tokio::time::Instant::now();
    assert!(fast.ends_with(b"ok"), "{}", String::from_utf8_lossy(&fast));
    let slow_done = slow_task.await.unwrap();
    assert!(
        fast_done < slow_done,
        "the second exchange waited for the slow body pass"
    );
}

/// A first-line rule that turns a GET into a HEAD: the response is read as
/// the answer to a HEAD (a length, no body), not left waiting for a body
/// the upstream never sends.
#[tokio::test]
async fn method_rule_response_read_for_sent_method() {
    let rules = compile(
        true,
        vec![lit(1, Target::RequestFirstLine, "GET /", "HEAD /")],
    );
    let head_answer = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n".to_vec();
    let r = rig(rules, vec![head_answer]).await;
    let mut c = r.open(&get_ka(r.port(), "/m")).await;
    let got = read_until(&mut c, b"\r\n\r\n").await;
    assert!(
        got.starts_with(b"HTTP/1.1 200 OK"),
        "{}",
        String::from_utf8_lossy(&got)
    );
    let up = r.wait_upstream(4).await;
    assert!(
        up.starts_with(b"HEAD /m "),
        "{}",
        String::from_utf8_lossy(&up)
    );
    let ex = r.recorded(1).await;
    assert_ne!(ex[0].state(), crosswire_model::ExchangeState::Error);
}
