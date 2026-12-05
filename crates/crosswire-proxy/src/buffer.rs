//! The relay's one body buffer, for either side of an exchange.
//!
//! A body is read into memory only when a hold (or, later, a body rule)
//! needs the whole of it before any byte goes on to the peer. It is read
//! under a limit (`intercept_hold.min(capture_cap)`), charged to the shared
//! in-flight [`Budget`] up front, for every framing that can be buffered:
//! `Content-Length` (reserved at its length), chunked (de-chunked while the
//! wire bytes are kept; reserved at twice the limit, for both copies) and
//! until-close (reserved at the limit). The capture receives the wire bytes
//! as they are read, as it does when a body streams, so a buffered body
//! keeps the same two-copy accounting as a request hold: the capture plus
//! the buffered copy.
//!
//! **Spill on cap.** No byte reaches the peer while a body buffers, so a
//! body that turns out larger than the limit (chunked or until-close) can
//! still go out unmodified: the head and every wire byte read so far are
//! written, the reservation is released, and the rest streams through the
//! pump ([`Pump::resume_body`]).
//!
//! **Never buffered** (a [`SkipReason`] instead): a `Content-Length` over
//! the limit, a request that expects `100-continue` (buffering it would
//! deadlock the client), a chunked request (0.2 streams it), a streaming
//! response (`text/event-stream`, `multipart/x-mixed-replace`), a
//! response with a non-identity `Content-Encoding` when the purpose is a
//! rule (a hold still buffers it), and a refused budget.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use crosswire_h1::{BodyFraming, Parser, RawMessage};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::capture::{Budget, CaptureBuf, Reservation};
use crate::pump::{Pump, PumpEnd, PumpFail};

/// Which message of the exchange a body belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The request, read from the client.
    Request,
    /// The response, read from the upstream.
    Response,
}

/// Why a body is buffered: the exclusions differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// A handler holds the message for an operator.
    Hold,
    /// A body rule may rewrite it (never an encoded body).
    Rules,
}

/// Why a body is not buffered; it streams as it would without a hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SkipReason {
    /// Its `Content-Length` is over the limit.
    TooLarge,
    /// The request expects `100-continue`.
    ExpectContinue,
    /// A chunked request, a streaming response, or no body framing to
    /// buffer by.
    Streaming,
    /// A non-identity `Content-Encoding`, for a rule.
    Encoded,
    /// The in-flight budget refused the buffer.
    Budget,
}

/// How a buffered body was framed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Framing {
    /// No body.
    None,
    /// A `Content-Length` of this many bytes.
    Length(u64),
    /// Chunked transfer coding.
    Chunked,
    /// Until the connection closes (responses only).
    UntilClose,
}

/// A whole body in memory, with its share of the budget (released when it
/// drops).
#[derive(Debug)]
pub(crate) struct BufferedBody {
    /// The body as framed on the wire, byte-exact.
    pub(crate) wire: Bytes,
    /// The payload: the de-chunked bytes for a chunked body, else `wire`.
    pub(crate) decoded: Bytes,
    /// A chunked body's trailer field lines (without the final empty line).
    pub(crate) trailers: Bytes,
    /// How it was framed.
    pub(crate) framing: Framing,
    /// Held for its `Drop`, which gives the bytes back to the budget.
    _reservation: Option<Reservation>,
}

impl BufferedBody {
    fn empty(framing: Framing) -> BufferedBody {
        BufferedBody {
            wire: Bytes::new(),
            decoded: Bytes::new(),
            trailers: Bytes::new(),
            framing,
            _reservation: None,
        }
    }

    /// The budget this body holds, in bytes.
    #[cfg(test)]
    fn reserved(&self) -> u64 {
        self._reservation.as_ref().map_or(0, Reservation::len)
    }
}

/// How [`buffer_body`] ended.
#[derive(Debug)]
pub(crate) enum BufferOutcome {
    /// The whole body is in memory; nothing reached the peer.
    Complete(BufferedBody),
    /// The body passed the limit: the head (when given; `head_sent`) and
    /// every wire byte were written to the peer unmodified, and the pump
    /// relayed the rest, ending as `end`.
    Spilled { head_sent: bool, end: PumpEnd },
    /// Nothing was read; the body streams.
    NotBuffered(SkipReason),
}

/// What [`buffer_body`] is asked for.
pub(crate) struct Want<'a> {
    pub(crate) side: Side,
    pub(crate) purpose: Purpose,
    /// The most wire bytes kept: `intercept_hold.min(capture_cap)`.
    pub(crate) limit: u64,
    pub(crate) budget: &'a Arc<Budget>,
    /// Bumped the moment the budget is reserved, before any body byte is
    /// read, so a reservation is counted even when the body later spills or
    /// the read fails (`Counters::rules_buffer_reservations` when a body
    /// rule may apply).
    pub(crate) count: Option<&'a AtomicU64>,
}

/// How `head`'s body would be buffered, or why it is not.
pub(crate) fn plan(
    head: &RawMessage,
    side: Side,
    purpose: Purpose,
    limit: u64,
) -> Result<Framing, SkipReason> {
    let framing = match resolved(head.head().framing()) {
        BodyFraming::None | BodyFraming::ContentLength(0) => return Ok(Framing::None),
        BodyFraming::ContentLength(n) => Framing::Length(*n),
        BodyFraming::Chunked if side == Side::Response => Framing::Chunked,
        BodyFraming::UntilClose if side == Side::Response => Framing::UntilClose,
        _ => return Err(SkipReason::Streaming),
    };
    match side {
        Side::Request => {
            if has_token(head, "Expect", b"100-continue") {
                return Err(SkipReason::ExpectContinue);
            }
        }
        Side::Response => {
            if streaming_type(head) {
                return Err(SkipReason::Streaming);
            }
            if purpose == Purpose::Rules && encoded(head) {
                return Err(SkipReason::Encoded);
            }
        }
    }
    match framing {
        Framing::Length(n) if n > limit => Err(SkipReason::TooLarge),
        f => Ok(f),
    }
}

/// Reads the body of `head` (just returned by `parser`) into memory, or
/// spills it to `to` when it passes the limit (writing `head` first when
/// given), or reports why it is not buffered without reading any of it.
///
/// Every wire byte read goes to `capture`. On an error the bytes read so far
/// are in `capture` and nothing went to `to`, unless the body had spilled.
#[allow(
    clippy::too_many_arguments,
    reason = "the pump, its parser and capture, and both ends"
)]
pub(crate) async fn buffer_body<R, W>(
    pump: &mut Pump,
    from: &mut R,
    parser: &mut Parser,
    capture: &mut CaptureBuf,
    head: &RawMessage,
    want: &Want<'_>,
    (to, spill_head): (&mut W, Option<&[u8]>),
) -> Result<BufferOutcome, PumpFail>
where
    R: AsyncRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
{
    let framing = match plan(head, want.side, want.purpose, want.limit) {
        Ok(f) => f,
        Err(reason) => return Ok(BufferOutcome::NotBuffered(reason)),
    };
    let (cap, charge) = match framing {
        Framing::None => return Ok(BufferOutcome::Complete(BufferedBody::empty(framing))),
        Framing::Length(n) => (n, n),
        Framing::Chunked => (want.limit, want.limit.saturating_mul(2)),
        Framing::UntilClose => (want.limit, want.limit),
    };
    let Some(reservation) = want.budget.try_reserve(charge) else {
        return Ok(BufferOutcome::NotBuffered(SkipReason::Budget));
    };
    if let Some(count) = want.count {
        count.fetch_add(1, Ordering::Relaxed);
    }
    let cap = usize::try_from(cap).unwrap_or(usize::MAX);
    let got = pump
        .collect(from, parser, capture, cap, framing == Framing::Chunked)
        .await?;
    if got.end.is_some() {
        let wire = Bytes::from(got.wire);
        let (decoded, trailers) = if framing == Framing::Chunked {
            let trailers = wire.slice(got.trailers);
            (Bytes::from(got.decoded), trailers)
        } else {
            (wire.clone(), Bytes::new())
        };
        return Ok(BufferOutcome::Complete(BufferedBody {
            wire,
            decoded,
            trailers,
            framing,
            _reservation: Some(reservation),
        }));
    }
    // Over the limit: nothing has reached the peer yet, so all of it goes
    // out unmodified, head first.
    drop(got.decoded);
    if let Some(h) = spill_head {
        pump.send(to, h).await?;
    }
    let end = pump
        .resume_body(from, parser, to, capture, (got.wire, Some(reservation)))
        .await?;
    Ok(BufferOutcome::Spilled {
        head_sent: spill_head.is_some(),
        end,
    })
}

fn resolved(f: &BodyFraming) -> &BodyFraming {
    match f {
        BodyFraming::Ambiguous { resolved, .. } => resolved,
        other => other,
    }
}

/// The trimmed value of the first `name` header.
fn header<'a>(head: &'a RawMessage, name: &str) -> Option<&'a [u8]> {
    let buf = head.bytes();
    head.head()
        .header(buf, name)
        .and_then(|s| buf.get(s.range()))
        .map(trim)
}

/// Whether the first `name` header lists `token` (comma-separated, any case).
pub(crate) fn has_token(head: &RawMessage, name: &str, token: &[u8]) -> bool {
    header(head, name).is_some_and(|v| {
        v.split(|&b| b == b',')
            .any(|t| trim(t).eq_ignore_ascii_case(token))
    })
}

/// A response media type that never ends on its own schedule.
fn streaming_type(head: &RawMessage) -> bool {
    header(head, "Content-Type").is_some_and(|v| {
        let media = trim(v.split(|&b| b == b';').next().unwrap_or_default());
        media.eq_ignore_ascii_case(b"text/event-stream")
            || media.eq_ignore_ascii_case(b"multipart/x-mixed-replace")
    })
}

/// A `Content-Encoding` other than `identity`.
fn encoded(head: &RawMessage) -> bool {
    header(head, "Content-Encoding").is_some_and(|v| {
        v.split(|&b| b == b',')
            .map(trim)
            .any(|t| !t.is_empty() && !t.eq_ignore_ascii_case(b"identity"))
    })
}

fn trim(b: &[u8]) -> &[u8] {
    let start = b
        .iter()
        .position(|&c| c != b' ' && c != b'\t')
        .unwrap_or(b.len());
    let end = b
        .iter()
        .rposition(|&c| c != b' ' && c != b'\t')
        .map_or(start, |i| i + 1);
    &b[start..end]
}

/// Drives the buffer over one message read from a stream, for the
/// integration tests (`tests/buffer.rs`). Not part of the proxy's API.
#[doc(hidden)]
pub mod test_support {
    use std::sync::Arc;

    use bytes::Bytes;
    use crosswire_h1::{Parser, ParserConfig, ResponseContext};
    use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

    use super::{buffer_body, BufferOutcome, Want};
    pub use super::{Purpose, Side, SkipReason};
    use crate::capture::{Budget, CaptureBuf};
    use crate::pump::Pump;

    /// How the run ended.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Outcome {
        /// The whole body was buffered.
        Complete,
        /// The body spilled to the peer.
        Spilled {
            /// The head was written by the spill.
            head_sent: bool,
        },
        /// The body was not buffered.
        NotBuffered(SkipReason),
    }

    /// What one run produced. Holds no budget.
    #[derive(Debug)]
    pub struct Run {
        /// How it ended.
        pub outcome: Outcome,
        /// The buffered wire bytes (empty unless complete).
        pub wire: Bytes,
        /// The buffered payload (empty unless complete).
        pub decoded: Bytes,
        /// The buffered trailer field lines.
        pub trailers: Bytes,
        /// The bytes the capture kept.
        pub captured: Bytes,
        /// The bytes the capture counted.
        pub captured_len: u64,
        /// The bytes read but left pending after the body.
        pub left: Bytes,
    }

    /// Reads one message head from `from`, then buffers its body with
    /// `limit` against `budget`, spilling (head first) to `to`; `to` is
    /// shut down at the end. A response answers a `GET`.
    ///
    /// # Errors
    /// The pump failure, as text.
    pub async fn run<R, W>(
        mut from: R,
        mut to: W,
        side: Side,
        purpose: Purpose,
        limit: u64,
        budget: Arc<Budget>,
    ) -> Result<Run, String>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let cfg = ParserConfig::default();
        let mut parser = match side {
            Side::Request => Parser::request(&cfg),
            Side::Response => Parser::response(&cfg, ResponseContext::for_method(b"GET")),
        };
        let mut pump = Pump::new(Bytes::new());
        let head = pump
            .head(&mut from, &mut parser)
            .await
            .map_err(|e| format!("{e:?}"))?
            .ok_or("no head")?;
        let mut capture = CaptureBuf::new(50 * 1024 * 1024, &budget);
        let want = Want {
            side,
            purpose,
            limit,
            budget: &budget,
            count: None,
        };
        let outcome = buffer_body(
            &mut pump,
            &mut from,
            &mut parser,
            &mut capture,
            &head,
            &want,
            (&mut to, Some(head.bytes().as_ref())),
        )
        .await
        .map_err(|e| format!("{e:?}"))?;
        let _ = to.shutdown().await;
        let captured = capture.finish();
        let mut run = Run {
            outcome: Outcome::Complete,
            wire: Bytes::new(),
            decoded: Bytes::new(),
            trailers: Bytes::new(),
            captured: Bytes::copy_from_slice(&captured.bytes),
            captured_len: captured.relay.len,
            left: Bytes::copy_from_slice(pump.pending()),
        };
        match outcome {
            BufferOutcome::Complete(body) => {
                run.wire = Bytes::copy_from_slice(&body.wire);
                run.decoded = Bytes::copy_from_slice(&body.decoded);
                run.trailers = Bytes::copy_from_slice(&body.trailers);
            }
            BufferOutcome::Spilled { head_sent, .. } => {
                run.outcome = Outcome::Spilled { head_sent };
            }
            BufferOutcome::NotBuffered(r) => run.outcome = Outcome::NotBuffered(r),
        }
        Ok(run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosswire_h1::{ParserConfig, Progress, ResponseContext};

    fn response(bytes: &[u8]) -> RawMessage {
        let mut p = Parser::response(
            &ParserConfig::default(),
            ResponseContext::for_method(b"GET"),
        );
        match p.feed(bytes).unwrap().event {
            Progress::Head(h) => h,
            other => panic!("{other:?}"),
        }
    }

    /// The reservation follows the framing: a `Content-Length` body is
    /// charged its length, a chunked one twice the limit (wire plus
    /// de-chunked copy); and it is released with the body.
    #[tokio::test]
    async fn reservation_matches_framing_and_is_released() {
        let budget = Arc::new(Budget::new(1 << 20));
        let want = Want {
            side: Side::Response,
            purpose: Purpose::Hold,
            limit: 1000,
            budget: &budget,
            count: None,
        };
        for (msg, charged) in [
            (&b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc"[..], 3),
            (
                &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n"[..],
                2000,
            ),
        ] {
            let head = response(msg);
            let mut parser = Parser::response(
                &ParserConfig::default(),
                ResponseContext::for_method(b"GET"),
            );
            let mut pump = Pump::new(Bytes::copy_from_slice(msg));
            let mut src = tokio::io::empty();
            assert!(pump.head(&mut src, &mut parser).await.unwrap().is_some());
            let mut cap = CaptureBuf::new(1 << 20, &budget);
            let mut sink = tokio::io::sink();
            let out = buffer_body(
                &mut pump,
                &mut src,
                &mut parser,
                &mut cap,
                &head,
                &want,
                (&mut sink, None),
            )
            .await
            .unwrap();
            let BufferOutcome::Complete(body) = out else {
                panic!("complete: {out:?}");
            };
            assert_eq!(&body.decoded[..], b"abc");
            assert_eq!(body.reserved(), charged);
            drop(cap);
            assert_eq!(budget.used(), charged);
            drop(body);
            assert_eq!(budget.used(), 0);
        }
    }
}
