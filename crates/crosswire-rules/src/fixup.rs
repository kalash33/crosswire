//! Framing fix-ups after a body rule (spec §3.3, D5).

use bytes::{Bytes, BytesMut};
use crosswire_core::ChangeReason;
use crosswire_h1::{
    apply_edits, content_length_edit, BodyEncoder, BodyFraming, EditError, Edited, ParserConfig,
    RawMessage, ResponseContext,
};

use crate::apply::body_rules_apply;

/// Makes a `Content-Length`-framed message's length match its inline body
/// (the body after the body rules), through
/// [`content_length_edit`] and [`apply_edits`]; the change is recorded with
/// reason `content-length`.
///
/// Call it only when a body rule changed the body: on an unchanged
/// message it would still normalise an odd but valid value (`+5`, `05`
/// is left alone) that the relay must forward as received.
///
/// Returns `Ok(None)` when there is nothing to do: the length already fits,
/// the message has no inline body, or it is not framed by exactly one
/// `Content-Length` line without `Transfer-Encoding` (chunked bodies are
/// re-emitted with [`rechunk_single`] instead; conflicting framing never
/// gets body rules, see [`body_rules_apply`]).
///
/// # Errors
///
/// The [`EditError`] of [`apply_edits`] if the fixed head does not re-parse.
pub fn content_length_fixup(
    msg: &RawMessage,
    cfg: &ParserConfig,
    ctx: Option<ResponseContext>,
) -> Result<Option<Edited>, EditError> {
    if !matches!(msg.head().framing(), BodyFraming::ContentLength(_)) || !body_rules_apply(msg) {
        return Ok(None);
    }
    let Some(edit) = content_length_edit(msg) else {
        return Ok(None);
    };
    apply_edits(msg, &[edit], cfg, ctx, ChangeReason::ContentLength).map(Some)
}

/// A rewritten chunked body as one chunk (via [`BodyEncoder`]), then the
/// last chunk, the original `trailers` byte for byte (field lines with
/// their terminators, as read) and the final empty line.
/// `Transfer-Encoding` stays as it was on the head. An empty body is just
/// the last chunk.
pub fn rechunk_single(body: &[u8], trailers: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(body.len() + trailers.len() + 24);
    BodyEncoder::chunked().chunk(body, None, &mut out);
    out.extend_from_slice(b"0\r\n");
    out.extend_from_slice(trailers);
    out.extend_from_slice(b"\r\n");
    out.freeze()
}
