//! Request intercept: holding a request, forwarding it unchanged or
//! edited, dropping it, the hold queue and timeout, the skip rules, and the
//! scope state recorded on every exchange.

mod common;

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::Bytes;
use common::relay::wait_for;
use common::upstream::{spawn_raw, RawUpstream};
use common::{
    connect_raw, loopback_config, read_until, read_until_close, ProxyHarness, TestSink,
    UpstreamWiring,
};
use crosswire_core::{ChangeOp, ChangeReason};
use crosswire_h1::{Parser, ParserConfig, Progress};
use crosswire_model::{ConnectionInfo, Exchange, ExchangeSink, ExchangeState, ScopeState};
use crosswire_proxy::{
    Budget, EditedBytes, Handler, HeldKind, HeldSummary, Intercept, InterceptError, InterceptRules,
    OnTimeout, Overflow, ProxyLimits, ResponseOnTimeout,
};
use crosswire_scope::{Compiled, HostPattern, Rule, Scope};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use ulid::Ulid;

/// A running proxy whose handler is a real [`Intercept`], reaching a plain
/// upstream recorded as `u.test`.
struct Rig {
    h: ProxyHarness,
    intercept: Arc<Intercept>,
    upstream: RawUpstream,
    scope: Arc<RwLock<Compiled>>,
}

/// A `200 OK` with `Connection: close`, so the client reads to EOF.
fn resp(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// An absolute-form GET to `u.test:{port}{path}` (the port the proxy
/// reaches the in-process upstream on).
fn get(port: u16, path: &str) -> Vec<u8> {
    format!("GET http://u.test:{port}{path} HTTP/1.1\r\nHost: u.test\r\n\r\n").into_bytes()
}

fn empty_scope() -> Arc<RwLock<Compiled>> {
    Arc::new(RwLock::new(Scope::default().compile().unwrap()))
}

/// A scope whose only include rule is an exact host.
fn scope_including(host: &str) -> Arc<RwLock<Compiled>> {
    let scope = Scope {
        include: vec![Rule {
            host: HostPattern::Exact(host.to_string()),
            ports: None,
            scheme: None,
            path: None,
        }],
        exclude: Vec::new(),
    };
    Arc::new(RwLock::new(scope.compile().unwrap()))
}

fn plain_wiring(port: u16) -> UpstreamWiring {
    UpstreamWiring {
        extra_roots: Vec::new(),
        allow: vec![("127.0.0.1".to_string(), port)],
        resolve: vec![("u.test".to_string(), IpAddr::from([127, 0, 0, 1]))],
        deny_unknown: false,
    }
}

async fn rig(
    limits: ProxyLimits,
    rules: InterceptRules,
    scope: Arc<RwLock<Compiled>>,
    script: Vec<Vec<u8>>,
    enabled: bool,
) -> Rig {
    let upstream = spawn_raw(script, None).await;
    let budget = Arc::new(Budget::new(limits.body_budget));
    let intercept = Arc::new(Intercept::new(
        &limits,
        Arc::clone(&scope),
        rules,
        budget,
        Arc::new(TestSink::default()) as Arc<dyn ExchangeSink>,
    ));
    intercept.set_enabled(enabled);
    let mut cfg = loopback_config();
    cfg.limits = limits;
    let wiring = plain_wiring(upstream.port());
    let handler: Arc<dyn Handler> = Arc::clone(&intercept) as Arc<dyn Handler>;
    let h = ProxyHarness::start_scoped(cfg, handler, wiring, Arc::clone(&scope)).await;
    Rig {
        h,
        intercept,
        upstream,
        scope,
    }
}

impl Rig {
    fn addr(&self) -> SocketAddr {
        self.h.addr
    }

    async fn open(&self, req: &[u8]) -> TcpStream {
        let mut c = connect_raw(self.addr()).await;
        c.write_all(req).await.unwrap();
        c.flush().await.unwrap();
        c
    }

    async fn wait_held(&self, n: usize) {
        let i = Arc::clone(&self.intercept);
        wait_for(&format!("{n} held requests"), move || i.held().len() == n).await;
    }

    fn upstream_bytes(&self) -> Vec<u8> {
        self.upstream.received.lock().unwrap().clone()
    }

    async fn wait_upstream_contains(&self, needle: &[u8]) {
        let up = Arc::clone(&self.upstream.received);
        let needle = needle.to_vec();
        wait_for("the upstream to receive the request", move || {
            let got = up.lock().unwrap();
            got.windows(needle.len()).any(|w| w == needle)
        })
        .await;
    }
}

#[tokio::test]
async fn disabled_intercept_forwards_immediately() {
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![resp("hi")],
        false,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/p")).await;
    let got = read_until_close(&mut c).await;
    assert!(
        String::from_utf8_lossy(&got).contains("200 OK"),
        "disabled intercept forwards and the client sees the response"
    );
    assert!(r.intercept.held().is_empty());
    r.wait_upstream_contains(b"GET /p HTTP/1.1").await;
}

#[tokio::test]
async fn held_request_is_listed_and_forwarded_unchanged() {
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![resp("hi")],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/p")).await;
    r.wait_held(1).await;
    let held = r.intercept.held();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].method, "GET");
    assert!(held[0].path.contains("/p"));
    assert!(held[0].editable, "a bodiless request is editable");
    assert_eq!(held[0].size, 0);
    assert!(
        r.upstream_bytes().is_empty(),
        "nothing reaches upstream yet"
    );

    r.intercept.forward(held[0].id, None, false).unwrap();
    let got = read_until_close(&mut c).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    r.wait_upstream_contains(b"GET /p HTTP/1.1\r\nHost: u.test\r\n\r\n")
        .await;
    assert!(r.intercept.held().is_empty());
}

#[tokio::test]
async fn held_request_forwarded_with_edited_head_records_changes() {
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![resp("hi")],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/original")).await;
    r.wait_held(1).await;
    let id = r.intercept.held()[0].id;
    let edited = EditedBytes {
        head: Bytes::from_static(b"GET /edited HTTP/1.1\r\nHost: u.test\r\nX-Edited: yes\r\n\r\n"),
        body: None,
    };
    r.intercept.forward(id, Some(edited), false).unwrap();
    let got = read_until_close(&mut c).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));

    // The upstream receives the edited bytes, not the original.
    r.wait_upstream_contains(b"GET /edited HTTP/1.1\r\nHost: u.test\r\nX-Edited: yes\r\n\r\n")
        .await;
    let up = String::from_utf8_lossy(&r.upstream_bytes()).into_owned();
    assert!(!up.contains("/original"), "the original path is not sent");

    let sink = Arc::clone(&r.h.sink);
    wait_for("the edited exchange to be recorded", move || {
        !sink.exchanges.lock().unwrap().is_empty()
    })
    .await;
    let exchanges = r.h.sink.exchanges.lock().unwrap();
    let diffs = exchanges[0].request().diffs();
    assert!(
        diffs
            .iter()
            .any(|d| matches!(d.reason(), ChangeReason::InterceptEdit)),
        "the recorded request carries an InterceptEdit change"
    );
}

/// D2 (ADR-0008): a held request shows the bytes that will go upstream:
/// origin-form, with `Proxy-Authorization` removed, not the browser's
/// absolute-form head. The body is the buffered body, verbatim.
#[tokio::test]
async fn held_bytes_exposes_original_head_and_body() {
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![resp("hi")],
        true,
    )
    .await;
    let body = b"name=value";
    let head = format!(
        "POST http://u.test:{}/submit HTTP/1.1\r\nHost: u.test\r\nProxy-Authorization: Basic c2VjcmV0\r\nContent-Length: {}\r\n\r\n",
        r.upstream.port(),
        body.len()
    );
    let mut req = head.into_bytes();
    req.extend_from_slice(body);
    let mut c = r.open(&req).await;
    r.wait_held(1).await;
    let id = r.intercept.held()[0].id;

    let bytes = r.intercept.held_bytes(id).expect("held bytes are present");
    assert_eq!(
        &bytes.head[..],
        format!(
            "POST /submit HTTP/1.1\r\nHost: u.test\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .as_bytes(),
        "the head is the upstream form: origin-form, no Proxy-Authorization"
    );
    assert!(
        !bytes.head.windows(7).any(|w| w == b"http://"),
        "no absolute-form target"
    );
    assert_eq!(
        bytes.body.as_deref(),
        Some(&body[..]),
        "the buffered body is returned verbatim"
    );

    // An unknown id yields nothing.
    assert!(r.intercept.held_bytes(Ulid::generate()).is_none());

    r.intercept.forward(id, None, false).unwrap();
    let _ = read_until_close(&mut c).await;
    // What was shown is what went upstream.
    let mut sent = bytes.head.to_vec();
    sent.extend_from_slice(body);
    r.wait_upstream_contains(&sent).await;
    assert!(!String::from_utf8_lossy(&r.upstream_bytes()).contains("Proxy-Authorization"));
}

#[tokio::test]
async fn held_request_dropped_closes_client() {
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![resp("hi")],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/p")).await;
    r.wait_held(1).await;
    let id = r.intercept.held()[0].id;
    Intercept::drop(&r.intercept, id).unwrap();
    let got = read_until_close(&mut c).await;
    assert!(got.is_empty(), "a dropped request closes with no response");
    assert!(r.intercept.held().is_empty());
    assert!(r.upstream_bytes().is_empty(), "nothing reaches upstream");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        r.h.sink.exchanges.lock().unwrap().is_empty(),
        "a dropped request records no exchange"
    );
}

#[tokio::test]
async fn body_over_hold_limit_streams_through_not_editable() {
    const MIB: usize = 1024 * 1024;
    let limits = ProxyLimits::builder().intercept_hold(MIB as u64).build();
    let r = rig(
        limits,
        InterceptRules::default(),
        empty_scope(),
        vec![resp("ok")],
        true,
    )
    .await;
    let body = vec![b'z'; 5 * MIB];
    let head = format!(
        "POST http://u.test:{}/up HTTP/1.1\r\nHost: u.test\r\nContent-Length: {}\r\n\r\n",
        r.upstream.port(),
        body.len()
    );
    let mut c = connect_raw(r.addr()).await;
    let (mut rd, mut wr) = c.split();
    let writer = async {
        wr.write_all(head.as_bytes()).await.unwrap();
        wr.write_all(&body).await.unwrap();
        wr.flush().await.unwrap();
    };
    let drive = async {
        r.wait_held(1).await;
        let held = r.intercept.held();
        assert!(
            !held[0].editable,
            "a body over the hold limit is not editable"
        );
        assert_eq!(held[0].size, 0, "an unbuffered body has no held size");
        // The head is still available, but an over-limit body is not buffered.
        let bytes = r.intercept.held_bytes(held[0].id).expect("held bytes");
        assert!(!bytes.head.is_empty(), "the head is always buffered");
        assert!(
            bytes.body.is_none(),
            "an over-limit body is not buffered, so no body bytes"
        );
        // Editing a non-editable request is refused; it stays held.
        let edit = EditedBytes {
            head: Bytes::from_static(b"POST /x HTTP/1.1\r\nHost: u.test\r\n\r\n"),
            body: Some(Bytes::from_static(b"small")),
        };
        assert!(matches!(
            r.intercept.forward(held[0].id, Some(edit), false),
            Err(InterceptError::NotEditable)
        ));
        assert_eq!(r.intercept.held().len(), 1, "still held after NotEditable");
        r.intercept.forward(held[0].id, None, false).unwrap();
    };
    let read = async {
        let got = read_until_close_split(&mut rd).await;
        assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    };
    tokio::join!(writer, drive, read);
    r.wait_upstream_contains(b"POST /up HTTP/1.1").await;
    // The upstream receives the rewritten (origin-form) head plus the whole
    // streamed body.
    wait_for("the whole body to reach upstream", || {
        r.upstream_bytes().len() >= body.len()
    })
    .await;
}

#[tokio::test]
async fn hold_timeout_forwards_or_504s_per_setting() {
    // Timeout -> Forward.
    let limits = ProxyLimits::builder()
        .intercept_hold_timeout(Duration::from_millis(200))
        .build();
    let rules = InterceptRules {
        on_timeout: OnTimeout::Forward,
        ..InterceptRules::default()
    };
    let r = rig(limits, rules, empty_scope(), vec![resp("hi")], true).await;
    let mut c = r.open(&get(r.upstream.port(), "/slow")).await;
    let got = read_until_close(&mut c).await;
    assert!(
        String::from_utf8_lossy(&got).contains("200 OK"),
        "a Forward timeout forwards the held request"
    );
    r.wait_upstream_contains(b"GET /slow HTTP/1.1").await;
    assert!(r.intercept.held().is_empty());

    // Timeout -> Respond504.
    let limits = ProxyLimits::builder()
        .intercept_hold_timeout(Duration::from_millis(200))
        .build();
    let rules = InterceptRules {
        on_timeout: OnTimeout::Respond504,
        ..InterceptRules::default()
    };
    let r = rig(limits, rules, empty_scope(), vec![resp("hi")], true).await;
    let mut c = r.open(&get(r.upstream.port(), "/slow")).await;
    let got = read_until_close(&mut c).await;
    assert!(
        String::from_utf8_lossy(&got).contains("504 Gateway Timeout"),
        "a Respond504 timeout answers the client with a 504"
    );
    assert!(r.upstream_bytes().is_empty(), "nothing reaches upstream");
    let sink = Arc::clone(&r.h.sink);
    wait_for("the 504 exchange to be recorded", move || {
        !sink.exchanges.lock().unwrap().is_empty()
    })
    .await;
    let exchanges = r.h.sink.exchanges.lock().unwrap();
    assert_eq!(exchanges[0].state(), ExchangeState::Error);
}

#[tokio::test]
async fn queue_overflow_forwards_per_setting() {
    // ForwardOldest: the third hold evicts and forwards the oldest.
    let limits = ProxyLimits::builder().intercept_queue(2).build();
    let rules = InterceptRules {
        overflow: Overflow::ForwardOldest,
        ..InterceptRules::default()
    };
    let r = rig(limits, rules, empty_scope(), vec![resp("x"); 8], true).await;
    let _c1 = r.open(&get(r.upstream.port(), "/1")).await;
    r.wait_held(1).await;
    let _c2 = r.open(&get(r.upstream.port(), "/2")).await;
    r.wait_held(2).await;
    let _c3 = r.open(&get(r.upstream.port(), "/3")).await;
    // The oldest is forwarded; the queue holds /2 and /3.
    wait_for("the oldest to be forwarded", || {
        let held = r.intercept.held();
        held.len() == 2 && held.iter().all(|h| !h.path.contains("/1"))
    })
    .await;
    r.wait_upstream_contains(b"GET /1 HTTP/1.1").await;

    // ForwardNewest: the third hold is forwarded without being held.
    let limits = ProxyLimits::builder().intercept_queue(2).build();
    let rules = InterceptRules {
        overflow: Overflow::ForwardNewest,
        ..InterceptRules::default()
    };
    let r = rig(limits, rules, empty_scope(), vec![resp("x"); 8], true).await;
    let _c1 = r.open(&get(r.upstream.port(), "/1")).await;
    r.wait_held(1).await;
    let _c2 = r.open(&get(r.upstream.port(), "/2")).await;
    r.wait_held(2).await;
    let mut c3 = r.open(&get(r.upstream.port(), "/3")).await;
    // /3 is forwarded straight away; /1 and /2 stay held.
    let got = read_until_close(&mut c3).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    r.wait_upstream_contains(b"GET /3 HTTP/1.1").await;
    let held = r.intercept.held();
    assert_eq!(held.len(), 2);
    assert!(held.iter().any(|h| h.path.contains("/1")));
    assert!(held.iter().any(|h| h.path.contains("/2")));
}

#[tokio::test]
async fn skip_rules_apply_extension_and_out_of_scope() {
    // A skipped extension is never held.
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![resp("img")],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/logo.png")).await;
    let got = read_until_close(&mut c).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    assert!(r.intercept.held().is_empty(), ".png is skipped, not held");
    r.wait_upstream_contains(b"GET /logo.png HTTP/1.1").await;

    // Under a scope that excludes u.test, an out-of-scope request is skipped;
    // under an empty scope it is held.
    let rules = InterceptRules {
        skip_out_of_scope: true,
        ..InterceptRules::default()
    };
    let r = rig(
        ProxyLimits::default(),
        rules,
        scope_including("other.test"),
        vec![resp("a"), resp("b")],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/p")).await;
    let got = read_until_close(&mut c).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    assert!(
        r.intercept.held().is_empty(),
        "an out-of-scope request is skipped"
    );

    // Swap in an empty scope: now the request is held.
    *r.scope.write().unwrap() = Scope::default().compile().unwrap();
    let _c = r.open(&get(r.upstream.port(), "/q")).await;
    r.wait_held(1).await;
    assert!(r.intercept.held()[0].path.contains("/q"));
}

#[tokio::test]
async fn default_rules_skip_out_of_scope() {
    // Spec §4.6: the default rules skip out-of-scope traffic. Under a scope
    // that includes u.test, an out-of-scope request is forwarded while an
    // in-scope one is held.
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        scope_including("u.test"),
        vec![resp("a"), resp("b")],
        true,
    )
    .await;
    assert!(
        InterceptRules::default().skip_out_of_scope,
        "the default skips out-of-scope traffic"
    );

    // holds() is the gate the relay consults; it skips Out, holds In, and is
    // a no-op under an empty scope (Empty, not Out).
    let mut p = Parser::request(&ParserConfig::default());
    let Progress::Head(head) = p
        .feed(b"GET /p HTTP/1.1\r\nHost: u.test\r\n\r\n")
        .unwrap()
        .event
    else {
        panic!("a head");
    };
    let conn = ConnectionInfo::new("u.test", 80);
    assert!(!r.intercept.holds(&head, &conn, ScopeState::Out));
    assert!(r.intercept.holds(&head, &conn, ScopeState::In));
    assert!(r.intercept.holds(&head, &conn, ScopeState::Empty));

    // End to end: an in-scope request is held.
    let _in = r.open(&get(r.upstream.port(), "/in")).await;
    r.wait_held(1).await;
    assert!(r.intercept.held()[0].path.contains("/in"));

    // An out-of-scope request (scope now excludes the host) is forwarded,
    // never held.
    *r.scope.write().unwrap() = including("other.test");
    let mut out = r.open(&get(r.upstream.port(), "/out")).await;
    let got = read_until_close(&mut out).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    assert_eq!(
        r.intercept.held().len(),
        1,
        "the out-of-scope request was forwarded, not held"
    );
    r.wait_upstream_contains(b"GET /out HTTP/1.1").await;
}

#[tokio::test]
async fn forward_all_releases_everything() {
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![resp("x"); 8],
        true,
    )
    .await;
    let mut c1 = r.open(&get(r.upstream.port(), "/1")).await;
    let mut c2 = r.open(&get(r.upstream.port(), "/2")).await;
    let mut c3 = r.open(&get(r.upstream.port(), "/3")).await;
    r.wait_held(3).await;
    r.intercept.forward_all();
    for c in [&mut c1, &mut c2, &mut c3] {
        let got = read_until_close(c).await;
        assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    }
    assert!(r.intercept.held().is_empty());
    wait_for("all three to reach upstream", || {
        r.upstream.connections.load(Ordering::SeqCst) >= 3
    })
    .await;
}

#[tokio::test]
async fn scope_state_is_recorded_on_history_exchanges() {
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![resp("x"); 8],
        false,
    )
    .await;

    // Empty scope -> Empty.
    one_request(&r, &get(r.upstream.port(), "/a"), "Host: u.test").await;
    assert_eq!(last_scope(&r), ScopeState::Empty);

    // In-scope host -> In.
    *r.scope.write().unwrap() = including("u.test");
    one_request(&r, &get(r.upstream.port(), "/b"), "Host: u.test").await;
    assert_eq!(last_scope(&r), ScopeState::In);

    // Scope excludes the host -> Out.
    *r.scope.write().unwrap() = including("other.test");
    one_request(&r, &get(r.upstream.port(), "/c"), "Host: u.test").await;
    assert_eq!(last_scope(&r), ScopeState::Out);

    // Connection in scope, Host header out -> HostMismatch.
    *r.scope.write().unwrap() = including("u.test");
    let req = format!(
        "GET http://u.test:{}/d HTTP/1.1\r\nHost: evil.test\r\n\r\n",
        r.upstream.port()
    );
    one_request(&r, req.as_bytes(), "Host: evil.test").await;
    assert_eq!(last_scope(&r), ScopeState::HostMismatch);
}

fn including(host: &str) -> Compiled {
    Scope {
        include: vec![Rule {
            host: HostPattern::Exact(host.to_string()),
            ports: None,
            scheme: None,
            path: None,
        }],
        exclude: Vec::new(),
    }
    .compile()
    .unwrap()
}

/// Sends one request, reads to EOF, and waits for one more recorded exchange.
async fn one_request(r: &Rig, req: &[u8], _host: &str) {
    let before = r.h.sink.exchanges.lock().unwrap().len();
    let mut c = connect_raw(r.addr()).await;
    c.write_all(req).await.unwrap();
    c.flush().await.unwrap();
    let _ = read_until_close(&mut c).await;
    let sink = Arc::clone(&r.h.sink);
    wait_for("one more recorded exchange", move || {
        sink.exchanges.lock().unwrap().len() > before
    })
    .await;
}

fn last_scope(r: &Rig) -> ScopeState {
    r.h.sink
        .exchanges
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .scope_state()
}

/// Reads one half of a split stream to EOF.
async fn read_until_close_split(rd: &mut tokio::net::tcp::ReadHalf<'_>) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
    })
    .await
    .expect("connection closed in time");
    out
}

/// A held request names the real destination: TLS on and the upstream's
/// port inside a MITM tunnel, TLS off and the absolute-form port on the
/// plain path (send-to-repeater from a hold used to open as port 80, TLS off).
#[tokio::test]
async fn held_summary_carries_tls_and_port() {
    use common::relay::{read_n, rig_with, Via};
    for via in [Via::Plain, Via::Tls] {
        let limits = ProxyLimits::default();
        let intercept = Arc::new(Intercept::new(
            &limits,
            empty_scope(),
            InterceptRules::default(),
            Arc::new(Budget::new(limits.body_budget)),
            Arc::new(TestSink::default()) as Arc<dyn ExchangeSink>,
        ));
        intercept.set_enabled(true);
        let body = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi".to_vec();
        let r = rig_with(
            via,
            vec![body.clone()],
            None,
            &["u.test"],
            loopback_config(),
            Arc::clone(&intercept) as Arc<dyn Handler>,
        )
        .await;
        let mut c = r.open("u.test").await;
        let req = format!(
            "{}\r\nHost: u.test\r\n\r\n",
            r.start_line("GET", "u.test", "/t")
        );
        c.write_all(req.as_bytes()).await.unwrap();
        c.flush().await.unwrap();
        let i = Arc::clone(&intercept);
        wait_for("one held request", move || i.held().len() == 1).await;
        let held = intercept.held();
        assert_eq!(held[0].tls, via == Via::Tls, "{via:?}");
        assert_eq!(held[0].port, r.port, "{via:?}");
        intercept.forward(held[0].id, None, false).unwrap();
        assert_eq!(read_n(&mut c, body.len()).await, body, "{via:?}");
    }
}

/// Records the tag of each request and, for the response hooks, the tag
/// they were called with; drops every response it is asked about.
#[derive(Default)]
struct TagProbe {
    req_tags: std::sync::Mutex<Vec<crosswire_proxy::ExchangeTag>>,
    resp_tags: std::sync::Mutex<Vec<crosswire_proxy::ExchangeTag>>,
}

impl Handler for TagProbe {
    fn on_request<'a>(
        &'a self,
        req: crosswire_proxy::HeldRequest<'a>,
    ) -> crosswire_proxy::BoxFuture<'a, crosswire_proxy::Decision> {
        self.req_tags.lock().unwrap().push(req.tag);
        Box::pin(async { crosswire_proxy::Decision::Forward })
    }
    fn holds_response(
        &self,
        tag: crosswire_proxy::ExchangeTag,
        _resp: &crosswire_h1::RawMessage,
        _req: &crosswire_h1::RawMessage,
        _scope_state: ScopeState,
    ) -> bool {
        self.resp_tags.lock().unwrap().push(tag);
        true
    }
    fn on_response<'a>(
        &'a self,
        resp: crosswire_proxy::HeldResponse<'a>,
    ) -> crosswire_proxy::BoxFuture<'a, crosswire_proxy::Decision> {
        self.resp_tags.lock().unwrap().push(resp.tag);
        assert!(
            resp.editable && resp.body.map(|b| &b[..]) == Some(&b"hi"[..]),
            "a small body is buffered for the hold"
        );
        Box::pin(async { crosswire_proxy::Decision::Drop })
    }
}

/// The response hooks get the tag of the request they answer, and a
/// response `Drop` closes the client before any response byte reaches it.
#[tokio::test]
async fn response_hooks_carry_the_request_tag_and_drop_closes() {
    use common::relay::{read_close, rig_with, Via};
    let probe = Arc::new(TagProbe::default());
    let r = rig_with(
        Via::Plain,
        vec![b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi".to_vec()],
        None,
        &["u.test"],
        loopback_config(),
        Arc::clone(&probe) as Arc<dyn Handler>,
    )
    .await;
    let mut c = r.open("u.test").await;
    let req = format!(
        "{}\r\nHost: u.test\r\n\r\n",
        r.start_line("GET", "u.test", "/t")
    );
    c.write_all(req.as_bytes()).await.unwrap();
    c.flush().await.unwrap();
    assert!(read_close(&mut c).await.is_empty(), "no response byte sent");
    let req_tags = probe.req_tags.lock().unwrap().clone();
    let resp_tags = probe.resp_tags.lock().unwrap().clone();
    assert_eq!(req_tags.len(), 1);
    assert_eq!(resp_tags, vec![req_tags[0], req_tags[0]]);
}

/// Time spent held does not count against the exchange's `total` deadline:
/// a hold longer than `total` still forwards and gets its response.
#[tokio::test]
async fn hold_extends_total_deadline() {
    let limits = ProxyLimits::builder()
        .total(Duration::from_millis(400))
        .build();
    let r = rig(
        limits,
        InterceptRules::default(),
        empty_scope(),
        vec![resp("late")],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/held")).await;
    r.wait_held(1).await;
    // Held for twice the total budget.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let id = r.intercept.held()[0].id;
    r.intercept.forward(id, None, false).unwrap();
    let got = read_until_close(&mut c).await;
    let got = String::from_utf8_lossy(&got);
    assert!(
        got.contains("200 OK") && got.ends_with("late"),
        "the held exchange completes after the hold: {got}"
    );
}

/// A client that goes away while its request is held withdraws the hold:
/// the entry leaves the queue (a late forward is `NotHeld`), the held-set
/// version moves, and the exchange is recorded as `error`.
#[tokio::test]
async fn client_eof_withdraws_held_request() {
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![resp("never")],
        true,
    )
    .await;
    let mut version = r.intercept.subscribe();
    let c = r.open(&get(r.upstream.port(), "/gone")).await;
    r.wait_held(1).await;
    let id = r.intercept.held()[0].id;
    version.mark_unchanged();
    drop(c);
    r.wait_held(0).await;
    assert!(
        version.has_changed().unwrap(),
        "the withdrawal bumps the held-set version"
    );
    assert!(matches!(
        r.intercept.forward(id, None, false),
        Err(InterceptError::NotHeld)
    ));
    let sink = Arc::clone(&r.h.sink);
    wait_for("the withdrawn exchange to be recorded", move || {
        !sink.exchanges.lock().unwrap().is_empty()
    })
    .await;
    let exchanges = r.h.sink.exchanges.lock().unwrap();
    assert_eq!(exchanges.len(), 1);
    assert_eq!(exchanges[0].state(), ExchangeState::Error);
    assert!(
        r.upstream_bytes().is_empty(),
        "a withdrawn request never reaches upstream"
    );
}

// ---------------------------------------------------------------------------
// Response intercept (0.2 Task 3; the beta-2 Task 0 list, then 0.2 §3.6).
// ---------------------------------------------------------------------------

/// Intercept rules that also hold responses by rule.
fn holding_responses() -> InterceptRules {
    InterceptRules {
        hold_responses: true,
        ..InterceptRules::default()
    }
}

/// A keep-alive `200 OK` (no `Connection: close`).
fn ka(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// A closing `200 OK` with `extra` header lines (each ending in CRLF).
fn with_headers(extra: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// The head of a scripted response (through the empty line).
fn head_of(resp: &[u8]) -> &[u8] {
    let end = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    &resp[..end]
}

/// A chunked response with two chunks and one trailer, closing.
const CHUNKED: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\nX-T: 1\r\n\r\n";

impl Rig {
    /// Waits for a held entry of `kind` and returns the oldest one.
    async fn wait_kind(&self, kind: HeldKind) -> HeldSummary {
        let i = Arc::clone(&self.intercept);
        wait_for(&format!("a held {kind:?}"), move || {
            i.held().iter().any(|h| h.kind == kind)
        })
        .await;
        self.intercept
            .held()
            .into_iter()
            .find(|h| h.kind == kind)
            .unwrap()
    }

    /// Waits for a held request and forwards it unchanged, asking for its
    /// response to be held when `intercept_response`.
    async fn pass_request(&self, intercept_response: bool) {
        let held = self.wait_kind(HeldKind::Request).await;
        self.intercept
            .forward(held.id, None, intercept_response)
            .unwrap();
    }

    fn held_responses(&self) -> usize {
        self.intercept
            .held()
            .iter()
            .filter(|h| h.kind == HeldKind::Response)
            .count()
    }

    /// Waits for `n` recorded exchanges and returns them.
    async fn recorded(&self, n: usize) -> Vec<Exchange> {
        let sink = Arc::clone(&self.h.sink);
        wait_for(&format!("{n} recorded exchanges"), move || {
            sink.exchanges.lock().unwrap().len() >= n
        })
        .await;
        self.h.sink.exchanges.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn held_response_is_listed_with_kind_and_status() {
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![resp("hello")],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/p")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    assert_eq!(r.intercept.held().len(), 1, "only the response is held");
    assert_eq!(held.status, Some(200));
    assert_eq!(held.method, "GET");
    assert_eq!(held.host, "u.test");
    assert_eq!(held.path, "/p");
    assert!(held.editable, "a small Content-Length body is buffered");
    assert_eq!(held.size, 5);
    assert_eq!(held.content_encoding, None);
    assert!(!held.tls);
    assert_eq!(held.port, r.upstream.port());
    // The flag is for requests only.
    assert!(matches!(
        r.intercept.forward(held.id, None, true),
        Err(InterceptError::NotARequest)
    ));
    assert_eq!(r.held_responses(), 1, "still held after NotARequest");
    r.intercept.forward(held.id, None, false).unwrap();
    let got = read_until_close(&mut c).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));
}

#[tokio::test]
async fn held_response_forwarded_unchanged_reaches_client() {
    let upstream = resp("hello");
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![upstream.clone()],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/p")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    let bytes = r.intercept.held_bytes(held.id).unwrap();
    assert_eq!(&bytes.head[..], head_of(&upstream));
    assert_eq!(bytes.body.as_deref(), Some(&b"hello"[..]));
    r.intercept.forward(held.id, None, false).unwrap();
    assert_eq!(read_until_close(&mut c).await, upstream, "byte-exact");
    let ex = r.recorded(1).await;
    assert!(ex[0].response().unwrap().diffs().is_empty());
}

#[tokio::test]
async fn held_response_forwarded_with_edited_head_records_response_diffs() {
    use common::relay::{body_bytes, head_bytes};
    let upstream = resp("hello");
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![upstream.clone()],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/p")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    let edited = b"HTTP/1.1 418 Teapot\r\nContent-Length: 5\r\nConnection: close\r\n\r\n";
    r.intercept
        .forward(
            held.id,
            Some(EditedBytes {
                head: Bytes::from_static(edited),
                body: Some(Bytes::from_static(b"hello")),
            }),
            false,
        )
        .unwrap();
    let got = read_until_close(&mut c).await;
    let mut want = edited.to_vec();
    want.extend_from_slice(b"hello");
    assert_eq!(got, want, "the client receives the edited response");

    let ex = r.recorded(1).await;
    let response = ex[0].response().unwrap();
    // Canonical: the bytes read from upstream.
    assert_eq!(&head_bytes(response)[..], head_of(&upstream));
    assert_eq!(&body_bytes(response)[..], b"hello");
    let diffs = response.diffs();
    assert_eq!(diffs.len(), 1, "{diffs:?}");
    assert_eq!(diffs[0].op(), ChangeOp::Replace);
    assert_eq!(diffs[0].reason(), &ChangeReason::InterceptEdit);
    assert_eq!(&diffs[0].before()[..], head_of(&upstream));
    assert_eq!(&diffs[0].after()[..], &edited[..]);
    assert!(
        !ex[0]
            .request()
            .diffs()
            .iter()
            .any(|d| matches!(d.reason(), ChangeReason::InterceptEdit)),
        "the request carries no intercept edit"
    );
}

#[tokio::test]
async fn held_response_dropped_closes_client_and_records_error() {
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![resp("hello")],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/p")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    Intercept::drop(&r.intercept, held.id).unwrap();
    assert!(
        read_until_close(&mut c).await.is_empty(),
        "a dropped response sends the client nothing"
    );
    let ex = r.recorded(1).await;
    assert_eq!(ex[0].state(), ExchangeState::Error);
    assert!(ex[0].response().is_some(), "the response head is recorded");
}

#[tokio::test]
async fn response_over_hold_limit_is_not_editable_and_streams_after_forward() {
    let limits = ProxyLimits::builder().intercept_hold(1024).build();
    let upstream = resp(&"x".repeat(1025));
    let r = rig(
        limits,
        holding_responses(),
        empty_scope(),
        vec![upstream.clone()],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/big")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    assert!(!held.editable, "a body over the hold limit is not editable");
    assert_eq!(held.size, 0);
    let bytes = r.intercept.held_bytes(held.id).unwrap();
    assert_eq!(&bytes.head[..], head_of(&upstream));
    assert!(bytes.body.is_none(), "an over-limit body is not buffered");
    let edit = EditedBytes {
        head: Bytes::from_static(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n"),
        body: Some(Bytes::from_static(b"y")),
    };
    assert!(matches!(
        r.intercept.forward(held.id, Some(edit), false),
        Err(InterceptError::NotEditable)
    ));
    r.intercept.forward(held.id, None, false).unwrap();
    assert_eq!(read_until_close(&mut c).await, upstream);
}

#[tokio::test]
async fn response_timeout_forwards_or_drops_per_rule() {
    for (policy, delivered) in [
        (ResponseOnTimeout::Forward, true),
        (ResponseOnTimeout::Drop, false),
    ] {
        let limits = ProxyLimits::builder()
            .intercept_hold_timeout(Duration::from_millis(200))
            .build();
        let rules = InterceptRules {
            response_on_timeout: policy,
            ..holding_responses()
        };
        let upstream = resp("late");
        let r = rig(limits, rules, empty_scope(), vec![upstream.clone()], true).await;
        // Nobody acts: the request hold times out (forwarded), then the
        // response hold does.
        let mut c = r.open(&get(r.upstream.port(), "/t")).await;
        let got = read_until_close(&mut c).await;
        if delivered {
            assert_eq!(got, upstream, "{policy:?}");
        } else {
            assert!(got.is_empty(), "{policy:?}");
            let ex = r.recorded(1).await;
            assert_eq!(ex[0].state(), ExchangeState::Error);
        }
        assert!(r.intercept.held().is_empty(), "{policy:?}");
    }
}

#[tokio::test]
async fn hold_responses_off_and_no_flag_holds_nothing() {
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![resp("hi")],
        true,
    )
    .await;
    assert!(!InterceptRules::default().hold_responses, "off by default");
    let mut c = r.open(&get(r.upstream.port(), "/p")).await;
    r.pass_request(false).await;
    let got = read_until_close(&mut c).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    assert!(r.intercept.held().is_empty());
}

#[tokio::test]
async fn intercept_response_flag_holds_exactly_that_response() {
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![ka("r1"), ka("r2"), ka("r3")],
        true,
    )
    .await;
    let port = r.upstream.port();
    let mut c = r.open(&get(port, "/1")).await;
    r.pass_request(true).await;
    let held = r.wait_kind(HeldKind::Response).await;
    assert_eq!(held.path, "/1");
    r.intercept.forward(held.id, None, false).unwrap();
    read_until(&mut c, b"r1").await;

    for (path, body) in [("/2", &b"r2"[..]), ("/3", &b"r3"[..])] {
        c.write_all(&get(port, path)).await.unwrap();
        r.pass_request(false).await;
        read_until(&mut c, body).await;
        assert_eq!(r.held_responses(), 0, "{path}: not flagged, not held");
    }
    assert_eq!(
        r.upstream.connections.load(Ordering::SeqCst),
        1,
        "all three exchanges reuse one upstream connection"
    );
}

#[tokio::test]
async fn mime_skip_and_out_of_scope_apply_to_responses() {
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![
            with_headers("Content-Type: IMAGE/PNG; x=y\r\n", "png"),
            with_headers(
                "Content-Type: text/html; charset=utf-8\r\nContent-Encoding: gzip\r\n",
                "<p>",
            ),
        ],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/img")).await;
    r.pass_request(false).await;
    let got = read_until_close(&mut c).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    assert_eq!(r.held_responses(), 0, "image/ is skipped by default");

    let mut c = r.open(&get(r.upstream.port(), "/page")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    assert_eq!(held.content_encoding.as_deref(), Some("gzip"));
    r.intercept.forward(held.id, None, false).unwrap();
    let _ = read_until_close(&mut c).await;

    // Out of scope: neither the request nor the response is held.
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        scope_including("other.test"),
        vec![with_headers("Content-Type: text/html\r\n", "x")],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/out")).await;
    let got = read_until_close(&mut c).await;
    assert!(String::from_utf8_lossy(&got).contains("200 OK"));
    assert!(r.intercept.held().is_empty());
}

#[tokio::test]
async fn forward_all_releases_mixed_queue() {
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![resp("a"), with_headers("Content-Type: image/png\r\n", "b")],
        true,
    )
    .await;
    let mut a = r.open(&get(r.upstream.port(), "/a")).await;
    r.pass_request(false).await;
    r.wait_kind(HeldKind::Response).await;
    let mut b = r.open(&get(r.upstream.port(), "/b")).await;
    r.wait_held(2).await;
    let kinds: Vec<HeldKind> = r.intercept.held().iter().map(|h| h.kind).collect();
    assert!(kinds.contains(&HeldKind::Request) && kinds.contains(&HeldKind::Response));
    r.intercept.forward_all();
    assert!(String::from_utf8_lossy(&read_until_close(&mut a).await).ends_with("a"));
    assert!(String::from_utf8_lossy(&read_until_close(&mut b).await).ends_with("b"));
    assert!(r.intercept.held().is_empty());
}

#[tokio::test]
async fn upgrade_101_and_interim_1xx_never_held() {
    // A 100 Continue reaches the client at once; only the final 200 is held.
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec()],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/i")).await;
    r.pass_request(false).await;
    read_until(&mut c, b"100 Continue\r\n\r\n").await;
    let held = r.wait_kind(HeldKind::Response).await;
    assert_eq!(held.status, Some(200));
    assert_eq!(r.held_responses(), 1);
    r.intercept.forward(held.id, None, false).unwrap();
    assert!(String::from_utf8_lossy(&read_until_close(&mut c).await).ends_with("ok"));

    // A 101 is relayed as today, never held.
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n".to_vec()],
        true,
    )
    .await;
    let req = format!(
        "GET http://u.test:{}/ws HTTP/1.1\r\nHost: u.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
        r.upstream.port()
    );
    let mut c = r.open(req.as_bytes()).await;
    r.pass_request(false).await;
    let got = read_until(&mut c, b"\r\n\r\n").await;
    assert!(String::from_utf8_lossy(&got).starts_with("HTTP/1.1 101"));
    assert_eq!(r.held_responses(), 0);
}

#[tokio::test]
async fn queue_cap_counts_both_kinds() {
    let limits = ProxyLimits::builder().intercept_queue(2).build();
    let r = rig(
        limits,
        holding_responses(),
        empty_scope(),
        vec![resp("a"), resp("c")],
        true,
    )
    .await;
    let _a = r.open(&get(r.upstream.port(), "/a")).await;
    r.pass_request(false).await;
    r.wait_kind(HeldKind::Response).await;
    let _b = r.open(&get(r.upstream.port(), "/b")).await;
    r.wait_held(2).await;
    // Full: the third request and then its response are forwarded
    // (ForwardNewest), not held.
    let mut c = r.open(&get(r.upstream.port(), "/c")).await;
    let got = read_until_close(&mut c).await;
    assert!(String::from_utf8_lossy(&got).ends_with("c"));
    let held = r.intercept.held();
    assert_eq!(held.len(), 2);
    assert!(held.iter().all(|h| h.path != "/c"));
    r.intercept.forward_all();
}

#[tokio::test]
async fn modify_on_non_editable_response_is_refused() {
    let limits = ProxyLimits::builder().intercept_hold(16).build();
    let upstream = resp(&"z".repeat(100));
    let r = rig(
        limits,
        holding_responses(),
        empty_scope(),
        vec![upstream.clone()],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/n")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    assert!(!held.editable);
    let edit = EditedBytes {
        head: Bytes::from_static(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"),
        body: None,
    };
    assert!(matches!(
        r.intercept.forward(held.id, Some(edit), false),
        Err(InterceptError::NotEditable)
    ));
    assert_eq!(r.held_responses(), 1, "still held after NotEditable");
    r.intercept.forward(held.id, None, false).unwrap();
    assert_eq!(read_until_close(&mut c).await, upstream);
}

/// The held response is what the relay would send (no rules exist yet, so
/// the head as received); a chunked body is shown de-chunked, and an
/// unedited forward sends the original wire bytes.
#[tokio::test]
async fn held_response_is_post_rule_and_dechunked() {
    use common::relay::body_bytes;
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![CHUNKED.to_vec()],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/c")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    assert!(held.editable);
    assert_eq!(held.size, 5, "the de-chunked size");
    let bytes = r.intercept.held_bytes(held.id).unwrap();
    assert_eq!(&bytes.head[..], head_of(CHUNKED));
    assert_eq!(bytes.body.as_deref(), Some(&b"abcde"[..]));
    r.intercept.forward(held.id, None, false).unwrap();
    assert_eq!(read_until_close(&mut c).await, CHUNKED, "wire bytes, exact");
    let ex = r.recorded(1).await;
    let response = ex[0].response().unwrap();
    assert_eq!(
        &body_bytes(response)[..],
        &CHUNKED[head_of(CHUNKED).len()..]
    );
    assert!(response.diffs().is_empty());
}

/// `Modify` frames the new body by the edited head: still chunked, one
/// chunk plus the original trailers; otherwise the bytes as given. The
/// recorded response stays the upstream bytes, and its diffs replay to what
/// the client received.
#[tokio::test]
async fn modify_chunked_hold_rechunks_per_edited_head() {
    use common::relay::{body_bytes, head_bytes};
    let chunked_head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\nX-Edited: 1\r\n\r\n";
    let length_head = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n";
    let cases: [(&[u8], &[u8]); 2] = [
        (chunked_head, b"4\r\nXYZ!\r\n0\r\nX-T: 1\r\n\r\n"),
        (length_head, b"XYZ!"),
    ];
    for (head, body_out) in cases {
        let r = rig(
            ProxyLimits::default(),
            holding_responses(),
            empty_scope(),
            vec![CHUNKED.to_vec()],
            true,
        )
        .await;
        let mut c = r.open(&get(r.upstream.port(), "/c")).await;
        r.pass_request(false).await;
        let held = r.wait_kind(HeldKind::Response).await;
        r.intercept
            .forward(
                held.id,
                Some(EditedBytes {
                    head: Bytes::copy_from_slice(head),
                    body: Some(Bytes::from_static(b"XYZ!")),
                }),
                false,
            )
            .unwrap();
        let mut want = head.to_vec();
        want.extend_from_slice(body_out);
        assert_eq!(read_until_close(&mut c).await, want);

        let ex = r.recorded(1).await;
        let response = ex[0].response().unwrap();
        let wire = &CHUNKED[head_of(CHUNKED).len()..];
        assert_eq!(&head_bytes(response)[..], head_of(CHUNKED));
        assert_eq!(&body_bytes(response)[..], wire);
        let diffs = response.diffs();
        assert_eq!(diffs.len(), 2, "{diffs:?}");
        assert!(diffs
            .iter()
            .all(|d| d.reason() == &ChangeReason::InterceptEdit));
        assert_eq!(&diffs[0].before()[..], head_of(CHUNKED));
        assert_eq!(&diffs[0].after()[..], head);
        assert_eq!(&diffs[1].before()[..], wire);
        assert_eq!(&diffs[1].after()[..], body_out);
    }
}

/// A `Modify` that changes a framing header (`Content-Length` here) closes
/// the client after the response; one that does not keeps it alive.
#[tokio::test]
async fn modified_response_framing_change_closes_client() {
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![ka("hi"), ka("second")],
        true,
    )
    .await;
    let port = r.upstream.port();
    // Control: a status edit keeps the connection.
    let mut c = r.open(&get(port, "/1")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    let same_framing = b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n";
    r.intercept
        .forward(
            held.id,
            Some(EditedBytes {
                head: Bytes::from_static(same_framing),
                body: Some(Bytes::from_static(b"hi")),
            }),
            false,
        )
        .unwrap();
    let got = read_until(&mut c, b"\r\n\r\nhi").await;
    assert!(got.starts_with(b"HTTP/1.1 201 Created"));
    c.write_all(&get(port, "/2")).await.unwrap();
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    // The framing changes: the connection closes after this response.
    let new_framing = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n";
    r.intercept
        .forward(
            held.id,
            Some(EditedBytes {
                head: Bytes::from_static(new_framing),
                body: Some(Bytes::from_static(b"hey")),
            }),
            false,
        )
        .unwrap();
    let mut want = new_framing.to_vec();
    want.extend_from_slice(b"hey");
    assert_eq!(read_until_close(&mut c).await, want);
}

#[tokio::test]
async fn one_shot_response_hold_on_keepalive_holds_only_tagged() {
    let r = rig(
        ProxyLimits::default(),
        InterceptRules::default(),
        empty_scope(),
        vec![ka("r1"), ka("r2"), ka("r3")],
        true,
    )
    .await;
    let port = r.upstream.port();
    let mut c = r.open(&get(port, "/1")).await;
    r.pass_request(false).await;
    read_until(&mut c, b"r1").await;
    assert_eq!(r.held_responses(), 0);

    c.write_all(&get(port, "/2")).await.unwrap();
    r.pass_request(true).await;
    let held = r.wait_kind(HeldKind::Response).await;
    assert_eq!(held.path, "/2", "the tagged exchange's response");
    r.intercept.forward(held.id, None, false).unwrap();
    read_until(&mut c, b"r2").await;

    c.write_all(&get(port, "/3")).await.unwrap();
    r.pass_request(false).await;
    read_until(&mut c, b"r3").await;
    assert_eq!(r.held_responses(), 0, "the flag held one response only");
}

#[tokio::test]
async fn drop_response_records_error_with_head() {
    use common::relay::{body_bytes, head_bytes};
    let upstream = resp("secret");
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![upstream.clone()],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/d")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    Intercept::drop(&r.intercept, held.id).unwrap();
    assert!(read_until_close(&mut c).await.is_empty());
    let ex = r.recorded(1).await;
    assert_eq!(ex.len(), 1);
    assert_eq!(ex[0].state(), ExchangeState::Error);
    let response = ex[0].response().expect("the response is recorded");
    assert_eq!(&head_bytes(response)[..], head_of(&upstream));
    assert!(b"secret".starts_with(&body_bytes(response)));
    assert!(response.diffs().is_empty());
}

/// The timeout policy applies to a head-only (not editable) hold too.
#[tokio::test]
async fn response_timeout_forward_and_drop() {
    for policy in [ResponseOnTimeout::Forward, ResponseOnTimeout::Drop] {
        let limits = ProxyLimits::builder()
            .intercept_hold(16)
            .intercept_hold_timeout(Duration::from_millis(200))
            .build();
        let rules = InterceptRules {
            response_on_timeout: policy,
            ..holding_responses()
        };
        let upstream = resp(&"q".repeat(64));
        let r = rig(limits, rules, empty_scope(), vec![upstream.clone()], true).await;
        let mut c = r.open(&get(r.upstream.port(), "/h")).await;
        let held = r.wait_kind(HeldKind::Response).await;
        assert!(!held.editable);
        let got = read_until_close(&mut c).await;
        match policy {
            ResponseOnTimeout::Forward => assert_eq!(got, upstream),
            _ => assert!(got.is_empty()),
        }
    }
}

#[tokio::test]
async fn client_eof_withdraws_held_response() {
    use common::relay::head_bytes;
    let upstream = resp("never");
    let r = rig(
        ProxyLimits::default(),
        holding_responses(),
        empty_scope(),
        vec![upstream.clone()],
        true,
    )
    .await;
    let c = r.open(&get(r.upstream.port(), "/gone")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    let mut version = r.intercept.subscribe();
    version.mark_unchanged();
    drop(c);
    r.wait_held(0).await;
    assert!(
        version.has_changed().unwrap(),
        "the withdrawal bumps the version"
    );
    assert!(matches!(
        r.intercept.forward(held.id, None, false),
        Err(InterceptError::NotHeld)
    ));
    let ex = r.recorded(1).await;
    assert_eq!(ex.len(), 1);
    assert_eq!(ex[0].state(), ExchangeState::Error);
    assert_eq!(
        &head_bytes(ex[0].response().unwrap())[..],
        head_of(&upstream)
    );
}

/// Time a response spends held does not count against the exchange's
/// `total` deadline either: a response hold longer than `total` still
/// reaches the client.
#[tokio::test]
async fn response_hold_extends_total_deadline() {
    let limits = ProxyLimits::builder()
        .total(Duration::from_millis(400))
        .build();
    let upstream = resp("late");
    let r = rig(
        limits,
        holding_responses(),
        empty_scope(),
        vec![upstream.clone()],
        true,
    )
    .await;
    let mut c = r.open(&get(r.upstream.port(), "/held")).await;
    r.pass_request(false).await;
    let held = r.wait_kind(HeldKind::Response).await;
    // Held for twice the total budget.
    tokio::time::sleep(Duration::from_millis(800)).await;
    r.intercept.forward(held.id, None, false).unwrap();
    assert_eq!(
        read_until_close(&mut c).await,
        upstream,
        "the held response completes after the hold"
    );
}

/// An edited body that disagrees with the edited head's framing (a
/// `Content-Length` it does not match, or a body on a bodiless status)
/// goes out as given, but the client connection then closes: the proxy
/// never frames the next response on a stream the edit desynchronised.
#[tokio::test]
async fn modified_response_body_not_matching_its_length_closes_client() {
    for (head, body) in [
        // Longer than its unchanged Content-Length.
        (
            &b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n"[..],
            &b"hello"[..],
        ),
        // A body on a status that has none.
        (
            &b"HTTP/1.1 204 No Content\r\nContent-Length: 2\r\n\r\n"[..],
            &b"hi"[..],
        ),
    ] {
        let r = rig(
            ProxyLimits::default(),
            holding_responses(),
            empty_scope(),
            vec![ka("hi"), ka("second")],
            true,
        )
        .await;
        let mut c = r.open(&get(r.upstream.port(), "/1")).await;
        r.pass_request(false).await;
        let held = r.wait_kind(HeldKind::Response).await;
        r.intercept
            .forward(
                held.id,
                Some(EditedBytes {
                    head: Bytes::copy_from_slice(head),
                    body: Some(Bytes::copy_from_slice(body)),
                }),
                false,
            )
            .unwrap();
        let mut want = head.to_vec();
        want.extend_from_slice(body);
        assert_eq!(read_until_close(&mut c).await, want);
    }
}
