# ADR-0008: Proxy rewrite pipeline and response diffs (0.2)

Status: Accepted. Builds on [ADR-0003](0003-proxy-relay.md); the design is in
the [0.2 spec](../superpowers/specs/2026-11-23-crosswire-0-2-response-intercept-match-replace-design.md)
(section 3 and decisions D1, D2, D5, D16).

## Context

0.2 adds response intercept and match-and-replace rules. Both rewrite bytes in
the relay, so three questions have to be answered once, before the code: in
what order do the rewrites run relative to the operator's hold, which bytes are
"canonical" in the recorded exchange, and what do the recorded `diffs` mean.

Today the hold is decided from the client-sent head, and the automatic head
rewrite (absolute-form to origin-form, hop-by-hop and `Proxy-Authorization`
removal) runs only after the operator forwards, so a held request in plain
proxy mode shows the browser's bytes, not what will go upstream. Only requests
record `diffs`, and the sequential-versus-original coordinate question for
them has never mattered because nothing applies them.

Product spec section 6.0 already says the canonical response is the bytes read
from upstream and that browser-side bytes are recoverable from the diff list.
The `diffs` key and the `match-replace` and `intercept-edit` codes are frozen
in the message wire format (`schema_version` 2), so whatever 0.2 does has to be
additive.

## Decision

**D2: one pipeline per message, the same on both sides.**

```
request:  parse head, scope verdict (from the client-sent head)
          -> auto rewrite (slow path only) -> head rules
          -> buffer body if a hold or a body rule needs it -> body rules
          -> framing fix-up -> Handler::on_request (operator sees post-rule bytes)
          -> Forward | Modify | Drop | Respond504
response: parse final head -> head rules
          -> buffer body if a hold or a body rule needs it -> body rules
          -> framing fix-up -> Handler::on_response -> Forward | Modify | Drop
```

The operator therefore sees and edits the bytes that will actually be sent:
post-rule, origin-form, with `Proxy-Authorization` stripped, which also keeps
proxy credentials out of the intercept editor. Scope is decided from the
client-sent head before any rule runs, so a `Host` rule can never move an
exchange in or out of scope. Rules run in list order in a single pass; a rule
never sees its own output, and a rule that fails or exceeds a cap is skipped
for that message (fail-open). When the master switch is off or no rule matches,
and the handler does not hold, the relay runs the code it runs today.

**D1: what is canonical, and what `diffs` mean.** The canonical request is the
bytes written upstream (post-rule, post-edit). The canonical response is the
bytes read from upstream. Rule and operator edits are recorded as `diffs` that
transform the bytes the proxy received into the bytes it sent, in travel
direction. `apply_edits` emits changes in ascending after-coordinates with
`before` the old bytes and `after` the new bytes, so applying them forward
turns a stage's input into its output. That gives one rule per direction:

- A **response** replays its diffs forward from the canonical bytes, in list
  order, to get what the browser received.
- A **request** has the canonical form on the output side, so the browser-sent
  bytes are recovered by applying the list in reverse order, replacing `after`
  with `before`.

The first draft of the 0.2 spec stated the request direction backwards; this is
the corrected rule. It is pinned in `docs/format.md` and tested in both
directions. Reasons use the existing codes only (`match-replace` carrying the
rule's ULID, `intercept-edit`, `content-length`); the diffs of one message are
capped at 1 MiB, after which one `custom: "diffs-truncated"` entry is recorded.

**D5: buffering and chunked re-emission.** A body is buffered only when a hold
or a body rule needs it, up to the existing `intercept_hold.min(capture_cap)`
(4 MiB by default), reserved from the in-flight budget. A chunked or
until-close body that grows past the cap spills: the head and every wire byte
read so far are forwarded unmodified and the rest streams, which is possible
because nothing had reached the peer yet. A modified chunked body is re-sent as
one chunk with `Transfer-Encoding` and the trailers kept, and is recorded as a
single whole-body `replace` diff attributed to the first rule that hit, which
keeps D1 exact because the recorded body is the wire form. An unmodified
buffered body is forwarded as its original wire bytes. Event streams and
multipart-replace responses are never buffered.

**D16: legacy rewrite spans.** `rewrite_request_head` gives several of its
edits spans in the original head's coordinates, which disagrees with the
sequential reading when one rewrite both replaces an absolute-form target and
inserts `Host`. That is left as it is and documented in `docs/format.md`. No
consumer applies diffs before the v0.2b CLI replay work, which is where the
writer gets fixed; changing it now would change how already-recorded data
reads for no 0.2 gain.

## Consequences

- **No format version bump.** `PRAGMA user_version` stays 6 and `SCHEMA_VERSION`
  stays 2. 0.2 adds two settings keys (`match_replace`, `intercept_rules`) and
  non-empty response `diffs`, both additive; a 0.1.x build ignores the keys and
  reads response diffs through the existing field.
- Held requests in plain (non-CONNECT) mode now show origin-form, rewritten
  bytes instead of the browser's absolute-form head. One existing test
  (`held_bytes_exposes_original_head_and_body`) changes with it.
- Send to repeater loads upstream-side bytes for responses as well as requests,
  matching section 6.0.
- A rule that edits `Content-Length`, `Transfer-Encoding` or `Connection` makes
  the relay close the client connection (response) or not reuse the upstream
  connection (request), so a rule cannot desynchronise framing of later
  exchanges.
- Diff bytes now count toward the stored size of an exchange.

## Alternatives considered

- **Record what the browser got as the canonical response.** Breaks section
  6.0, and Send to repeater would replay edited bytes as if the server had sent
  them.
- **Hold first, run rules after.** Closer to Burp for some rule types, but the
  operator would edit bytes that rules then change again, and proxy credentials
  would show in the editor.
- **Convert a modified chunked body to `Content-Length`, or skip chunked
  bodies.** Conversion drops trailers and adds a header diff; skipping would
  make rules look broken on most dynamic responses.
- **Fix the rewrite span coordinates now (D16).** Rejected for 0.2 as above.
