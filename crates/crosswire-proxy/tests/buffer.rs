//! The relay's body buffer: which framings it reads into memory, what it
//! keeps (wire bytes, de-chunked bytes, trailers), the streaming exclusions,
//! the budget refusal, and spill-on-cap (nothing reaches the peer before the
//! limit is crossed; then every byte goes out unmodified).

use std::sync::Arc;
use std::time::Duration;

use crosswire_proxy::buffer_test_support::{run, Outcome, Purpose, Run, Side, SkipReason};
use crosswire_proxy::Budget;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KIB: usize = 1024;
const MIB: u64 = 1024 * 1024;

/// Runs the buffer over `message` (one whole message, read from an
/// in-memory source that then ends) with `limit`, collecting what reached
/// the peer.
async fn run_bytes(
    message: &[u8],
    side: Side,
    purpose: Purpose,
    limit: u64,
    budget: &Arc<Budget>,
) -> (Run, Vec<u8>) {
    let mut peer = Vec::new();
    let r = run(message, &mut peer, side, purpose, limit, Arc::clone(budget))
        .await
        .expect("the buffer ran");
    (r, peer)
}

fn budget() -> Arc<Budget> {
    Arc::new(Budget::new(256 * MIB))
}

/// A chunked body of `total` payload bytes in `piece`-byte chunks, and its
/// payload.
fn chunked(total: usize, piece: usize) -> (Vec<u8>, Vec<u8>) {
    let payload: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
    let mut wire = Vec::new();
    for c in payload.chunks(piece) {
        wire.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
        wire.extend_from_slice(c);
        wire.extend_from_slice(b"\r\n");
    }
    wire.extend_from_slice(b"0\r\n\r\n");
    (wire, payload)
}

#[tokio::test]
async fn cl_body_buffered_exact() {
    let b = budget();
    let msg = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloNEXT";
    let (r, peer) = run_bytes(msg, Side::Response, Purpose::Hold, MIB, &b).await;
    assert_eq!(r.outcome, Outcome::Complete);
    assert_eq!(&r.wire[..], b"hello");
    assert_eq!(&r.decoded[..], b"hello");
    assert!(r.trailers.is_empty());
    assert_eq!(
        &r.captured[..],
        b"hello",
        "the capture holds the wire bytes"
    );
    assert!(
        peer.is_empty(),
        "a complete buffer sends nothing to the peer"
    );
    assert_eq!(&r.left[..], b"NEXT", "bytes after the body stay pending");
}

#[tokio::test]
async fn chunked_dechunked_wire_kept() {
    let b = budget();
    let body = b"5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nX-T: 1\r\nX-U: 2\r\n\r\n";
    let mut msg = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    msg.extend_from_slice(body);
    let (r, peer) = run_bytes(&msg, Side::Response, Purpose::Rules, MIB, &b).await;
    assert_eq!(r.outcome, Outcome::Complete);
    assert_eq!(&r.wire[..], &body[..], "the wire bytes are kept byte-exact");
    assert_eq!(&r.decoded[..], b"hello world");
    assert_eq!(&r.trailers[..], b"X-T: 1\r\nX-U: 2\r\n");
    assert_eq!(&r.captured[..], &body[..]);
    assert!(peer.is_empty());
}

#[tokio::test]
async fn until_close_buffered_to_eof() {
    let b = budget();
    let msg = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nall of it until the end";
    let (r, peer) = run_bytes(msg, Side::Response, Purpose::Hold, MIB, &b).await;
    assert_eq!(r.outcome, Outcome::Complete);
    assert_eq!(&r.wire[..], b"all of it until the end");
    assert_eq!(&r.decoded[..], b"all of it until the end");
    assert!(peer.is_empty());
}

#[tokio::test]
async fn chunked_over_cap_spills_unmodified() {
    let b = budget();
    let limit = 64 * KIB as u64;
    let (body, _) = chunked(200 * KIB, 8 * KIB);
    let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    let mut msg = head.clone();
    msg.extend_from_slice(&body);
    let (r, peer) = run_bytes(&msg, Side::Response, Purpose::Rules, limit, &b).await;
    assert_eq!(r.outcome, Outcome::Spilled { head_sent: true });
    assert_eq!(&peer[..head.len()], &head[..], "the head goes out first");
    assert_eq!(
        &peer[head.len()..],
        &body[..],
        "every wire byte, unmodified"
    );
    assert_eq!(
        &r.captured[..],
        &body[..],
        "the capture is the upstream bytes"
    );
    assert_eq!(r.captured_len, body.len() as u64);
    drop(r);
    assert_eq!(b.used(), 0, "the buffer's reservation is released");
}

#[tokio::test]
async fn spill_sends_no_byte_before_cap() {
    let b = budget();
    let limit = 64 * KIB as u64;
    let (body, _) = chunked(160 * KIB, 4 * KIB);
    let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    let (mut src_w, src_r) = tokio::io::duplex(512 * KIB);
    let (peer_w, mut peer_r) = tokio::io::duplex(512 * KIB);
    let task = tokio::spawn(run(
        src_r,
        peer_w,
        Side::Response,
        Purpose::Rules,
        limit,
        Arc::clone(&b),
    ));
    // Everything below the cap: head plus 48 KiB of the body.
    let first = 48 * KIB;
    src_w.write_all(&head).await.unwrap();
    src_w.write_all(&body[..first]).await.unwrap();
    src_w.flush().await.unwrap();
    let mut probe = [0u8; 1];
    let early = tokio::time::timeout(Duration::from_millis(300), peer_r.read(&mut probe)).await;
    assert!(early.is_err(), "no byte reaches the peer before the cap");
    // Past the cap: the rest goes out, head first.
    src_w.write_all(&body[first..]).await.unwrap();
    src_w.shutdown().await.unwrap();
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), peer_r.read_to_end(&mut got))
        .await
        .expect("the peer gets everything")
        .unwrap();
    let r = task.await.unwrap().expect("the buffer ran");
    assert_eq!(r.outcome, Outcome::Spilled { head_sent: true });
    let mut want = head.clone();
    want.extend_from_slice(&body);
    assert_eq!(got, want);
}

#[tokio::test]
async fn cl_over_cap_not_buffered() {
    let b = budget();
    let msg = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n";
    let (r, peer) = run_bytes(msg, Side::Response, Purpose::Hold, 99, &b).await;
    assert_eq!(r.outcome, Outcome::NotBuffered(SkipReason::TooLarge));
    assert!(r.captured.is_empty() && peer.is_empty(), "nothing is read");
}

#[tokio::test]
async fn budget_refused_not_buffered() {
    let b = Arc::new(Budget::new(1024));
    let body = vec![b'x'; 4096];
    let mut msg = b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 4096\r\n\r\n".to_vec();
    msg.extend_from_slice(&body);
    let (r, peer) = run_bytes(&msg, Side::Request, Purpose::Hold, MIB, &b).await;
    assert_eq!(r.outcome, Outcome::NotBuffered(SkipReason::Budget));
    assert!(r.captured.is_empty(), "no body byte is read");
    assert!(peer.is_empty());
    assert_eq!(b.used(), 0);
}

#[tokio::test]
async fn sse_never_buffered() {
    let b = budget();
    for ct in [
        "text/event-stream",
        "Text/Event-Stream; charset=utf-8",
        "multipart/x-mixed-replace; boundary=x",
    ] {
        let msg = format!("HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: 2\r\n\r\nhi");
        for purpose in [Purpose::Hold, Purpose::Rules] {
            let (r, peer) = run_bytes(msg.as_bytes(), Side::Response, purpose, MIB, &b).await;
            assert_eq!(
                r.outcome,
                Outcome::NotBuffered(SkipReason::Streaming),
                "{ct} {purpose:?}"
            );
            assert!(peer.is_empty() && r.captured.is_empty());
        }
    }
}

#[tokio::test]
async fn expect_continue_never_buffered() {
    let b = budget();
    let msg =
        b"POST / HTTP/1.1\r\nHost: a\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\nhello";
    let (r, _) = run_bytes(msg, Side::Request, Purpose::Hold, MIB, &b).await;
    assert_eq!(r.outcome, Outcome::NotBuffered(SkipReason::ExpectContinue));
    // A chunked request is never buffered in 0.2.
    let msg = b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
    let (r, _) = run_bytes(msg, Side::Request, Purpose::Hold, MIB, &b).await;
    assert_eq!(r.outcome, Outcome::NotBuffered(SkipReason::Streaming));
}

#[tokio::test]
async fn encoded_body_skipped_for_rules_only() {
    let b = budget();
    let msg = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\nhi";
    let (r, _) = run_bytes(msg, Side::Response, Purpose::Rules, MIB, &b).await;
    assert_eq!(r.outcome, Outcome::NotBuffered(SkipReason::Encoded));
    let (r, _) = run_bytes(msg, Side::Response, Purpose::Hold, MIB, &b).await;
    assert_eq!(r.outcome, Outcome::Complete, "a hold still buffers it");
    assert_eq!(&r.wire[..], b"hi");
    let identity = b"HTTP/1.1 200 OK\r\nContent-Encoding: identity\r\nContent-Length: 2\r\n\r\nhi";
    let (r, _) = run_bytes(identity, Side::Response, Purpose::Rules, MIB, &b).await;
    assert_eq!(r.outcome, Outcome::Complete);
}
