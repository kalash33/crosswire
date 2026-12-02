# Crosswire 0.2: response intercept and match-and-replace (design spec)

> **Status:** accepted (2026-11-23). Decisions D1–D18 are appended below as "Accepted decisions"; every
> recommendation is accepted as written, and this spec is written to match. Where a decision changes the design, the
> section that depends on it names the decision.
>
> **Authority:** the product spec `docs/superpowers/specs/2026-10-22-crosswire-design.md`
> (§6.0 fidelity, §7.3 intercept, §7.4 match-and-replace, §11 security, §11.6 `Limits`,
> §13 gates). Where this document and the product spec disagree, the product spec wins unless
> a decision here says it amends the product spec.
>
> **Relation to beta-2:** response intercept was designed as beta-2
> (`docs/superpowers/specs/2026-10-31-crosswire-beta-2-response-intercept-design.md`, plan
> `docs/superpowers/plans/2026-10-31-crosswire-beta-2-response-intercept.md`). It was never
> built: the SDD ledger has no task progress
> (`.superpowers/sdd/2026-10-31-crosswire-beta-2-response-intercept/progress.md`), and
> `on_response_head` is still synchronous (`crates/crosswire-proxy/src/handler.rs:84`,
> called at `relay.rs:596`). **Part A keeps beta-2 §3–§7 as its base design.** §3.6 lists only
> the changes. The beta-2 spec carries a "superseded by" note naming this spec.

## 1. Goals and non-goals

**Goals (0.2, the Show HN release; `.superpowers/drafts/launch/plan.md:7-19`):**

- **A. Response intercept.** Hold, inspect, edit and then forward or drop an HTTP/1.1 response, in the same queue,
  editor and keymap scope as held requests. Responses are held by rule and on demand ("intercept
  the response to this request").
- **B. Match-and-replace.** Ordered rules, each scoped and each with an enable switch, that rewrite request and response
  start lines, headers and bodies in the proxy. A master switch, persistence in the project, JSON import and
  export, and a rule-test preview. Every hit is recorded in the exchange's diffs.

**Non-goals (0.2):** HTTP/2 (the proxy offers only `http/1.1` in ALPN, `mitm.rs:269`, so the
browser never speaks h2 to it; the v0.2a h2 adapter is a separate plan); WebSocket frame holds and
frame rules (frames are an opaque tunnel after the 101, `relay.rs:632-649`; that is v0.3);
Content-Encoding decode/re-encode (D3); `${var}` session variables (v0.3, reserved here, D6);
rules in Repeater sends (D7); per-rule host filters beyond in-scope/all; and the full query
language for rule conditions (v0.2b).

## 2. User stories

1. **Response edit.** As a hunter, I turn on "Hold responses", reload a page, change
   `"isAdmin":false` to `true` in the held JSON response and forward it. The browser gets my bytes.
   History shows the response as the server sent it, with my edit as a diff.
2. **One-shot response.** On a held *request* I tick "Intercept response" and forward it. Only
   that request's response is held, even on a kept-alive connection that carries other exchanges.
3. **Drop a response.** I drop a held response. The browser's connection closes at once, and
   history keeps the request and the response head with state `error`.
4. **Strip a header everywhere.** I add a rule "Response header, regex
   `^Content-Security-Policy:.*$`, replace empty, in-scope". Every in-scope response loses its CSP.
   The history detail shows a `match-replace` diff naming the rule.
5. **Add a header.** I add a rule "Request header, empty match, replace `X-Bug-Bounty: me`".
   Every in-scope request gets the line.
6. **Body rewrite.** I add a rule "Response body, literal `"role":"user"` → `"role":"admin"`".
   `Content-Length` is fixed up automatically, and a gzip-encoded response is skipped, which the
   rule's counters and the Test pane both say (D3).
7. **Test before enabling.** I pick a captured exchange in the Test pane, run my draft rule,
   and see the output bytes, each hit and the time taken. Nothing is sent anywhere.
8. **Share rules.** I export my rules as a JSON file. A teammate imports them, and they arrive
   **disabled** (D4). From Burp, I import my `match_replace_rules` from a Burp user-options JSON (D10).
9. **Keyboard.** In the Rules view I create (`Alt+N`), toggle (`Alt+E`), reorder
   (`Alt+↑/↓`) and test (`Ctrl+Enter`) rules without the mouse.

## 3. Behaviour

### 3.1 The proxy pipeline (one exchange, D2)

Today the hold is decided from the client-sent head (`relay.rs:355-360`), the body is buffered
for a held request (`relay.rs:369-425`), `on_request` is awaited (`relay.rs:428-436`), and the
automatic head rewrite runs only on `Forward` (`relay.rs:461`). `Modify` drops it
(`relay.rs:466-468`). 0.2 fixes this order:

```
request:  parse head ─► scope verdict (client-sent head, unchanged: relay.rs:334)
          ─► [slow path only] auto rewrite (rewrite.rs:38) → re-parse
          ─► request head rules ─► buffer body if (hold ∨ a body rule may apply)
          ─► request body rules ─► framing fix-up ─► Handler::on_request (operator sees post-rule bytes)
          ─► Forward: send post-rule bytes | Modify: operator bytes as given | Drop | Respond504
response: parse final head ─► response head rules ─► buffer body if (holds_response ∨ a body rule may apply)
          ─► response body rules ─► framing fix-up ─► Handler::on_response
          ─► Forward | Modify | Drop
```

- **Fast path unchanged.** When the master switch is off or no enabled rule's target and scope
  match the message, and the handler does not hold, the relay runs exactly today's code:
  rewrite at forward, no extra parse, no buffering. The check is one `Arc` load plus a
  per-target bitmask (§6).
- **Scope is decided before rules.** A rule that rewrites `Host` never changes the exchange's
  scope verdict, intercept skips, or which rules apply to it. It also cannot change the
  destination, which is already fixed by the CONNECT or by the absolute-form target
  (`relay.rs:52-73`).
- **The operator sees upstream-form bytes.** A held request now shows the rewritten, origin-form head
  without `Proxy-Authorization` (`rewrite.rs:9-10`). This matches §6.0 ("Send to repeater loads
  upstream-side bytes", design.md:247). It also stops proxy credentials from appearing in the
  intercept editor. **Behaviour change**: `crates/crosswire-proxy/tests/intercept.rs::held_bytes_exposes_original_head_and_body` (line 237) is updated.
- **Single pass, in list order.** Rule *k* sees the output of rule *k−1*. A rule never runs
  on its own output. Within one rule, matches are non-overlapping and left to right
  (`regex::bytes::Regex::find_iter`), and all of them are replaced. There is no fixpoint iteration, so
  rules cannot loop.
- **Failure is fail-open per rule.** If a rule's output exceeds a cap (§5.3) or no longer parses
  (`EditError::Reparse`, `edit.rs:57-68`), that rule's result is discarded for this message.
  Its `capped` or `failed` counter goes up, and the pipeline continues with the previous output.
  Traffic is never dropped or delayed because a rule failed.

### 3.2 Rule targets and semantics

| Target | Matched against | Empty-match + non-empty replace | Empty replacement result |
|---|---|---|---|
| `request-first-line` / `response-first-line` | the start line without its terminator | — (an empty match at 0 inserts) | refused at validation (a message needs a start line) |
| `request-header` / `response-header` | **each field line** separately, without its terminator, from the parser's header spans; `^`/`$` anchor the line | **adds** the replacement as a new field line before the empty line (Burp semantics) | **removes** the whole line including its terminator |
| `request-body` / `response-body` | the whole body, de-chunked (§3.4) | inserts at each empty-match position, subject to the hit cap | the body becomes empty |

- A rule with a header or first-line target may not have a replacement that contains CR or LF
  (validation error `crlf_in_head_replacement`). To add two lines, use two rules. Raw
  smuggling payloads belong in Repeater. Body replacements may contain any bytes.
- **Match types:** `literal` (bytes of the UTF-8 text, optional ASCII case-insensitivity) and
  `regex` (`regex::bytes`, Unicode mode on, optional `(?i)`; byte classes such as `(?-u:\xFF)`
  work). There are no look-arounds or backreferences, by construction of the `regex` crate (§7).
- **Replacement template (D6):** `$$` gives `$`. `$N` / `${N}` (0–99) gives capture group *N*; in a literal
  rule only `$0` exists. `${ident}` is **reserved** for v0.3 variables and rejected now with
  `variables_not_supported`. Any other `$` is literal. The same parser serves both match
  types, so a v0.3 template written today means the same thing later.
- **Applies to (D14):** `in-scope` (default) matches `ScopeState::In` and `Empty` (an empty scope
  counts as in-scope, §4.6). `HostMismatch`, `Out` and `Unknown` do not match. `all` matches everything.
- **Never rewritten:** interim `1xx` heads (forwarded inside `send_request`, `relay.rs:539-554`);
  `CONNECT` and passthrough tunnels; tunnel bytes after a `101`. Head rules **do** apply to the upgrade
  request and to the `101` head itself (D18). Body rules never apply to them, since they have no body.

### 3.3 Framing fix-ups after an edit

- **Content-Length.** When a body **rule** changes the body length and the message is
  framed by `Content-Length` (no `Transfer-Encoding`), `content_length_edit` (`edit.rs:237`)
  updates the first `Content-Length`. The change is recorded with reason `content-length`. This is
  never done when `Transfer-Encoding` is present (the same rule as repeater assisted mode, design.md §7.2).
  An **operator edit** is sent as given (§3.6.3): there is no automatic fix-up. If the edited
  response's body does not fit its own framing, the relay sends the bytes and then closes the client
  connection (implemented in 34d81eb).
- **Chunked (D5).** A modified chunked body is sent as **one chunk** with `BodyEncoder`
  (`crates/crosswire-h1/src/writer.rs:29-70`), followed by the original trailers and the
  terminator, and `Transfer-Encoding` is kept. An *unmodified* buffered body is forwarded as its
  original wire bytes, byte-exact.
- **A rule that touches framing headers** (`Content-Length`, `Transfer-Encoding`, `Connection`) on
  a response closes the client connection after the exchange. On a request, the upstream connection is
  not reused. Desync tests stay possible, but the proxy never frames the next exchange on a stream it
  has desynchronised. The relay already has both exits: `Next::Close` (`relay.rs:712-716`) and
  `drop_upstream`.
- `HEAD` responses, `204` and `304` have no body, so body rules do not apply to them.

### 3.4 Buffering, size caps and streaming

The relay buffers a body only when a hold or a body rule needs it. The limit is the existing
`hold_limit = intercept_hold.min(capture_cap)` (`relay.rs:369`; default 4 MiB, `limits.rs:71`; D11).
That limit is reserved from the shared budget up front with `Budget::try_reserve` (`capture.rs:41`).
It uses the same two-copy scheme as a request hold: the capture plus the forwarded copy
(`relay.rs:366-368`).

| Body framing | Buffered when | Over the cap / not bufferable |
|---|---|---|
| `Content-Length` ≤ cap | read fully before any byte goes to the peer | — |
| `Content-Length` > cap | never | head rules apply; body streams; body rules counted `skipped:too_large`; a response hold is head-only and `editable: false` |
| chunked | de-chunked into the buffer while the wire bytes are kept | **spill**: on the first byte past the cap, the head (after head rules) and every wire byte read so far are written to the peer unmodified, then the rest streams; body rules `skipped:too_large` |
| until-close (response) | buffered until EOF or the cap | spill as for chunked; the client connection closes after it, as today |
| request with `Expect: 100-continue` | never (buffering would deadlock it, `relay.rs:362-365`) | body rules `skipped:expect_continue` |
| request, chunked | never in 0.2 | `skipped:streaming` |
| response `text/event-stream`, `multipart/x-mixed-replace` | never | `skipped:streaming` |
| response with `Content-Encoding` other than `identity` | never for rules (D3); a hold still buffers it | `skipped:encoded` |
| budget refused | never | `skipped:budget` (and a hold becomes non-editable, as today, `relay.rs:421-424`) |

Spill is possible because no byte has reached the peer before the buffer completes. Interim
responses are an exception: they are already forwarded before the final head and are not
affected. A spilled exchange records the canonical capture exactly as today.

Applying body rules to more than 64 KiB runs in `tokio::task::spawn_blocking`, so a large regex pass
never blocks a reactor thread. Smaller bodies run inline only while the side's enabled body rules
together are charged less than 64 KiB of compiled size (`Compiled::body_charge`; plain patterns are
charged 4 KiB each). A large automaton, such as a counted repetition `a{1024}` or more, passes the
compile limits but can make the lazy DFA fall back to a scan costing about its size per byte (some
hundreds of milliseconds on 16 KiB), so its passes always go to the blocking pool, whatever the body size.

### 3.5 Recording and diffs (D1)

- **Canonical bytes do not change meaning** (design.md:244). The canonical request is the bytes written
  upstream, which are now post-rule (and post-edit, as today, `relay.rs:462-478`). The canonical
  response is the bytes read from upstream. The capture always receives upstream bytes, and the client
  gets the rewritten copy.
- `ExchangeDraft` (`relay.rs:81-103`) gains `resp_diffs: Vec<Diff>`. `Recorder::record` attaches
  it with `Message::with_diffs` (`crates/crosswire-model/src/message.rs:716`) on the response,
  as it already does for the request (`record.rs:199-201`). Today the response branch has none
  (`record.rs:207-214`).
- **What diffs mean, pinned in `docs/format.md` (D1).** `diffs` is an *ordered* list that transforms
  the bytes the proxy received into the bytes it sent, in travel direction. `apply_edits` emits changes
  in ascending *after*-coordinates with `before` = old bytes and `after` = new bytes
  (`edit.rs:156-179`), so applying them forward (at `span.start`, replace `before.len()` bytes equal to
  `before` with `after`) turns a stage's input into its output. For a **response** that is canonical
  (upstream) to browser-received, so a response replays its diffs *forward* from the canonical bytes.
  For a **request** the canonical form is the *output* (what went upstream), so the browser-sent bytes
  are recovered by applying the list *in reverse order, replacing `after` with `before`*. Each pipeline
  stage appends its own list in stage order. Body spans address the recorded body bytes. For a chunked
  body that is the wire form, so a modified chunked body is recorded as one whole-body `replace` diff,
  attributed to the first rule that hit (D5). P2 (T7) and the end-to-end replay test (T8) test both
  directions.
- Reasons use existing codes only. A rule hit is `match-replace {"rule": <rule id>}` (D9; the `ChangeReason::MatchReplace` doc and the `format.md` example say "name" today and are updated, with no type or wire change;
  `crates/crosswire-core/src/change.rs:40-43`). An operator edit is `intercept-edit`. A length fix-up is
  `content-length`. **The message wire format does not change** (`format.md:200`, `:220`,
  `:247`).
- **Diff size cap (D8).** The `before`+`after` bytes of one message's diffs are capped at 1 MiB.
  Past that cap, the remaining stage is recorded as a single `custom: "diffs-truncated"` entry with
  empty bytes. The UI then says "browser-side bytes not fully recoverable". `approx_size`
  (`crates/crosswire-store/src/sink.rs:305`) starts counting diff bytes (pre-0.1.0 backlog item).
- Diffs pass through redaction unchanged in structure (`redact.rs:209-222`), so rule diffs on
  `Cookie` or `Authorization` lines are scrubbed in every export surface.
- **Pre-existing wrinkle, documented and not changed:** `rewrite_request_head` gives several edits
  spans in *original* coordinates (`rewrite.rs:36-37`). That disagrees with sequential application
  when it both replaces an absolute-form target and inserts `Host`. format.md records that rule for
  the `hop-by-hop` and `custom: absolute-form`/`host-from-target` reasons. Fixing the writer is
  deferred to the CLI replay work (v0.2b), which is the first consumer that applies diffs (D16).

### 3.6 Response intercept: changes to beta-2

Beta-2 §3 (relay hook), §4 (`Intercept`), §5 (API) and §6 (UI) stand, with these changes:

1. **Ordering:** head rules, then body rules, then `holds_response`/`on_response` (§3.1). The held bytes
   are post-rule. The editor's "rules applied: N" chip counts the rule diffs so far.
2. **What is recorded:** the canonical response is the upstream bytes. The operator's `Modify` is recorded
   as `intercept-edit` diffs on the response (§3.5). Beta-2 §3 left this ambiguous.
3. **Body shown for a chunked response:** `held_bytes(id).body` is the **de-chunked** body for
   responses. The head is shown as received. On `Modify` the relay frames the new body according to
   the *edited* head: if `Transfer-Encoding: chunked` is still present, it sends one chunk plus the
   original trailers; otherwise it sends the bytes as given (assisted mode owns `Content-Length`,
   design.md §7.2). An unedited `Forward` sends the original wire bytes.
4. **Client gone while held:** while either kind of hold is pending, the relay also watches the
   client for EOF or an error. It reads at most 64 KiB into `req_pump`'s pending buffer and stops
   watching after that, so pipelined bytes stay bounded. On EOF the entry is withdrawn from the queue
   (`InterceptError::NotHeld` for a late forward), the event version is bumped, and the exchange is
   recorded with state `error`. Today a hold only ends at the timeout (`intercept.rs:489-505`).
5. **Upstream gone while held:** for an editable hold the body is already buffered, so nothing changes.
   For a head-only hold, upstream is not read (TCP backpressure). After `Forward`, a closed upstream
   ends the body on the existing partial path (`relay.rs:679-686`).
6. **Deadline:** the exchange `total` deadline (`relay.rs:325`) is extended by the time spent held,
   for both kinds, so a 120 s hold never uses up the 300 s budget.
7. **`HeldSummary`/`HeldDto` gain `tls: bool` and `port: u16`**, taken from `Relay.dest`
   (`relay.rs:52-57`). They also gain `content_encoding: Option<String>` for responses. This fixes the backlog bug where send-to-repeater
   from an HTTPS hold opens as port 80 with TLS off (`ui/src/routes/Intercept.svelte:116-127`).
8. **Intercept rules are persisted** under the settings key `intercept_rules`. This closes the pre-0.1.0 backlog
   item; today they are not stored, `format.md:150`, `serve.rs:212`. The on/off state is still
   **not** persisted: intercept always starts disabled.
9. **Keymap:** a new `intercept-response` action (`Alt+R`, intercept scope) toggles the
   checkbox on a focused held request (D13). `forward`/`drop` are unchanged.

Timeouts stay as beta-2 has them: `response_on_timeout ∈ {forward, drop}`, default `forward`.
`Drop` on a response closes both connections and records `error` with the request, the response head
and the captured body. `Respond504` is never produced for a response.

## 4. Data model

### 4.1 `crosswire-rules` (new crate, product spec §5 table row "crosswire-rules"; dependencies listed below)

```rust
pub struct RuleSet { pub enabled: bool, pub rules: Vec<Rule> }          // order = priority
pub struct Rule {
    pub id: Ulid,             // stable; recorded as ChangeReason::MatchReplace { rule: id }
    pub name: String,         // ≤ 128 B, display only
    pub enabled: bool,
    pub target: Target,       // RequestFirstLine | RequestHeader | RequestBody | ResponseFirstLine | ResponseHeader | ResponseBody
    pub matcher: Matcher,     // Literal { text, case_insensitive } | Regex { pattern, case_insensitive }
    pub replace: String,      // template, §3.2
    pub applies_to: AppliesTo,// InScope | All
    pub comment: String,      // ≤ 1 KiB
}
pub struct Compiled { /* Arc'd; per-target index + bitmask; compiled regexes */ }
impl RuleSet { pub fn compile(&self, lim: &RuleLimits) -> Result<Compiled, Vec<RuleError>>; }
impl Compiled {
    pub fn wants(&self, side: Side, scope: ScopeState) -> TargetMask;                 // fast path
    pub fn apply_head(&self, msg: &RawMessage, side: Side, scope: ScopeState, cfg: &ParserConfig,
                      ctx: Option<ResponseContext>, stats: &Stats) -> StageOut;      // uses apply_edits
    pub fn apply_body(&self, body: &[u8], side: Side, scope: ScopeState, stats: &Stats) -> BodyOut;
}
pub struct StageOut { pub message: RawMessage, pub changes: Vec<Change>, pub per_rule: Vec<RuleOutcome> }
pub enum RuleOutcome { Applied { hits: u32 }, NoMatch, Skipped(SkipReason), Failed(String), Capped }
```

There is no I/O and no `tokio`. The crate depends on `crosswire-core` (`Change`, `ChangeReason`),
`crosswire-h1` (`apply_edits`, `RawMessage`, `ParserConfig`), `crosswire-model` (`ScopeState`,
`crates/crosswire-model/src/exchange.rs:28`), `regex` (`Cargo.toml:46`), `ulid`, `serde`, `serde_json`
and `bytes`. All are already in the workspace graph, so no new crate enters it. Every edit goes through `apply_edits` (`edit.rs:121`), which the product spec
names as "the ONE edit entry point" (design.md §5.1).

### 4.2 Persisted document (settings key `match_replace`, also the import/export file)

```json
{ "format": "crosswire.match-replace", "version": 1, "enabled": true,
  "rules": [ { "id": "01JD…", "name": "Strip CSP", "enabled": true,
               "target": "response-header",
               "match": { "type": "regex", "pattern": "^Content-Security-Policy:.*$", "case_insensitive": true },
               "replace": "", "applies_to": "in-scope", "comment": "" } ] }
```

Codes are kebab-case, following the wire-format style (`format.md:202-206`). Unknown fields are ignored. An unknown
`target` or `match.type` makes **that rule** load as disabled, with `unsupported` shown in the UI, rather
than failing the whole document. A `version` above 1 is refused, with the stored value kept untouched.

### 4.3 Storage and format impact (D4): **no `user_version` bump**

- The rules live in the existing `settings` table (`format.md:134-150`; `Control::setting_put`,
  `crates/crosswire-store/src/control.rs:114`). They are written by `PUT /rules` through the control
  connection and loaded when `serve` opens the project, following the `scope` pattern
  (`crates/crosswire-server/src/api_cmd.rs:37-49`, `crates/crosswire-api/src/routes/scope.rs:71-100`).
  A value that does not parse is logged and the proxy starts with **no** rules. The stored value is kept,
  and the UI shows a banner offering to view the raw value or reset it.
- **Additive only:** two new settings keys (`match_replace`, `intercept_rules`) and non-empty
  response `diffs`. A 0.1.x build opening a 0.2 project ignores both keys and reads response diffs
  through the existing `diffs` field. No migration and no `.bak` copy are needed.
  `PRAGMA user_version` stays 6 and `SCHEMA_VERSION` stays 2 (`format.md:39`,
  `crates/crosswire-model/src/lib.rs:61`).
- **format.md edits:** the settings-key table gains both keys, with the `match_replace` document
  linked to a new "Match-and-replace rules document" section (§4.2 verbatim plus limits).
  `format.md:150` is reworded. The "Top-level `Message` keys" section gains the pinned `diffs` semantics
  (§3.5) and the legacy-rewrite note.

### 4.4 Counters (in memory, since `serve` start; not persisted)

Each rule has: `hits`, `messages`, `failed`, `capped`, and `skipped{too_large, encoded, streaming,
expect_continue, budget}`. These are atomics in `Compiled`, so a recompile resets them, which is
documented. They are exposed by `GET /rules`.

## 5. API (crosswire-api; every route in the OpenAPI document so the route-auth, cookie and
host-421 gates walk it automatically, `docs/security-gates.md:129-131`)

### 5.1 Rules

| Route | Scope | Body / result | Audit |
|---|---|---|---|
| `GET /api/v1/rules` | read | `RulesDocDto` (§4.2) + `stats: {rule_id: RuleStatsDto}` + `load_error?: string` | — |
| `PUT /api/v1/rules` | admin | `RulesDocDto`. Validated and compiled **before** the swap and persist (the `put_scope` pattern). `422 rules_invalid` with `errors: [{rule_id?, field, code, message}]` | `rules.set` (detail: count; never patterns) |
| `PUT /api/v1/rules/enabled` | admin | `{enabled}` master switch (persisted in the document) | `rules.enabled` |
| `POST /api/v1/rules/import` | admin | `{document: RulesDocDto \| BurpOptions, mode: "append" \| "replace"}`; request body ≤ 1 MiB; imported rules **forced `enabled:false`**; colliding ids regenerated; result `{imported, skipped:[{index, reason}]}` | `rules.import` |
| `GET /api/v1/rules/export` | read | the document, `Content-Disposition: attachment; filename="crosswire-rules.json"` | `rules.export` |
| `POST /api/v1/rules/test` | read | `RuleTestBody` → `RuleTestResult` (§5.2) | — |

Error codes follow the stable envelope (`docs/api.md` "Envelope and versions"); the list is
`error.errors`. Validation codes:
`too_many_rules`, `name_too_long`, `comment_too_long`, `pattern_too_long`, `replacement_too_long`,
`regex_invalid`, `regex_too_big`, `crlf_in_head_replacement`, `empty_first_line`,
`variables_not_supported`, `bad_group_ref`, `unknown_target`, `duplicate_id`. A body that is not a
v1 document (not JSON of that shape, another `format`, `version` other than 1, an `id` that is not
a ULID) is the same `422 rules_invalid` with one `document_invalid` entry. `PUT /rules/enabled`
while `load_error` is set is `409 rules_load_error`, so the switch cannot overwrite a stored
value that is only unreadable; `PUT /rules` replaces it and clears the error.

### 5.2 Rule-test preview

```ts
interface RuleTestBody {
  rules?: RulesDocDto;                 // an unsaved draft; omitted = the live set
  only?: string[];                     // rule ids to run (default: every enabled rule in `rules`)
  include_disabled?: boolean;          // test a disabled draft rule (default false)
  source: { exchange: string; side: 'request' | 'response' }
        | { raw: string /* base64, ≤ 4 MiB */; kind: 'request' | 'response'; method?: string };
  scope_state?: 'in' | 'out' | 'empty' | 'host-mismatch';  // default: the exchange's, or 'in'
}
interface RuleTestResult {
  output: string;                      // base64 head ++ body after all stages and fix-ups
  changes: ChangeDto[];                // reuse crates/crosswire-api/src/routes/repeater.rs:59
  per_rule: { id: string; outcome: 'applied'|'no-match'|'skipped'|'failed'|'capped'; hits: number; detail?: string }[];
  elapsed_us: number;
  truncated_input: boolean;            // exchange body was larger than the 4 MiB test cap
}
```

The test runs the same `Compiled::apply_*` code as the proxy, in `spawn_blocking`, with the same
limits. It sends nothing, so the idle-egress gate is unaffected, and it records nothing. A body
stored as a blob is read up to 4 MiB.

### 5.3 Intercept (beta-2 §5, plus §3.6)

- `HeldDto` gains `kind: "request"|"response"`, `status?: number`, `tls: boolean`, `port: number`,
  and `content_encoding?: string`. The base DTO is `crates/crosswire-api/src/routes/intercept.rs:91-105`.
- `RulesDto` (`intercept.rs:25-35`) gains `skip_mime_types: string[]`, `hold_responses: boolean`
  and `response_on_timeout: "forward"|"drop"`. These are optional on the way in, with defaults, so a 0.1.x UI keeps working.
  `PUT /intercept/rules` also persists them (§3.6 item 8).
- `ForwardBody` (`intercept.rs:139-145`) gains `intercept_response?: boolean`. Setting it to `true` on a response gives
  `400 not_a_request`.
- Events: the existing `{"type":"intercept","held":N}` frame (`crates/crosswire-api/src/events.rs:145`)
  is unchanged. A new `{"type":"rules","version":N}` frame is sent on every rule-set swap, using the same
  `watch` pattern, so a second UI tab can refresh.

### 5.4 Types

The request DTOs derive `ToSchema`, so `docs/api/openapi.json` names them and `ui/src/lib/api/types.ts`
mirrors them through `MIRRORED_SCHEMAS` (`types.ts:1-5`; `client.test.ts` checks it). The response
DTOs are hand-typed in a new `ui/src/lib/api/rules.ts`, as `ui/src/lib/api/intercept.ts:1-35` does today.

## 6. Performance budget

**Baseline.** The proxy added-latency gate asserts the p50 delta below 2 ms. The measured value is about 1.8 ms
(`bench/README.md:12`, `:115-130`; harness `crates/crosswire-proxy/tests/perf_added_latency.rs:55`).
**That leaves about 0.2 ms of headroom.** Throughput must stay at or above 5,000 req/s
(`perf_throughput.rs`).

| Case | Budget | How it is measured |
|---|---|---|
| Master off, or no enabled rule for this side/scope; intercept off | **no measurable change** (p50 delta within ±0.05 ms of the pre-0.2 baseline, 3 runs) | `perf_added_latency` as today |
| 20 enabled header rules (mix of literal/regex), 16 KiB bodies | p50 added-latency **< 2 ms still asserted**; ≥ 5k req/s | new env `CROSSWIRE_PERF_RULES=head20` in both harnesses (maintainer `CROSSWIRE_PERF_ASSERT=1`; CI report-only) |
| 5 response-body rules, 16 KiB `Content-Length` bodies (buffering on) | report-only; expected TTFB increase ≈ body transfer time | `CROSSWIRE_PERF_RULES=body5`, report-only row in bench/README |
| Engine micro-benchmarks (criterion, `crates/crosswire-rules/benches/apply.rs`) | 20 header rules on a 1 KiB head **< 25 µs**; 5 regex body rules on 64 KiB **< 1 ms**; pathological patterns (`(a\|aa)*c`, `.*.*.*=`, empty-match `x*`) on 4 MiB **< 250 ms and linear** (time(4 MiB)/time(1 MiB) ≤ 5) | `cargo bench -p crosswire-rules` |
| Response intercept with intercept **on** but nothing held | one `holds_response` call (an atomic load plus a MIME prefix check) | covered by the first row with intercept enabled and `hold_responses=false` |

The `oha` cross-check (`bench/README.md:18-20`) is re-run by the maintainer with `head20` before the
tag. Following the dev-box ruling, the release-mode perf runs happen once, in the final task, sequentially, and never
piped through `tail`.

## 7. Security

1. **No code execution.** Rules are data: literals, `regex` patterns and a `$`-template. There is no
   scripting, no plugin hook and no shell. The import parser is `serde_json` behind a 1 MiB body cap,
   with every field length-capped before compile.
2. **ReDoS.** `regex::bytes` runs in worst-case linear time (no backtracking, look-around or
   backrefs). Compile limits per rule: `size_limit` 1 MiB, `dfa_size_limit` 2 MiB, `nest_limit` 64.
   The whole set is capped at 16 MiB compiled. This tightens the product spec §11.6 row "regex compiled size
   10 MiB" (design.md:421) to a per-set bound, because 256 rules × 10 MiB would be 2.5 GiB (D11).
   Body passes over 64 KiB, and every body pass of a set whose body rules are charged 64 KiB or more
   (§3.4), run in `spawn_blocking`. The criterion linearity row (§6) is the regression guard.
3. **Replacement and output limits** (`RuleLimits`, constants, documented in §11.6 and format.md):
   at most 256 rules; pattern ≤ 4 KiB; replacement ≤ 64 KiB; name ≤ 128 B; at most 10,000 hits per rule per
   message; body output ≤ `max(input, hold_limit)` + 1 MiB; head output ≤ `ParseLimits.head_size`
   (64 KiB; a larger head fails to re-parse and counts as `failed`); diffs ≤ 1 MiB per message (D8).
   Every buffer is charged to the in-flight budget, so the §13 #18 flat-RSS ledger gains two
   rows (§8).
4. **Loop safety.** There is a single pass and no re-application (§3.1). Rules run after the
   destination is fixed, so no rule can route traffic to the proxy or API listeners. The destination
   gate already lists the API port among the never-allowlistable own ports
   (`crates/crosswire-server/src/serve.rs:192-196`; gate #7, `docs/security-gates.md:25`); T8 adds a
   rules-specific regression test that a `Host`-rewriting rule cannot reach the API port. Framing-header
   edits force a close or no reuse (§3.3), so a rule cannot desynchronise the relay's own framing of later exchanges.
5. **TLS, CA key and session cookie.** Rules see only plaintext after termination. No target reaches
   SNI, ALPN, certificates, upstream verification (§11.9) or the CA (`crosswire-ca`). The rules
   surfaces (API DTOs, export, test results, audit detail, logs) carry no CA material, and gate #6
   `ca_key_never_leaves` is extended to `GET /rules`, `/rules/export` and `/rules/test`. The API
   session cookie (`cw_sid_<port>`, `Path=/api`, design.md §11.2) belongs to the API listener. The
   proxy refuses loopback destinations unless allowlisted, and never its own or the API's ports
   (item 4), so the cookie cannot transit the proxy where a rule could copy it.
6. **Hostile project or import (threat-model row added to design.md §11.0).** Response rules can inject
   script into pages the tester browses. That is the feature, and it is also the risk of opening
   someone else's project. Controls: imported rules always arrive disabled (D4); the status bar shows
   a persistent "M&R: N active" chip whenever any enabled rule exists; `rules.set`, `rules.enabled`,
   `rules.import` and `rules.export` are audited (added to the audited-actions list,
   `docs/security-gates.md:103-106`, and to `audit_completeness`,
   `crates/crosswire-server/tests/gates.rs:316`).
7. **Redaction and logs.** Rule diffs are redacted with the message (`redact.rs:209-222`). The trace
   layer logs method and path only (`crates/crosswire-api/src/app.rs:236-246`). Rule patterns and
   test bytes are never logged. Export is unredacted by design, because the rules are the user's own
   values; it is audited.
8. **UI rendering (§11.1).** Rule names, patterns, replacements, test output, held-response bytes and
   diff `before`/`after` render as text or through `ByteEditor` only. There is no `{@html}` or
   `innerHTML` (lint, `ui/eslint.config.js:14-35`) and no `style=` attribute or `style:` directive
   (the UI CSP `style-src 'self' 'nonce-…'` has no `'unsafe-inline'`,
   `crates/crosswire-server/src/ui.rs:143-151`). Hex colours appear only in `ui/src/lib/theme.css`
   (`ui/src/lib/no-hex.test.ts`). Export is a static `<a href="/api/v1/rules/export" download>`, so no
   dynamic `href` and no Blob URL are built from captured data.
9. **Permissions.** Mutations require admin (rules) or send (forward/drop), matching the existing intercept
   split (`intercept.rs:181`, `:247`). Gate #2 (`read_token_cannot_mutate`) gains the new
   mutating routes.

## 8. Test plan

**crosswire-rules (unit + proptest, `proptest` is already in the tree, `Cargo.lock:1538`):**
- Validation: one test per error code in §5.1. Template parser: `$$`, `$1`, `${12}`, `${x}` rejected,
  trailing `$`, `$` followed by a non-digit.
- Header semantics: line anchors, add on empty match, remove on empty result, obs-fold lines,
  case-insensitive names, CR/LF refusal.
- **Properties** (corpus messages from `corpus/h1/cases` plus generated messages and rules):
  P1 *identity*: no match or every rule disabled gives a byte-identical output and zero changes.
  P2 *diff replay*: replaying `changes` in order on the input gives exactly the output (the §3.5
  contract). P3 *bounds*: output ≤ caps, hits ≤ cap, and a capped rule leaves the input unchanged.
  P4 *isolation*: head targets never touch body bytes and body targets never touch head bytes.
  P5 *re-parse or refuse*: every applied head stage re-parses, else the outcome is `Failed` with the input
  unchanged. P6 *length fix-up*: after a body change under `Content-Length`, the parsed CL equals the
  body length. P7 *chunk re-emit*: the single-chunk output decodes to the rewritten body, and
  trailers are preserved. P8 *determinism* and *order*: swapping two non-interacting rules gives the
  same output, and an interacting pair follows list order.
- Linearity and pathological-pattern tests (§6) run as debug-mode smoke tests with generous bounds.
  Criterion holds the tight numbers.

**crosswire-proxy integration** (rig at `crates/crosswire-proxy/tests/intercept.rs:81`; new
`tests/rules.rs` on the same rig):
- Rules: header add/replace/remove on a request and a response; body rewrite under `Content-Length` with CL fix-up;
  a chunked response rewritten to a single chunk with trailers kept; until-close buffered then closed;
  over-cap chunked spill (client bytes equal upstream bytes, counter `too_large`); gzip skipped;
  `text/event-stream` streamed with first bytes arriving before upstream finishes; `Expect: 100-continue`
  skipped; out-of-scope with `in-scope` not applied; `Host` rewrite does not change scope or destination;
  a framing-header rule closes the client or does not reuse upstream; a 101 upgrade head rewritten and the
  tunnel then opaque; 1xx untouched; the master switch off restores the fast path (asserted through a
  counter: no buffer reservation). Recorded exchange: the canonical response is the upstream bytes, and
  replaying the response diffs equals the client-received bytes (P2 end to end).
- Response intercept: every beta-2 §7 case, plus §3.6: post-rule bytes held; de-chunked held body;
  `Modify` on a chunked hold re-chunked per the edited head; client EOF withdraws the entry; the deadline is extended
  by the hold; `tls`/`port` on the summary; persisted intercept rules round-trip.
- **Flat RSS (#18):** `limits_rss_intercept.rs` gains `response_intercept_hold_flat_rss`, the beta-2
  leg next to `intercept_hold_flat_rss` (`:70`). A new `limits_rss_rules.rs` adds
  `rules_body_buffer_flat_rss` (many concurrent 1 GiB chunked responses with a body rule: spill, flat)
  and `rules_output_growth_flat_rss` (an empty-match rule on cap-size bodies: capped, flat). Both are
  `multi_thread, worker_threads=2` with a yielding drive (the binding 2b ruling).

**crosswire-recorder-tests:** a rule-modified exchange goes through the real store (`fetch_and_record.rs` style)
and back. Response diffs survive the JSON column and the journal, `approx_size` counts them, and the
redacted copy-raw/curl of a rule-rewritten exchange carries no seeded secret. The redaction golden #14
is extended.

**crosswire-api:** DTO round trips; `422 rules_invalid` per code; import forced-disabled and id
regeneration; Burp import mapping table (D10); export headers; the test endpoint on exchange and raw sources,
on blob bodies, on the 4 MiB cap, and checked for no egress (`idle_egress` style counter stays 0); audit rows; the OpenAPI
snapshot (`tests/openapi.rs:13`); route-auth/read-token gates pick up the new routes.

**crosswire-server:** rules and intercept rules load at `serve` open; a corrupt value starts empty with
`load_error`; gate #6 covers the new bodies; `audit_completeness` covers the four new actions.

**UI (vitest + Playwright):**
- vitest: `rules` store (draft/dirty/reorder/save/conflict), template hints, keymap tables (no
  co-active clash; new actions survive the stored-override loader, `keymap.ts:95`).
- e2e `rules.spec.ts`: create, reorder, toggle, save, reload; test pane on a captured exchange; import
  (lands disabled) and export download; status chip; mouse-free pass over the rules scope (extend
  `mouse-free.spec.ts`).
- e2e `intercept.spec.ts`: beta-2 §7 UI cases plus the `Alt+R` toggle and an HTTPS hold sent to
  repeater with TLS on.
- **XSS (#3):** `xss-repeater-intercept.spec.ts` gains a held-response case. A new `xss-rules.spec.ts`
  loads every corpus payload as a rule name, pattern, replacement and comment, as test output, and as
  diff bytes in the history "Edits" section, and asserts that nothing executes (the detector self-test
  pattern from `xss-corpus.spec.ts`).

**Full gate**, once, in the last task: `cargo test --workspace` (background, never piped through
`tail`), fmt/clippy/doc/deny, UI lint/vitest/e2e, the UI bundle rebuilt once per milestone that touches `ui/src` (CI runs `just ui-dist-check` on every PR), and the perf rows in §6.

## 9. UI (text wireframes)

**Rules view** (`/rules`, nav label "Match & replace", added to `ui/src/lib/router.svelte.ts:45-52`;
`data-keyscope="rules"`):

```
┌ Match & replace ───────────────────────── [● On] [Import…] [Export] [+ New rule  Alt+N] ┐
│ ⚠ Stored rules could not be read: view raw · reset            (only when load_error)    │
│ #  On  Name              Target           Match                  Applies   Hits  Skips   │
│ 1  [x] Strip CSP         Response header  /^Content-Securi…/i    in-scope    42    0     │
│ 2  [ ] admin=true        Request body     "admin=false"          all          0    0     │
│ 3  [x] Add X-Bug-Bounty  Request header   (empty) → X-Bug-…      in-scope   310    0     │
│ 4  [x] role→admin        Response body    "role":"user"          in-scope     7   12 ⓘ  │  ⓘ = 12 gzip-encoded
├─ Rule 1 ───────────────────────────────────────┬─ Test ──────────────────────────────────┤
│ Name    [Strip CSP                     ]       │ Source (•) Exchange [#1234 ▾] [Response] │
│ Target  [Response header ▾] Applies [In scope ▾]│        ( ) Paste raw                     │
│ Match   (•) Regex ( ) Literal  [x] Ignore case │ [Run  Ctrl+Enter]  1 hit · 0.21 ms       │
│ Pattern [^Content-Security-Policy:.*$  ]       │ ┌ ByteEditor, read-only ──────────────┐  │
│ Replace [                              ]       │ │ HTTP/1.1 200 OK⏎ …                  │  │
│ ⓘ empty result removes the header line         │ └─────────────────────────────────────┘  │
│ Comment [                              ]       │ Changes: delete 112..160 · Strip CSP     │
│ [Save] [Revert] [Delete]          unsaved ●    │ Per rule: 1 applied (1) · 3 no-match     │
└────────────────────────────────────────────────┴──────────────────────────────────────────┘
```

Validation errors are shown inline under the field (text). The template hint lists `$1`, `$$` and
"`${name}` arrives in 0.3".

**Intercept view** (`ui/src/routes/Intercept.svelte`): `HeldList` rows gain a `REQ`/`RESP` badge
and the status for responses. The detail toolbar has Forward / Drop / Send to Repeater (requests only) /
Copy raw / `[ ] Intercept response  Alt+R` (requests only). The chips are `Not editable`,
`Content-Encoding: gzip, edits apply to encoded bytes`, `Rules applied: N`, and
`Chunked: sent as one chunk if edited`. `RulesEditor` gains a MIME-type list, `Hold responses` and
the response-timeout select (beta-2 §6).

**History detail:** a collapsible "Edits" section lists the request and response diffs: reason
(rule name resolved from its id, or "deleted rule 01J…"), op, span, and `before → after` in
`HexWindow`/text. It shows "browser-side bytes not fully recoverable" for `diffs-truncated`.

**Status bar:** an `M&R: N active` chip whenever the master switch is on and N ≥ 1, linking to `/rules`.

**Keymap** (`ui/src/lib/keymap.ts`): `SCOPES` gains `rules` (`:18`), and `PARENTS.rules = ['global']`
(`:36-42`), `routeScopeFor('/rules') = 'rules'` (`:160-170`). The new actions are listed in the post-U2 set (`:95`)
so stored overrides stay legal:

| Action | Scope | Default | Why this chord |
|---|---|---|---|
| `rule-new` | rules | `alt+n` | `ctrl+n` is browser-reserved (`keymap.ts:276-283`) |
| `rule-toggle` | rules | `alt+e` | no co-active clash |
| `rule-move-up` / `rule-move-down` | rules | `alt+arrowup` / `alt+arrowdown` | works inside inputs |
| `rule-test` | rules | `ctrl+enter` | fires in fields (Ctrl chord) |
| `intercept-response` | intercept | `alt+r` | `ctrl+r` is the global send-to-repeater |

## 10. Task breakdown

Every task is a PR-sized, independently reviewable unit with its own FULL GATE for the crates it
touches. `cargo test --workspace` and the perf runs happen once, in T14 (dev-box ruling). The UI bundle is
rebuilt once per milestone that touches `ui/src`, in that milestone's closing task, because CI runs
`just ui-dist-check` on every PR (`.github/workflows/ci.yml:55`). Commits are Conventional Commits with real bodies and no attribution trailers. `relay.rs` is a hot spot, so
**T2 → T3 → T8 are strictly serial**.

| # | Task | Touches | Depends on | Can run in parallel with |
|---|---|---|---|---|
| T0 | ADR-0008 "proxy rewrite pipeline and response diffs" (D1, D2, D5); format.md diff semantics and the two settings keys; beta-2 spec "superseded by" note | docs | — | T1, T6 |
| T1 | Proxy plumbing: `ExchangeTag`, `HeldRequest.{tag,tls,port}`, `HeldResponse`, `Handler::{holds_response,on_response}` (defaults never hold), remove `on_response_head`; `ExchangeDraft.resp_diffs` and `record.rs` attaching them; `approx_size` counts diffs | proxy, store | — | T0, T6, T7 |
| T2 | Relay body-buffer primitive for both sides: CL, chunked (de-chunk while keeping wire bytes), until-close; spill-on-cap; budget reservation; streaming-type exclusions; deadline extension on hold; client-gone watch | proxy (`relay.rs`, `pump.rs`) | T1 | T6, T7 |
| T3 | Response intercept in `Intercept` and the relay (beta-2 §3–§4 + §3.6): kinds, MIME skips, the flag, timeouts, de-chunked held body, `Modify` framing, `HeldSummary.{tls,port,content_encoding}`, the persisted `intercept_rules` value is the API's existing `RulesDto` JSON (the proxy type stays serde-free, T4); flat-RSS response leg | proxy | T2 | T6, T7, T9 |
| T4 | API intercept additions (§5.3) + `intercept_rules` persistence and load at `serve` | api, server | T3 | T7, T9, T10 |
| T5 | UI intercept: kind badge/status, response editing, chips, `Intercept response` + `Alt+R`, HTTPS-to-repeater fix, rules-editor fields | ui | T4 | T10, T11 |
| T6 | `crosswire-rules` crate: model, JSON v1 document, validation, template parser, compile with limits, `wants()` mask | rules | — | T0–T3 |
| T7 | `crosswire-rules` apply engine: head and body targets via `apply_edits`, caps, outcomes, counters; P1–P8 proptests; criterion bench | rules | T6 | T1–T4 |
| T8 | Wire rules into the relay (§3.1–§3.4): `ProxyDeps.rules` handle, fast path, request and response stages, fix-ups, framing-touch close, `spawn_blocking` > 64 KiB, a regression test that a `Host`-rewriting rule cannot reach the API port; `tests/rules.rs`; `limits_rss_rules.rs`; `CROSSWIRE_PERF_RULES` in both perf harnesses | proxy, client, server | T3, T7 | T9, T5 |
| T9 | API rules CRUD, master switch, import (native), export, persistence + load at `serve`, `rules` event, audit actions; OpenAPI snapshot | api, server, store docs | T6 (T8 only for live effect in e2e) | T3, T4, T8 |
| T10 | API `POST /rules/test` (§5.2) | api | T7, T9 | T4, T5 |
| T11 | UI Rules view: list, editor, validation display, master switch, import/export, status chip, `rules` keymap scope | ui | T9 (T10 for the test pane) | T5 |
| T12 | UI history "Edits" section (diffs by reason, rule-name resolution, truncated notice) | ui | T1 (data shape only) | T5, T11 |
| T13 | Burp import mapping (D10), **cuttable** | api | T9 | T11, T12 |
| T14 | Gates and docs: XSS specs, gate #2/#6/#17/#18 rows and ledger, threat-model row, §11.6 rows, `docs/api.md` (rename "Intercept (requests)", add Rules), `coming-from-burp.md`, README matrix (`README.md:157-158`), CHANGELOG; bundle rebuild (this milestone's); `cargo test --workspace`; perf rows recorded in bench/README | all docs, ui bundle | all | — |

**Critical path:** T1 → T2 → T3 → T8 → T14. Track B (T6 → T7) runs alongside T1–T3. The UI
tasks (T5, T11, T12) can run in separate worktrees because they touch different files.
`keymap.ts` is edited only in T11. T5 adds `intercept-response` there **after** T11 merges, or T11
adds both. The plan picks one and names it in the T5/T11 Interfaces blocks.

**Proposed task count: 15 (T0–T14), 14 if T13 is cut.**

## 11. Risks

| Risk | Likelihood / impact | Mitigation |
|---|---|---|
| Latency gate headroom is about 0.2 ms; rule work on the hot path breaks the p50 assertion | medium / high | the fast path is unchanged code; head20 budget measured in T8 before T14; criterion guard; if it misses, an ADR plus a precompiled per-header-name index (no gate lowering) |
| `relay.rs` (1,544 lines) grows complex across three serial tasks; spill/hold/rule interleavings hide bugs | high / high | T2 isolates buffering as one primitive with its own tests; opus implementer and reviewer for T2/T3/T8 (the beta-2 ledger ruling); P2 diff-replay checked end to end |
| The operator-visible request changes to upstream form (D2) and surprises Burp users or breaks the existing e2e | medium / low | CHANGELOG "Changed" entry; tests updated in T3; matches §6.0 |
| A hostile project injects response script through rules | low / high | imports disabled, active chip, audit (§7.6); threat-model row |
| gzip/br responses make body rules look broken (most real traffic is compressed) | high / medium | `skipped:encoded` counters and an ⓘ in the list; a one-click preset "Strip `Accept-Encoding` (in scope)" (a request-header rule, disabled by default) in the New-rule menu; D3 revisits decoding |
| Diff-coordinate ambiguity in already-recorded 0.1.x data (rewrite spans) | certain / low | documented legacy rule (D16); no consumer replays diffs before v0.2b |
| Chunked rewrite records a coarse whole-body diff, losing per-rule attribution in the diffs | certain / low | per-rule counters and the Test pane attribute hits; D5 |
| Buffering responses for body rules delays TTFB on large pages | medium / medium | only when a body rule targets this side and scope; 4 MiB cap and spill; streaming types excluded |

## Accepted decisions

The text below is `decisions.md` verbatim (2026-11-23). Every recommendation is accepted as decided.

Spec: `.superpowers/drafts/0.2/spec-response-intercept-match-replace.md`. The spec is written as
if every recommendation below is accepted. To answer, write "D<n>: accept" or give the alternative.
**★ marks the five most consequential decisions.**

1. ★ **D1. What a response records, and what `diffs` mean.**
   *Recommend:* the canonical response is the bytes read from upstream. Rule and intercept edits are
   response `diffs` that turn canonical into browser-received bytes. `diffs` is an ordered list
   applied sequentially (at `span.start`, replace `before` with `after`), which is exactly what
   `apply_edits` already emits. This is pinned in format.md with no version bump.
   *Why:* product spec §6.0 already says "canonical response = bytes read from upstream; browser-side
   bytes recoverable from the diff list". The `diffs` key and the `match-replace` code are already frozen, so this is
   additive. *Alternative:* record what the browser got. That breaks §6.0, and "Send to repeater" would
   replay edited bytes as if the server sent them.

2. ★ **D2. Pipeline order: auto-rewrite → rules → intercept hold, on both sides.**
   *Recommend:* the operator sees, and edits, the bytes that will actually be sent: post-rule and
   origin-form, with `Proxy-Authorization` stripped. Scope is decided from the client-sent head, before
   rules. *Why:* what you see is what goes out; this matches §6.0 ("send to repeater loads
   upstream-side bytes"); it keeps proxy credentials out of the editor; and a `Host` rule can never
   move an exchange in or out of scope. *Cost:* a visible behaviour change for held requests in plain
   (non-CONNECT) mode, which used to show absolute-form, plus one updated test. *Alternative:* hold
   first and run rules after. That is Burp-like for some rule types, but the operator then edits bytes
   that rules will change again.

3. ★ **D3. Content-Encoding (gzip/br/deflate/zstd) in 0.2.**
   *Recommend:* **no decode or re-encode in 0.2.** Body rules skip encoded bodies, and the skip is
   counted and shown. Holds show encoded bytes with a chip. Ship a disabled preset rule "Strip
   `Accept-Encoding` (in scope)" so servers send identity bodies. *Why:* there is no deflate or
   brotli crate in the tree today (only zstd). Re-encoding brings decompression-bomb bounds (the
   §11.6 "64 MiB / 100:1" row is still unbuilt, security-gates.md:75-78), re-compression fidelity
   questions and new `cargo deny` surface, all of which belong with the v0.2a decode view. Burp users
   already know the strip-AE trick. *Alternative:* add `flate2` (with the `miniz_oxide` backend) and
   `brotli` now, decode → rule → re-encode under the 64 MiB / 100:1 bound. That adds about 1 to 1.5 tasks and two dependencies.

4. ★ **D4. Rules persistence and hostile projects.**
   *Recommend:* persist the rule set and the master switch in the existing `settings` table (key
   `match_replace`, a versioned JSON document) with **no `user_version` bump**. Imported rules
   always arrive **disabled**. A persistent "M&R: N active" status chip appears whenever any rule is on.
   Every change, import and export is audited. *Why:* settings keys are additive and opaque to the store,
   so 0.1.x ignores them and a downgrade is safe. Persisting is what users expect from Burp. The
   disabled-on-import rule plus the visible chip covers the main new risk: a shared or hostile
   project that silently injects script into pages the tester visits. *Alternative:* never persist
   the master switch, so it always starts off like intercept. That is safer but annoying, because
   rules are meant to be always-on.

5. ★ **D5. Body buffering and chunked re-emission.**
   *Recommend:* buffer only when a body rule (or a hold) needs it, up to the existing
   `intercept_hold.min(capture_cap)` (4 MiB). Chunked and until-close bodies over the cap **spill**:
   everything read so far is forwarded unmodified and the rest streams, which is possible because no byte
   reached the peer yet. A modified chunked body is re-sent as **one chunk** with `Transfer-Encoding` and
   the trailers kept, and is recorded as a single whole-body `replace` diff attributed to the first
   rule that hit. SSE and multipart-replace are never buffered. *Why:* most dynamic responses are
   chunked, so rules that skip chunked bodies would look broken. One chunk keeps header churn at zero.
   The whole-body diff keeps D1 exact, because the recorded body is the wire form. *Alternative:*
   convert to `Content-Length` (which drops trailers and adds a header diff), or skip chunked bodies entirely.

6. **D6. Replacement template syntax.** *Recommend:* `$$`, `$N`/`${N}` for groups 0–99. `${ident}`
   is reserved and rejected in 0.2 with `variables_not_supported`. Named-group references are not
   supported. The same parser serves literal and regex rules. *Why:* product spec §7.4 reserves
   `${var}` for v0.3 session rules, so it must not mean "named capture" today (the regex crate's
   default meaning).

7. **D7. Rules apply to proxied traffic only, not Repeater sends.** *Recommend:* yes, proxy only.
   *Why:* Repeater is explicit bytes, so silent rewriting there breaks byte-exact replay. A
   per-tab "apply rules" toggle can come later.

8. **D8. Diff byte cap per message.** *Recommend:* 1 MiB of `before`+`after` bytes per message. Past it,
   one `custom:"diffs-truncated"` marker entry is recorded and the UI notes that browser-side bytes are
   not fully recoverable. *Why:* diffs are inline in the row JSON, not in packs, and a whole-body
   rewrite of a 4 MiB body would otherwise add 8 MiB per exchange.

9. **D9. `match-replace` reason payload: rule id or name.** *Recommend:* the rule's ULID id. The UI
   resolves the name and shows "deleted rule 01J…" when the rule is gone. *Why:* names are mutable and
   can repeat. The id is stable for the life of the recorded exchange.

10. **D10. Burp import in 0.2.** *Recommend:* yes, as the last and **cuttable** task (T13). It maps
    Burp user-options JSON `proxy.match_replace_rules` (`rule_type`, `string_match`, `string_replace`,
    `is_simple_match`, `enabled`, `comment`) onto the native rules, skipping unsupported types with
    reasons. *Why:* "can I bring my Burp rules?" is the first question in the Show HN thread
    (launch plan). It is cheap, but it is not core.

11. **D11. Limits: reuse `intercept_hold` for rule buffering, and tighten the regex size row.**
    *Recommend:* add no new `ProxyLimits` knob; reuse `hold_limit`. Set the regex compile limits to
    1 MiB per rule and 16 MiB per set (the product spec says 10 MiB "compiled size" with no set
    bound), 256 rules at most, and 10k hits per rule per message. *Why:* one knob for "bytes buffered
    for edit", and the spec's per-regex figure × 256 rules is 2.5 GiB.

12. **D12. Response holds default.** *Recommend:* keep beta-2: `hold_responses` defaults to off, so
    responses are held only on demand or when switched on. *Why:* this is Burp parity, and holding every
    response by default doubles the operator's clicks.

13. **D13. New keymap actions.** *Recommend:* a `rules` scope with `alt+n` (new), `alt+e` (toggle),
    `alt+↑/↓` (move) and `ctrl+enter` (test), plus `intercept-response` = `alt+r` in the intercept scope.
    This reverses beta-2's "no new keymap action" for the flag. *Why:* the mouse-free core loop gate,
    no co-active clashes, and `ctrl+n` is browser-reserved.

14. **D14. What "in-scope" means for a rule.** *Recommend:* `In` and `Empty` match; `Out`,
    `HostMismatch` and `Unknown` do not. *Why:* the existing intercept convention (an empty scope counts
    as in-scope, `intercept.rs:71-73`), and a host mismatch is exactly the case where rewriting is
    unsafe to assume.

15. **D15. Rules that edit framing headers.** *Recommend:* allowed (they are needed for desync
    tests), but the relay closes the client after such a response and does not reuse the upstream after
    such a request. *Why:* the proxy must never frame the next exchange on a stream it has
    desynchronised.

16. **D16. Pre-existing rewrite diff coordinates.** *Recommend:* leave `rewrite_request_head` as it is
    and document that its multi-edit spans are original-coordinate (the `hop-by-hop` and
    `absolute-form`/`host-from-target` reasons). Fix it with v0.2b CLI replay, the first consumer of
    diffs. *Why:* changing it now changes how already-recorded data reads, with no user-visible gain in 0.2.

17. **D17. Rule-test endpoint permission and input.** *Recommend:* `read` scope. It accepts an
    exchange id or raw base64 (≤ 4 MiB), runs a draft or the live set, and sends and records nothing.
    *Why:* it mutates nothing and has no egress. Its CPU use is bounded by the same limits as the proxy path.

18. **D18. Rules on WebSocket upgrades.** *Recommend:* head rules apply to the upgrade request and
    the `101` head. Frames are never touched (v0.3). *Why:* rewriting `Origin` and cookies on the
    upgrade is a common test. Frames are an opaque tunnel today.
