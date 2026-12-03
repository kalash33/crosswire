//! A dry run of the relay's rule stages on one whole message: the engine
//! behind the rule-test preview (`POST /api/v1/rules/test`, spec §5.2).
//!
//! [`Compiled::preview`] takes the bytes of one message (head and body as
//! framed on the wire) and runs what the relay runs on a live exchange, in
//! the same order and under the same limits:
//!
//! 1. the start-line and header rules ([`Compiled::apply_head`]);
//! 2. when a body rule may apply (a plain framing the original and the
//!    rewritten head agree on, no framing header touched), the relay's
//!    buffering exclusions: a chunked request, `Expect: 100-continue`, a
//!    streaming or encoded response, and a body over the hold limit are
//!    reported `skipped` exactly as the relay counts them;
//! 3. the body rules on the de-chunked body ([`Compiled::apply_body`]);
//! 4. the framing fix-ups: a `Content-Length` body gets
//!    [`content_length_fixup`], a chunked one is re-emitted as one chunk
//!    with its trailers ([`rechunk_single`]) and recorded as one whole-body
//!    replace attributed to the first rule that hit, as the relay records it
//!    (D5).
//!
//! It is pure: nothing is sent or recorded. The counters of the set it runs
//! on do move, so callers that must not disturb the live counters run it on
//! a freshly compiled copy.

use core::fmt;
use core::ops::Range;

use bytes::Bytes;
use crosswire_core::{Change, ChangeOp, Span};
use crosswire_h1::{BodyFraming, Parser, ParserConfig, Progress, RawMessage, ResponseContext};
use crosswire_model::ScopeState;

use crate::apply::{body_rules_apply, is_diffs_truncated, offset_changes, RuleReport};
use crate::compile::{Compiled, SkipReason};
use crate::fixup::{content_length_fixup, rechunk_single};
use crate::model::Side;

/// One message to run a set on.
#[derive(Clone, Copy, Debug)]
pub struct PreviewInput<'a> {
    /// The message as framed on the wire: head, then body bytes.
    pub message: &'a [u8],
    /// Request or response.
    pub side: Side,
    /// The scope verdict the rules see.
    pub scope: ScopeState,
    /// For a response, the method of the request it answers (it decides
    /// whether the response has a body); ignored for a request.
    pub request_method: &'a [u8],
    /// The body bytes are only a prefix of the real body (the caller cut
    /// them at its input cap): body rules are reported
    /// `skipped: too-large`, as the relay does past its hold limit, and the
    /// body is passed through as given.
    pub body_cut: bool,
    /// The relay's buffer limit (`intercept_hold.min(capture_cap)`); bodies
    /// over it are not rewritten, and it bounds the body output.
    pub hold_limit: usize,
}

/// What [`Compiled::preview`] produced.
#[derive(Clone, Debug)]
pub struct Preview {
    /// The message after every stage and fix-up: head, then body as framed.
    pub output: Vec<u8>,
    /// The changes, in application order; replaying them forward over the
    /// input's message bytes gives `output`. When the body stage's diff
    /// budget ran out the list holds a
    /// [`DIFFS_TRUNCATED`](crate::DIFFS_TRUNCATED) change and the later
    /// changes carry positions only (replay is then refused).
    pub changes: Vec<Change>,
    /// One report per rule that ran (head rules, then body rules), in
    /// order, including body rules skipped by a buffering exclusion.
    pub per_rule: Vec<RuleReport>,
}

/// Why a message could not be previewed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewError {
    /// The input does not start with a complete, parsable head.
    Head(String),
    /// The body does not match its framing (shorter than its
    /// `Content-Length`, a broken chunk).
    Body(String),
}

impl fmt::Display for PreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PreviewError::Head(m) => write!(f, "the head does not parse: {m}"),
            PreviewError::Body(m) => write!(f, "the body does not match its framing: {m}"),
        }
    }
}

impl std::error::Error for PreviewError {}

/// How a body would be buffered for a rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
    None,
    Length(u64),
    Chunked,
    UntilClose,
}

/// A body read out of the input.
struct ReadBody {
    /// The wire bytes of the body.
    wire: Range<usize>,
    /// The payload (de-chunked).
    decoded: Bytes,
    /// A chunked body's trailer field lines, without the final empty line.
    trailers: Range<usize>,
}

impl Compiled {
    /// Runs the set's stages on one whole message (see the module
    /// documentation). The master switch is honoured as the relay honours
    /// it: with it off, nothing runs and the output is the input.
    ///
    /// # Errors
    ///
    /// [`PreviewError`] when the input's head does not parse, or when a body
    /// rule needs the body and it does not match its framing.
    pub fn preview(
        &self,
        input: &PreviewInput<'_>,
        cfg: &ParserConfig,
    ) -> Result<Preview, PreviewError> {
        let ctx = (input.side == Side::Response)
            .then(|| ResponseContext::for_method(input.request_method));
        let mut parser = match ctx {
            Some(ctx) => Parser::response(cfg, ctx),
            None => Parser::request(cfg),
        };
        let step = parser
            .feed(input.message)
            .map_err(|e| PreviewError::Head(e.to_string()))?;
        let Progress::Head(head) = step.event else {
            return Err(PreviewError::Head(
                "the input does not hold a complete head".to_owned(),
            ));
        };
        let rest = &input.message[step.consumed..];

        let staged = self.apply_head(&head, input.side, input.scope, cfg, ctx);
        let mut changes = staged.changes;
        let mut per_rule = staged.per_rule;
        let shown = staged.message;
        let passthrough = |shown: &RawMessage, changes, per_rule| Preview {
            output: concat(shown.bytes(), rest),
            changes,
            per_rule,
        };

        // As the relay decides it: body rules need a plain framing that the
        // original and the rewritten head agree on.
        let body_rules = self.wants(input.side, input.scope).wants_body()
            && !staged.framing_touched
            && body_rules_apply(&head)
            && body_rules_apply(&shown);
        if !body_rules {
            return Ok(passthrough(&shown, changes, per_rule));
        }
        let framing = match plan(&head, input.side, input.hold_limit) {
            Ok(Framing::None) => return Ok(passthrough(&shown, changes, per_rule)),
            Ok(f) => f,
            Err(why) => {
                per_rule.extend(self.skip_body(input.side, input.scope, why));
                return Ok(passthrough(&shown, changes, per_rule));
            }
        };
        if input.body_cut {
            per_rule.extend(self.skip_body(input.side, input.scope, SkipReason::TooLarge));
            return Ok(passthrough(&shown, changes, per_rule));
        }
        let body = read_body(&mut parser, rest)?;
        if body.wire.len() > input.hold_limit {
            // A chunked or until-close body past the limit spills unmodified.
            per_rule.extend(self.skip_body(input.side, input.scope, SkipReason::TooLarge));
            return Ok(passthrough(&shown, changes, per_rule));
        }
        let wire = &rest[body.wire.clone()];
        let after = &rest[body.wire.end..];
        let out = self.apply_body(&body.decoded, input.side, input.scope, input.hold_limit);
        per_rule.extend(out.per_rule);
        if out.changes.is_empty() {
            return Ok(passthrough(&shown, changes, per_rule));
        }
        let head_len = shown.bytes().len();
        let (head_bytes, new_wire) = match framing {
            Framing::Chunked => {
                // Attributed to the first rule that hit, never the marker.
                let reason = out
                    .changes
                    .iter()
                    .find(|c| !is_diffs_truncated(c.reason()))
                    .map_or_else(|| out.changes[0].reason().clone(), |c| c.reason().clone());
                let new_wire = rechunk_single(&out.body, &rest[body.trailers.clone()]);
                changes.push(Change::new(
                    ChangeOp::Replace,
                    span(head_len..head_len + new_wire.len()),
                    Bytes::copy_from_slice(wire),
                    new_wire.clone(),
                    reason,
                ));
                (shown.bytes().clone(), new_wire)
            }
            Framing::Length(_) => {
                let whole = shown.clone().with_inline_body(out.body.clone());
                // A fix-up that does not re-parse discards the body rules'
                // result (fail-open), as on the relay.
                let Ok(fix) = content_length_fixup(&whole, cfg, ctx) else {
                    return Ok(passthrough(&shown, changes, per_rule));
                };
                changes.extend(offset_changes(out.changes, head_len));
                let head_bytes = match fix {
                    Some(fixed) => {
                        changes.extend(fixed.changes);
                        fixed.message.bytes().clone()
                    }
                    None => shown.bytes().clone(),
                };
                (head_bytes, out.body)
            }
            Framing::UntilClose | Framing::None => {
                changes.extend(offset_changes(out.changes, head_len));
                (shown.bytes().clone(), out.body)
            }
        };
        let mut output = Vec::with_capacity(head_bytes.len() + new_wire.len() + after.len());
        output.extend_from_slice(&head_bytes);
        output.extend_from_slice(&new_wire);
        output.extend_from_slice(after);
        Ok(Preview {
            output,
            changes,
            per_rule,
        })
    }
}

fn concat(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(a.len() + b.len());
    v.extend_from_slice(a);
    v.extend_from_slice(b);
    v
}

fn span(r: Range<usize>) -> Span {
    let to = |v: usize| u32::try_from(v).unwrap_or(u32::MAX);
    Span::new(to(r.start), to(r.end))
}

/// The relay's buffering decision for a rule (`crosswire-proxy`
/// `buffer::plan` with the `Rules` purpose): how the body would be read, or
/// why it is not.
fn plan(head: &RawMessage, side: Side, limit: usize) -> Result<Framing, SkipReason> {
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
            if encoded(head) {
                return Err(SkipReason::Encoded);
            }
        }
    }
    match framing {
        Framing::Length(n) if n > u64::try_from(limit).unwrap_or(u64::MAX) => {
            Err(SkipReason::TooLarge)
        }
        f => Ok(f),
    }
}

/// Reads the body after the head out of `rest` with the parser that read
/// the head: the wire range, the payload and the trailer lines.
fn read_body(parser: &mut Parser, rest: &[u8]) -> Result<ReadBody, PreviewError> {
    let bad = |e: crosswire_h1::ParseError| PreviewError::Body(e.to_string());
    let mut off = 0;
    let mut decoded = Vec::new();
    let mut trailers = 0..0;
    loop {
        let input = &rest[off..];
        let step = parser.feed(input).map_err(bad)?;
        let base = off;
        off += step.consumed;
        match step.event {
            Progress::BodyData { data, .. } => decoded.extend_from_slice(&input[data.range()]),
            Progress::Trailers(fields) => {
                // The field lines, without the final empty line.
                let consumed = &input[..step.consumed];
                let start = fields.first().map_or(0, |f| f.line().start() as usize);
                let tail = if consumed.ends_with(b"\r\n") {
                    2
                } else {
                    usize::from(consumed.ends_with(b"\n"))
                };
                trailers = base + start..base + consumed.len() - tail;
            }
            Progress::Done => break,
            _ if step.consumed == 0 => {
                // Nothing more to read: the input ends here, like a closed
                // connection. Only an until-close body completes so.
                parser.feed_eof().map_err(bad)?;
                break;
            }
            _ => {}
        }
    }
    Ok(ReadBody {
        wire: 0..off,
        decoded: Bytes::from(decoded),
        trailers,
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

fn has_token(head: &RawMessage, name: &str, token: &[u8]) -> bool {
    header(head, name).is_some_and(|v| {
        v.split(|&b| b == b',')
            .any(|t| trim(t).eq_ignore_ascii_case(token))
    })
}

fn streaming_type(head: &RawMessage) -> bool {
    header(head, "Content-Type").is_some_and(|v| {
        let media = trim(v.split(|&b| b == b';').next().unwrap_or_default());
        media.eq_ignore_ascii_case(b"text/event-stream")
            || media.eq_ignore_ascii_case(b"multipart/x-mixed-replace")
    })
}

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
