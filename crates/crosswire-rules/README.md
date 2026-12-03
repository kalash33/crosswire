# crosswire-rules

Match-and-replace rules for the proxy: ordered, scoped, individually
switchable rules that rewrite request and response start lines, header lines
and bodies. Part of
[Crosswire](https://github.com/kalash33/crosswire/blob/main/README.md), an
open-source Rust web security testing platform.

The crate is pure: no I/O and no async runtime. It depends on
`crosswire-core`, `crosswire-h1` and `crosswire-model` (for `ScopeState`),
plus `regex`, `ulid`, `serde`, `serde_json` and `bytes`, all already in the
workspace graph.

## Model

A [`RuleSet`] is a master switch plus an ordered list of [`Rule`]s. Order is
priority: rule *k* sees the output of rule *k-1*, and no rule runs on its own
output.

| Field | Meaning |
|---|---|
| `id` | ULID, stable across edits; recorded as the `match-replace` change reason |
| `name` | display only, at most 128 bytes |
| `enabled` | per-rule switch |
| `target` | `request-first-line`, `request-header`, `request-body`, `response-first-line`, `response-header`, `response-body` |
| `match` | `literal` (exact UTF-8 bytes, optional ASCII case folding) or `regex` (`regex::bytes`, Unicode on, optional `i`) |
| `replace` | a template, see below |
| `applies_to` | `in-scope` (default: scope `In` or `Empty`) or `all` |
| `comment` | at most 1 KiB |

## Document

`parse_document` and `document_to_string` read and write the v1 JSON document
(`format.md`, "Match-and-replace rules document"). Unknown fields are ignored;
a rule with an unknown `target` or `match.type` loads disabled and keeps its
codes; a `version` other than 1 is refused before anything else is read.

## Replacement template

| Text | Meaning |
|---|---|
| `$$` | a literal `$` |
| `$N`, `$NN` | capture group *N* (two digits at most) |
| `${N}` | capture group *N*, 0 to 99 |
| `${ident}` | reserved for variables in a later version; refused (`variables_not_supported`) |
| any other `$` | literal |

A literal rule has only `$0`.

## Validation and limits

`RuleSet::compile` (or `validate`) reports every error with a stable code:
`too_many_rules`, `name_too_long`, `comment_too_long`, `pattern_too_long`,
`replacement_too_long`, `regex_invalid`, `regex_too_big`,
`crlf_in_head_replacement`, `empty_first_line`, `variables_not_supported`,
`bad_group_ref`, `unknown_target`, `duplicate_id`.

| Limit | Value |
|---|---|
| rules | 256 |
| pattern / replacement / name / comment | 4 KiB / 64 KiB / 128 B / 1 KiB |
| per regex | `size_limit` 1 MiB, `dfa_size_limit` 2 MiB, `nest_limit` 64 |
| enabled rules together | 16 MiB compiled |
| hits per rule per message | 10,000 |
| diff bytes per message (body stage) | 1 MiB of `before` + `after` copies; past it one `diffs-truncated` change, then changes without bytes |

The product spec's 10 MiB per regex times 256 rules would be 2.5 GiB, hence
the per-set bound. The `regex` crate does not report a compiled size, so each
rule is charged the smallest power of two from 4 KiB to 1 MiB it compiles
under (at most twice its real size).

A head or start-line replacement may not contain CR or LF, and a start-line
rule needs a non-empty replacement (cut text out with groups, `$1$2`).

## Compiled set

`Compiled::wants(side, scope)` is the relay's fast path: a `TargetMask` of the
parts (start line, header, body) some enabled rule wants on that side, empty
when the master switch is off. `Compiled::rules_for(target)` iterates a
target's rules in list order. Each compiled rule carries atomic counters
(`hits`, `messages`, `failed`, `capped`, `skipped` by reason) that start at
zero on every compile.

## Applying

`Compiled::apply_head` runs the start-line and header rules of one side, in
list order, through `crosswire_h1::apply_edits`; `Compiled::apply_body` runs
the body rules on a whole, de-chunked body. Each returns the new bytes, the
`Change` list (reason `match-replace` with the rule id) and one outcome per
rule: `Applied { hits }`, `NoMatch`, `Skipped(reason)`, `Failed` or
`Capped`.

| Target | Matched against | Empty pattern | Empty result |
|---|---|---|---|
| start line | the start line, no terminator | inserts at every position | refused at validation |
| header | each field line, no terminator (`^`/`$` anchor the line) | adds the replacement as a new line | removes the line |
| body | the whole body | inserts at every position | empty body |

- A head rule whose output does not re-parse, or whose edit moves the end of
  the head, is `Failed`; a rule past 10,000 hits, or a body past
  `max(input, hold limit) + 1 MiB` for the whole stage, is `Capped`. Either
  way the rule's output is discarded and the next rule sees the previous
  output (fail-open).
- `StageOut::framing_touched` is set when an applied rule changed a
  `Content-Length`, `Transfer-Encoding` or `Connection` line or the parsed
  framing; the relay then closes or does not reuse the connection.
- `body_rules_apply` says whether a head's framing allows body rules (one
  `Content-Length` line, chunked, or until-close; never conflicting
  framing). After a body rule changed the body, `content_length_fixup`
  updates the length and `rechunk_single` re-emits a chunked body as one
  chunk with the original trailers.
- `replay_forward` and `undo_reverse` are the `diffs` contract (format.md,
  ADR-0008): a response replays its changes forward from the canonical
  bytes, a request undoes them in reverse. Each change's span addresses its
  own rule's output, so changes replay in order, one at a time.

## Off the reactor

`Compiled::body_charge(side)` sums the compiled-size charges of a side's
enabled body rules. `regex` is linear, but a large automaton (a counted
repetition such as `a{2048}`) can make its lazy DFA give up and fall back to a
scan that costs about the automaton's size per byte: hundreds of milliseconds
on 16 KiB, against well under a millisecond for plain patterns. The relay runs
a body pass inline only for a body of at most 64 KiB under a charge below
64 KiB, and on the blocking pool otherwise.

## Preview

`Compiled::preview` runs every stage on one whole message (head and body as
framed) the way the relay does: head rules; the relay's buffering exclusions
(chunked request, `Expect: 100-continue`, a streaming or encoded response, a
body over the hold limit, or a body the caller cut); body rules on the
de-chunked body; then the `Content-Length` fix-up or the single-chunk re-emit.
It returns the output bytes, the changes and the per-rule outcomes, and is the
engine behind `POST /api/v1/rules/test`. It does no I/O; the counters of the
set it runs on move, so the API runs it on a freshly compiled copy.

## Benchmarks

`cargo bench -p crosswire-rules --bench apply` (criterion) covers the spec §6
rows: 20 header rules on a 1 KiB head (target < 25 µs), 5 regex body rules on
64 KiB (< 1 ms), and the pathological patterns `(a|aa)*c`, `.*.*.*=` and
`x*` on 1 and 4 MiB (< 250 ms at 4 MiB, 4 MiB/1 MiB time ratio ≤ 5). The
measured numbers are in `bench/README.md`.

[`RuleSet`]: crate::RuleSet
[`Rule`]: crate::Rule
