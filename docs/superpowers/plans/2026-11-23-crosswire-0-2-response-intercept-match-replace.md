# Crosswire 0.2 — Response Intercept and Match-and-Replace: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

## Goal

Ship the two 0.2 (Show HN) features: **A. response intercept** (hold, inspect, edit, forward or drop an HTTP/1.1 response, by rule and on demand, in the same queue, editor and keymap scope as held requests) and **B. match-and-replace** (ordered, scoped, individually switchable rules that rewrite request and response start lines, headers and bodies in the proxy; master switch; persisted in the project; JSON import/export; Burp import; a rule-test preview; every hit recorded as a diff). No on-disk format version change (`user_version` stays 6, `SCHEMA_VERSION` stays 2), and the no-rules, no-hold proxy path does not regress against the added-latency gate.

**Architecture:** Response intercept follows the beta-2 design (an async `Handler::on_response` hook plus a per-exchange `ExchangeTag`), on top of one new relay primitive that buffers a body for either side (Content-Length, chunked, until-close) under the existing `intercept_hold.min(capture_cap)` budget, with spill-on-cap. Match-and-replace is a new pure crate, `crosswire-rules` (no I/O, no tokio), whose every edit goes through `crosswire_h1::apply_edits`. The relay runs one fixed pipeline per message: auto-rewrite → head rules → (buffer) → body rules → framing fix-up → intercept hold. The fast path (master off or no matching rule, and no hold) is today's code. The canonical response is the upstream bytes; rule and operator edits are response `diffs`.

**Tech Stack:** Rust (MSRV 1.89), `regex` 1 (`regex::bytes`, already a workspace dependency), `crosswire-h1` `apply_edits`/`content_length_edit`/`BodyEncoder`, tokio, axum + utoipa, Svelte 5 + TypeScript, Vitest, Playwright, proptest and criterion (both already in `Cargo.lock`).

**Branch:** `feat/0.2-intercept-mr` from `main` at `bf69ed5` (head when this plan was written; every file:line below was re-read on that tree). First commit: `docs: 0.2 response intercept and match-and-replace spec and plan` (the spec and decisions into `docs/superpowers/specs/2026-11-23-crosswire-0-2-response-intercept-match-replace-design.md`, this plan into `docs/superpowers/plans/2026-11-23-crosswire-0-2-response-intercept-match-replace.md`).

## Inputs

- **Spec:** [`docs/superpowers/specs/2026-11-23-crosswire-0-2-response-intercept-match-replace-design.md`](../specs/2026-11-23-crosswire-0-2-response-intercept-match-replace-design.md) (section numbers below, "spec §n", refer to it).
- **Decisions:** the "Accepted decisions" section of that spec, D1–D18. **Every recommendation is accepted as decided**; the spec text already assumes them. Where this plan corrects the spec (see "Spec corrections" below), the correction wins.
- **Base design for Part A:** beta-2 spec `docs/superpowers/specs/2026-10-31-crosswire-beta-2-response-intercept-design.md` §3–§7 and its never-executed plan `docs/superpowers/plans/2026-10-31-crosswire-beta-2-response-intercept.md` (its Task 0 test list is reused verbatim in T3 here).
- **Authority:** product spec `docs/superpowers/specs/2026-10-22-crosswire-design.md` (§6.0, §7.3, §7.4, §11, §11.6, §13).

### Spec corrections (found while verifying against `bf69ed5`)

1. **Diff direction for requests is stated backwards (spec §3.5).** `apply_edits` emits changes in ascending *after*-coordinates with `before` = old bytes, `after` = new bytes (`crates/crosswire-h1/src/edit.rs:156-179`). Applying them forward ("at `span.start` replace `before` with `after`") turns a stage's **input** into its **output**. For a response that is canonical (upstream) → browser-received, as the spec says. For a request the canonical form is the *output* (what went upstream), so the browser-sent bytes are recovered by applying the list **in reverse order, replacing `after` with `before`**. The pinned format.md text (T0) states the rule as: *diffs transform the bytes the proxy received into the bytes it sent, in travel direction; a response replays them forward from the canonical bytes, a request undoes them in reverse from the canonical bytes.* P2 (T7) and the end-to-end replay test (T8) test both directions.
2. **The API port is already in the destination gate's never-allowlistable ports.** `crates/crosswire-server/src/serve.rs:192-196` builds `DestinationGate::new(vec![own_port, api_port])`, and gate #7 already lists `crosswire-server/tests/gates.rs::allowlisted_api_port_is_refused_by_proxy_and_repeater` (`docs/security-gates.md:25`). Spec §7.4 and the T8 row "API port in the destination gate" are dropped; T8 only adds a rules-specific regression test (a `Host`-rewriting rule cannot reach the API port).
3. **`ChangeReason::MatchReplace { rule }` is documented as "Name of the rule"** (`crates/crosswire-core/src/change.rs:40-43`), and `format.md:206` uses the example `{"rule":"strip-x"}`. D9 makes it the rule's ULID. T0 changes both doc texts (no type or wire change: it stays a string).
4. **`crosswire-rules` cannot depend "only on `regex`" (spec §4.1).** It needs `crosswire-core` (`Change`, `ChangeReason`), `crosswire-h1` (`apply_edits`, `RawMessage`, `ParserConfig`), `crosswire-model` (`ScopeState` is `crates/crosswire-model/src/exchange.rs:28`), `regex`, `ulid`, `serde`, `serde_json`, `bytes`. All are already in the workspace graph, so "no new crate in the graph" still holds.
5. **`crosswire-proxy` has no `serde` dependency** (its `[dependencies]` list), so spec T3's "`serde` on `InterceptRules`" would add one. Instead the persisted `intercept_rules` value is the API's existing `RulesDto` JSON (already `Serialize`/`Deserialize`), written and loaded in `crosswire-api`/`crosswire-server` (T4). The proxy type stays serde-free.
6. **"The bundle is rebuilt once, in T14" conflicts with shipping milestones.** CI runs `just ui-dist-check` on every PR (`.github/workflows/ci.yml:55` and `ui-dist-check.yml`), so any milestone PR that changes `ui/src` must commit a rebuilt bundle. The bundle is rebuilt once **per milestone that touches the UI** (in its closing task), never per task.
7. Minor line drift only, otherwise every spec reference was confirmed: `on_response_head` is `handler.rs:84` (spec says 82-84), the hold decision is `relay.rs:360`, the request-hold buffer is `relay.rs:369-425`, `with_diffs` on the request is `record.rs:199`.

## Milestones

Three PRs to `main`, merged in order. Each is shippable on its own (CI green, CHANGELOG `## [Unreleased]` entries, docs for what it adds), and each ends in its own full gate (the closing task named below). The `0.2.0` tag (Show HN) is cut only after M-c. M-a uses the branch in the header; M-b and M-c branch from `main` after the previous merge (`feat/0.2-mr-engine`, `feat/0.2-mr-ui`).

| Milestone | Tasks | Closing task (full gate) | CHANGELOG scope (`## [Unreleased]`) | Bundle rebuild |
|---|---|---|---|---|
| **M-a: response intercept** | T0, T1, T2, T3, T4, T5 | T5 | *Added:* response intercept (hold by rule or on demand, edit, forward, drop), `Alt+R`, persisted intercept rules. *Changed:* a held request shows upstream-form bytes (origin-form, no `Proxy-Authorization`). *Fixed:* send-to-repeater from an HTTPS hold opened as port 80 with TLS off. | yes, once, in T5 (touches `ui/src`) |
| **M-b: match-and-replace engine** | T6, T7, T8, T9, T10 | T10 | *Added:* `crosswire-rules`; match-and-replace in the proxy (six targets, master switch, persisted, counters); `GET/PUT /api/v1/rules`, `PUT /rules/enabled`, `POST /rules/test`; response `diffs` recorded. API-only in this milestone (documented as such). | only if `just ui-dist-check` drifts. T9/T10 must touch `ui/src/lib/api/types.ts`: `client.test.ts:127-134` requires `MIRRORED_SCHEMAS` to equal every schema in `openapi.json` (count 14 today). Types-only edits are erased by the build, so no drift is expected; T10 runs the check and rebuilds if it fails |
| **M-c: UI plus import/export** | T11, T12, T13, T14 | T14 | *Added:* Rules view and `rules` keymap scope, status chip, history "Edits" section, `POST /rules/import` (native + Burp), `GET /rules/export`; docs (`coming-from-burp.md`, README matrix, `docs/api.md`). | yes, once, in T14 |

**Plan-level move (not in the spec's table):** the native import and export routes move from spec T9 into T13, next to the Burp mapping, so M-b has no import surface and M-c owns all of import/export. T13's Burp half stays cuttable (D10); the native half is not.

## User-visible changes

- **Response intercept (M-a).** `Hold responses` in the intercept rules, a per-request `Intercept response` checkbox (`Alt+R`), `REQ`/`RESP` badges, response status in the queue, chips (`Not editable`, `Content-Encoding: …`, `Chunked: sent as one chunk if edited`, `Rules applied: N`). Dropping a response closes the browser connection; history keeps the exchange as `error`.
- **Behaviour change (M-a, D2).** A held request now shows the bytes that will be sent upstream: origin-form, `Proxy-Authorization` removed. Plain-proxy users who saw absolute-form before will notice. CHANGELOG "Changed".
- **Fix (M-a).** Send-to-repeater from an HTTPS hold keeps TLS and the real port.
- **Persistence (M-a, M-b).** Intercept rules and the match-and-replace document survive a restart. Intercept on/off does not (always starts off).
- **Match-and-replace (M-b API, M-c UI).** Rules view at `/rules` ("Match & replace"), master switch, `M&R: N active` status chip, rule-test pane, per-rule hit and skip counters (skips name the reason, e.g. gzip).
- **History (M-b data, M-c UI).** Response `diffs` are recorded; an "Edits" section shows request and response diffs by reason and rule name.
- **Import/export (M-c).** JSON export download, JSON and Burp import; imported rules always arrive disabled.
- **No change** to the project format version (`user_version` 6, `SCHEMA_VERSION` 2); a 0.1.x build can still open a 0.2 project.

## Global Constraints

- **Commits:** Conventional Commits, subject ≤ 72 characters, a real body (what changed, why, the test or measurement line). **No AI attribution anywhere**: no `Co-Authored-By`, `Claude-Session`, "Generated with" or similar, in commits or PR bodies. Each PR body ends with `git log --format=%B origin/main.. | grep -ci -e claude -e co-authored -e generated` = 0.
- **Cargo on the dev box (8 GB):** one cargo command at a time, never two in parallel, every Rust task strictly after the previous one. Every cargo invocation is prefixed `CARGO_BUILD_JOBS=1 CARGO_NET_RETRY=10` and uses `--locked`. Output goes to a scratchpad log; read the exit code and `grep -E '^test result|FAILED|panicked|error'` the log. **Never pipe a gate through `tail` or `head`.**
- **Parallelism:** only UI (`ui/`, npm, vitest, Playwright: the e2e `webServer` is `vite preview`, no cargo) and docs tasks may run alongside another task, each in its own worktree.
- **Workspace test once per milestone**, in the closing task, in the background: `CARGO_BUILD_JOBS=1 CARGO_NET_RETRY=10 cargo test --workspace --locked --all-features --no-fail-fast > <scratchpad>/0.2-<m>-workspace.log 2>&1` (~40 min; check `pgrep -P <pid>` before calling it hung). Per-task gates run only the touched crates.
- **Format:** no `user_version` or `SCHEMA_VERSION` change, no migration; only additive settings keys and non-empty response `diffs`. `compat.rs::opens_0_1_0_project` and `tests/fixtures/project-0.1.0/` are not edited.
- **No loosened assertion:** CSP, iframe sandbox, XSS corpus, flat-RSS, perf (added latency, throughput, ingest, UI frame) and every security gate stay or tighten. A failing gate is fixed in code, never by editing its bound.
- **Added-latency gate holds for the no-rules, no-hold path** (see "Proxy latency gate"). The fast path (master off or no matching rule, and no hold) is today's code.
- **UI rules:** no `{@html}`, `innerHTML`, `style=` attribute or `style:` directive; hex colours only in `ui/src/lib/theme.css`; no new `eslint-disable`; no dynamic `href`/Blob URL built from captured data.
- **Secrets:** the CA private key and the API session cookie never appear in any DTO, export, test result, audit detail or log; rule patterns and test bytes are never logged.
- **Security tasks** (proxy, relay, rules engine, API permissions, import) use an opus implementer and an opus reviewer; mechanical UI and docs use sonnet.
- **Every `relay.rs` task (T1, T2, T3, T8) is serial**, and each one keeps `crates/crosswire-proxy/tests/{intercept,record,relay_plain,relay_tls,limits_rss_intercept}.rs` passing.

## Review Focus

Trace each through the code (file:line in the review notes), not just the tests:

1. **Fast path is today's code.** Master off, intercept off: one `Arc` load, one mask check, no `try_reserve`, no extra parse, rewrite still at forward (`relay.rs:461`). The `tests/rules.rs` counter test proves no buffer reservation.
2. **Spill before any peer byte.** A 6 MiB chunked response with a body rule: nothing reaches the client before the 4 MiB cap is crossed; then head (post head-rules) plus every wire byte read so far go out unmodified, then streaming; the capture equals the upstream bytes; the reservation is released.
3. **Diff replay both directions** (spec correction 1). Response: canonical forward → client-received bytes. Request: canonical, reversed, `after`→`before` → browser-sent bytes. T7 P2 and T8's end-to-end test.
4. **One-shot response hold on keep-alive.** `ExchangeTag` routes the hold to exactly the tagged exchange, never the next one on the same connection.
5. **Client gone while held.** EOF withdraws the entry, bumps the event version, records `error`; a late forward gets `NotHeld`; the watch buffer stops at 64 KiB.
6. **Framing-header rule.** A response rule touching `Content-Length`/`Transfer-Encoding`/`Connection` ends in `Next::Close`; a request rule ends in `drop_upstream()` (`relay.rs:1103`).
7. **Hold deadline.** Time held is added back to `total` (`relay.rs:325`) for both kinds.

## Security review focus

Each risk is closed by the named test(s); the reviewer checks the test exists, fails without the fix, and is not weakened later.

| Risk | Control | Named test(s) (task) |
|---|---|---|
| **Regex DoS** | `regex::bytes` only (linear, no backrefs/look-around); per rule `size_limit` 1 MiB, `dfa_size_limit` 2 MiB, `nest_limit` 64; set ≤ 16 MiB; pattern ≤ 4 KiB; body passes > 64 KiB in `spawn_blocking` | `crosswire-rules/tests/validate.rs::{regex_too_big_rejected, set_compiled_size_capped}` (T6); `tests/limits.rs::pathological_patterns_are_linear` (T7, `(a\|aa)*c`, `.*.*.*=`, `x*` at 1 and 4 MiB, ratio ≤ 5); criterion `benches/apply.rs` (T7); `crosswire-api/tests/rules.rs::test_endpoint_runs_off_reactor` (T10) |
| **Replace-size blowup** | ≤ 10,000 hits per rule per message; body output ≤ `max(input, hold_limit)` + 1 MiB; head ≤ 64 KiB; replacement ≤ 64 KiB; diffs ≤ 1 MiB (D8); every buffer charged to the budget | `tests/limits.rs::{empty_match_hits_capped, body_output_capped_leaves_input}` and proptest `prop_bounds` P3 (T7); `crosswire-proxy/tests/limits_rss_rules.rs::{rules_output_growth_flat_rss, rules_body_buffer_flat_rss}` (T8); `crosswire-recorder-tests/tests/rules_diffs.rs::diffs_truncated_past_1_mib` (T8) |
| **Rule loops** | single pass in list order, never on own output; rules run after the destination is fixed; scope decided before rules | proptest `prop_order` P8 and `tests/apply.rs::rule_never_reapplies_to_own_output` (T7); `crosswire-proxy/tests/rules.rs::host_rule_changes_neither_scope_nor_destination` (T8); `crosswire-server/tests/gates.rs::host_rule_cannot_reach_api_port` (T8, spec correction 2) |
| **Imported-rule injection** | imports forced `enabled:false`; colliding ids regenerated; body ≤ 1 MiB; full validation before swap; unknown `target`/`match.type` loads disabled; rule text rendered as text only; `rules.import` audited; status chip | `crosswire-api/tests/rules_import.rs::{import_forces_disabled, import_regenerates_colliding_ids, import_over_1_mib_is_413, import_validates_before_swap, burp_unsupported_types_skipped}` (T13); `crosswire-rules/tests/document.rs::unknown_target_loads_disabled` (T6); `ui/e2e/xss-rules.spec.ts` (T14); `audit_completeness` (T9, T13) |
| **Header smuggling via edited messages** | head/first-line replacements may not contain CR/LF; every head stage re-parses or is discarded (`Failed`); a framing-header edit (rule or operator `Modify`) closes the client / drops the upstream | `tests/validate.rs::crlf_in_head_replacement_rejected` (T6); proptest `prop_reparse_or_refuse` P5 (T7); `crosswire-proxy/tests/rules.rs::{framing_rule_closes_client, framing_rule_request_drops_upstream}` (T8); `tests/intercept.rs::modified_response_framing_change_closes_client` (T3) |
| **Content-Length fix-ups** | only when framed by `Content-Length` and no `Transfer-Encoding`; first `Content-Length` via `content_length_edit` (`edit.rs:237`); chunked re-emitted as one chunk with trailers; messages with conflicting framing (duplicate differing CL, CL + TE) get no body rules | proptests `prop_length_fixup` P6, `prop_chunk_reemit` P7 (T7); `crosswire-proxy/tests/rules.rs::{cl_fixup_after_body_rule, no_cl_fixup_with_transfer_encoding, conflicting_framing_skips_body_rules}` (T8); `tests/intercept.rs::modify_chunked_hold_rechunks_per_edited_head` (T3) |
| **CA key / session cookie** | no CA material on any rules surface; cookie cannot transit the proxy | `crosswire-server/tests/gates.rs::ca_key_never_leaves` extended to `GET /rules`, `/rules/export`, `/rules/test` (T9, T13); `crosswire-api/tests/auth.rs::read_token_cannot_mutate` gains every new mutating route (T4, T9, T13) |

## Proxy latency gate (before/after)

The asserted gate is p50 added latency < 2 ms (`bench/README.md:12`, `:104-130`); the 0.1.x baseline is ~1.8 ms, so headroom is ~0.2 ms. 0.2's own budget is tighter: the no-rules, no-hold path stays within **±0.05 ms of the before-median** (spec §6). Run on the M2, AC power, Low Power Mode off (`pmset -g | grep lowpowermode` prints 0), nothing else heavy, each command alone, never piped through `tail`/`head`. The exact command (`bench/README.md:106-107`), plus the dev-box prefix and a log:

```sh
CARGO_BUILD_JOBS=1 CARGO_NET_RETRY=10 CROSSWIRE_PERF_ASSERT=1 \
  cargo test --release -p crosswire-proxy --test perf_added_latency -- --nocapture \
  > <scratchpad>/lat-<when>-<n>.log 2>&1; echo "exit=$?"
grep SUMMARY <scratchpad>/lat-<when>-<n>.log
```

Throughput companion (`bench/README.md:161-162`): `CROSSWIRE_PERF_ASSERT=1 cargo test --release -p crosswire-proxy --test perf_throughput -- --nocapture --test-threads=1` (≥ 5,000 req/s).

- [ ] **Before** (T1 step 1, on `bf69ed5`, before any proxy edit): 3 runs of the latency command (`<when>=before`), 1 of throughput. Record the three p50 deltas and their median in the T1 commit body and a new "0.2 baseline" row in `bench/README.md`.
- [ ] **After M-a** (T5 closing gate): 3 runs with intercept enabled and `hold_responses=false`. Median within ±0.05 ms of before; every run asserted < 2 ms.
- [ ] **After M-b** (T10 closing gate): 3 runs with the master switch on and an empty set, 3 with the master off: same bound. Then `CROSSWIRE_PERF_RULES=head20` in both harnesses: p50 < 2 ms asserted, ≥ 5k req/s; `body5` report-only.
- [ ] **Final** (T14): the M-b set again on the merged tree; `oha` cross-check with `head20` (maintainer); all rows into `bench/README.md`.
- **If a run misses:** stop. No gate edit. Fix the fast path (spec §11 risk 1: an ADR plus a precompiled per-header-name index), then re-run all 3.

## Task dependency graph

```
M-a  T0 docs (sonnet, no cargo) ┐
     T1 ─> T2 ─> T3 ─> T4 ──────┴─> T5 UI + M-a gate            [PR 1]
M-b  T6 ─> T7 ─> T8 ─> T9 ─> T10 + M-b gate                     [PR 2]
M-c  T13 (API import/export) ─────────┐
     T12 UI Edits (from M-c start) ───┼─> T14 docs, gates, final [PR 3]
     T11 UI Rules view ───────────────┘  (import/export step waits for T13)
```

- **Cargo order is a single line:** T1, T2, T3, T4, (T5 gate), T6, T7, T8, T9, T10, T13, T14. No two of these overlap.
- **May overlap:** T0 with T1–T4 (docs); T5's UI code with T4 once T4's DTOs are fixed (its e2e mocks need only the DTO shapes); T11 and T12 with each other and with T13 (separate worktrees; vitest/Playwright only).
- **`keymap.ts` ownership:** T5 adds `intercept-response`; T11 adds the `rules` scope after M-a has merged. No two open tasks edit it.
- **`relay.rs` hot spot:** T1 → T2 → T3 → T8 only.

## Tasks

Shorthand: `$C` = `CARGO_BUILD_JOBS=1 CARGO_NET_RETRY=10 cargo`. **Crate gate (crates X)** = `$C fmt --all --check`, then `$C clippy --locked -p X --all-targets --all-features -- -D warnings`, then `$C test --locked -p X --all-features`, each alone, each to a scratchpad log. **UI gate** = `npm --prefix ui run lint`, `npm --prefix ui run test`, `npm --prefix ui run check` (svelte-check), then the named Playwright specs (`npm --prefix ui run e2e -- <spec>`). Every task follows TDD: the named failing tests are written and seen failing first.

### M-a: response intercept

### Task 0: ADR, format.md and spec landing (sonnet; docs, no cargo; may run alongside T1–T4)

**Files:**
- Create `docs/superpowers/specs/2026-11-23-crosswire-0-2-response-intercept-match-replace-design.md` (the spec, with decisions D1–D18 appended verbatim as an "Accepted decisions" section and the plan's "Spec corrections" 1–6 applied in place) and `docs/superpowers/plans/2026-11-23-crosswire-0-2-response-intercept-match-replace.md` (this plan).
- Create `docs/adr/0008-proxy-rewrite-pipeline-and-response-diffs.md`: D1, D2, D5 and the pipeline of spec §3.1; the diff direction rule of spec correction 1; the legacy rewrite-span note (D16).
- `docs/format.md`: settings-key table (`:134-150`) gains `match_replace` and `intercept_rules`; `:150` reworded (intercept rules are now persisted); new section "Match-and-replace rules document" (spec §4.2 + the §7.3 limits); "Top-level `Message` keys" (`:200-247`) gains the pinned `diffs` semantics (correction 1 wording) and the legacy note; `:206` example becomes `{"rule":"01JD…"}` (D9).
- `docs/superpowers/specs/2026-10-31-crosswire-beta-2-response-intercept-design.md`: a "Superseded by" note at the top naming the new spec.

- [ ] Step 1: commit the spec and plan: `docs: 0.2 response intercept and match-and-replace spec and plan`.
- [ ] Step 2: write the ADR and the format.md edits; check every link resolves (`grep -o '([^)]*\.md[^)]*)'` and `ls` each target).
- [ ] **Commit** `docs: ADR-0008 rewrite pipeline and response diff semantics`. Body: D1/D2/D5, the diff-direction rule, no version bump.

### Task 1: proxy plumbing for response holds and response diffs (opus)

No behaviour change: every handler still forwards responses.

**Files:**
- `crates/crosswire-proxy/src/handler.rs`: `HeldRequest` (`:54`) gains `tag: ExchangeTag`, `tls: bool`, `port: u16`; new `pub struct ExchangeTag` (per-exchange id, `Copy`) and `pub struct HeldResponse<'a>` (beta-2 §3); the trait (`:69`) gains `fn holds_response(&self, tag, resp_head, req_head, scope) -> bool { false }` and `fn on_response<'a>(&'a self, HeldResponse<'a>) -> BoxFuture<'a, Decision>` (default `Forward`); `on_response_head` (`:84`, default `:95`) removed.
- `crates/crosswire-proxy/src/relay.rs`: `:596-597` uses `holds_response` (always false here) and forwards; `ExchangeDraft` (`:81-103`) gains `resp_diffs: Vec<Diff>`; `Dest` (`:52-57`) feeds `tls`/`port` into `HeldRequest`.
- `crates/crosswire-proxy/src/record.rs`: the response branch (`:207-214`) attaches `resp_diffs` with `Message::with_diffs`, as the request does at `:199-201`.
- `crates/crosswire-proxy/src/intercept.rs`: `impl Handler for Intercept` (`:423`) drops `on_response_head` (`:509`); `HeldSummary` (`:103`) gains `tls`, `port`.
- `crates/crosswire-proxy/tests/common/relay.rs:549-553` (`DropAll`) moves to `holds_response`/`on_response`.
- `crates/crosswire-proxy/README.md:51`, `:83`: the trait table.
- `crates/crosswire-store/src/sink.rs:305`: `approx_size` adds `before.len() + after.len()` of every diff on both messages.
- `crates/crosswire-core/src/change.rs:40-43`: `MatchReplace { rule }` doc reads "ULID of the rule" (spec correction 3; no type change).

**Tests:** `$C test --locked -p crosswire-proxy --test record --test intercept --test relay_plain --test relay_tls`, `$C test --locked -p crosswire-store --lib`; new `record.rs::response_diffs_are_recorded`, `sink.rs` unit `approx_size_counts_diffs`, `intercept.rs::held_summary_carries_tls_and_port`.

- [ ] Step 1: **latency baseline** (see "Proxy latency gate", Before) on `bf69ed5`, before any edit.
- [ ] Step 2: failing tests, then the plumbing; crate gate (crosswire-proxy, crosswire-store, crosswire-core).
- [ ] **Commit** `feat(proxy): response hold hook, exchange tag and response diffs`. Body: the trait change (breaking for `Handler` implementors, pre-1.0), the baseline p50 numbers.

### Task 2: relay body-buffer primitive for both sides (opus)

**Files:**
- Create `crates/crosswire-proxy/src/buffer.rs`: `BufferedBody { wire: Vec<u8>, decoded: Vec<u8>, trailers, framing }`, `enum BufferOutcome { Complete, Spilled { head_sent: bool }, NotBuffered(SkipReason) }`; reads CL / chunked (de-chunk while keeping wire bytes) / until-close up to `hold_limit`; spill-on-cap writes the head and every wire byte read so far, then hands off to the existing pump; streaming exclusions (`text/event-stream`, `multipart/x-mixed-replace`, `Expect: 100-continue`, request chunked, non-identity `Content-Encoding` for rules) as `SkipReason`.
- `crates/crosswire-proxy/src/relay.rs`: the request-hold buffer (`:369-425`) moves onto `buffer.rs` (same `try_reserve` at `:383`, same two-copy accounting `:366-368`); hold time added back to `total` (`:325`); a client-gone watch while a hold is pending (≤ 64 KiB into the pending buffer, spec §3.6.4).
- `crates/crosswire-proxy/src/pump.rs`: a "resume after N wire bytes" entry for spill.
- `crates/crosswire-proxy/src/lib.rs`: `mod buffer;`.

**Tests:** new `crates/crosswire-proxy/tests/buffer.rs`: `cl_body_buffered_exact`, `chunked_dechunked_wire_kept`, `until_close_buffered_to_eof`, `chunked_over_cap_spills_unmodified`, `spill_sends_no_byte_before_cap`, `budget_refused_not_buffered`, `sse_never_buffered`, `expect_continue_never_buffered`; `intercept.rs::{hold_extends_total_deadline, client_eof_withdraws_held_request}`; `limits_rss_intercept.rs` unchanged and passing.

- [ ] Step 1: failing tests; Step 2: implement; Step 3: crate gate (crosswire-proxy) plus `$C test --locked --release -p crosswire-proxy --test limits_rss_intercept`.
- [ ] **Commit** `feat(proxy): one body-buffer primitive with spill-on-cap`. Body: framings covered, spill rule, the budget accounting, the deadline and client-gone changes.

### Task 3: response intercept in `Intercept` and the relay (opus)

**Files:**
- `crates/crosswire-proxy/src/intercept.rs`: `InterceptRules` (`:50`) gains `skip_mime_types`, `hold_responses` (default false, D12), `response_on_timeout` (`Forward` default); held entries gain `kind`, `status`, `content_encoding`; `held_bytes` (`:300`) returns the de-chunked body for responses; `forward` (`:325`) accepts `intercept_response` for requests only; the one-shot flag keyed by `ExchangeTag`; client-gone withdrawal → `NotHeld`. No `serde` (spec correction 5).
- `crates/crosswire-proxy/src/relay.rs` (response path from `:596`): auto-rewrite before the request hold (D2: operator sees origin-form, no `Proxy-Authorization`); after the final head: `holds_response` → buffer (T2) → `on_response`; `Modify` framing per the edited head (one chunk + original trailers if still chunked, else as given); a `Modify` that changes framing headers closes the client; `Drop` closes both and records `error`; unedited `Forward` sends the original wire bytes; operator edits recorded as `intercept-edit` response diffs.
- `crates/crosswire-proxy/tests/intercept.rs`: `held_bytes_exposes_original_head_and_body` (`:237`) updated to the upstream form (D2).
- `crates/crosswire-proxy/tests/limits_rss_intercept.rs`: `response_intercept_hold_flat_rss` next to `:70`.

**Tests:** beta-2 plan Task 0 test list verbatim in `tests/intercept.rs`, plus `held_response_is_post_rule_and_dechunked`, `modify_chunked_hold_rechunks_per_edited_head`, `modified_response_framing_change_closes_client`, `one_shot_response_hold_on_keepalive_holds_only_tagged`, `drop_response_records_error_with_head`, `response_timeout_forward_and_drop`, `client_eof_withdraws_held_response`. `$C test --locked -p crosswire-proxy --test intercept`, then `--release --test limits_rss_intercept`.

- [ ] Step 1: failing tests; Step 2: implement; Step 3: crate gate (crosswire-proxy).
- [ ] **Commit** `feat(proxy): hold, edit, forward and drop responses`. Body: ordering, the D2 behaviour change and the updated test, Modify framing, what is recorded.

### Task 4: intercept API additions and intercept-rules persistence (opus)

**Files:**
- `crates/crosswire-api/src/routes/intercept.rs`: `RulesDto` (`:26`) gains `skip_mime_types`, `hold_responses`, `response_on_timeout` (optional in, with defaults); `HeldDto` (`:92`) gains `kind`, `status?`, `tls`, `port`, `content_encoding?`; `ForwardBody` (`:140`) gains `intercept_response?` (`400 not_a_request` on a response); `PUT /intercept/rules` writes `RulesDto` JSON to the `intercept_rules` setting through the control connection.
- `crates/crosswire-server/src/api_cmd.rs`: `SETTING_INTERCEPT_RULES` and `load_intercept_rules` next to `load_scope` (`:37`); a bad value logs and starts with defaults.
- `crates/crosswire-server/src/serve.rs:212`: rules loaded into `Intercept::new`; comment updated.
- `docs/api/openapi.json` (regenerated by `tests/openapi.rs:13`), `ui/src/lib/api/types.ts` (`ForwardBody` mirror only).

**Tests:** `crates/crosswire-api/tests/intercept.rs::{held_response_dto_fields, forward_intercept_response_on_response_is_400, rules_dto_defaults_for_old_clients, put_rules_persists}`; `crosswire-server/tests/cli.rs::intercept_rules_survive_restart`, `::corrupt_intercept_rules_start_default`; `auth.rs::read_token_cannot_mutate` still covers both routes. Crate gate (crosswire-api, crosswire-server).

- [ ] Step 1: failing tests; Step 2: implement; Step 3: crate gate; `npm --prefix ui run test -- client` (mirror check).
- [ ] **Commit** `feat(api): response intercept fields and persisted intercept rules`. Body: DTO additions, defaults for 0.1.x clients, the settings key.

### Task 5: UI intercept for responses, and the M-a gate (sonnet for UI; opus runs steps 4–7)

**Files:**
- `ui/src/lib/api/intercept.ts` (`HeldDto`, `RulesDto`, `ForwardBody` at `:8-35`), `ui/src/lib/stores/intercept.svelte.ts` (+ `.test.ts`).
- `ui/src/lib/components/HeldList.svelte`: `REQ`/`RESP` badge, status; `ui/src/routes/Intercept.svelte`: response editing via `ByteEditor`, chips, `Intercept response` checkbox (requests only), send-to-repeater using `tls`/`port` (`:116-127`); `ui/src/lib/components/RulesEditor.svelte`: MIME list, `Hold responses`, response-timeout select.
- `ui/src/lib/keymap.ts`: `intercept-response` = `alt+r` in `intercept` scope, listed in the post-U2 set (`:95`); `keymap.test.ts`.
- `ui/e2e/intercept.spec.ts` (held response edit/forward/drop, `Alt+R`, HTTPS hold → repeater with TLS on), `ui/e2e/xss-repeater-intercept.spec.ts` (held-response case).
- `crates/crosswire-server/assets/ui/` (bundle), `CHANGELOG.md` `## [Unreleased]` (M-a scope), `docs/api.md` "Intercept (requests)" (`:378`) → "Intercept" with responses, `crates/crosswire-proxy/README.md`.

- [ ] Step 1: failing vitest/e2e; Step 2: implement; Step 3: UI gate (`intercept.spec.ts`, `xss-repeater-intercept.spec.ts`, `mouse-free.spec.ts`, `keymap-scopes.spec.ts`).
- [ ] Step 4: `just ui-build`, then `just ui-dist-check` (must pass); docs and CHANGELOG.
- [ ] Step 5: M-a latency "After" runs (3) and throughput.
- [ ] Step 6: milestone gate: `$C fmt --all --check`, `just lint`, `just doc`, `cargo deny check`, `just features`, `$C +1.89 check --workspace --locked --all-features`, then the workspace test in the background (Global Constraints).
- [ ] Step 7: whole-branch opus review against Review Focus 2, 4, 5, 7 and the security rows for T3/T4; fixes in new commits; PR (see "Final gate and PR" for the body checklist).
- [ ] **Commits** `feat(ui): intercept and edit held responses`, `build(ui): rebuild the bundle for response intercept`, `docs: response intercept in the API guide and changelog`.

### M-b: match-and-replace engine

### Task 6: `crosswire-rules` crate: model, document, validation, compile (opus)

**Files:**
- Create `crates/crosswire-rules/{Cargo.toml,README.md,src/lib.rs,src/model.rs,src/document.rs,src/template.rs,src/validate.rs,src/compile.rs}`. Deps (spec correction 4): `crosswire-core`, `crosswire-h1`, `crosswire-model`, `regex`, `ulid`, `serde`, `serde_json`, `bytes`, all `workspace = true`; `[lints] workspace = true`; no `tokio`.
- `model.rs`: `RuleSet`, `Rule`, `Target`, `Matcher`, `AppliesTo` (spec §4.1). `document.rs`: the v1 JSON document (§4.2), kebab-case, unknown fields ignored, unknown `target`/`match.type` → rule loads disabled with `unsupported`, `version > 1` refused. `template.rs`: D6 parser (`$$`, `$N`, `${N}` 0–99, `${ident}` → `variables_not_supported`). `validate.rs`: every §5.1 code; `RuleLimits` constants (§7.3). `compile.rs`: `RegexBuilder` with `size_limit` 1 MiB, `dfa_size_limit` 2 MiB, `nest_limit` 64, set ≤ 16 MiB; per-target index and `TargetMask`; `wants(side, scope)` (D14: `In`/`Empty` only for `in-scope`); atomic counters (§4.4).
- `Cargo.toml` (workspace): no change needed (`members = ["crates/*"]`); `deny.toml` unchanged.

**Tests:** `crates/crosswire-rules/tests/validate.rs` (one test per code incl. `regex_too_big_rejected`, `set_compiled_size_capped`, `crlf_in_head_replacement_rejected`, `empty_first_line_rejected`), `tests/template.rs` (`$$`, `$1`, `${12}`, `${x}`, trailing `$`, `$a`), `tests/document.rs` (round trip, `unknown_target_loads_disabled`, `version_2_refused`), `tests/wants.rs` (scope matrix). Crate gate (crosswire-rules); `cargo deny check`; `$C tree -d --locked` unchanged.

- [ ] Step 1: failing tests; Step 2: implement; Step 3: crate gate + deny + `just doc`.
- [ ] **Commit** `feat(rules): rule model, document, validation and compile limits`. Body: limits and why (D11), template reservation (D6), dependency list.

### Task 7: `crosswire-rules` apply engine, properties and bench (opus)

**Files:**
- Create `crates/crosswire-rules/src/apply.rs`: `apply_head` (first-line and per-field-line header targets from parser spans; empty-match add, empty-result remove; every edit via `crosswire_h1::apply_edits`, `edit.rs:121`; re-parse or `Failed`), `apply_body` (`find_iter`, ≤ 10,000 hits, output cap, `Capped` leaves input), `StageOut`, `BodyOut`, `RuleOutcome`; `framing_touched` flag for `Content-Length`/`Transfer-Encoding`/`Connection`.
- Create `src/fixup.rs`: `content_length_fixup` (via `content_length_edit`, `edit.rs:237`; only CL-framed, no TE; none on conflicting framing), `rechunk_single` (via `BodyEncoder`, `writer.rs:29-70`, original trailers).
- Create `tests/apply.rs`, `tests/props.rs` (P1–P8, corpus from `corpus/h1/cases`; P2 tests both diff directions, spec correction 1), `tests/limits.rs` (`pathological_patterns_are_linear`, `empty_match_hits_capped`, `body_output_capped_leaves_input`, debug bounds), `benches/apply.rs` (criterion; spec §6 rows).
- `crates/crosswire-rules/Cargo.toml`: `[dev-dependencies]` `proptest`, `criterion` (both already in `Cargo.lock`), `[[bench]] harness = false`.

**Tests:** `$C test --locked -p crosswire-rules`, then `$C bench --locked -p crosswire-rules --bench apply` once (record numbers in the commit body: 20 header rules / 1 KiB < 25 µs; 5 body rules / 64 KiB < 1 ms; pathological 4 MiB < 250 ms, ratio ≤ 5).

- [ ] Step 1: failing unit tests and properties; Step 2: implement; Step 3: crate gate; Step 4: bench once.
- [ ] **Commit** `feat(rules): apply engine with caps, fix-ups and properties`. Body: semantics table, the P1–P8 list, bench numbers.

### Task 8: wire rules into the relay (opus; the largest task, see the note at the end)

**Files:**
- `crates/crosswire-proxy/Cargo.toml`: `crosswire-rules` dependency. `src/listener.rs` (`ProxyDeps`, `:42`): `rules: Arc<RulesHandle>` (an `ArcSwap`-free `RwLock<Arc<Compiled>>` or `watch`, whichever adds no crate; decided in step 1 and named in the commit).
- `crates/crosswire-proxy/src/relay.rs`: the §3.1 pipeline. Fast path check first (`wants` mask, no hold → today's code). Slow path: auto-rewrite → re-parse → head rules → buffer (T2) if a body rule may apply → body rules (`spawn_blocking` above 64 KiB) → fix-ups → hold. Response side the same before `holds_response`. `resp_diffs` and request diffs append per stage; D8 1 MiB cap → `custom: "diffs-truncated"`. Framing-touch → `Next::Close` (response) / `drop_upstream()` (request, `:1103`). Never on 1xx (`:539-554`), tunnels, post-101 bytes; head rules on the upgrade request and the `101` head (D18).
- `crates/crosswire-proxy/src/counters.rs`: a `rules_buffer_reservations` counter (test-visible).
- `crates/crosswire-proxy/tests/rules.rs` (new, rig of `tests/intercept.rs:81`), `tests/limits_rss_rules.rs` (new), `tests/perf_added_latency.rs` and `tests/perf_throughput.rs`: `CROSSWIRE_PERF_RULES=head20|body5`.
- `crates/crosswire-server/src/serve.rs` (the only non-test `ProxyDeps` constructor) and the test rigs under `crates/crosswire-proxy/tests/common/`: pass an empty handle (live wiring in T9); `crates/crosswire-proxy/README.md` example.
- `crates/crosswire-recorder-tests/tests/rules_diffs.rs` (new): round trip through the real store, `approx_size`, `diffs_truncated_past_1_mib`.
- `crates/crosswire-server/tests/gates.rs`: `host_rule_cannot_reach_api_port`; `redaction_golden` (#14) gains a rule-rewritten exchange with a seeded secret in a diff.

**Tests:** spec §8 "Rules" list in `tests/rules.rs`, including `master_off_takes_fast_path` (zero reservations), `host_rule_changes_neither_scope_nor_destination`, `framing_rule_closes_client`, `framing_rule_request_drops_upstream`, `cl_fixup_after_body_rule`, `no_cl_fixup_with_transfer_encoding`, `conflicting_framing_skips_body_rules`, `chunked_rewritten_single_chunk_trailers_kept`, `sse_streams_first_bytes_early`, `gzip_skipped_counted`, `upgrade_head_rewritten_tunnel_opaque`, `interim_1xx_untouched`, `response_diff_replay_equals_client_bytes`, `request_diff_reverse_equals_browser_bytes`. Release: `--test limits_rss_rules`. Crate gate (crosswire-proxy, crosswire-recorder-tests, crosswire-server).

- [ ] Step 1: failing tests; Step 2: request side; crate gate; **commit** `feat(proxy): apply match-and-replace rules to requests`.
- [ ] Step 3: response side, diffs cap, framing close; crate gate + release RSS tests; **commit** `feat(proxy): apply match-and-replace rules to responses`.
- [ ] Step 4: perf harness knobs; one report-only run of each (`head20`, `body5`); **commit** `test(proxy): rule-load knobs for the latency and throughput harnesses`. Bodies carry the measured numbers.

### Task 9: rules API, persistence, events and audit (opus)

**Files:**
- Create `crates/crosswire-api/src/routes/rules.rs`: `GET /api/v1/rules` (document + stats + `load_error`), `PUT /api/v1/rules` (validate and compile before swap and persist, the `put_scope` pattern, `routes/scope.rs:71`; `422 rules_invalid`), `PUT /api/v1/rules/enabled`. DTOs derive `ToSchema`. Admin for mutations, read for `GET`.
- `crates/crosswire-api/src/app.rs:176+`: register the routes; `src/routes/mod.rs`; `src/events.rs` (`:123-145`): `{"type":"rules","version":N}` frame on swap.
- `crates/crosswire-server/src/api_cmd.rs`: `SETTING_MATCH_REPLACE`, `load_rules` (corrupt → empty set + `load_error`, stored value kept); `serve.rs`: live `RulesHandle` into `ProxyDeps` and the API state.
- Audit actions `rules.set`, `rules.enabled` (detail: rule count only): `docs/security-gates.md:103-106`, `crosswire-server/tests/gates.rs::audit_completeness` (`:316`), `ca_key_never_leaves` (`:24`) extended to `GET /rules`.
- `docs/api/openapi.json` (snapshot), `ui/src/lib/api/types.ts` (mirror + `MIRRORED_SCHEMAS` count, `client.test.ts:127`).

**Tests:** `crates/crosswire-api/tests/rules.rs` (`422` per code, swap atomic on error, enabled switch, event frame, stats shape); `auth.rs::read_token_cannot_mutate` gains the two `PUT`s; `openapi.rs`; server `cli.rs::rules_survive_restart`, `::corrupt_rules_start_empty_with_load_error`. Crate gate (crosswire-api, crosswire-server); `npm --prefix ui run test -- client`.

- [ ] Step 1: failing tests; Step 2: implement; Step 3: crate gate.
- [ ] **Commit** `feat(api): match-and-replace rules routes and persistence`. Body: routes, permissions, audit actions, settings key.

### Task 10: rule-test endpoint, and the M-b gate (opus)

**Files:**
- `crates/crosswire-api/src/routes/rules.rs`: `POST /api/v1/rules/test` (spec §5.2; read scope, D17), `spawn_blocking`, exchange source (blob read ≤ 4 MiB, `truncated_input`) or raw base64 ≤ 4 MiB, reuse `ChangeDto` (`routes/repeater.rs:59`); records and sends nothing.
- `crosswire-server/tests/gates.rs::ca_key_never_leaves` gains `/rules/test`; `docs/api.md` new "Match and replace" section (API-only note for M-b); `CHANGELOG.md` (M-b scope); `crates/crosswire-rules/README.md`; `ui/src/lib/api/types.ts` mirror.

**Tests:** `crates/crosswire-api/tests/rules.rs::{test_on_exchange_request_and_response, test_on_raw, test_blob_body_capped_4_mib, test_draft_include_disabled, test_sends_and_records_nothing, test_endpoint_runs_off_reactor}`; crate gate (crosswire-api, crosswire-server).

- [ ] Step 1: failing tests; Step 2: implement; Step 3: crate gate; `just ui-dist-check` (rebuild and commit only if it drifts).
- [ ] Step 4: M-b latency "After" runs (no rules ×3, master off ×3, `head20` asserted, `body5` report-only); `$C bench --locked -p crosswire-rules --bench apply` recorded in `bench/README.md`.
- [ ] Step 5: milestone gate as T5 step 6 (workspace test once, background); opus whole-branch review against Review Focus 1, 3, 6 and every security row for T6–T10; PR.
- [ ] **Commits** `feat(api): rule-test preview endpoint`, `docs: match-and-replace API, bench rows and changelog`.

### M-c: UI plus import/export

### Task 13: rules import (native and Burp) and export (opus; runs first in M-c)

**Files:**
- `crates/crosswire-api/src/routes/rules.rs`: `POST /api/v1/rules/import` (`{document, mode: append|replace}`; route body limit 1 MiB → `413`; every rule forced `enabled:false`; colliding ids regenerated; full validation and compile before swap; result `{imported, skipped:[{index, reason}]}`), `GET /api/v1/rules/export` (`Content-Disposition: attachment; filename="crosswire-rules.json"`). Admin / read.
- Create `crates/crosswire-rules/src/burp.rs` (**cuttable half**, D10): Burp user-options `proxy.match_replace_rules` (`rule_type`, `string_match`, `string_replace`, `is_simple_match`, `enabled`, `comment`) → native; unsupported types skipped with a reason; mapping table in the module docs.
- Audit `rules.import`, `rules.export`; `audit_completeness`, `docs/security-gates.md:103-106`; `ca_key_never_leaves` gains `/rules/export`; `read_token_cannot_mutate` gains import.
- `docs/api/openapi.json`, `ui/src/lib/api/types.ts` mirror.

**Tests:** `crates/crosswire-api/tests/rules_import.rs::{import_forces_disabled, import_regenerates_colliding_ids, import_over_1_mib_is_413, import_validates_before_swap, import_append_and_replace, export_headers_and_round_trip, burp_mapping_table, burp_unsupported_types_skipped}`; `crosswire-rules/tests/burp.rs` (fixture JSON in `tests/fixtures/burp-user-options.json`, hand-written, no vendor content). Crate gate (crosswire-rules, crosswire-api, crosswire-server).

- [ ] Step 1: failing tests; Step 2: native import/export; crate gate; **commit** `feat(api): import and export match-and-replace rules`.
- [ ] Step 3: Burp mapping (skip this step and its tests if D10 is cut); crate gate; **commit** `feat(rules): import Burp match-and-replace rules`.

### Task 11: UI Rules view (sonnet; parallel with T12 and T13; import/export step waits for T13)

**Files:**
- Create `ui/src/routes/Rules.svelte` (`data-keyscope="rules"`), `ui/src/lib/api/rules.ts` (hand-typed response DTOs, as `intercept.ts`), `ui/src/lib/stores/rules.svelte.ts` (+ `rules.test.ts`: draft, dirty, reorder, save, `422` mapping, conflict on a `rules` event), `ui/src/lib/components/RuleEditor.svelte`, `RuleTestPane.svelte` (read-only `ByteEditor`, changes, per-rule), `RulesImport.svelte` (file → `POST /rules/import`; export is a static `<a href="/api/v1/rules/export" download>`).
- `ui/src/lib/router.svelte.ts:45-52`: `/rules` "Match & replace". `ui/src/lib/keymap.ts`: `SCOPES` (`:18`) + `rules`, `PARENTS.rules = ['global']` (`:36`), `ACTION_SCOPES` (`:73`), `routeScopeFor` (`:160`), post-U2 set (`:95`): `rule-new` `alt+n`, `rule-toggle` `alt+e`, `rule-move-up/down` `alt+arrowup/arrowdown`, `rule-test` `ctrl+enter`; `keymap.test.ts` (no co-active clash, overrides survive). `ui/src/lib/components/StatusBar.svelte`: `M&R: N active` chip; `ShortcutsDialog.svelte` picks the scope up.
- A disabled preset "Strip `Accept-Encoding` (in scope)" in the New-rule menu (spec §11).
- `ui/e2e/rules.spec.ts` (new), `ui/e2e/mouse-free.spec.ts` (rules pass), `ui/e2e/keymap-scopes.spec.ts`.

- [ ] Step 1: failing vitest; Step 2: list, editor, validation, master switch, chip, keymap; Step 3: test pane; Step 4 (after T13 merges into the branch): import/export; Step 5: UI gate (`rules.spec.ts`, `mouse-free.spec.ts`, `keymap-scopes.spec.ts`).
- [ ] **Commits** (one per step 2, 3, 4) `feat(ui): match-and-replace rules view`, `feat(ui): rule test pane`, `feat(ui): import and export rules`.

### Task 12: UI history "Edits" section (sonnet; parallel with T11 and T13)

**Files:** `ui/src/lib/components/ExchangeDetail.svelte` (collapsible "Edits"), create `ui/src/lib/components/EditsList.svelte` (reason, rule name resolved from id or "deleted rule 01J…", op, span, `before → after` via `HexWindow`/text, the `diffs-truncated` notice), `ui/src/lib/api/exchanges.ts` (diff type, if missing), `edits-list.test.ts`, `ui/e2e/history.spec.ts` (an exchange fixture with request and response diffs).

- [ ] Step 1: failing tests; Step 2: implement; Step 3: UI gate (`history.spec.ts`, `viewer.spec.ts`).
- [ ] **Commit** `feat(ui): show request and response edits in history`.

### Task 14: gates, docs, bundle and final gate (opus; docs steps may go to sonnet)

**Files:**
- `ui/e2e/xss-rules.spec.ts` (new: every corpus payload as rule name, pattern, replacement, comment, test output and history diff bytes; detector self-test as in `xss-corpus.spec.ts`).
- `docs/security-gates.md`: rows #2, #3, #6, #17, #18 updated (new routes, specs, RSS legs); `docs/superpowers/specs/2026-10-22-crosswire-design.md` §11.0 threat-model row (hostile project/import) and §11.6 rows (regex 1 MiB per rule / 16 MiB per set, rule-count, hits, output caps).
- `docs/api.md` (Rules: import/export), `docs/coming-from-burp.md` (match-and-replace, Burp import, strip-AE trick), `README.md:157-158` feature matrix, `bench/README.md` (0.2 rows), `CHANGELOG.md` (M-c scope).
- `crates/crosswire-server/assets/ui/` bundle.

- [ ] Step 1: `xss-rules.spec.ts` (failing first against a deliberately unsafe local render, then reverted); UI gate on every e2e spec (`npm --prefix ui run e2e`).
- [ ] Step 2: docs; **commit** `docs: match-and-replace guides, gate rows and threat model`.
- [ ] Step 3: `just ui-build`, `just ui-dist-check`; **commit** `build(ui): rebuild the bundle for match-and-replace`.
- [ ] Step 4: the final gate below.

## Final gate and PR

Run by the closing task of each milestone (T5, T10, T14), on the milestone branch, each command alone, each to its own scratchpad log, exit code and summary read from the log (never `| tail`/`| head`). Every cargo line carries `CARGO_BUILD_JOBS=1 CARGO_NET_RETRY=10`.

- [ ] `cargo fmt --all --check`; `just lint`; `just doc`; `cargo deny check`; `just features`; `cargo +1.89 check --workspace --locked --all-features` (CI `msrv`).
- [ ] `just ui-lint`, `just ui-test`, `npm --prefix ui run check`, `npm --prefix ui run e2e` (all specs), `just ui-dist-check` (milestones that touch `ui/src`).
- [ ] Release-mode RSS legs: `cargo test --locked --release -p crosswire-proxy --test limits_rss_intercept` (+ `--test limits_rss_rules` from M-b).
- [ ] Latency and throughput per "Proxy latency gate" for this milestone; numbers into `bench/README.md` and the PR body.
- [ ] `cargo test --locked -p crosswire-store --test compat` (0.1.0 fixture opens unchanged).
- [ ] The workspace test, **once per milestone**, in the background: `cargo test --workspace --locked --all-features --no-fail-fast > <scratchpad>/0.2-<m>-workspace.log 2>&1`, then `grep -E '^test result|FAILED|panicked' <log>`; zero failures.
- [ ] Manual (maintainer, M-a and M-c): open a project written by this branch with the 0.1.2 release binary; history lists, a rule-edited exchange opens, settings keys are ignored.
- [ ] Whole-branch opus review of `git diff origin/main...` in full against Review Focus and the Security review focus rows for this milestone's tasks; findings fixed in new commits; the touched gates re-run.
- [ ] Push and open the PR. Title: Conventional Commits style. Body: milestone scope, the CHANGELOG entries, the before/after latency table (3 runs each), throughput, the RSS and gate list, the manual check, the D-decisions it implements, and the attribution check `git log --format=%B origin/main.. | grep -ci -e claude -e co-authored -e generated` = 0. **No AI attribution in the PR body.**
- [ ] After M-c merges: the release-plz PR for `0.2.0` follows the usual curated-changelog flow (launch plan: Show HN at 0.2).

**Task-size notes for review.** T8 is too big for one review pass: it is split into three commits (request side, response side, perf knobs) and should be reviewed per commit, with the request-side commit merged into the branch only after its own review. T2 and T3 are each one reviewable unit but touch the same `relay.rs` region; review T3 with T2's diff as context. T11 is the largest UI task; its steps 2–4 are separate commits for review.
