# Performance ledger (spec §13)

Which harness covers which §13 gate, and how each is wired. **`just perf`** is
the maintainer reference run (full scale, asserting where marked, run on the
reference machines). **`just perf-smoke`** is what CI runs on the ubuntu `check`
job: it proves everything builds and runs and that the gross floors and hard
invariants hold, and it asserts none of the hardware-sensitive reference
numbers. The 1M ingest/UI runs are maintainer-only (slow, several GB of disk).

| §13 gate | harness | target | `just perf` (maintainer) | `just perf-smoke` (CI) |
|---|---|---|---|---|
| Added latency | `crates/crosswire-proxy/tests/perf_added_latency.rs` | p50 delta < 2 ms | ASSERTED (p50); p99 reported (contention-dominated in-process, `oha` is authoritative) | report-only |
| Throughput | `crates/crosswire-proxy/tests/perf_throughput.rs` | >= 5,000 req/s (+ SNI-tunnel row) | ASSERTED | report-only |
| History queries / RSS | `crates/crosswire-store/benches/history.rs` via `scripts/perf-gate.sh` (Plan 6) | p95 < 50 ms warm / < 500 ms cold; RSS < 500 MB at 1M | ASSERTED at 1M | asserted at 100k with loose bounds, plus EXPLAIN QUERY PLAN tests |
| Ingest | `crates/crosswire-store/tests/perf_ingest.rs` | >= 2,000 exchanges/s (median of 3 x 10 s; each run >= 1,800) | target met on the M2 (median 3,295/s, min 3,023, 314-361 MB/s; was ~924 before 0.1.2); run with `CROSSWIRE_PERF_ASSERT=1 CROSSWIRE_INGEST_RUNS=3 CROSSWIRE_INGEST_WINDOW_SECS=10`; MB/s and the `typical` mix report-only | not run |
| UI frame / filter | `ui/e2e/perf-scroll.spec.ts` via `just ui-perf` | frame <= 32 ms, filter < 300 ms, DOM rows <= 2 x visible + 8 | ASSERTED at 100k in CI (own `ui-perf` job, ubuntu, one retry); 1M report-only (maintainer) | not run (the `ui-perf` job asserts instead) |

`oha` (run as a separate process, see the last section) is the authoritative
cross-check for the added-latency p99 and for throughput; the in-process
harness numbers are the regression guard. `oha` is documented only: it is not a
repo or CI dependency.

# History benchmark baseline

The named history queries (spec §13) over a deterministic synthetic project,
measured by `crates/crosswire-store/benches/history.rs`:

```sh
# bench-sized (100 000 rows, criterion sampling plus the SUMMARY block)
cargo bench -p crosswire-store --features synthetic --bench history
# the 1 000 000-row gate (few runs per query; the load alone is ~3 minutes)
CROSSWIRE_BENCH_QUICK=1 CROSSWIRE_BENCH_N=1000000 \
  cargo bench -p crosswire-store --features synthetic --bench history
```

The bench prints `SUMMARY ...` lines (p95 per query, warm and cold, scroll
time, anonymous RSS start and peak). Targets: structured queries p95 < 50 ms
warm and < 500 ms cold; peak anonymous RSS < 500 MB at 1 000 000 rows.

* Warm: repeated on the pooled, already-open reader connection.
* Cold: pooled connections dropped before each run, so a fresh connection with
  an empty SQLite page cache. The OS page cache is not dropped.
* RSS is anonymous memory only (`RssAnon` on Linux, `phys_footprint` on macOS),
  never `VmRSS`, so the mmap'd database file is excluded.

## Reference machine: MacBook Air (Mac14,2), Apple M2, 8 cores, 8 GiB, macOS

Measured 2026-10-27, seed 7, release profile. The 100 000-row table below predates the v5 index change (schema v4).

### N = 100 000 (200 warm and 20 cold runs per query)

| query | kind | warm p95 (ms) | cold p95 (ms) |
|---|---|---|---|
| host | structured | 4.0 | 3.0 |
| status>=500 and POST | structured | 17.1 | 22.2 |
| min_resp_len=1048577 | structured | 30.9 | 64.6 |
| tag=Y | structured | 12.0 | 7.0 |
| in-scope | structured | 6.7 | 3.7 |
| path_contains | path scan | 2.6 | 24.2 |
| path_regex | path scan | 23.4 | 34.1 |

Scroll (10 pages of 200): 11.2 ms. Peak anonymous RSS 102 MB (includes
criterion's own sampling buffers). Load 13.3 s.

### N = 1 000 000 (quick mode: 8 warm and 4 cold runs, so p95 is the max)

Schema v5 (covering `method_status` and `resp_len` indexes). All structured
queries meet the targets (warm < 50 ms, cold < 500 ms).

| query | kind | warm p95 (ms) | cold p95 (ms) |
|---|---|---|---|
| host | structured | 2.4 | 2.6 |
| status>=500 and POST | structured | 0.20 | 0.50 |
| min_resp_len=1048577 | structured | 0.95 | 1.6 |
| tag=Y | structured | 9.7 | 10.4 |
| in-scope | structured | 2.2 | 3.9 |
| path_contains | path scan | 1.7 | 4.2 |
| path_regex | path scan | 2.1 | 7.2 |

Scroll (10 pages of 200): 1.6 ms. Peak anonymous RSS 21 MB (bound 500 MB).
Load 260 s.

History of the fix: with the v3 index `(req_method, resp_status, ulid)` the
`status>=500 and POST` query took 12 188 ms warm at 1M (temp b-tree sort after
fetching ~12 300 rows from the 5 GB primary tree). Reordering to
`(req_method, ulid, resp_status)` removed the sort (73 ms) but SQLite still
did a primary-tree lookup for every scanned entry; covering the list columns
brought it to 0.2 ms. `resp_len` had the same shape (34 to 49 ms, then the
planner flipped to a primary-key scan at 1M, 42 ms); it is covered too and
pinned with `INDEXED BY` (0.95 ms).

The 1 000 000 numbers are a single local quick-mode run on the reference
machine; the maintainer's full-gate run replaces them.

# Proxy added-latency gate (spec §13)

The proxy's steady-state **added** latency on the realistic HTTPS hot path
(MITM TLS on, recording on), measured by
`crates/crosswire-proxy/tests/perf_added_latency.rs` with the in-process load
harness (`crates/crosswire-proxy/tests/load/mod.rs`, `drive_mitm`):

```sh
# Report-only (CI smoke): runs, prints the SUMMARY line, never asserts.
cargo test --release -p crosswire-proxy --test perf_added_latency -- --nocapture
# Maintainer gate: additionally asserts delta < 2000 us.
CROSSWIRE_PERF_ASSERT=1 \
  cargo test --release -p crosswire-proxy --test perf_added_latency -- --nocapture
```

The gate drives 64 keep-alive connections issuing back-to-back origin-form
`GET /` for a 16 KiB response body over client TLS, once straight to a TLS echo
upstream and once through a real MITM proxy that mints a leaf, relays and
records; the per-connection TLS handshake and `CONNECT` setup (plus a
32-request warmup) are excluded from the samples. The `SUMMARY` line prints
both the p50 and p99 deltas; the maintainer gate **asserts on the p50 delta**
(`p50_proxy − p50_direct < 2 ms`, the intrinsic per-request proxy overhead).
Always built **`--release`** — debug rustls/ring crypto is ~20x slower and
meaningless here.

## Reference machine: MacBook Air (Mac14,2), Apple M2, 8 cores, 8 GiB, macOS

Measured 2026-10-28, release profile, 2 s per path.

| metric | direct | via MITM proxy | added (proxy − direct) |
|---|---|---|---|
| **p50 (asserted)** | ~0.73 ms | ~2.55 ms | **~1.8 ms — under the 2 ms target** |
| p99 (reported) | ~1.1–3.4 ms | ~4.3–5.9 ms | ~2.5–4.6 ms (contention-dominated) |
| throughput | ~55–87k rps | ~20–24k rps | — |

The **p50 added latency is a stable ~1.8 ms** across runs and is the asserted
baseline. The **p99 is contention-dominated in-process; see the `oha`
maintainer gate** — it is reported only, not asserted. Four back-to-back runs
gave p99 deltas of 2.48 / 3.24 / 4.57 / 3.10 ms (high run-to-run variance)
while p50 held ~1.8 ms.

### 0.2 before/after ledger (no-rules, no-hold path)

0.2's own budget for the no-rules, no-hold path is **±0.05 ms of the
before-median** (on top of the asserted < 2 ms). Same machine, AC power, Low
Power Mode off, each run alone with `CROSSWIRE_PERF_ASSERT=1`; the test binary
is built first so no run follows a cold release build.

| build | p50 delta runs (µs) | median | throughput (MITM) | notes |
|---|---|---|---|---|
| **0.2 baseline**: `8e8c99e` (proxy sources as at `bf69ed5`), 2026-11-24 | 1064 / 1070 / 1618 | **1070** | 31,043 req/s | a first run straight after the cold release build gave 2072 (proxy at half its later rate) and is excluded |
| after 0.2 T1 (response hold hook, exchange tag, response diffs) | 1053 / 1111 / 1177 | **1111** (+41) | 36,596 req/s | within ±0.05 ms; every run < 2 ms |
| **after M-a** (`cffa629`: T1–T5, response intercept), 2026-12-01 | 1463 / 1026 / 1029 | **1029** (−41) | 23,506 / 30,621 req/s | within ±0.05 ms; every run < 2 ms. The first latency run (straight after Spotlight indexing settled) is the high one, as in the baseline row; two throughput runs back to back, both well over 5,000 |
| **after M-b**, rules master on with an empty set (`CROSSWIRE_PERF_RULES=empty`; `4ae2560`: T6–T10 plus review fixes), 2026-12-02 | 1101 / 1167 / 1103 | **1103** (+33) | 34,980 req/s | within ±0.05 ms; every run < 2 ms. Runs started at 1-min load < 4, AC, Low Power Mode 0 (the 5- and 15-min loads were still settling from earlier builds) |
| after M-b, rules loaded with the master switch off (`CROSSWIRE_PERF_RULES=off`: the head20 and body5 rules, switch off) | 1155 / 1081 / 1091 | **1091** (+21) | — | within ±0.05 ms; every run < 2 ms |
| **final 0.2 gate**, rules master on with an empty set (`CROSSWIRE_PERF_RULES=empty`; main at `2a37e49`, all of 0.2), 2026-12-07 | 1070 / 1046 / 1090 | **1070** (+0) | 34,799 req/s | within ±0.05 ms; every run < 2 ms. AC, Low Power Mode 0, 1-min load < 3.4 at each run (direct p50 632-659 µs, steady). An earlier attempt under heavy Spotlight load was discarded as invalid |

#### M-b rule loads (not the no-rules budget)

| load | p50 delta (µs) | throughput (MITM) | gate |
|---|---|---|---|
| `head20`: 20 header rules, 10 per side, every field line scanned, one header added per side | 1217 | 32,876 req/s | asserted: p50 < 2 ms and ≥ 5,000 req/s, both met |
| `body5`: 5 response-body rules, every 16 KiB body buffered | 1285 | 31,416 req/s | report-only |


Why the p99 is not the bound here: this is an *in-process, closed-loop*
measurement — the load generator, the proxy and the TLS upstream all share one
4-worker Tokio runtime on an 8-core box, driven back-to-back (max-rate), and
the `TestSink` records synchronously under a single mutex (full 16 KiB body
clones), unlike the production async queue→writer. So the proxy path saturates
the machine and its p99 reflects in-process queueing and lock contention, not
intrinsic per-request latency. The **authoritative §13 p99 < 2 ms added-latency**
figure is a maintainer-run `oha`-vs-direct measurement against a standalone
`crosswire serve` (separate-process load generator, real async writer) on the
reference machines, wired in a later task (Task 5).

# Proxy throughput gate (spec §13)

The proxy must sustain **>= 5,000 req/s** with MITM TLS on and recording on,
measured by `crates/crosswire-proxy/tests/perf_throughput.rs` with the same
in-process harness (`drive_mitm`): 64 keep-alive client-TLS connections issuing
back-to-back `GET /` for a 16 KiB body through a `CONNECT` tunnel for 3 s, which
saturates the proxy. Always run **`--release`** (debug TLS crypto is ~20x
slower). Run the two tests serially (`--test-threads=1`) so they do not contend
for the same cores:

```sh
# Report-only (CI smoke): prints the SUMMARY rows, never asserts throughput.
cargo test --release -p crosswire-proxy --test perf_throughput -- --nocapture --test-threads=1
# Maintainer gate: additionally asserts MITM >= 5000 req/s.
CROSSWIRE_PERF_ASSERT=1 \
  cargo test --release -p crosswire-proxy --test perf_throughput -- --nocapture --test-threads=1
```

| row | what | asserted |
|---|---|---|
| `throughput_mitm_at_least_5k` | MITM + recording on (`recorded > 0` always asserted) | `>= 5000 req/s` under `CROSSWIRE_PERF_ASSERT=1` |
| `throughput_sni_tunnel` | SNI passthrough tunnel, no cert minted (reference) | no |

## Reference machine: MacBook Air (Mac14,2), Apple M2, 8 cores, 8 GiB, macOS

Measured 2026-10-28, release profile, 64 connections, 3 s.

| row | req/s | p50 | p99 |
|---|---|---|---|
| MITM + recording | ~25,200 | ~2.4 ms | ~3.7 ms |
| SNI passthrough tunnel (reference) | ~43,200 | ~1.4 ms | ~2.1 ms |

Caveat: load generator, proxy and upstream share one 4-worker runtime and the
`TestSink` records synchronously, so these in-process figures are a
conservative floor; the authoritative throughput is the maintainer `oha` run
against a standalone `crosswire serve` (Task 5).

# Store ingest gate (spec §13)

The store must sustain **>= 2,000 exchanges/s** committed through the real
writer path at the §13 body mix, measured by
`crates/crosswire-store/tests/perf_ingest.rs`. It submits through the same
`ExchangeSink::submit` the proxy uses (bounded queue, then the OS writer
thread, default config: `BEGIN IMMEDIATE`, a batch commits after 250 ms, 1,000
exchanges or 32 MiB of queued bytes, whichever comes first), not the synthetic
bulk insert. Bodies follow the §13 mix `s13` (60 % < 4 KiB, 30 % 4-64 KiB,
9 % 64 KiB-1 MiB, 1 % 1-8 MiB uniform), unique and incompressible; the test
asserts the submitted proportions are within tolerance. The rate counts
**committed** exchanges only: `Event::Committed` ids are counted by a
subscriber (also used as flow control so the queue never overruns into the
journal-spill path: at most 9,000 exchanges / 56 MiB in flight), the writer is
drained, the total is cross-checked against `count(*) ... state = 'committed'`
in the database, and the rate is committed over the wall time from the first
submit to the last commit (the submit window plus the final drain). Always
**`--release`**.

The reference run (the only invocation whose numbers count), on the M2, on AC
power, with **Low Power Mode off** (`pmset -g | grep lowpowermode` prints
`lowpowermode 0`), nothing else heavy running, and a **cool** machine:

```sh
CROSSWIRE_PERF_ASSERT=1 CROSSWIRE_INGEST_RUNS=3 CROSSWIRE_INGEST_WINDOW_SECS=10 \
  cargo test --locked --release -p crosswire-store --test perf_ingest -- --nocapture --test-threads=1
```

Knobs (read by the harness only, never by the library):
`CROSSWIRE_INGEST_RUNS` (default 1; each run on a fresh project, 5 s apart,
then a `SUMMARY ingest-gate median=… min=… runs=…` line),
`CROSSWIRE_INGEST_WINDOW_SECS` (default 3), `CROSSWIRE_INGEST_MIX` = `s13`
(default) | `typical` (70/25/4.5/0.5, the large bucket 1-4 MiB, half the bodies
compressible text; a proposal, report-only). Adding `--features stage-timing`
prints a per-stage `STAGES` table of the writer's time; asserted numbers always
come from a build without the feature. A run whose generator was busy for more
than 80 % of the window (`gen_busy_pct`) measured the harness, not the writer,
and **fails as invalid**. Each run prints a `SUMMARY ingest` line (committed,
secs, rate, mb_per_s, mix, gen_busy_pct). The test always asserts the body mix
and a gross-regression floor of 300 exchanges/s (release builds). The rate
assertion against the gate below is switched on under `CROSSWIRE_PERF_ASSERT=1`
by the gate commit that follows these measurements (plan T4); until then the
gate is read from the `SUMMARY ingest-gate` line.

**Status: target met on the reference machine** (0.1.2,
[ADR-0007](../docs/adr/0007-ingest-batching-and-hashing.md), closing the ingest
half of [ADR-0006](../docs/adr/0006-performance-gates-0-1-0.md)). The gate is
median of 3 runs >= 2,000/s and every run >= 1,800/s, 10 s windows, `s13` mix,
M2 only; `mb_per_s` and the `typical` mix are report-only, and so is the
4-vCPU Linux VM until it has a baseline.

## Reference machine: MacBook Air (Mac14,2), Apple M2, 8 cores, 8 GiB, macOS

Measured 2026-11, release profile, `s13` mix, 3 x 10 s, the invocation above
(AC power, Low Power Mode off, cool machine).

| build | runs (exchanges/s) | median | min | body MB/s | notes |
|---|---|---|---|---|---|
| 0.1.0 (`sha2` 0.10, software SHA-256), 2026-10-29 | 698 / 708 / 722 (3 s windows) | ~708 | 698 | ~65 | the ADR-0006 miss |
| before: 0.1.1 writer on `sha2` 0.11 (`0f144c0`) | 818 / 1016 / 924 | **924** | 818 | 88-108 | `writer_busy_pct` ~50; `typical` median 2459 (2459 / 2676 / 1986), report-only |
| **after: 0.1.2 writer** | 3023 / 3482 / 3295 | **3295** | 3023 | 314-361 | `gen_busy_pct` 11-12; **target met** (>= 2,000 median, >= 1,800 each run) |

Per step (medians of a separate `--features stage-timing` run, same
invocation; the instrumented build reads a little differently from the plain
one, e.g. 1048 for the baseline):

| step | stage-timing median | what moved |
|---|---|---|
| baseline (`0f144c0`) | 1048 | writer busy ~50 % of the wall time; JSON encode ~30 % and double hashing ~22 % of writer time |
| stop base64-encoding bodies into discarded JSON (`7299da3`) | 1148 | `json` 30 % -> 2 % of writer time |
| hash each pack body once (`562d30a`) | 1382 | second SHA-256 pass (`sha_append`) -> 0 |
| close a batch at 32 MiB of queued bytes (`e7d4221`) | 3104 | writer busy 36-42 % -> 94-97 % |

Why the batch threshold mattered most: at ~106 KB per `s13` exchange, the
64 MiB queue (and the harness's 56 MiB in-flight cap below it) holds only
~530-600 exchanges, fewer than the 1,000-exchange batch trigger. Every batch
therefore waited out the 250 ms timer while the producer was blocked on a full
queue, and the writer sat idle about half the time, so cutting writer CPU alone
could not raise the rate. The new `StoreConfig::batch_bytes_max` (default
32 MiB, half the queue budget) closes a batch early; it was chosen from a sweep
of 4, 8, 16, 24, 32 and 48 MiB (48 MiB nears the in-flight cap and the idle
gap returns). It only ever makes a batch smaller, so the 250 ms / 1,000 loss
window of ADR-0002 still bounds it.

The in-process SHA-256 probe (`SUMMARY sha256`) reads ~2,100 MB/s on the M2:
`sha2` 0.11 already uses the ARMv8 SHA instructions, so no hardware-SHA change
was needed. The on-disk format is unchanged (SHA-256 everywhere, zstd level 3,
stored JSON byte-identical to 0.1.1, the 0.1.0 fixture opens).

**Thermal caveat:** the M2 is fanless. A warm machine measured about 2,400/s
at the same commit, still above the target but with far less headroom; take
the gate on a cool machine, on AC power, with Low Power Mode off, or the
numbers are not comparable with this table.

# UI frame-time and filter-latency trace (spec §13)

The history view must stay smooth at 1M rows: **no animation frame > 32 ms**
during a 10 s scroll, and a filter applied in **< 300 ms**. Measured by
`ui/e2e/perf-scroll.spec.ts` against a REAL `crosswire serve` on a seeded
synthetic project (`scripts/ui-perf.sh` builds, seeds via the
`crosswire-store` `seed_project` example behind the `synthetic` feature,
serves, and runs Playwright). Frames are sampled PASSIVELY: an in-page
`requestAnimationFrame` collector records timestamp deltas and reads no layout;
the scroll is real wheel events from outside the page, and the list
auto-loads its pages. Then `host = api.example.com` is applied and timed from the
click until every rendered row is that host.

```sh
# Default 100,000 rows, asserting; prints the SUMMARY ui_perf line.
just ui-perf
# Maintainer size: 1M rows, report-only (seeding ~6 min, serve opens it in
# ~2 min, ~5 GB).
CROSSWIRE_UI_PERF_ROWS=1000000 just ui-perf
```

**Status: ASSERTED at <= 100k rows, report-only above** (0.1.1, closing the
UI half of [ADR-0006](../docs/adr/0006-performance-gates-0-1-0.md)). The
History list is virtualised: only the rows in view plus `OVERSCAN` (8) above
and below are in the DOM, between two spacer rows, and the next keyset page
auto-loads as the window nears the loaded end. The driver therefore sends only
wheel events (no Load-more clicks) and counts pages from the network
(`GET /api/v1/exchanges?…after=…`). With `CROSSWIRE_UI_PERF_ASSERT=1`
(`scripts/ui-perf.sh` defaults it to 1 at <= 100k rows and 0 above; an
explicit value wins) the spec asserts:

- max frame <= 32 ms over the 10 s scroll (first delta excluded),
- filter applied in < 300 ms,
- DOM rows <= `2 x visible_rows + OVERSCAN` (the spec's acceptance bound;
  the exact window size, `visible_rows + 2 x OVERSCAN`, is pinned by the
  vitest window math and `history-virtual.spec.ts`), where `visible_rows` is
  `ceil(list.clientHeight / rowH)` read after the scroll, and at least one row,
- `pages_loaded >= 1` and `loaded_rows >= 1,000` (auto-load ran and the scroll
  went deep),

plus the always-on gross floors (max frame < 2 s, filter < 5 s). Frames are
sampled only after the first page has rendered, the network is idle and two
frames have passed (mount is not measured); page fetches during the scroll are
inside the window. CI runs it at
100k rows in its own `ui-perf` job on ubuntu (30 min timeout) with one
Playwright retry (`playwright.perf-scroll.config.ts`). The retry re-runs the
whole measurement in a fresh page against the same `serve`, project and
session: the single-use bootstrap token is exchanged once in the config's
global setup (`ui/e2e/perf-scroll.setup.ts`) and the session is loaded as
Playwright `storageState` from a 0600 file in the script's temp directory,
which its exit trap removes. A pass on the retry is reported as `flaky`, and the
first attempt's failure stays in the log; it is a signal to read, not a pass to
ignore. Two failed attempts fail the job. The
1M maintainer run (`CROSSWIRE_UI_PERF_ROWS=1000000 just ui-perf`, and the UI
step of `just perf`) stays report-only but is expected to meet the same
numbers. The SUMMARY line adds `slow_frames` (index:ms of each frame over
32 ms, or `none`), `pages_loaded`, `loaded_rows`, `visible_rows` and
`dom_row_bound`, so CI logs show the headroom.

The numbers below before the 0.1.1 row are the non-virtualised list, kept for
the record.


## Match-and-replace engine (spec §6)

`cargo bench --locked -p crosswire-rules --bench apply` (criterion), M2, AC
power, Low Power Mode 0, 2026-12-02, `4ae2560`:

| row | median | target | result |
|---|---|---|---|
| 20 header rules on a 1 KiB request head (6 hit, one adds a line) | 37.9 µs | < 25 µs | **missed** (see below) |
| 5 regex body rules on 64 KiB | 291.7 µs | < 1 ms | met |
| `(a\|aa)*c` 1 MiB / 4 MiB | 0.70 ms / 2.81 ms (ratio 4.0) | < 250 ms, ratio ≤ 5 | met |
| `.*.*.*=` 1 MiB / 4 MiB | 0.67 ms / 2.86 ms (ratio 4.2) | < 250 ms, ratio ≤ 5 | met |
| `x*` (empty match, hit cap) 1 MiB / 4 MiB | 0.33 ms / 0.36 ms (ratio 1.1) | < 250 ms, ratio ≤ 5 | met |

The head row misses its target. A breakdown in a release build: the 14
rules that match nothing cost 6.2 µs together; the 6 that hit cost 29 µs,
about 4.8 µs each, of which about 3 µs is the mandatory re-parse of the edited
1 KiB head (`apply_edits`; a bare `crosswire-h1` parse of that head is 2.9 µs)
and most of the rest is the framing-header comparison. The target is not
changed here; closing it needs a faster head parse or a proven-safe way to skip
the re-parse for value-only edits, and is open for a decision. The proxy-level
`head20` gate above (p50 < 2 ms, ≥ 5,000 req/s) holds.

## Reference machine: MacBook Air (Mac14,2), Apple M2, 8 cores, 8 GiB, macOS

Measured 2026-10-29, headless Chromium (Playwright 1.64), release server,
passive sampling.

| rows | max frame | p99 frame | frames > 32 ms | filter | DOM rows / nodes after scroll |
|---|---|---|---|---|---|
| 100,000 | 117 ms | 100 ms | 61 / 474 | 122 ms | 3,900 / 48,344 |
| 1,000,000 | 117 ms | 100 ms | 64 / 459 | 124 ms | 3,800 / 47,068 |
| 100,000, 0.1.1 virtualised (asserting gate) | 16.8 ms | 16.8 ms | 0 / ~602 | 10–27 ms | 37 (bound 50) / 895 |
| 1,000,000, 0.1.1 virtualised | not yet measured | — | — | — | — |

(The earlier forced-layout harness read 283 ms max frame; passive sampling
roughly halves it but the target is still missed by ~3.6x.)

Re-measured after the U2 History paging change (100,000 rows, real paging):
max frame 200 ms, p99 150 ms, 76 of 356 frames over 32 ms, filter 190 ms. The
frame target is still missed. The decision to ship 0.1.0 with this gate
report-only, and the 0.1.1 plan, are in
[ADR-0006](../docs/adr/0006-performance-gates-0-1-0.md).

# oha cross-check (authoritative p99 and throughput)

The in-process harness shares cores between load generator, proxy and
upstream, so its p99 is contention-dominated. For the authoritative added-latency
p99 and throughput on the reference machines, drive a standalone
`crosswire serve` from a separate process with [`oha`](https://github.com/hatoo/oha).
Maintainer-only and optional: `cargo install oha` yourself; it is not in
`Cargo.toml` or CI.

```sh
cargo build --release -p crosswire-server
BIN=target/release/crosswire
# Start the proxy (see scripts/ui-perf.sh for the full serve lifecycle; the CA
# dir must live outside the project). Note the printed proxy address.
$BIN serve --project /tmp/oha/proj --ca-dir /tmp/oha/ca \
  --api-bind 127.0.0.1:0 --proxy-bind 127.0.0.1:0 --bootstrap-file /tmp/oha/boot
# Any local HTTPS origin serving a 16 KiB body at / (the harness's shape).
# Baseline: straight to the origin, no proxy.
oha -z 10s -c 64 --no-tui --insecure https://127.0.0.1:8443/
# Through the proxy (MITM on, recording on); --insecure because the minted
# leaf chains to the Crosswire CA, not a system root.
oha -z 10s -c 64 --no-tui --insecure -x http://127.0.0.1:<proxy-port> https://127.0.0.1:8443/
```

Added latency is the difference of the two runs' p99 (and p50) latency columns;
throughput is the proxied run's requests/sec (target >= 5,000). Record the
reference-machine numbers next to the matching harness section above.
