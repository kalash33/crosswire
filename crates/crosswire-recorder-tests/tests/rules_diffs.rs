//! Match-and-replace diffs through the real store: a rule-rewritten
//! exchange relayed by the proxy is committed, read back, and its response
//! diffs still replay the upstream bytes into what the client received;
//! past the 1 MiB diff cap (D8) only a `diffs-truncated` marker is kept.
mod common;

use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crosswire_ca::{Ca, IssuerLimits, LeafIssuer};
use crosswire_client::{DestinationGate, RustlsBackend, Transport};
use crosswire_core::{Change, ChangeReason};
use crosswire_model::{Event, Exchange, Head};
use crosswire_proxy::{NoopHandler, Proxy, ProxyConfig, ProxyDeps, RulesHandle};
use crosswire_rules::{replay_forward, AppliesTo, Matcher, Rule, RuleLimits, RuleSet, Target};
use crosswire_store::{BodySide, EventStream, ExchangeFilter, Project, Store, StoreConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use ulid::Ulid;

/// The D8 cap on one message's `before` + `after` diff bytes.
const DIFF_CAP: usize = 1024 * 1024;

fn open(dir: &std::path::Path) -> Store {
    let cfg = StoreConfig {
        batch_interval: Duration::from_millis(10),
        ..StoreConfig::default()
    };
    Store::open(Project::open_or_create(dir).unwrap(), cfg).unwrap()
}

fn regex_rule(n: u128, target: Target, pattern: &str, replace: &str) -> Rule {
    Rule {
        id: Ulid(n),
        name: format!("rule {n}"),
        enabled: true,
        target,
        matcher: Matcher::Regex {
            pattern: pattern.to_owned(),
            case_insensitive: false,
        },
        replace: replace.to_owned(),
        applies_to: AppliesTo::All,
        comment: String::new(),
    }
}

/// Starts a proxy recording into `store`, with `rules`, that reaches the
/// upstream at `upstream`.
async fn start_proxy(
    store: &Store,
    rules: Vec<Rule>,
    upstream: SocketAddr,
) -> (SocketAddr, watch::Sender<bool>) {
    let ca = Arc::new(Ca::generate("rules-diffs").unwrap());
    let mut gate = DestinationGate::new(Vec::new());
    gate.allow("127.0.0.1", upstream.port());
    let compiled = RuleSet {
        enabled: true,
        rules,
    }
    .compile(&RuleLimits::default())
    .unwrap();
    let deps = ProxyDeps {
        issuer: Arc::new(LeafIssuer::new(Arc::clone(&ca), IssuerLimits::default())),
        ca_der: ca.cert_der(),
        ca_pem: ca.cert_pem(),
        ca_spki: ca.spki_sha256_base64(),
        transport: Arc::new(Transport::new(
            Arc::new(RustlsBackend::webpki_roots()),
            Arc::new(gate),
        )),
        sink: store.sink(),
        handler: Arc::new(NoopHandler),
        scope: Arc::new(RwLock::new(
            crosswire_scope::Scope::default().compile().unwrap(),
        )),
        rules: Arc::new(RulesHandle::new(compiled)),
        resolve_override: None,
    };
    let proxy = Proxy::bind(ProxyConfig::new("127.0.0.1:0".parse().unwrap()), deps)
        .await
        .unwrap();
    let addr = proxy.local_addr();
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let _ = proxy.run(rx).await;
    });
    (addr, tx)
}

/// Sends one absolute-form GET through the proxy and reads the response
/// until the proxy closes the connection.
async fn fetch(proxy: SocketAddr, upstream: SocketAddr) -> Vec<u8> {
    let mut c = TcpStream::connect(proxy).await.unwrap();
    let req = format!(
        "GET http://127.0.0.1:{}/r HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        upstream.port()
    );
    c.write_all(req.as_bytes()).await.unwrap();
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), c.read_to_end(&mut got))
        .await
        .expect("the response in time")
        .unwrap();
    got
}

/// Waits for the first exchange to commit and reads it back.
async fn first_committed(store: &Store, ev: &mut EventStream) -> (Ulid, Exchange) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(Event::Committed { .. })) => break,
            Ok(Some(_)) => {}
            other => panic!("no Committed event: {other:?}"),
        }
    }
    let id = store
        .list(&ExchangeFilter::default(), None, 10)
        .unwrap()
        .items[0]
        .id;
    (id, store.get(id).unwrap().expect("the exchange"))
}

fn head_of(ex: &Exchange) -> Vec<u8> {
    match ex.response().unwrap().head() {
        Head::Http1Raw { bytes, .. } => bytes.to_vec(),
        other => panic!("not raw: {other:?}"),
    }
}

/// A rule-rewritten response survives the JSON column and the journal: its
/// canonical bytes are the upstream's, and its diffs replay forward into the
/// client's bytes after a reopen.
#[tokio::test(flavor = "multi_thread")]
async fn rule_diffs_round_trip_through_the_store() {
    let upstream_bytes =
        b"HTTP/1.1 200 OK\r\nServer: up\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"a\":\"user\"}\n"
            .to_vec();
    let upstream = common::spawn_plain_scripted(upstream_bytes.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("p");
    let store = open(&dir);
    let mut ev = store.subscribe();
    let (proxy, stop) = start_proxy(
        &store,
        vec![
            regex_rule(
                1,
                Target::ResponseHeader,
                "^Server: .*$",
                "Server: crosswire",
            ),
            regex_rule(2, Target::ResponseBody, "user", "admin"),
        ],
        upstream,
    )
    .await;
    let got = fetch(proxy, upstream).await;
    let (id, _) = first_committed(&store, &mut ev).await;
    let _ = stop.send(true);
    store.close().unwrap();

    let store = open(&dir);
    let ex = store.get(id).unwrap().expect("the exchange after reopen");
    let mut canonical = head_of(&ex);
    canonical.extend(
        store
            .get_body(id, BodySide::Resp)
            .unwrap()
            .unwrap_or_default(),
    );
    assert_eq!(canonical, upstream_bytes, "canonical = the upstream bytes");
    let diffs = ex.response().unwrap().diffs();
    assert!(diffs.iter().any(|d| d.reason()
        == &ChangeReason::MatchReplace {
            rule: Ulid(2).to_string()
        }));
    let changes: Vec<Change> = diffs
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
        .collect();
    let replayed = replay_forward(&canonical, &changes).expect("the diffs fit");
    assert_eq!(
        replayed, got,
        "replaying the stored diffs gives the client bytes"
    );
    store.close().unwrap();
}

/// A body rewrite whose diff bytes pass 1 MiB is recorded as one empty
/// `diffs-truncated` change, and the stored diffs stay within the cap.
#[tokio::test(flavor = "multi_thread")]
async fn diffs_truncated_past_1_mib() {
    let body = vec![b'x'; 1536 * 1024];
    let mut upstream_bytes = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    upstream_bytes.extend_from_slice(&body);
    let upstream = common::spawn_plain_scripted(upstream_bytes).await;
    let tmp = tempfile::tempdir().unwrap();
    let store = open(&tmp.path().join("p"));
    let mut ev = store.subscribe();
    // One match covering the whole body: a 1.5 MiB `before`.
    let (proxy, stop) = start_proxy(
        &store,
        vec![regex_rule(1, Target::ResponseBody, "x+", "y")],
        upstream,
    )
    .await;
    let got = fetch(proxy, upstream).await;
    assert!(
        got.ends_with(b"\r\n\r\ny"),
        "the client got the rewritten body"
    );
    let (_, ex) = first_committed(&store, &mut ev).await;
    let _ = stop.send(true);
    let diffs = ex.response().unwrap().diffs();
    let bytes: usize = diffs
        .iter()
        .map(|d| d.before().len() + d.after().len())
        .sum();
    assert!(bytes <= DIFF_CAP, "{bytes} diff bytes kept");
    let last = diffs.last().expect("the truncation marker");
    assert_eq!(
        last.reason(),
        &ChangeReason::Custom("diffs-truncated".into())
    );
    assert!(last.before().is_empty() && last.after().is_empty());
    store.close().unwrap();
}
