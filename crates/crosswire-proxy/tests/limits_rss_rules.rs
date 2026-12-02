//! Flat-RSS proof for the match-and-replace rows (§13 gate #18, spec §8):
//!
//! - `rules_body_buffer_flat_rss`: concurrent 1 GiB chunked responses with a
//!   body rule each pass the buffer limit, spill unmodified, and stream on;
//!   memory is bounded by the limit per connection, never by the volume.
//! - `rules_output_growth_flat_rss`: an empty-match rule and a growing rule
//!   on bodies at the buffer limit are capped (hit cap, output cap) and leave
//!   the body as it was; repeated exchanges stay flat.
//!
//! `multi_thread, worker_threads = 2` (a current-thread runtime would starve
//! the sampler and pass vacuously); the upstreams write from one reused
//! 64 KiB block and the clients count bytes without keeping them.

mod common;
#[path = "flat_rss/mod.rs"]
mod flat_rss;

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use common::{connect_raw, loopback_config, ProxyHarness, UpstreamWiring};
use crosswire_proxy::{NoopHandler, ProxyLimits, RulesHandle};
use crosswire_rules::{AppliesTo, Matcher, Rule, RuleLimits, RuleSet, Target};
use flat_rss::with_flat_rss;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use ulid::Ulid;

const MIB: u64 = 1024 * 1024;

fn body_rule(n: u128, pattern: &str, replace: &str) -> Rule {
    Rule {
        id: Ulid(n),
        name: format!("rule {n}"),
        enabled: true,
        target: Target::ResponseBody,
        matcher: Matcher::Regex {
            pattern: pattern.to_owned(),
            case_insensitive: false,
        },
        replace: replace.to_owned(),
        applies_to: AppliesTo::All,
        comment: String::new(),
    }
}

/// An upstream that answers each request (head read, no body) with a
/// `body_len`-byte body of `a`, chunked in 64 KiB chunks or under
/// `Content-Length`, written from one reused block, then closes.
async fn upstream(body_len: u64, chunked: bool) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = vec![0u8; 8192];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tcp.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let framing = if chunked {
                    "Transfer-Encoding: chunked".to_string()
                } else {
                    format!("Content-Length: {body_len}")
                };
                let resp_head =
                    format!("HTTP/1.1 200 OK\r\n{framing}\r\nConnection: close\r\n\r\n");
                if tcp.write_all(resp_head.as_bytes()).await.is_err() {
                    return;
                }
                let block = vec![b'a'; 64 * 1024];
                let mut left = body_len;
                while left > 0 {
                    let n = left.min(block.len() as u64) as usize;
                    let sent = if chunked {
                        let mut piece = format!("{n:x}\r\n").into_bytes();
                        piece.extend_from_slice(&block[..n]);
                        piece.extend_from_slice(b"\r\n");
                        tcp.write_all(&piece).await
                    } else {
                        tcp.write_all(&block[..n]).await
                    };
                    if sent.is_err() {
                        return;
                    }
                    left -= n as u64;
                }
                if chunked {
                    let _ = tcp.write_all(b"0\r\n\r\n").await;
                }
                let _ = tcp.shutdown().await;
            });
        }
    });
    port
}

async fn proxy(
    limits: ProxyLimits,
    port: u16,
    rules: Vec<Rule>,
) -> (ProxyHarness, Arc<RulesHandle>) {
    let compiled = RuleSet {
        enabled: true,
        rules,
    }
    .compile(&RuleLimits::default())
    .unwrap();
    let handle = Arc::new(RulesHandle::new(compiled));
    let mut cfg = loopback_config();
    cfg.limits = limits;
    let wiring = UpstreamWiring {
        extra_roots: Vec::new(),
        allow: vec![("127.0.0.1".to_string(), port)],
        resolve: vec![("u.test".to_string(), IpAddr::from([127, 0, 0, 1]))],
        deny_unknown: false,
    };
    let h = ProxyHarness::start_ruled(
        cfg,
        Arc::new(NoopHandler),
        wiring,
        common::empty_scope(),
        Arc::clone(&handle),
    )
    .await;
    (h, handle)
}

/// Sends one GET through the proxy and counts the response bytes until the
/// proxy closes; returns the count and whether the body bytes seen were all
/// `a` (the body went out unmodified).
async fn fetch_count(proxy: std::net::SocketAddr, port: u16) -> (u64, bool) {
    let mut c = connect_raw(proxy).await;
    let req = format!("GET http://u.test:{port}/big HTTP/1.1\r\nHost: u.test\r\n\r\n");
    c.write_all(req.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    let mut changed = false;
    tokio::time::timeout(Duration::from_secs(300), async {
        loop {
            match c.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    total += n as u64;
                    changed |= buf[..n].contains(&b'b') || buf[..n].contains(&b'Z');
                }
            }
        }
    })
    .await
    .expect("the response in time");
    (total, !changed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rules_body_buffer_flat_rss() {
    // Four concurrent 1 GiB chunked responses, each with a body rule that
    // would rewrite every byte. The capture cap is lowered to 2 MiB (a
    // config knob, not a limit change), which makes the buffer limit
    // (`intercept_hold.min(capture_cap)`) 2 MiB: each body spills past it
    // and streams, so growth stays near 4 x (buffer + capture), never near
    // the 4 GiB relayed.
    const VOLUME: u64 = 1024 * MIB;
    const CONNS: usize = 4;
    with_flat_rss(48, || async {
        let port = upstream(VOLUME, true).await;
        let limits = ProxyLimits::builder().capture_cap(2 * MIB).build();
        let (h, rules) = proxy(limits, port, vec![body_rule(1, "a+", "b")]).await;
        let mut runs = Vec::new();
        for _ in 0..CONNS {
            let addr = h.addr;
            runs.push(tokio::spawn(fetch_count(addr, port)));
        }
        for run in runs {
            let (n, unmodified) = run.await.unwrap();
            assert!(n > VOLUME, "the whole body arrived ({n} bytes)");
            assert!(unmodified, "a spilled body goes out unmodified");
        }
        let stats = rules.load().stats_of(Ulid(1)).unwrap();
        assert_eq!(stats.skipped.too_large, CONNS as u64);
        assert_eq!(stats.messages, 0);
    })
    .await;
}

/// Waits until the harness sink holds `n` recorded exchanges, then drops
/// them (test-side memory, not the proxy's); returns how many there were.
async fn recorded_and_dropped(h: &ProxyHarness, n: usize) -> usize {
    tokio::time::timeout(Duration::from_secs(30), async {
        while h.sink.exchanges.lock().unwrap().len() < n {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the exchanges were recorded in time");
    std::mem::take(&mut *h.sink.exchanges.lock().unwrap()).len()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rules_output_growth_flat_rss() {
    // Bodies exactly at the default 4 MiB buffer limit, two at a time, eight
    // rounds. An empty-match rule passes the 10,000-hit cap and a rule that
    // replaces short runs with 64 KiB passes the output cap: both are
    // capped and leave the body as it was, so the output never grows.
    //
    // What the proxy holds per exchange in flight (2 at a time):
    //   buffered wire body (Content-Length, so the payload shares it)  4 MiB
    //   capture of the same bytes (capture_cap 8 MiB, body is 4 MiB)    4 MiB
    //   rule 1 scan: 10,000 one-byte expansions + 10,000 hit records   ~0.3 MiB
    //   rule 2 scan: ~16 expansions of 64 KiB before the 5 MiB bound     ~1 MiB
    //   (rule outputs are never built: both rules stop in the scan; no
    //   diffs, since capped rules record none)
    // so about 9.5 MiB per exchange, 19 MiB for two, under the 48 MiB cap
    // shared with the other flat-RSS rows.
    //
    // The harness's `TestSink` is not the proxy: it keeps every recorded
    // exchange, with its 4 MiB captured body, in a Vec for the test to read.
    // Left alone over 16 exchanges that is 64 MiB of test-side retention
    // (the 82 MiB growth CI measured: 64 MiB retained plus the in-flight
    // pair). Each round therefore checks its two recordings and drops them,
    // so the bound measures what the proxy holds, as in production, where
    // the recorder hands each exchange to the store.
    const BODY: u64 = 4 * MIB;
    with_flat_rss(48, || async {
        let port = upstream(BODY, false).await;
        let limits = ProxyLimits::builder().capture_cap(8 * MIB).build();
        assert_eq!(
            limits.intercept_hold,
            4 * MIB,
            "the row under test is the default limit"
        );
        let big = "Z".repeat(64 * 1024);
        let (h, rules) = proxy(
            limits,
            port,
            vec![body_rule(1, "", "Z"), body_rule(2, "a{16}", &big)],
        )
        .await;
        for _ in 0..8 {
            let a = tokio::spawn(fetch_count(h.addr, port));
            let b = tokio::spawn(fetch_count(h.addr, port));
            for run in [a, b] {
                let (n, unmodified) = run.await.unwrap();
                assert!(n > BODY, "the whole body arrived ({n} bytes)");
                assert!(unmodified, "a capped rule leaves the body unchanged");
            }
            let recorded = recorded_and_dropped(&h, 2).await;
            assert_eq!(recorded, 2, "both exchanges of the round were recorded");
        }
        let set = rules.load();
        for id in [1, 2] {
            let stats = set.stats_of(Ulid(id)).unwrap();
            assert_eq!(stats.capped, 16, "rule {id} capped on every body");
            assert_eq!(stats.messages, 0);
        }
    })
    .await;
}
