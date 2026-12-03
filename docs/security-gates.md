# Security gates (spec §13)

Every security gate in the v0.1.0 definition of done (spec §13, "Security gates
in CI") is listed here with the executable test that proves it, as
`crate/tests/file.rs::test_name`. The Rust tests run under `just test` (the
normal `cargo test --workspace`). The UI gates (3 and 4) are Playwright specs
under `ui/e2e/`; CI runs them on the ubuntu `check` job with
`npm --prefix ui run e2e` (there is no `just` recipe for them; run the same
command locally after `npx playwright install chromium` in `ui/`). Every test
named below was checked to exist. Rows marked **PARTIAL** cover the clause only
in part.

The two performance targets that 0.1.0 misses are not in this table; see
"Performance gates" at the end and
[ADR-0006](adr/0006-performance-gates-0-1-0.md).

| # | §13 gate | Proven by | Status |
|---|----------|-----------|--------|
| 1 | route-auth: every route except the five unauthenticated ones is `401` without a credential | `crosswire-api/tests/gates.rs::route_auth_every_route_except_the_five_is_401` | proven |
| 2 | `read`-token-cannot-mutate: every send/admin route refuses a read token with `403` | `crosswire-api/tests/auth.rs::read_token_cannot_mutate`, whose list includes every 0.2 mutating route: `PUT /api/v1/intercept/rules`, `PUT /api/v1/rules`, `PUT /api/v1/rules/enabled` and `POST /api/v1/rules/import`. `POST /api/v1/rules/test` (a preview that sends and records nothing) and `GET /api/v1/rules/export` (the operator's own rules, as `GET /rules` already shows them) are `read` by design | proven |
| 3 | XSS corpus: loaded into history/repeater/intercept, nothing executes | `ui/e2e/xss-corpus.spec.ts`: the detector self-test (`catches a dialog, an off-origin request and a navigation`, so the harness can fail), `corpus in list and detail renders as inert text`, `hex_tab_and_diagnostics_groups_render_hostile_data_as_text`, `typed_tag_and_notes_payloads_render_as_text` (tag payloads over the 64-char UI limit are typed as their first 64 chars), `decoder_outputs_are_text_for_every_payload` (every codec, both directions, plus a JWT-shaped string); the U1 additions (headers tab, detail title, context menu and toasts; repeater tab title and the seeded Decoder route; Start panel, status bar and Settings against hostile health values); the U2 additions (Pretty JSON, form and query views; a hostile search query; repeater tab names, send history, notices, errors and the diff view; a hostile project name and path in the chip, its title and the window title). `ui/e2e/xss-repeater-intercept.spec.ts`: `repeater: corpus in a loaded draft, send result and response bytes is inert`, `intercept: corpus in held host/method/path and held bytes is inert`, `intercept: corpus in a held RESPONSE (status line, headers, body, encoding chip) is inert`. Match and replace (0.2), where rules can come from a hostile project or import and rule hits record captured bytes: `ui/e2e/xss-rules.spec.ts` (its own detector self-test, then every corpus payload one by one as a rule's name, pattern, replacement and comment in the list and the editor; as rule-test output bytes, change and per-rule outcome text; and as history "Edits" before/after bytes and rule names, both sides; the spec was seen failing against a deliberately unsafe `{@html}` render of each surface before it was reverted), plus `ui/e2e/rules.spec.ts` (`hostile rule name, comment and pattern are inert text`, `test pane: hostile output bytes, rule names and error text stay inert`, `import: hostile skip reasons are inert text`) and `ui/e2e/history.spec.ts` (`the Edits section lists request and response diffs, resolves rule names and keeps bytes inert`). The preview surface is gate 4 | proven (Playwright, in the CI `check` job on ubuntu) |
| 4 | preview zero-egress: the preview corpus makes no outbound request | `ui/e2e/preview-zero-egress.spec.ts` (12 hostile vectors loaded into the real sandboxed iframe with the deny-all CSP and `Referrer-Policy`, zero requests reach an external host or the `localhost` API origin; the spec also pins its CSP to the server's `PREVIEW_CSP`); server side: `crosswire-api/tests/preview.rs` (HMAC token, 127.0.0.1-origin-only route, deny-all CSP, no `Set-Cookie`) and the token unit tests; iframe `sandbox=""` in `ExchangeDetail.svelte` asserted by `ui/e2e/preview.spec.ts`; the token mint is audited as `preview.mint` and covered by `crosswire-api/tests/preview_token.rs` | proven |
| 5 | idle-egress: an idle sidecar (API open, event stream connected) makes zero upstream connections and zero DNS lookups | `crosswire-api/tests/gates.rs::idle_egress_zero_connections` (in-process); `crosswire-server/tests/gates.rs::real_serve_makes_no_outbound_connection_while_idle` (real binary, Linux `/proc` socket probe) | proven |
| 6 | CA-key-leakage: the CA private key appears in no API body, no project-dir file and not in the OpenAPI document | `crosswire-server/tests/gates.rs::ca_key_never_leaves` (with a stored rule set, so the walk covers a populated `GET /api/v1/rules` and `GET /api/v1/rules/export`, and a `POST /api/v1/rules/test` preview body; the project directory it scans holds the saved rules and intercept rules) | proven |
| 7 | loopback-spelling relay refusal: after resolution and after unwrapping IPv6 transition forms (IPv4-mapped, SIIT, IPv4-compatible, NAT64 incl. local-use `64:ff9b:1::/48`, 6to4, Teredo), never-allowlistable refusal of unspecified (`0.0.0.0/8`, `::`), multicast (`224.0.0.0/4`, `ff00::/8`), broadcast, cloud metadata and credential addresses (`169.254.169.254`, `100.100.100.200`, ECS `169.254.170.2`, EKS Pod Identity `169.254.170.23`/`fd00:ec2::23`, Azure `168.63.129.16`, `fd00:ec2::254`, `fd20:ce::254`) and names (`metadata.google.internal`, `metadata`, refused before DNS), and own listener ports (proxy and API, both gates) on loopback, link-local or any address the host owns; allowlistable refusal of loopback and link-local; every resolved address checked, empty resolution refused | `crosswire-client/tests/gate.rs::spellings_that_resolve_to_refused_ranges_are_refused`, `::gate_refuses_after_resolution`, `::own_ports_are_refused_on_loopback_even_when_allowlisted`, `::refuses_new_ranges_in_every_spelling`, `::allowlist_cannot_exempt_metadata_multicast_or_own_ports`, `::allowlisted_name_resolving_to_metadata_is_refused`, `::metadata_host_names_are_refused_before_resolution`, `::empty_resolution_is_unresolved`, `::every_resolved_address_is_checked`, `::private_and_cgnat_and_ula_are_allowed`, `::own_port_on_local_interface_is_refused`, `::more_credential_endpoints_are_metadata`, `::allowlisted_name_resolving_to_ecs_credentials_is_refused`, `::own_port_on_link_local_is_refused_even_when_allowlisted`; `crosswire-client/tests/gate_transition.rs::canonical_unwraps_transition_forms`; `crosswire-client/tests/transport_tls.rs::metadata_host_name_is_refused_without_a_lookup`; `crosswire-server/tests/gates.rs::allowlisted_api_port_is_refused_by_proxy_and_repeater` | proven |
| 8 | proxy origin-form refusal: an origin-form request to an unknown host is refused `400` | `crosswire-proxy/tests/front.rs::origin_form_to_unknown_host_is_refused_400` | proven |
| 9 | same-site cookie isolation: a page on another localhost port cannot read any route or the event stream | `crosswire-api/tests/gates.rs::another_localhost_port_cannot_read_any_route_or_events` | proven |
| 10 | host-421: a non-loopback `Host` is refused `421` on every route and the WS upgrade | `crosswire-api/tests/gates.rs::host_421` | proven |
| 11 | bootstrap single-use: a bootstrap token works once, then fails; it expires | `crosswire-api/tests/auth.rs::bootstrap_is_single_use_and_expires` | proven |
| 12 | non-loopback proxy-auth: a non-loopback proxy bind requires `--allow-non-loopback` and proxy auth | `crosswire-proxy/tests/config.rs::config_refuses_non_loopback_without_flag`, `::config_requires_auth_on_non_loopback`; `crosswire-proxy/tests/front.rs::non_loopback_bind_without_flag_fails`, `::proxy_auth_required_then_accepted` | proven |
| 13 | scope matrix incl. empty scope (§4.6): In/Out/Empty/HostMismatch verdicts drive history recording and the repeater's four cases | `crosswire-api/tests/gates.rs::scope_matrix_including_empty_scope` (repeater: empty/in/out + strict refusal); `crosswire-proxy/tests/intercept.rs::scope_state_is_recorded_on_history_exchanges` (history In/Out/Empty/HostMismatch); `crosswire-tools/tests/repeater.rs` (repeater verdicts and out-of-scope audit) | proven |
| 14 | redaction golden (§11.4): copy-as-curl (redacted), copy-raw and logs of a seeded project contain no seeded secret | `crosswire-server/tests/gates.rs::redaction_golden` | proven |
| 15 | bad-chain refusal and chained-upstream anchor (§11.9) | bad-chain refusal: `crosswire-client/tests/transport_tls.rs::verifies_ca_issued_leaf_and_refuses_unknown_chain` (unknown chain → `ClientError::Tls`), `::wrong_name_is_refused_under_webpki`; chained-upstream anchor: `crosswire-client/tests/transport_tls.rs::private_ca_leaf_refused_without_anchor_accepted_with_it` (same private-CA leaf refused under `webpki_roots()`, accepted under `with_extra_roots([that CA])`) | proven |
| 16 | hostile-project corpus (torn pack, zstd bomb, hostile SQLite and journal) | torn pack: `crosswire-store/tests/packs.rs::torn_tail_recovery`, `::frame_without_content_size_refused`, `::flipped_payload_byte_is_corrupt`, `::sweep_repairs_index_after_crash_between_truncate_and_cleanup`; zstd bomb: `::decompression_bomb_refused`; hostile SQLite: `crosswire-store/tests/hostile.rs::hostile_sqlite_schema_does_not_execute_on_open` (a planted trigger/view is refused on open with no code run); malformed journal: `::malformed_journal_is_skipped_without_panic_or_unbounded_alloc` (good record replays, bad records quarantined, an over-cap file size drives no allocation) and `crosswire-store/tests/project.rs::symlinked_journal_directory_is_refused` | proven |
| 17 | audit-completeness: every §9.4 audited action produces a row | `crosswire-server/tests/gates.rs::audit_completeness` (including `intercept.rules`, `rules.set`, `rules.enabled`, `rules.import` and `rules.export`); counts only, never rule text: `crosswire-api/tests/rules_import.rs::import_forces_disabled` and `::export_headers_and_round_trip` assert the import and export rows carry no name, pattern, replacement or comment, and `::import_validates_before_swap` that a refused import writes no `rules.import` row | proven |
| 18 | one hostile fixture per `Limits` row with flat RSS | `crosswire-proxy/tests/limits_rss*.rs` (0.2 adds `limits_rss_intercept.rs::response_intercept_hold_flat_rss` and `limits_rss_rules.rs::{rules_body_buffer_flat_rss, rules_output_growth_flat_rss}`, run in release by the final gate), `crosswire-store/tests/limits_rss_store.rs` (per-row ledger below) | **proven** — every memory-relevant row has a flat-RSS fixture with the hostile input far over its cap; every counter/timeout row is bounded by a refusal, not a buffer (see "Gate 18 ledger") |

## Gate 18 ledger: flat RSS per Limits row

Each memory-relevant row drives hostile input far over its cap and asserts both
the observable refusal and that anonymous RSS stays flat (`RssAnon` on Linux,
`phys_footprint` on macOS; the RSS leg SKIPs where no probe exists, and CI-Linux
is the gate). Every flat-RSS test is `multi_thread` (or samples on its own
thread) so the sampler really runs, and none holds the attacker volume itself.

| Row | Flat-RSS test |
|---|---|
| Parse rows: head size, header count, line length, max chunks, chunk-size line, trailer size | `crosswire-proxy/tests/limits_rss_parse.rs` |
| `capture_cap` | `crosswire-proxy/tests/limits_rss_body.rs::capture_cap_flat_rss` |
| In-flight `body_budget` | `crosswire-proxy/tests/limits_rss_body.rs::inflight_budget_flat_rss` |
| Until-close response | `crosswire-proxy/tests/limits_rss.rs::rss_flat_under_large_until_close_response` |
| Pack-body decompression (64 MiB bound) | `crosswire-store/tests/limits_rss_store.rs::pack_decompression_flat_rss` |
| Store write queue (spill, journal cap, gap) | `crosswire-store/tests/limits_rss_store.rs::store_queue_flat_rss` |
| `intercept_hold` (requests) | `crosswire-proxy/tests/limits_rss_intercept.rs::intercept_hold_flat_rss` |
| `intercept_hold` (responses, 0.2) | `crosswire-proxy/tests/limits_rss_intercept.rs::response_intercept_hold_flat_rss` |
| Match-and-replace body buffer (0.2; `intercept_hold.min(capture_cap)`, spill on cap) | `crosswire-proxy/tests/limits_rss_rules.rs::rules_body_buffer_flat_rss` |
| Match-and-replace output growth (0.2; body output ≤ max(input, hold limit) + 1 MiB, 10,000 hits per rule per message) | `crosswire-proxy/tests/limits_rss_rules.rs::rules_output_growth_flat_rss`; the engine bounds are unit-tested in `crosswire-rules/tests/limits.rs::{empty_match_hits_capped, body_output_capped_leaves_input, growth_does_not_compound_across_rules}` |
| Match-and-replace recorded diffs (0.2; 1 MiB per message, then a `diffs-truncated` marker) | `crosswire-recorder-tests/tests/rules_diffs.rs::diffs_truncated_past_1_mib`. The body stage charges its diff copies to the same 1 MiB while the rules run, so 256 rules each matching a whole 4 MiB body copy nothing past it (one marker, then changes without bytes; what is recorded is unchanged): `crosswire-rules/tests/limits.rs::{body_diff_copies_charged_to_the_diff_budget, whole_body_rules_copy_nothing_past_the_default_budget}`, `crosswire-proxy` `record::tests::a_marker_from_the_rules_ends_the_kept_diffs` |

Rows bounded by a counter or refusal, not a buffer (no per-row RSS fixture; an
attacker cannot make these grow memory because they hold no attacker bytes or
cap their state by count):

| Row | Why it is not a memory-growth surface |
|---|---|
| Pending CONNECT | an atomic counter; past `max_pending_connect` the connection is refused at accept before any buffer exists |
| Per-IP connections | a per-peer-IP count (non-loopback only); past `max_per_client_ip` the accept is refused |
| Max connections | an `AtomicUsize` counter (`active`) checked at accept; past `max_connections` the accept is refused and the socket closed, never buffered or queued |
| SNI length | a length check on a fixed-size parsed field; over-long names are rejected, never stored |
| DNS timeout | a deadline on the lookup; holds one pending future, no attacker bytes |
| TLS-handshake timeout | a deadline per handshake; a stalled peer is dropped at the timeout |
| Handshake rejection | a per-host sliding-window counter in a bounded LRU (1,024 hosts, at most `rejections_per_window` timestamps each); reaching the threshold reports once per window and holds no attacker bytes |
| Leaf-cert LRU / mint | a fixed-capacity LRU of issued leaf certs, so the cache cannot grow past its capacity |
| Match-and-replace rule set (0.2) | refused before compile: 256 rules, a 4 KiB pattern, a 64 KiB replacement, 1 MiB compiled per regex and 16 MiB for the set (`crosswire-rules/tests/validate.rs::{too_many_rules_rejected, regex_too_big_rejected, set_compiled_size_capped}`); a `POST /rules/import` body over 1 MiB is `413` before parsing (`crosswire-api/tests/rules_import.rs::import_over_1_mib_is_413`) |
| Redirect-follow | a hop counter on the repeater; the chain stops at the limit and each response is capture-capped |
| WS event buffer | one bounded `broadcast` ring shared by all receivers; a receiver that falls behind gets `RecvError::Lagged`, surfaced as `Event::Lagged`, rather than growing the ring |
| `audit.jsonl` cap | rotates to one prior generation at `audit_rotate_bytes`; disk, not memory |
| Journal disk cap | `journal_cap` bounds spilled bytes on disk; past it exchanges are dropped with a gap marker (exercised in `store_queue_flat_rss`) |

Deferred: the Content-Encoding decode-view row (the 100:1 ratio bound of
spec 11.6, a derived view with a banner) is deferred. The decode view is a v0.2a
feature and is not yet implemented; its flat-RSS test lands when it ships. The
store-side pack decompression bound is covered by `pack_decompression_flat_rss`.


## Supporting gate: authentication-failure rate limiting

Not a numbered §13 row, but part of the hardening the gates assume: ten
authentication failures per peer per minute trip a `429`, and every failure is
audited. Proven end to end, including the WebSocket first-frame path (closed in
Task 6), by `crosswire-api/tests/gates.rs::auth_failures_rate_limited_and_audited`
and, for the bootstrap path, `crosswire-api/tests/auth.rs::bootstrap_rate_limited_after_10_failures_and_audited`.

## Supporting gate: corpus coverage

Every `DiagnosticCode` must be exercised by at least one golden case in
`corpus/h1/cases`. Two independent checks enforce it:
`crosswire-h1/tests/corpus.rs::every_diagnostic_code_has_a_corpus_case` (Rust,
derives the expected set from `DiagnosticCode::ALL`, so a new code without a case
fails under `just test`) and `scripts/corpus-check.py` (pairing, schema and
coverage), run in CI on the ubuntu `check` job as `just corpus-check`.

## Audited actions (used by audit-completeness)

The exact action strings the code emits, each produced once by
`audit_completeness`:

`session.bootstrap`, `auth.fail`, `token.create`, `token.revoke`, `scope.set`,
`intercept.enabled`, `intercept.rules`, `rules.set`, `rules.enabled`,
`rules.import`, `rules.export`, `repeater.send`,
`repeater.send.out_of_scope`, `allow.add`, `cert.override.config`,
`browser.profile_reset`, `listener.bind`, `listener.stop`, `ca.generate`.

The match-and-replace actions (`rules.set` from `PUT /api/v1/rules`,
`rules.enabled` from `PUT /api/v1/rules/enabled`, `rules.import` from
`POST /api/v1/rules/import`, `rules.export` from `GET /api/v1/rules/export`)
record counts only: the rule count, for the switch `enabled` or `disabled`,
and for an import the mode and the imported and skipped counts; never a
rule's name, pattern, replacement or comment.

Three more actions are audited but are not in the list above, so
`audit_completeness` does not assert them: `enforce_scope_strictly` (written by
`PUT /api/v1/settings/enforce_scope_strictly`, result `enabled` or `disabled`),
`copy.curl` and `copy.raw` (copy-as-curl and copy-raw), and `preview.mint` (a
preview token).

## Notes

- The `idle-egress` gate reads a connect counter and a DNS counter added to
  `crosswire_client::Transport` (`connect_count()`, `dns_count()`); they only
  advance when the transport actually dials or resolves, so an idle run leaves
  them at zero.
- The `idle-egress` gate is scoped to the in-process repeater `Transport`, the
  single primitive every upstream dial and DNS lookup goes through. The test
  builds the API over that transport and watches its counters; it does not run
  the full `crosswire serve` binary. The test idles for about 10 seconds. The
  real-binary counterpart spawns `crosswire serve`, opens a session and the event
  stream, and asserts via `/proc/<pid>/{fd,net/*}` that the process holds no
  established non-loopback TCP connection (and no connected non-loopback UDP
  socket) over a 6 second idle window. It skips on non-Linux hosts; the probe's
  row parser is unit-tested on every host.
- The route-auth, cookie-isolation and host-421 gates walk the committed
  OpenAPI document (`crosswire_api::document()`), so a new route cannot escape
  the walk without also appearing in the document the snapshot test guards.
- `/api/v1/events` is excluded from the plain route-auth walk because it
  authenticates inside its handler (it may defer to a first-frame bearer); its
  refusals are covered by the cookie-isolation, host-421 and rate-limit gates.

## Performance gates (spec §13)

Two of the §13 performance targets were **not met at 0.1.0** and shipped
**REPORT-ONLY** ([ADR-0006](adr/0006-performance-gates-0-1-0.md)). In 0.1.1 the
History list is virtualised and the UI frame/filter gate **asserts** at 100k
rows in CI. In 0.1.2 the ingest target is met on the reference machine
([ADR-0007](adr/0007-ingest-batching-and-hashing.md)). The harness wiring is in
[bench/README.md](../bench/README.md). Numbers are from the
reference maintainer machine (MacBook Air M2, 8 GiB, macOS), release builds,
headless Chromium.

| §13 target | Harness | Measured | Status |
|---|---|---|---|
| Ingest >= 2,000 exchanges/s at the 60/30/9/1 body mix (the 1 % bucket 1-8 MiB uniform) | `crosswire-store/tests/perf_ingest.rs` (`CROSSWIRE_PERF_ASSERT=1 CROSSWIRE_INGEST_RUNS=3 CROSSWIRE_INGEST_WINDOW_SECS=10`, release, `--test-threads=1`) | 0.1.2, 3 x 10 s on a cool machine (AC power, Low Power Mode off): 3023 / 3482 / 3295/s, median 3295, 314-361 MB/s. Before (0.1.1 writer on `sha2` 0.11): median 924/s; 0.1.0: about 700/s | **Met** (gate: median of 3 >= 2,000, every run >= 1,800, M2 only). MB/s, the `typical` mix and the Linux VM are report-only; the body mix, run validity and a 300/s floor always assert |
| UI: no frame > 32 ms over a 10 s scroll | `ui/e2e/perf-scroll.spec.ts` (`just ui-perf`, `scripts/ui-perf.sh`, seeded by `crosswire-store/examples/seed_project.rs`; CI `ui-perf` job on ubuntu; one retry of the whole measurement on the same serve and session, a retried pass reported as `flaky`) | 0.1.1 virtualised list, 100k rows, 5 local runs: max frame 16.8 ms in all (no frame over 32 ms), p99 16.8 ms; DOM rows 37 against a bound of 50 (2 x 21 visible + 8); 35 auto-loaded pages, 3,600 rows. An earlier round without the settle-before-measure step had one run with a single 33.3 ms frame. Before (0.1.0, not virtualised): max 200 ms | **ASSERTED** at 100k: max frame <= 32 ms, DOM rows <= 2 x visible + OVERSCAN, pages loaded >= 1, rows loaded >= 1,000. 1M stays report-only (maintainer) |
| UI: filter applied in < 300 ms | same | 10 to 27 ms (5 runs); one 194 ms outlier in an earlier round | **ASSERTED** at 100k (< 300 ms) |
| Peak anonymous RSS < 500 MB at 1M rows | `crosswire-store/benches/history.rs` via `scripts/perf-gate.sh` | 21 MB | met, asserted at 1M by `just perf` |
| First capture visible in the UI in < 2 minutes | `ui/e2e/first-capture-ui.spec.ts` (`just first-capture-ui`, CI ubuntu) | 5 to 14 s in maintainer runs | met, asserted (limit 120 s) |

The 0.1.0 frame miss had one cause: the History table was not virtualised, so
every loaded row stayed in the DOM (about 3.8k rows at 100k). 0.1.1 renders only
the rows in view plus 8 above and below, and the gate asserts the spec's
acceptance bound on it (2 x visible + 8). The 0.1.0 ingest miss was mostly
batching, not CPU: at about 106 KB per exchange the 64 MiB queue holds fewer
exchanges than the 1,000-exchange batch trigger, so batches waited out the
250 ms timer and the writer sat idle about half the time. 0.1.2 closes a batch
at 32 MiB of queued bytes, stops building a discarded base64 JSON copy of each
body and hashes each pack body once, with no format change and the same
durability; the target was not lowered (ADR-0007).
