//! Applying a compiled set to one message (spec §3.1-§3.2).
//!
//! | Target | Matched against | Empty pattern | Empty result |
//! |---|---|---|---|
//! | start line | the start line without its terminator | inserts at every position (hit cap) | refused at validation |
//! | header | each field line without its terminator (an obs-fold line is one line); `^`/`$` anchor the line | **adds** the replacement as a new field line before the empty line | **removes** the whole line with its terminator |
//! | body | the whole (de-chunked) body | inserts at every position (hit cap) | the body becomes empty |
//!
//! Rules run once each, in list order; rule *k* sees the output of rule
//! *k-1* and never its own. Within a rule, matches are the non-overlapping,
//! left-to-right `find_iter` matches, all replaced. A rule whose result
//! breaks a limit or no longer parses is discarded for the message
//! (fail-open) and counted; the next rule sees the previous output.
//!
//! Head stages go through [`crosswire_h1::apply_edits`] and are re-parsed;
//! a head whose end moves (an edit that creates an early empty line) is
//! refused as well. Body stages splice the body directly: the spans they
//! record address the body, and [`offset_changes`] moves them past the head.

use core::ops::Range;

use bytes::{Bytes, BytesMut};
use crosswire_core::{Change, ChangeOp, ChangeReason, Span};
use crosswire_h1::{
    apply_edits, BodyFraming, Edit, ParserConfig, RawMessage, ResponseContext, StartLine,
};
use crosswire_model::ScopeState;
use ulid::Ulid;

use crate::compile::{Compiled, CompiledRule, SkipReason};
use crate::model::{Part, Side, Target};
use crate::template::Piece;

/// What one rule did to one message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleOutcome {
    /// The rule changed the message with `hits` replacements.
    Applied {
        /// Replacements made (identical replacements included).
        hits: u32,
    },
    /// The rule matched nothing, or every replacement equalled its match.
    NoMatch,
    /// The rule did not run (body rules only, decided by the relay).
    Skipped(SkipReason),
    /// The rule's output did not re-parse, or moved the end of the head; it
    /// was discarded.
    Failed(String),
    /// The rule passed the hit cap or the body output cap; it was discarded.
    Capped,
}

/// The outcome of one rule on one message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleReport {
    /// The rule's id.
    pub rule: Ulid,
    /// What it did.
    pub outcome: RuleOutcome,
}

/// The result of the head stage ([`Compiled::apply_head`]).
#[derive(Clone, Debug)]
pub struct StageOut {
    /// The message after every head rule (the input when none changed it).
    pub message: RawMessage,
    /// The changes, in application order; each rule's spans address its
    /// own output, so replaying them in order turns the input into
    /// `message`.
    pub changes: Vec<Change>,
    /// One report per rule that applies to this side and scope, in list
    /// order.
    pub per_rule: Vec<RuleReport>,
    /// An applied rule changed a `Content-Length`, `Transfer-Encoding` or
    /// `Connection` line, or the parsed body framing (spec §3.3): the relay
    /// closes the client (response) or does not reuse the upstream
    /// (request).
    pub framing_touched: bool,
}

/// The result of the body stage ([`Compiled::apply_body`]).
#[derive(Clone, Debug)]
pub struct BodyOut {
    /// The body after every body rule (the input when none changed it).
    pub body: Bytes,
    /// The changes, in application order, with spans into the body (byte 0
    /// is the first body byte); see [`offset_changes`]. Past the diff
    /// budget a [`DIFFS_TRUNCATED`] change appears once and the later
    /// changes carry no bytes.
    pub changes: Vec<Change>,
    /// One report per rule that applies to this side and scope, in list
    /// order.
    pub per_rule: Vec<RuleReport>,
}

/// The `custom` reason of the change that marks where a message's recorded
/// diffs stop (D8). The body stage leaves one where its diff budget runs
/// out; the recorder cuts the diffs there and keeps one marker last.
pub const DIFFS_TRUNCATED: &str = "diffs-truncated";

/// Position-only changes the body stage keeps after its diff budget ran
/// out: one more than the rule test lists (10,000), so it can still say
/// the list was cut. Later changes are dropped, so the change list stays
/// bounded however many rules hit.
pub const MAX_POSITION_ONLY_CHANGES: usize = 10_001;

/// Whether `reason` is the [`DIFFS_TRUNCATED`] marker.
pub fn is_diffs_truncated(reason: &ChangeReason) -> bool {
    matches!(reason, ChangeReason::Custom(c) if c == DIFFS_TRUNCATED)
}

/// The `before` plus `after` bytes the body stage may still copy into its
/// changes ([`RuleLimits::max_diff_bytes`](crate::RuleLimits::max_diff_bytes)).
/// Past it, one [`DIFFS_TRUNCATED`] change is left and the later changes keep
/// their op, span and reason but no bytes (at most
/// [`MAX_POSITION_ONLY_CHANGES`] of them), so no rule can hold more than the
/// budget in diff copies for one message, however many rules hit.
struct DiffBudget {
    left: usize,
    spent: bool,
    positions_left: usize,
}

impl DiffBudget {
    fn new(bytes: usize) -> Self {
        DiffBudget {
            left: bytes,
            spent: false,
            positions_left: MAX_POSITION_ONLY_CHANGES,
        }
    }

    /// Copies of `before` and `after` while the budget lasts; empty bytes
    /// (after pushing the marker once onto `changes`) from the first change
    /// that would pass it; `None` (drop the change) once
    /// [`MAX_POSITION_ONLY_CHANGES`] position-only changes were kept.
    fn copy(
        &mut self,
        before: &[u8],
        after: &[u8],
        changes: &mut Vec<Change>,
    ) -> Option<(Bytes, Bytes)> {
        if !self.spent {
            let need = before.len().saturating_add(after.len());
            if need <= self.left {
                self.left -= need;
                // Copies, not slices: a slice would keep the whole input
                // and output buffers alive for as long as the diff lives
                // (drafts, the recorder queue).
                return Some((
                    Bytes::copy_from_slice(before),
                    Bytes::copy_from_slice(after),
                ));
            }
            self.spent = true;
            changes.push(Change::new(
                ChangeOp::Replace,
                span(0..0),
                Bytes::new(),
                Bytes::new(),
                ChangeReason::Custom(DIFFS_TRUNCATED.into()),
            ));
        }
        if self.positions_left == 0 {
            return None;
        }
        self.positions_left -= 1;
        Some((Bytes::new(), Bytes::new()))
    }
}

/// Why a scan stopped early.
enum Over {
    /// More hits than the cap.
    Hits,
    /// The output would pass the size bound.
    Size,
}

/// One replacement: the matched range of the haystack and the range of its
/// expansion in the scan's arena.
struct Hit {
    at: Range<usize>,
    repl: Range<usize>,
}

/// The matches of `rule` on `hay`, expanded into `arena`. `len` is the
/// current size of the whole output (head or body) and `max_len` its bound;
/// `hits` counts every match, identical or not.
#[allow(clippy::too_many_arguments)]
fn scan(
    rule: &CompiledRule,
    hay: &[u8],
    max_hits: u32,
    hits: &mut u32,
    len: &mut usize,
    max_len: usize,
    out: &mut Vec<Hit>,
    arena: &mut Vec<u8>,
) -> Result<(), Over> {
    let pieces = rule.template().pieces();
    // A replacement is admitted (hit cap, size bound) before it is written:
    // a template may repeat a group thousands of times (`$0$0...` within
    // the 64 KiB replacement limit), so one expansion can be far larger
    // than the bound it would break.
    let mut admit = |at: &Range<usize>, added: usize| -> Result<(), Over> {
        if *hits >= max_hits {
            return Err(Over::Hits);
        }
        *hits += 1;
        *len = (*len - at.len()).saturating_add(added);
        if *len > max_len {
            return Err(Over::Size);
        }
        Ok(())
    };
    let mut record = |at: Range<usize>, arena: &mut Vec<u8>, start: usize| {
        if arena[start..] == hay[at.clone()] {
            arena.truncate(start);
        } else {
            out.push(Hit {
                at,
                repl: start..arena.len(),
            });
        }
    };
    match rule.template().max_group() {
        // Only literal bytes, or the whole match: no capture groups needed.
        None | Some(0) => {
            for m in rule.regex().find_iter(hay) {
                let added = pieces
                    .iter()
                    .map(|p| match p {
                        Piece::Literal(b) => b.len(),
                        Piece::Group(_) => m.len(),
                    })
                    .fold(0usize, usize::saturating_add);
                admit(&m.range(), added)?;
                let start = arena.len();
                for p in pieces {
                    match p {
                        Piece::Literal(b) => arena.extend_from_slice(b),
                        Piece::Group(_) => arena.extend_from_slice(m.as_bytes()),
                    }
                }
                record(m.range(), arena, start);
            }
        }
        Some(_) => {
            for caps in rule.regex().captures_iter(hay) {
                let at = caps.get(0).map_or(0..0, |m| m.range());
                admit(&at, rule.template().expanded_len(&caps))?;
                let start = arena.len();
                rule.template().expand(&caps, arena);
                record(at, arena, start);
            }
        }
    }
    Ok(())
}

/// Turns scanned hits on a line starting at `base` into head edits.
fn collect(base: usize, found: &mut Vec<Hit>, arena: &[u8], edits: &mut Vec<Edit>) {
    for h in found.drain(..) {
        edits.push(Edit {
            span: span(base + h.at.start..base + h.at.end),
            replacement: Bytes::copy_from_slice(&arena[h.repl]),
        });
    }
}

/// The range of the start line, without its terminator.
fn start_line_range(msg: &RawMessage) -> Range<usize> {
    let head = msg.bytes();
    let start = match msg.head().start() {
        StartLine::Request { method, .. } => method.start() as usize,
        StartLine::Response { version, .. } => version.start() as usize,
        _ => 0,
    };
    let start = start.min(head.len());
    let end = head[start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(head.len(), |i| start + i);
    let end = if end > start && head[end - 1] == b'\r' {
        end - 1
    } else {
        end
    };
    start..end
}

/// A line's range without its final terminator.
fn content(head: &[u8], line: Range<usize>) -> Range<usize> {
    let mut end = line.end;
    if end > line.start && head[end - 1] == b'\n' {
        end -= 1;
        if end > line.start && head[end - 1] == b'\r' {
            end -= 1;
        }
    }
    line.start..end
}

fn span(r: Range<usize>) -> Span {
    let to = |v: usize| u32::try_from(v).unwrap_or(u32::MAX);
    Span::new(to(r.start), to(r.end))
}

/// The framing header lines of a head: lowercased name and value bytes.
fn framing_fields(msg: &RawMessage) -> Vec<(Vec<u8>, Vec<u8>)> {
    let buf = msg.bytes();
    msg.head()
        .headers()
        .iter()
        .filter_map(|h| {
            let name = buf.get(h.name().range())?;
            let keep = name.iter().rposition(|&b| b != b' ' && b != b'\t');
            let name = name[..keep.map_or(0, |i| i + 1)].to_ascii_lowercase();
            matches!(
                &name[..],
                b"content-length" | b"transfer-encoding" | b"connection"
            )
            .then(|| (name, buf.get(h.value().range()).unwrap_or(&[]).to_vec()))
        })
        .collect()
}

fn touches_framing(before: &RawMessage, after: &RawMessage) -> bool {
    before.head().framing() != after.head().framing()
        || framing_fields(before) != framing_fields(after)
}

/// The change reason recorded for a rule.
fn reason(rule: &CompiledRule) -> ChangeReason {
    ChangeReason::MatchReplace {
        rule: rule.id().to_string(),
    }
}

/// The body target of a side.
fn body_target(side: Side) -> Target {
    match side {
        Side::Request => Target::RequestBody,
        Side::Response => Target::ResponseBody,
    }
}

impl Compiled {
    /// Runs the start-line and header rules for `side` and `scope` on `msg`,
    /// in list order (spec §3.2). `cfg` and `ctx` re-parse each rule's
    /// output as [`apply_edits`] documents (`ctx` is the request a response
    /// answers). An inline body on `msg` is carried through untouched.
    ///
    /// With the master switch off this returns `msg` unchanged and no
    /// reports.
    pub fn apply_head(
        &self,
        msg: &RawMessage,
        side: Side,
        scope: ScopeState,
        cfg: &ParserConfig,
        ctx: Option<ResponseContext>,
    ) -> StageOut {
        let mut out = StageOut {
            message: msg.clone(),
            changes: Vec::new(),
            per_rule: Vec::new(),
            framing_touched: false,
        };
        if !self.enabled() {
            return out;
        }
        let rules = self.rules().iter().filter(|r| {
            r.target().side() == Some(side) && r.target().is_head() && r.applies_to().matches(scope)
        });
        for rule in rules {
            let outcome = match self.head_rule(rule, &out.message, cfg, ctx) {
                Ok(None) => RuleOutcome::NoMatch,
                Ok(Some((edited, changes, hits))) => {
                    out.framing_touched |= touches_framing(&out.message, &edited);
                    out.message = edited;
                    out.changes.extend(changes);
                    rule.stats().record_applied(hits);
                    RuleOutcome::Applied { hits }
                }
                Err(outcome) => {
                    match &outcome {
                        RuleOutcome::Capped => rule.stats().record_capped(),
                        _ => rule.stats().record_failed(),
                    }
                    outcome
                }
            };
            out.per_rule.push(RuleReport {
                rule: rule.id(),
                outcome,
            });
        }
        out
    }

    /// One head rule on `msg`: `Ok(None)` for no change, the edited message
    /// with its changes and hit count, or the failed/capped outcome.
    #[allow(clippy::type_complexity)]
    fn head_rule(
        &self,
        rule: &CompiledRule,
        msg: &RawMessage,
        cfg: &ParserConfig,
        ctx: Option<ResponseContext>,
    ) -> Result<Option<(RawMessage, Vec<Change>, u32)>, RuleOutcome> {
        let head = msg.bytes();
        let max_hits = self.limits().max_hits;
        let max_len = cfg.limits().head_size as usize;
        let mut len = head.len();
        let mut hits = 0u32;
        let mut edits: Vec<Edit> = Vec::new();
        let mut found = Vec::new();
        let mut arena = Vec::new();
        let over = |o: Over| match o {
            Over::Hits => RuleOutcome::Capped,
            Over::Size => {
                RuleOutcome::Failed("the edited head is larger than the head limit".into())
            }
        };

        match rule.target().part() {
            Some(Part::FirstLine) => {
                let line = start_line_range(msg);
                scan(
                    rule,
                    &head[line.clone()],
                    max_hits,
                    &mut hits,
                    &mut len,
                    max_len,
                    &mut found,
                    &mut arena,
                )
                .map_err(over)?;
                collect(line.start, &mut found, &arena, &mut edits);
            }
            Some(Part::Header) if rule.regex().as_str().is_empty() => {
                // Burp semantics: an empty match expression adds the
                // replacement as a new field line.
                let mut line = Vec::new();
                for p in rule.template().pieces() {
                    if let Piece::Literal(b) = p {
                        line.extend_from_slice(b);
                    }
                }
                if line.is_empty() {
                    return Ok(None);
                }
                let crlf = head.ends_with(b"\r\n");
                line.extend_from_slice(if crlf { b"\r\n" } else { b"\n" });
                let at = head.len() - if crlf { 2 } else { 1 };
                if head.len() + line.len() > max_len {
                    return Err(over(Over::Size));
                }
                hits = 1;
                edits.push(Edit {
                    span: span(at..at),
                    replacement: Bytes::from(line),
                });
            }
            Some(Part::Header) => {
                for h in msg.head().headers() {
                    let whole_line = h.line().range();
                    let text = content(head, whole_line.clone());
                    let before_len = len;
                    let before_hits = hits;
                    scan(
                        rule,
                        &head[text.clone()],
                        max_hits,
                        &mut hits,
                        &mut len,
                        max_len,
                        &mut found,
                        &mut arena,
                    )
                    .map_err(over)?;
                    // The scan moved the head length by exactly the line
                    // content's change, so the content is now empty when
                    // the head shrank by its whole length.
                    let emptied = len + text.len() == before_len;
                    if hits > before_hits && emptied && !text.is_empty() {
                        // An empty result removes the whole line.
                        found.clear();
                        len -= whole_line.len() - text.len();
                        edits.push(Edit {
                            span: span(whole_line),
                            replacement: Bytes::new(),
                        });
                    } else {
                        collect(text.start, &mut found, &arena, &mut edits);
                    }
                }
            }
            _ => return Ok(None),
        }

        if edits.is_empty() {
            return Ok(None);
        }
        let removed: usize = edits.iter().map(|e| e.span.range().len()).sum();
        let added: usize = edits.iter().map(|e| e.replacement.len()).sum();
        let expected = head.len() + added - removed;
        let edited = apply_edits(msg, &edits, cfg, ctx, reason(rule))
            .map_err(|e| RuleOutcome::Failed(e.to_string()))?;
        if edited.message.bytes().len() != expected {
            return Err(RuleOutcome::Failed(
                "the edit moved the end of the head".to_owned(),
            ));
        }
        Ok(Some((edited.message, edited.changes, hits)))
    }

    /// Runs the body rules for `side` and `scope` on a whole, de-chunked
    /// body, in list order. `hold_limit` is the relay's buffer limit: the
    /// stage's output never passes `max(body.len(), hold_limit)` plus
    /// [`RuleLimits::body_growth`](crate::RuleLimits::body_growth); a rule
    /// that would is [`RuleOutcome::Capped`] and leaves its input.
    ///
    /// The changes' `before` and `after` bytes together stay within
    /// [`RuleLimits::max_diff_bytes`](crate::RuleLimits::max_diff_bytes):
    /// from the first change that would pass it, a [`DIFFS_TRUNCATED`]
    /// change is inserted and the later changes carry no bytes. The output
    /// body does not depend on the budget.
    ///
    /// Callers check [`body_rules_apply`](crate::body_rules_apply) on the
    /// head first.
    pub fn apply_body(
        &self,
        body: &Bytes,
        side: Side,
        scope: ScopeState,
        hold_limit: usize,
    ) -> BodyOut {
        let mut out = BodyOut {
            body: body.clone(),
            changes: Vec::new(),
            per_rule: Vec::new(),
        };
        if !self.enabled() {
            return out;
        }
        let max_len = body
            .len()
            .max(hold_limit)
            .saturating_add(self.limits().body_growth)
            .min(u32::MAX as usize);
        let target = body_target(side);
        let mut budget = DiffBudget::new(self.limits().max_diff_bytes);
        for rule in self
            .rules_for(&target)
            .filter(|r| r.applies_to().matches(scope))
        {
            let outcome = match self.body_rule(rule, &out.body, max_len, &mut budget) {
                Ok(None) => RuleOutcome::NoMatch,
                Ok(Some((new, changes, hits))) => {
                    out.body = new;
                    out.changes.extend(changes);
                    rule.stats().record_applied(hits);
                    RuleOutcome::Applied { hits }
                }
                Err(_) => {
                    rule.stats().record_capped();
                    RuleOutcome::Capped
                }
            };
            out.per_rule.push(RuleReport {
                rule: rule.id(),
                outcome,
            });
        }
        out
    }

    #[allow(clippy::type_complexity)]
    fn body_rule(
        &self,
        rule: &CompiledRule,
        body: &Bytes,
        max_len: usize,
        budget: &mut DiffBudget,
    ) -> Result<Option<(Bytes, Vec<Change>, u32)>, Over> {
        let mut hits = 0u32;
        let mut len = body.len();
        let mut found = Vec::new();
        let mut arena = Vec::new();
        scan(
            rule,
            body,
            self.limits().max_hits,
            &mut hits,
            &mut len,
            max_len,
            &mut found,
            &mut arena,
        )?;
        if found.is_empty() {
            return Ok(None);
        }
        let mut buf = BytesMut::with_capacity(len);
        let mut afters = Vec::with_capacity(found.len());
        let mut at = 0;
        for h in &found {
            buf.extend_from_slice(&body[at..h.at.start]);
            let start = buf.len();
            buf.extend_from_slice(&arena[h.repl.clone()]);
            afters.push(start..buf.len());
            at = h.at.end;
        }
        buf.extend_from_slice(&body[at..]);
        let new = buf.freeze();
        let why = reason(rule);
        let mut changes = Vec::with_capacity(found.len());
        for (h, after) in found.iter().zip(afters) {
            let op = match (h.at.is_empty(), after.is_empty()) {
                (true, _) => ChangeOp::Insert,
                (false, true) => ChangeOp::Delete,
                (false, false) => ChangeOp::Replace,
            };
            let Some((b, a)) = budget.copy(&body[h.at.clone()], &new[after.clone()], &mut changes)
            else {
                continue;
            };
            changes.push(Change::new(op, span(after), b, a, why.clone()));
        }
        Ok(Some((new, changes, hits)))
    }

    /// Records that the body rules for `side` and `scope` did not run on a
    /// message, and returns their reports (spec §3.4: too large, encoded,
    /// streaming, `Expect: 100-continue`, budget).
    pub fn skip_body(&self, side: Side, scope: ScopeState, why: SkipReason) -> Vec<RuleReport> {
        if !self.enabled() {
            return Vec::new();
        }
        self.rules_for(&body_target(side))
            .filter(|r| r.applies_to().matches(scope))
            .map(|r| {
                r.stats().record_skipped(why);
                RuleReport {
                    rule: r.id(),
                    outcome: RuleOutcome::Skipped(why),
                }
            })
            .collect()
    }
}

/// Moves body-relative changes past a head of `head_len` bytes, so they
/// address `head ++ body`.
pub fn offset_changes(changes: Vec<Change>, head_len: usize) -> Vec<Change> {
    changes
        .into_iter()
        .map(|c| {
            let r = c.span().range();
            Change::new(
                c.op(),
                span(r.start + head_len..r.end + head_len),
                c.before().clone(),
                c.after().clone(),
                c.reason().clone(),
            )
        })
        .collect()
}

/// Replays `changes` forward over `input`, in list order: at `span.start`,
/// the `before.len()` bytes (which must equal `before`) become `after`. This
/// turns the bytes the proxy received into the bytes it sent (format.md,
/// D1); for a response, the canonical bytes into what the browser received.
/// `None` when a change does not fit, or when the list holds a
/// [`DIFFS_TRUNCATED`] marker (the bytes are not all there).
pub fn replay_forward(input: &[u8], changes: &[Change]) -> Option<Vec<u8>> {
    if changes.iter().any(|c| is_diffs_truncated(c.reason())) {
        return None;
    }
    let mut buf = input.to_vec();
    for c in changes {
        splice(&mut buf, c.span().start() as usize, c.before(), c.after())?;
    }
    Some(buf)
}

/// Undoes `changes` over `output`, in reverse list order: at `span.start`,
/// `after` becomes `before`. For a request this turns the canonical bytes
/// (what went upstream) into what the browser sent. `None` when a change
/// does not fit, or when the list holds a [`DIFFS_TRUNCATED`] marker.
pub fn undo_reverse(output: &[u8], changes: &[Change]) -> Option<Vec<u8>> {
    if changes.iter().any(|c| is_diffs_truncated(c.reason())) {
        return None;
    }
    let mut buf = output.to_vec();
    for c in changes.iter().rev() {
        splice(&mut buf, c.span().start() as usize, c.after(), c.before())?;
    }
    Some(buf)
}

fn splice(buf: &mut Vec<u8>, at: usize, old: &[u8], new: &[u8]) -> Option<()> {
    let end = at.checked_add(old.len())?;
    if buf.get(at..end)? != old {
        return None;
    }
    buf.splice(at..end, new.iter().copied());
    Some(())
}

/// Whether body rules may run on a message with this head: a plain framing
/// with a body (spec §3.3-§3.4). A single `Content-Length` line, a chunked
/// body without `Content-Length`, or a response read until close. Never for
/// no body (`HEAD`, `204`, `304`, a request without a length), an upgrade,
/// conflicting framing (differing lengths, `Content-Length` with
/// `Transfer-Encoding`) or duplicate `Content-Length` lines, whose length
/// could not be fixed up consistently.
pub fn body_rules_apply(msg: &RawMessage) -> bool {
    let lengths = framing_fields(msg)
        .iter()
        .filter(|(n, _)| n == b"content-length")
        .count();
    match msg.head().framing() {
        BodyFraming::ContentLength(_) => lengths == 1,
        BodyFraming::Chunked => lengths == 0,
        BodyFraming::UntilClose => lengths == 0,
        _ => false,
    }
}
