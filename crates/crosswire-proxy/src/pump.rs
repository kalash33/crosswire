//! Moves one message from one connection to another through an h1 parser,
//! forwarding exactly the bytes the parser consumed.

use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes, BytesMut};
use crosswire_h1::{ParseError, Parser, Progress, RawMessage};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::capture::{CaptureBuf, Reservation};
use crate::Decision;

/// Size of one read: the most bytes read ahead of the parser.
pub(crate) const READ_BUF: usize = 64 * 1024;
/// `head_seen` capacity kept between heads; a larger buffer (left by a
/// large head) is freed so an idle keep-alive connection does not hold it.
const HEAD_SEEN_KEEP: usize = 16 * 1024;

/// How a body pump ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PumpEnd {
    /// The message is complete; bytes after it stay pending (pipelining).
    Done,
    /// The source closed, which completed an until-close body.
    Eof,
    /// The handler dropped the message.
    Dropped,
}

/// Which clock ran out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Clock {
    /// Nothing moved for the idle limit.
    Idle,
    /// The exchange's total deadline passed.
    Total,
}

/// Why a pump stopped before the message was complete.
#[derive(Debug)]
pub(crate) enum PumpFail {
    /// The source's bytes do not parse. For a body, every byte consumed
    /// before the error was forwarded; for a head, the bytes consumed are
    /// in [`Pump::head_seen`]. The rest is still pending.
    Parse(ParseError),
    /// The source closed mid-message; the parser's verdict on that.
    Eof(ParseError),
    /// Reading the source failed.
    Read(std::io::Error),
    /// Writing the destination failed.
    Write(std::io::Error),
    /// A clock ran out.
    Timeout(Clock),
}

/// What an idle connection holds before the next message is sent on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Probe {
    /// Nothing to read: the connection can carry the next exchange.
    Idle,
    /// The peer closed it (or it failed).
    Closed,
    /// Bytes nobody asked for: they belong to no exchange.
    Stray,
}

/// When the next read or write must finish, and which clock that is.
type Limit = Option<(Instant, Clock)>;

/// One direction of a connection: unconsumed bytes waiting to be
/// re-presented to the parser, and when the first byte of a read arrived.
///
/// Bounded buffering: a read happens only when the parser asks for more
/// (`NeedMore`), and the consumed bytes are written to the destination,
/// with the write awaited, before that read. At most [`READ_BUF`] bytes
/// plus one incomplete body token are held.
///
/// Every read and write is bounded by the per-operation `idle` limit and
/// the `deadline`, when set ([`Pump::set_limits`]).
pub(crate) struct Pump {
    pending: BytesMut,
    /// The read buffer, [`READ_BUF`] bytes once the pump first reads
    /// (empty before, so a connection that never reads costs nothing).
    scratch: Box<[u8]>,
    first_byte: Option<Instant>,
    /// The bytes the parser consumed for the current head (at most the
    /// head size limit): forwarded as-is when the head does not parse.
    head_seen: BytesMut,
    idle: Option<Duration>,
    deadline: Option<Instant>,
}

impl Pump {
    /// A pump whose first bytes are `initial` (already read elsewhere).
    pub(crate) fn new(initial: Bytes) -> Pump {
        Pump {
            pending: BytesMut::from(&initial[..]),
            scratch: Box::default(),
            first_byte: None,
            head_seen: BytesMut::new(),
            idle: None,
            deadline: None,
        }
    }

    /// Bytes read but not yet consumed by the parser.
    pub(crate) fn pending(&self) -> &[u8] {
        &self.pending
    }

    /// Takes the pending bytes (to forward them raw).
    pub(crate) fn take_pending(&mut self) -> Bytes {
        self.pending.split().freeze()
    }

    /// The bytes consumed for the last head read, parsed or not.
    pub(crate) fn head_seen(&self) -> &[u8] {
        &self.head_seen
    }

    /// Bounds each later read and write: at most `idle` per operation and
    /// nothing past `deadline` (`None` = no bound).
    pub(crate) fn set_limits(&mut self, idle: Option<Duration>, deadline: Option<Instant>) {
        self.idle = idle;
        self.deadline = deadline;
    }

    /// Starts timing: [`first_byte`](Pump::first_byte) becomes the time
    /// of the next read, or now when bytes are already pending.
    pub(crate) fn arm(&mut self) {
        self.first_byte = (!self.pending.is_empty()).then(Instant::now);
    }

    /// When the first byte since [`arm`](Pump::arm) arrived.
    pub(crate) fn first_byte(&self) -> Option<Instant> {
        self.first_byte
    }

    /// The read buffer, allocated on first use.
    fn scratch(&mut self) -> &mut [u8] {
        if self.scratch.is_empty() {
            self.scratch = vec![0u8; READ_BUF].into_boxed_slice();
        }
        &mut self.scratch
    }

    fn limit(&self) -> Limit {
        let idle = self.idle.map(|d| (Instant::now() + d, Clock::Idle));
        let total = self.deadline.map(|d| (d, Clock::Total));
        match (idle, total) {
            (Some(i), Some(t)) => Some(if t.0 <= i.0 { t } else { i }),
            (i, t) => i.or(t),
        }
    }

    /// Checks, without waiting, whether `from` has bytes or a close
    /// pending between messages. Bytes it reads are discarded: they must
    /// not be parsed as the next message.
    pub(crate) async fn probe<R>(&mut self, from: &mut R) -> Probe
    where
        R: AsyncRead + Unpin + ?Sized,
    {
        if !self.pending.is_empty() {
            return Probe::Stray;
        }
        let mut rb = ReadBuf::new(self.scratch());
        std::future::poll_fn(|cx| {
            Poll::Ready(match Pin::new(&mut *from).poll_read(cx, &mut rb) {
                Poll::Pending => Probe::Idle,
                Poll::Ready(Ok(())) if rb.filled().is_empty() => Probe::Closed,
                Poll::Ready(Ok(())) => Probe::Stray,
                Poll::Ready(Err(_)) => Probe::Closed,
            })
        })
        .await
    }

    /// Reads once; returns the byte count (0 at EOF).
    async fn fill<R>(&mut self, from: &mut R) -> Result<usize, PumpFail>
    where
        R: AsyncRead + Unpin + ?Sized,
    {
        let limit = self.limit();
        let read = from.read(self.scratch());
        let n = match limit {
            None => read.await,
            Some((until, clock)) => tokio::time::timeout_at(until.into(), read)
                .await
                .map_err(|_| PumpFail::Timeout(clock))?,
        }
        .map_err(PumpFail::Read)?;
        if n > 0 {
            self.first_byte.get_or_insert_with(Instant::now);
            self.pending.extend_from_slice(&self.scratch[..n]);
        }
        Ok(n)
    }

    /// Writes `bytes` to `to` under this pump's limits.
    pub(crate) async fn send<W>(&self, to: &mut W, bytes: &[u8]) -> Result<(), PumpFail>
    where
        W: AsyncWrite + Unpin + ?Sized,
    {
        write_limited(to, bytes, self.limit()).await
    }

    /// Reads one message head. The parser buffers head bytes, so nothing
    /// is forwarded: the caller writes the head (possibly rewritten).
    /// `None` when `from` closes cleanly before a message starts.
    pub(crate) async fn head<R>(
        &mut self,
        from: &mut R,
        parser: &mut Parser,
    ) -> Result<Option<RawMessage>, PumpFail>
    where
        R: AsyncRead + Unpin + ?Sized,
    {
        if self.head_seen.capacity() > HEAD_SEEN_KEEP {
            self.head_seen = BytesMut::new();
        } else {
            self.head_seen.clear();
        }
        loop {
            if !self.pending.is_empty() {
                let step = parser.feed(&self.pending).map_err(PumpFail::Parse)?;
                self.head_seen
                    .extend_from_slice(&self.pending[..step.consumed]);
                self.pending.advance(step.consumed);
                match step.event {
                    Progress::Head(msg) => return Ok(Some(msg)),
                    Progress::NeedMore => {}
                    // A parser between messages only reports a head or
                    // asks for more; anything else is a broken message.
                    _ => return Err(PumpFail::Parse(ParseError::NoTerminator)),
                }
            }
            if self.fill(from).await? == 0 {
                return if parser.is_idle() && self.pending.is_empty() {
                    Ok(None)
                } else {
                    Err(PumpFail::Eof(ParseError::UnexpectedEof))
                };
            }
        }
    }

    /// Relays the body of the message whose head `parser` just returned:
    /// feeds pending bytes, writes exactly the consumed bytes to `to` (and
    /// `capture`) before reading more, re-presents what was not consumed,
    /// and calls `on_data` with each piece of decoded data.
    ///
    /// On a parse error the bytes consumed before it are forwarded first;
    /// the unparsable rest stays pending.
    pub(crate) async fn body<R, W>(
        &mut self,
        from: &mut R,
        parser: &mut Parser,
        to: &mut W,
        capture: &mut CaptureBuf,
        mut on_data: impl FnMut(&[u8]) -> Decision,
    ) -> Result<PumpEnd, PumpFail>
    where
        R: AsyncRead + Unpin + ?Sized,
        W: AsyncWrite + Unpin + ?Sized,
    {
        loop {
            let mut off = 0;
            let mut done = false;
            let mut failed = None;
            loop {
                let input = &self.pending[off..];
                let step = match parser.feed(input) {
                    Ok(step) => step,
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                };
                if let Progress::BodyData { data, .. } = &step.event {
                    if on_data(&input[data.range()]) == Decision::Drop {
                        return Ok(PumpEnd::Dropped);
                    }
                }
                off += step.consumed;
                match step.event {
                    Progress::Done => {
                        done = true;
                        break;
                    }
                    Progress::NeedMore => break,
                    _ => {}
                }
            }
            if off > 0 {
                // Cancel-safe: each partial write is consumed (and
                // captured) before the next await, so a future dropped
                // mid-write never leaves bytes that are already on the
                // wire in `pending`.
                let limit = self.limit();
                while off > 0 {
                    let n = write_some(to, &self.pending[..off], limit).await?;
                    capture.push(&self.pending[..n]);
                    self.pending.advance(n);
                    off -= n;
                }
                flush_limited(to, limit).await?;
            }
            if let Some(e) = failed {
                return Err(PumpFail::Parse(e));
            }
            if done {
                return Ok(PumpEnd::Done);
            }
            if self.fill(from).await? == 0 {
                return match parser.feed_eof() {
                    Ok(_) => Ok(PumpEnd::Eof),
                    Err(e) => Err(PumpFail::Eof(e)),
                };
            }
        }
    }

    /// Reads the body of the message whose head `parser` just returned into
    /// memory instead of forwarding it: the wire bytes (also pushed to
    /// `capture`), the decoded bytes when `keep_decoded`, and where the
    /// trailer fields sit in the wire bytes.
    ///
    /// At most `cap` wire bytes are consumed: when the body needs more, it
    /// stops with [`Collected::over_cap`] set and the parser where it was, so
    /// [`resume_body`](Pump::resume_body) can relay the rest. Bytes after a
    /// complete body stay pending. Buffers grow with the data, never past
    /// `cap`.
    pub(crate) async fn collect<R>(
        &mut self,
        from: &mut R,
        parser: &mut Parser,
        capture: &mut CaptureBuf,
        cap: usize,
        keep_decoded: bool,
    ) -> Result<Collected, PumpFail>
    where
        R: AsyncRead + Unpin + ?Sized,
    {
        let mut out = Collected {
            wire: Vec::new(),
            decoded: Vec::new(),
            trailers: 0..0,
            end: None,
        };
        loop {
            let mut off = 0;
            let mut failed = None;
            loop {
                let room = cap - out.wire.len();
                let end = self.pending.len().min(off + room);
                let truncated = end < self.pending.len();
                let input = &self.pending[off..end];
                let step = match parser.feed(input) {
                    Ok(step) => step,
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                };
                let base = out.wire.len();
                let consumed = &input[..step.consumed];
                grow_within(&mut out.wire, consumed.len(), cap);
                out.wire.extend_from_slice(consumed);
                capture.push(consumed);
                off += step.consumed;
                match step.event {
                    Progress::BodyData { data, .. } if keep_decoded => {
                        let data = &input[data.range()];
                        grow_within(&mut out.decoded, data.len(), cap);
                        out.decoded.extend_from_slice(data);
                    }
                    Progress::Trailers(fields) => {
                        // The field lines, without the final empty line.
                        let start = fields.first().map_or(0, |f| f.line().start() as usize);
                        let tail = if consumed.ends_with(b"\r\n") {
                            2
                        } else {
                            usize::from(consumed.ends_with(b"\n"))
                        };
                        out.trailers = base + start..base + consumed.len() - tail;
                    }
                    Progress::Done => {
                        out.end = Some(PumpEnd::Done);
                        break;
                    }
                    Progress::NeedMore => {
                        // More is needed, but only past the cap.
                        if truncated {
                            out.end = None;
                            self.pending.advance(off);
                            return Ok(out);
                        }
                        break;
                    }
                    _ => {}
                }
            }
            self.pending.advance(off);
            if let Some(e) = failed {
                return Err(PumpFail::Parse(e));
            }
            if out.end.is_some() {
                return Ok(out);
            }
            if self.fill(from).await? == 0 {
                return match parser.feed_eof() {
                    Ok(_) => {
                        out.end = Some(PumpEnd::Eof);
                        Ok(out)
                    }
                    Err(e) => Err(PumpFail::Eof(e)),
                };
            }
        }
    }

    /// Relays the rest of a body after [`collect`](Pump::collect) stopped at
    /// its cap: writes `ahead` (the wire bytes the parser already consumed,
    /// already in `capture`) to `to`, frees them and their `reservation`,
    /// then continues as [`body`](Pump::body) from where the parser stopped.
    pub(crate) async fn resume_body<R, W>(
        &mut self,
        from: &mut R,
        parser: &mut Parser,
        to: &mut W,
        capture: &mut CaptureBuf,
        (ahead, reservation): (Vec<u8>, Option<Reservation>),
    ) -> Result<PumpEnd, PumpFail>
    where
        R: AsyncRead + Unpin + ?Sized,
        W: AsyncWrite + Unpin + ?Sized,
    {
        if !ahead.is_empty() {
            write_limited(to, &ahead, self.limit()).await?;
        }
        drop(ahead);
        drop(reservation);
        self.body(from, parser, to, capture, |_| Decision::Forward)
            .await
    }

    /// Resolves when `from` closes or fails, reading what it sends meanwhile
    /// into the pending bytes, which stay for the parser. Once `max` bytes
    /// are pending it stops reading and never resolves, so a peer that keeps
    /// sending is held back by TCP rather than by memory. No time limit
    /// applies. Cancel-safe: drop it to stop watching.
    pub(crate) async fn watch_close<R>(&mut self, from: &mut R, max: usize)
    where
        R: AsyncRead + Unpin + ?Sized,
    {
        loop {
            let room = max.saturating_sub(self.pending.len()).min(READ_BUF);
            if room == 0 {
                return std::future::pending().await;
            }
            match from.read(&mut self.scratch()[..room]).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    self.first_byte.get_or_insert_with(Instant::now);
                    self.pending.extend_from_slice(&self.scratch[..n]);
                }
            }
        }
    }
}

/// A body read into memory by [`Pump::collect`].
pub(crate) struct Collected {
    /// The body as framed on the wire.
    pub(crate) wire: Vec<u8>,
    /// The payload (de-chunked), when asked for.
    pub(crate) decoded: Vec<u8>,
    /// The trailer field lines within `wire` (empty when none).
    pub(crate) trailers: std::ops::Range<usize>,
    /// How the body ended; `None` when it did not fit under the cap.
    pub(crate) end: Option<PumpEnd>,
}

/// Makes room in `v` for `more` bytes, doubling (from 4 KiB) but never past
/// `cap`, so the buffer stays within what was reserved for it.
fn grow_within(v: &mut Vec<u8>, more: usize, cap: usize) {
    let need = v.len() + more;
    if v.capacity() >= need {
        return;
    }
    let target = v
        .capacity()
        .saturating_mul(2)
        .max(4 * 1024)
        .max(need)
        .min(cap.max(need));
    v.reserve_exact(target - v.len());
}

/// Writes and flushes `bytes`, failing with [`PumpFail::Timeout`] when
/// `limit` passes first.
async fn write_limited<W>(to: &mut W, bytes: &[u8], limit: Limit) -> Result<(), PumpFail>
where
    W: AsyncWrite + Unpin + ?Sized,
{
    let write = async {
        to.write_all(bytes).await?;
        to.flush().await
    };
    match limit {
        None => write.await,
        Some((until, clock)) => tokio::time::timeout_at(until.into(), write)
            .await
            .map_err(|_| PumpFail::Timeout(clock))?,
    }
    .map_err(PumpFail::Write)
}

/// One `write` (whatever part of `bytes` the writer takes) under `limit`.
async fn write_some<W>(to: &mut W, bytes: &[u8], limit: Limit) -> Result<usize, PumpFail>
where
    W: AsyncWrite + Unpin + ?Sized,
{
    let n = match limit {
        None => to.write(bytes).await,
        Some((until, clock)) => tokio::time::timeout_at(until.into(), to.write(bytes))
            .await
            .map_err(|_| PumpFail::Timeout(clock))?,
    }
    .map_err(PumpFail::Write)?;
    if n == 0 {
        return Err(PumpFail::Write(std::io::ErrorKind::WriteZero.into()));
    }
    Ok(n)
}

async fn flush_limited<W>(to: &mut W, limit: Limit) -> Result<(), PumpFail>
where
    W: AsyncWrite + Unpin + ?Sized,
{
    match limit {
        None => to.flush().await,
        Some((until, clock)) => tokio::time::timeout_at(until.into(), to.flush())
            .await
            .map_err(|_| PumpFail::Timeout(clock))?,
    }
    .map_err(PumpFail::Write)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review focus: a slow reader holds back at most one read of the
    /// other side, never the whole body.
    #[tokio::test]
    async fn read_buffer_is_64_kib_and_allocated_on_first_read() {
        assert_eq!(READ_BUF, 64 * 1024);
        let mut pump = Pump::new(Bytes::new());
        assert!(pump.scratch.is_empty(), "no read buffer before a read");
        let cfg = crosswire_h1::ParserConfig::default();
        let mut parser = Parser::request(&cfg);
        let mut src: &[u8] = b"GET / HTTP/1.1\r\n\r\n";
        assert!(pump.head(&mut src, &mut parser).await.unwrap().is_some());
        assert_eq!(pump.scratch.len(), 64 * 1024);
    }

    #[tokio::test]
    async fn head_seen_is_freed_after_a_large_head() {
        let cfg = crosswire_h1::ParserConfig::default();
        let mut parser = Parser::request(&cfg);
        let line = format!("X: {}\r\n", "a".repeat(1000));
        let big = format!("GET / HTTP/1.1\r\n{}\r\n", line.repeat(24));
        let mut pump = Pump::new(Bytes::from(big));
        let mut src = tokio::io::empty();
        assert!(pump.head(&mut src, &mut parser).await.unwrap().is_some());
        assert!(pump.head_seen.capacity() > HEAD_SEEN_KEEP);
        // The next head starts from a fresh buffer; the connection then
        // closes (no bytes), which is a clean end between messages.
        parser.reset();
        assert!(pump.head(&mut src, &mut parser).await.unwrap().is_none());
        assert!(pump.head_seen.capacity() <= HEAD_SEEN_KEEP);
    }

    /// Takes `room` bytes, then never accepts more (`Pending`).
    struct Stall {
        room: usize,
        taken: Vec<u8>,
    }

    impl AsyncWrite for Stall {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.room == 0 {
                return Poll::Pending;
            }
            let n = buf.len().min(self.room);
            self.room -= n;
            self.taken.extend_from_slice(&buf[..n]);
            Poll::Ready(Ok(n))
        }
        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// A body future dropped mid-write leaves pending exactly the bytes
    /// not yet written, and the capture holds exactly the ones that were.
    #[tokio::test]
    async fn dropped_body_write_leaves_only_the_unwritten_bytes_pending() {
        let cfg = crosswire_h1::ParserConfig::default();
        let mut parser = Parser::request(&cfg);
        let mut pump = Pump::new(Bytes::from_static(
            b"POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\n0123456789",
        ));
        let mut src = tokio::io::empty();
        assert!(pump.head(&mut src, &mut parser).await.unwrap().is_some());
        let budget = std::sync::Arc::new(crate::capture::Budget::new(1 << 20));
        let mut cap = CaptureBuf::new(1 << 20, &budget);
        let mut to = Stall {
            room: 4,
            taken: Vec::new(),
        };
        let body = pump.body(&mut src, &mut parser, &mut to, &mut cap, |_| {
            Decision::Forward
        });
        assert!(tokio::time::timeout(Duration::from_millis(50), body)
            .await
            .is_err());
        assert_eq!(to.taken, b"0123");
        assert_eq!(pump.pending(), b"456789");
        let r = cap.finish();
        assert_eq!(&r.bytes[..], b"0123");
        assert_eq!(r.relay.len, 4);
    }

    #[test]
    fn the_earlier_clock_wins() {
        let mut p = Pump::new(Bytes::new());
        assert!(p.limit().is_none());
        let soon = Instant::now() + Duration::from_millis(10);
        p.set_limits(Some(Duration::from_secs(60)), Some(soon));
        assert_eq!(p.limit(), Some((soon, Clock::Total)));
        p.set_limits(
            Some(Duration::from_millis(1)),
            Some(Instant::now() + Duration::from_secs(60)),
        );
        assert_eq!(p.limit().map(|l| l.1), Some(Clock::Idle));
    }
}
