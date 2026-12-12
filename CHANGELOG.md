# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.1](https://github.com/kalash33/crosswire/compare/v0.2.0...v0.2.1) - 2026-12-12

### Fixed

- Repeater no longer shows an empty response (0 B, no status) for a send to a
  fast target. The send returned as soon as the store accepted the exchange,
  before it was committed, so the response pane read it back too early and
  got nothing. `POST /api/v1/repeater/send` now answers once the exchange
  (and any redirect hops) is committed and readable, waiting at most 5
  seconds.
- History rows for traffic that arrives while the view is open now show
  their method, host, path and status. Live events carry only the exchange
  id, so these rows stayed blank until the list was reloaded. Once a row is
  committed, History now reads its summary back under the current filter,
  and drops it if the filter excludes it.
- Updated `serde_json` to 1.0.157 for RUSTSEC-2026-0649. Crosswire does not
  use `RawValue`, so it was not affected; the update keeps `cargo deny` clean.

## [0.2.0](https://github.com/kalash33/crosswire/compare/v0.1.2...v0.2.0) - 2026-12-05

### Added

- Response intercept. Intercept can now hold a response before it reaches the
  browser, edit its head and body, and forward or drop it. Tick **Intercept
  response** on a held request (Alt+R) to hold just that request's response, or
  turn on **Hold responses** in the Intercept rules to hold every response that
  is not skipped. Image, font, audio, video, CSS and JavaScript responses are
  skipped by default, and the list is editable. The new **On response timeout**
  setting chooses between forwarding and dropping a response that is held too
  long.
- Held responses appear in the Intercept queue with a `RESP` badge and their
  status code. The editor warns when a response has a `Content-Encoding` (edits
  apply to the encoded bytes) or is chunked (an edited body is sent as one
  chunk).
- The intercept API reports each held entry's `kind`, `status`,
  `content_encoding`, `tls` and `port`, and takes `intercept_response` on
  forward. The new rule fields (`skip_mime_types`, `hold_responses`,
  `response_on_timeout`) are optional, so existing clients keep working.
- Match and replace. Ordered rules rewrite the request or response start
  line, single header lines or the whole body, with a literal or a regex and a
  `$1`-style replacement. Rules apply to in-scope traffic by default, run once
  each in list order, and every change is recorded on the exchange with the
  rule that made it. After a body change the `Content-Length` is fixed and a
  chunked body is sent as one chunk. A rule that changes the framing headers
  closes the connection after the exchange. Compressed, streaming and
  over-4 MiB bodies are left alone and counted. The rules and their master
  switch are saved with the project; saving and switching them is audited.
- The **Match & replace** view: a rule list with per-rule hit and skip counts,
  an editor that shows validation errors next to the field, the master switch,
  reordering, and a disabled **Strip Accept-Encoding (in scope)** preset so
  body rules see uncompressed responses. Keys: Alt+N (new rule), Alt+E
  (switch the selected rule), Alt+Up and Alt+Down (move it), Ctrl+Enter (run
  the test). The status bar shows `M&R: N active` while rules are live.
- A rule test pane runs the unsaved rules on a recorded exchange or on pasted
  bytes and shows the output, each change and what every rule did, without
  sending or recording anything (`POST /api/v1/rules/test` in the API).
- History shows an **Edits** section under an exchange: every change made by
  a rule or an intercept edit, on either side, with the rule's name, the
  position and the bytes before and after.
- Rules can be exported as JSON (`GET /api/v1/rules/export`) and imported from
  that file or from a Burp Suite options file's match-and-replace rules
  (`POST /api/v1/rules/import`, append or replace). Imported rules always
  arrive disabled; Burp rules that cannot be mapped are listed with the
  reason. Imports and exports are audited with counts only.

### Changed

- Intercept rules are now saved with the project and survive a restart. Whether
  intercept is on is still not saved: it always starts off.
- A held request is now shown as it will be sent upstream: an origin-form
  target, without the proxy's own `Proxy-Authorization` and `Proxy-Connection`
  headers. Edits apply to that form.
- A held request or response whose browser connection closes now leaves the
  queue at once and is recorded as an error, instead of waiting for the hold
  timeout. Time spent held no longer counts towards the exchange's total time
  limit.
- An edited response whose body no longer matches its head's framing (or whose
  edit changes `Content-Length`, `Transfer-Encoding` or `Connection`) is sent as
  given, and the browser connection is closed after it.

- A redacted copy of a message now redacts the bytes of every change made by a
  match-and-replace rule or an intercept edit whole, since they can be a bare
  token the redaction policy would not recognise.

### Fixed

- Send to Repeater from a held HTTPS request now opens the tab with TLS on and
  the upstream's real port, instead of port 80 with TLS off.

## [0.1.2](https://github.com/kalash33/crosswire/compare/v0.1.1...v0.1.2) - 2026-11-23

### Changed

- Ingest is about three times faster at the product-spec §13 mix (60/30/9/1,
  1% of bodies 1–8 MiB): a median of 924 exchanges/s before, 2,900–3,300/s
  after (Apple M2, AC power; the target is 2,000/s). The writer no longer
  builds and discards a base64 copy of every body, hashes each pack body once,
  and closes a batch early when its queued bytes reach the new
  `StoreConfig::batch_bytes_max` (default 32 MiB), so large bodies no longer
  wait out the 250 ms batch timer. When and in what order anything becomes
  durable is unchanged, and so is the on-disk format: projects written by
  0.1.2 open with 0.1.1, and 0.1.0/0.1.1 projects open unchanged. See
  ADR-0007.
- The §13 ingest rate is now asserted by `just perf` on the reference machine
  (median at least 2,000/s, every run at least 1,800/s).
- Dependency refresh (minor and major upgrades that Dependabot does not take):
  - `ulid` 1.2.1 → 3.0.0 (`Ulid::new()` is now `Ulid::generate()`; the text
    form is unchanged).
  - `sha2` 0.10.9 → 0.11.1.
  - `rand` 0.9.5 → 0.10.4.
  - `tower-http` 0.6.11 → 0.7.1.
  - `base64` 0.22.1 → 0.23.1, with `default-features = false` and `std`.
  - `dirs` 6.0.0 → 7.0.0.
  - `webpki-roots` 0.26.11 → 1 (locked 1.0.10, the same 120 trust anchors).
  - `criterion` (dev) 0.5.1 → 0.8.2.
  - `rust-embed` 8.13.0 → 8.14.0 and `rustls-pki-types` 1.15.1 → 1.16.0
    (lockfile only).
  - Bundled SQLite stays 3.54.1 (`rusqlite` stays 0.41). No project-format
    or API-shape change, and ids are still written the same way; 0.1.0 and
    0.1.1 projects open unchanged.

### Fixed

- The API, the journal reader and the `token` CLI reject non-canonical ULID
  text (see Security).

### Security

- The API, the journal reader and the `token` CLI now reject non-canonical
  ULID text. The `ulid` crate accepts a 26-character id whose first character
  is above `7` by dropping the overflow bits, so one id had several spellings
  (`80000000000000000000000000` parsed as the nil id). No consumer could be
  exploited through this (storage keys and audit rows use the re-encoded id),
  so this is hardening. Lowercase ids are still accepted.
- `base64` 0.23 is taken with its default `simd-unsafe` engines off. Crosswire
  decodes no bulk base64 on a hot path, so the SIMD engines would add `unsafe`
  code it never calls.
- Root-certificate store changes now arrive as `webpki-roots` patch updates
  through Dependabot; see [Upstream trust store](SECURITY.md#upstream-trust-store).
- `url` 2.5.9 for RUSTSEC-2026-0592 (lockfile only).

## [0.1.1](https://github.com/kalash33/crosswire/compare/v0.1.0...v0.1.1) - 2026-11-17

### Added

- **UI performance gate** (§13): `just ui-perf` now asserts at 100k rows
  against a real `serve` on a seeded synthetic project: no frame over 32 ms in
  a 10 s wheel scroll, a filter applied in under 300 ms, at most
  2 × visible + overscan History rows in the DOM, and pages auto-loaded while
  scrolling. It runs on every push and pull request in its own ubuntu CI job,
  with one retry for shared-runner noise; the 1M-row run stays maintainer-only
  and report-only.

### Changed

- **Web UI, History**: the list is virtualised. Only the rows on screen plus a
  small overscan are in the DOM, whatever the number loaded; the next page
  loads as you scroll near the end (Load more is kept); the client holds at
  most 50,000 rows and then says so, with a note to narrow the filter.
  `Home`/`End` jump to the first/last loaded row and `PageUp`/`PageDown` move
  a screenful. On a first run in a window under 1600 px wide the list starts
  at 55% of the width (45% otherwise; a saved split still wins), and Host
  takes 40% of the width left for Host and Path.
- **Web UI, shortcuts**: shortcuts have a scope (Everywhere, History,
  Repeater, Intercept, Message viewer); a chord only conflicts with one in an
  overlapping scope, and the innermost focused scope wins. Settings and the
  `?` sheet group shortcuts by scope, and the sheet adds the fixed "History
  list" keys. Find (`Ctrl+F`) is now a remappable message-viewer action that
  shares its chord with Intercept's Forward; `/` is the remappable "Focus the
  History search". Plain-key shortcuts (such as `?` and `/`) are ignored
  while a menu or dialog is open.
- The minimum supported Rust version is now 1.89 (was 1.88), required by
  `rusqlite` 0.41.

### Fixed

- **Web UI**: Load more could append the same page twice; the live-row cap
  could leave a gap in paged history; some shortcut hints stayed stale after a
  remap; an action whose chord was taken over by a remap vanished from
  Settings (it now shows "Not set").

### Security

- **Bundled SQLite 3.54.1** (crosswire-store): `rusqlite` 0.32 → 0.41
  (`libsqlite3-sys` 0.30.1 → 0.39.1, SQLite 3.46.0 → 3.54.1) for
  CVE-2026-119375 / RUSTSEC-2026-0459. SQLite before 3.54.0 could return
  uninitialised page-cache memory when a database was opened next to a `-wal`
  file with a different page size, which a hostile project directory can
  supply. This raises the MSRV to 1.89. The project format is unchanged:
  0.1.0 projects open without migration (pinned by a committed 0.1.0 fixture).
- `rustix` 1.1.5 → 1.1.6 for RUSTSEC-2026-0486 (unsound xattr functions).

### Note

- On macOS, `Cmd+F` inside a message viewer now opens the browser's find (the
  keymap never matches Meta); use `Ctrl+F` for the viewer's own find. Whether
  to alias Meta to Ctrl for viewer shortcuts on macOS is an open question in
  the V1 design spec
  (`docs/superpowers/specs/2026-11-02-crosswire-v1-virtual-history-keymap-design.md`,
  §7).

## [0.1.0] - 2026-11-03

The first public release.

### Added

- **Web UI overhaul** (U1): a redesigned, dark-by-default interface with a
  light theme toggle, built on in-repo design tokens and components (no new
  dependencies). A tool rail and top bar replace the old header; a Start panel
  walks a new project through proxy, CA and browser setup; Decoder and Settings
  are routes of their own; History gets a selection toolbar, a row context menu,
  bulk tag and add-to-scope, a foldable filter bar and a split exchange detail
  with Headers, Raw and Hex tabs; Repeater, Intercept and Scope move onto the
  same component set; a `?` sheet lists every shortcut.
- **Web UI super-app pass** (U2):
  - *Message viewer* (History detail and Repeater response): Pretty, Raw,
    Headers and Hex tabs; Pretty formats JSON (by content type or by parse)
    and shows form and query parameters as tables; Raw colours HTTP heads,
    JSON and markup through CSS classes only, with line wrap, visible control
    characters and find-in-message. Large bodies are bounded (Pretty refuses
    over 2 MiB, Raw shows the first 1 MiB with "Show all").
  - *Repeater bench*: a new tab opens on a `GET /` template with the caret on
    the Host header, and a target typed only there is used on send; each tab
    keeps its last 50 sends (status, size, timings) in its draft, a send can be
    restored into the editor without being sent, "Compare with previous" diffs
    two responses line by line (capped at 2 MiB a side), and tabs can be
    renamed. A failed send shows one error toast.
  - *History navigation*: a search box over the loaded rows (`/` focuses it,
    Esc clears it), `j`/`k`/arrows, Enter and Space on rows with a single tab
    stop, a column picker that remembers its choice, `MMM D` times for older
    rows and a 45/55 first-run split.
  - *Remappable shortcuts*: Settings records a new chord per action, refuses
    browser-reserved chords, bare keys and conflicts, persists the overrides
    in the browser and resets one or all; the hints shown in Settings and the
    shortcuts sheet follow the keymap. Ctrl+F inside a message viewer is the
    viewer's own find and never reaches a remappable action.
  - *Identity*: the top bar shows the project name (path on hover) and the
    window title reads `project · view · Crosswire`; a favicon, an
    apple-touch icon and a web app manifest (`display: standalone`, drawn
    in-repo) let Chrome and Edge install Crosswire as its own window.
- **Web UI beta-1**: tags and a notes editor on each exchange, and a decoder
  pane for the selected message.
- **Preview zero-egress layer**: the previewed content cannot make a network
  request of its own.
- **crosswire-api**: every gated response carries `Crosswire-Schema-Version: 2`,
  including the gate's own `401`, `421` and `404` refusals. `GET /api/v1/health`
  adds `schema_version` and `format_version` (`crosswire-store` exports
  `FORMAT_VERSION`).
- **crosswire-api**: `GET /api/v1/health` reports the proxy's bound address as
  an optional `proxy_addr`, so clients show the right address when
  `serve --proxy-bind` used a non-default one.
- **crosswire-server**: `serve --open[=browser|app]` opens the one-time
  bootstrap URL once the API listens, in the default browser or in a
  Chromium-based browser's app mode (its own window and profile), so the
  60-second token is never copied by hand; off by default, a failure only
  warns. `crosswire app --project DIR` runs `serve --open=app` and launches the
  wired browser too, and stops both browsers when it stops.
- **crosswire-api**: `GET /api/v1/health` carries an optional
  `project: {name, path}` (the project directory's name and absolute path),
  which `serve` sets, so clients can show which project they are attached to.
  It is reported to loopback peers only.
- **Release pipeline and governance** (R2): one workspace version; release-plz
  opens the release PR and cuts the `v<version>` tag; cargo-dist builds the
  `crosswire` binary for `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`
  and `aarch64-apple-darwin`, publishes a shell installer and `cargo binstall`
  metadata, and attaches GitHub build-provenance attestations to every archive;
  a UI drift check gates every release build; `GOVERNANCE.md`, `MAINTAINERS.md`
  and ADR-0005.

### Changed

- **Web UI**: the intercept toggle moves from Ctrl+T (reserved by browsers)
  to Ctrl+I; every shortcut hint is derived from the keymap; the status bar no
  longer shows an Intruder count (no such tool yet); Intercept gains a Copy raw
  button; the Decoder page has no Back button; the Scope view reads the
  server's strict flag.
- **crosswire-api**: repeater change `op` and `reason` now use the frozen wire
  codes (`replace`, `content-length`, `{"intruder-position":3}`) instead of Rust
  debug names, and `GET /api/v1/scope` reports `enforce_strict`.
- **Breaking, wire format** (`SCHEMA_VERSION` 2): enum codes are frozen
  (kebab-case or snake_case, no PascalCase), tagged unions use a `type` tag, and
  defaults are fixed. Unknown enum codes read back as an `Unknown` variant
  instead of failing, so a newer project stays readable.
- **Breaking, project format 6**: a fresh project is created at `user_version`
  6. Projects written by pre-release builds (`user_version` 1 to 5) are refused
  on open, before any migration or snapshot; re-record the traffic.
- All crates now share one workspace version, `0.1.0-rc.1`.

### Removed

- `cert_override` is no longer on the wire.

### Fixed

- **Web UI**: History's Load more button stayed disabled since the UI
  redesign, so the list stopped at 100 rows; paging works again.

### Security

- **Destination gate** (crosswire-client, used by the proxy relay, the
  repeater and the CLI): IPv6 transition forms (IPv4-mapped, SIIT,
  IPv4-compatible, NAT64 including local-use `64:ff9b:1::/48`, 6to4, Teredo)
  are unwrapped before the rules run. Unspecified (`0.0.0.0/8`), multicast,
  broadcast, more cloud credential endpoints (GCP `fd20:ce::254`, ECS
  `169.254.170.2`, EKS Pod Identity, Azure `168.63.129.16`) and the
  `metadata.google.internal`/`metadata` host names (refused before DNS) are
  now refused. An `--allow` entry exempts only loopback and link-local, no
  longer metadata or own ports. Own listener ports are refused on any local
  address, and both gates now protect both the proxy and the API port. An
  empty resolution is refused (`Unresolved` from the gate; the transport
  reports it as a DNS error before the gate is reached).

## [0.1.0-alpha.2] - 2026-10-26

_No git tag was cut for this milestone._

The backend of `0.1.0-alpha.2`. Everything the web UI will drive exists and is
tested; the UI itself (Plan 5) does not. The API and the project format are not
frozen. Nothing here phones home: the launcher opens only the proxy's own CA
page or the URL you pass, and an idle sidecar makes no upstream connection
(the idle-egress gate).

### Added

- **crosswire-h1**: `apply_edits` with re-parse (`Edit`, `Edited`, `EditError`),
  plus the `content_length_edit` and `crlf_edits` helpers. An edit addresses
  `head ++ body` and every change is returned as a `Change` in the new bytes.
- **crosswire-scope** (new): the scope rule grammar (exact, suffix, regex, IP and
  CIDR hosts, with ports, scheme and path), a precompiled evaluator with
  include and exclude precedence, two-identity evaluation (`PairVerdict` with
  `HostMismatch`), a program-list importer, and a JSON form pinned by tests.
- **crosswire-store**: schema version 2 (`0002_sidecar.sql`: `settings`,
  `tokens`, `drafts`), a migration that snapshots `project.db` to
  `project.db.v1.bak` first, a control connection (`Store::control`) for
  settings, API tokens, repeater drafts and editing an exchange's tags and notes,
  new `ExchangeFilter` fields (`scope_state`, `tag`) and `Counts.by_namespace`.
- **crosswire-tools** (new): the repeater (raw and assisted modes, a scope
  check on the connection and message identity, strict enforcement, redirects
  up to ten hops, drafts, an audit hook) and the shared recording recipe moved
  out of `crosswire-recorder-tests`.
- **crosswire-proxy**: request intercept (`Intercept`, `InterceptRules`):
  hold, edit and forward, drop and forward-all, skip rules (extensions and
  out-of-scope traffic by default), a 4 MiB editable-body limit, a hold timeout,
  a hold queue with an overflow policy, held bodies charged to the in-flight
  budget. `Handler` gained an asynchronous `on_request` and the `Modify` and
  `Respond504` decisions. The scope verdict is recorded on every exchange.
- **crosswire-api** (new): the REST and WebSocket API (exchanges with keyset
  paging and filters, bodies, markers, counts, scope, repeater, intercept,
  tokens, an event stream with sequence numbers and `lagged` frames) with a
  committed OpenAPI document (`docs/api/openapi.json`). Credentials: a
  single-use 60-second bootstrap token exchanged for a `cw_sid_<port>` session
  cookie (`HttpOnly`, `SameSite=Strict`, 30-minute idle expiry), and `read`,
  `send` and `admin` tokens hashed at rest. Cookie requests must be same-origin
  (`Sec-Fetch-Site` or an exact `Origin`), the `Host` must be
  `localhost` or `127.0.0.1` (else `421`), no CORS header is ever sent,
  authentication failures are rate-limited (10 per minute per peer) and audited,
  and the WebSocket can authenticate by a first-frame bearer.
- **crosswire-server**: `crosswire serve` now binds a separate loopback API
  listener (`--api-bind`, default `127.0.0.1:8081`) and delivers the bootstrap
  URL once on stdout or to a 0600 file (`--bootstrap-file`); scope and
  `--enforce-scope-strictly` persist in the project; `crosswire token`
  (`create`, `list`, `revoke`, `rotate`); `crosswire browser` (Chrome, Chromium,
  Edge or Brave with a 0700 `browser-profile/` under the project, exit code 3
  when none is found) and `crosswire browser reset-profile`.
- **Tests and tooling**: the section 13 security gates that can be proven
  without a UI, each with a named test (`docs/security-gates.md`), an audit
  completeness test over every audited action, and
  `scripts/first-capture.sh` (`just first-capture`, run in CI on Ubuntu), which
  times build-to-first-recorded-exchange through a real headless browser under
  120 seconds, with a browserless Rust counterpart that runs in every test run.
- **docs**: the API guide (`docs/api.md`), ADR-0004 (API credentials), the
  security-gates map, and `docs/format.md` for schema version 2.

### Changed

- `Handler` and `ProxyDeps` changed shape (an async `on_request`, a `holds`
  method, and a `scope` in `ProxyDeps`); `crosswire_client::Transport` gained
  `connect_count` and `dns_count` for the idle-egress gate.
- Projects at schema version 1 are migrated to 2 on open. A project written by
  this version cannot be opened by an alpha.1 binary.

### Not yet built

- The web UI (Plan 5) and the three gates that need it or the export tooling:
  the XSS corpus, preview zero-egress and the redaction golden.
- Response intercept (on the spec section 14 cut list), and persistence of the
  intercept rules (intercept always starts disabled with default rules).
- OS-keychain storage, CA installation, pack-writer streaming, and the
  1,000,000-exchange memory check (Plan 6).

## [0.1.0-alpha.1] - 2026-10-24

_No git tag was cut for this milestone._

The first release, `0.1.0-alpha.1`: a headless recorder. A browser pointed at
`crosswire serve` is recorded byte for byte into a project directory. There is
no UI yet. The minimum supported Rust version is 1.88.

### Added

- **crosswire-core**: shared types (byte spans, the 26-code
  `DiagnosticCode` catalogue, profiles, change records); `no_std` + `alloc`
  without the `std` feature.
- **crosswire-h1**: sans-IO HTTP/1 parser and byte-exact writer with spans and
  diagnostics for every element, framing resolution (`Ambiguous` with the rule
  that resolved it), parser limits, a split-feed proptest and fuzz targets.
- **crosswire-model**: the exchange schema (`Exchange`, `Message`, `Head`,
  `Body`, `Event`, `Marker`), the `ExchangeSink` trait, redaction on the way
  out, and additive serde (old JSON still reads).
- **crosswire-ca**: a local P-256 certificate authority with a file key store
  and a cached, rate-limited leaf issuer (IP SANs, SNI up to 253 bytes).
- **crosswire-client**: a recording upstream HTTP/1.1 client with a destination
  gate (loopback, link-local and cloud-metadata refused unless allowed) and a
  rustls backend with per-host certificate overrides.
- **crosswire-store**: the crash-safe project store: SQLite plus content packs,
  a bounded writer queue with a fsynced spill journal, gap markers for every
  loss, an audit log, and a kill -9 durability test.
- **crosswire-proxy**: the HTTP/1.1 MITM proxy engine: a byte-for-byte relay
  through the h1 parser, TLS termination with minted leaves, SNI passthrough,
  bounded body capture under a shared in-flight budget, a recorder thread
  behind a bounded queue, generated 400/502/504 responses recorded as `error`
  exchanges, opaque tunnels for WebSockets, `CONNECT` answers and anything
  that cannot be delimited, hostile `Limits` fixtures, and a corpus golden of
  208 recorded captures (104 corpus cases, each written whole and fragmented)
  covering all 26 diagnostic codes.
- **crosswire-server**: the `crosswire` binary: `crosswire serve` (proxy into a
  project, audited `--allow` and `--accept-invalid-cert`, proxy auth for
  non-loopback binds, a CA directory kept outside the project) and
  `crosswire ca` (`export`, `path`, `spki`), plus a CA info page at
  `http://crosswire/`.
- **crosswire-recorder-tests**: integration tests across the recorder crates
  and the reference client-side recording recipe.
- **corpus/h1**: the golden HTTP/1 fidelity corpus with expectations.
- **docs**: the project format (`docs/format.md`), ADR-0001 to ADR-0003, the
  CA install guide and the h1 diagnostics catalogue.

[Unreleased]: https://github.com/kalash33/crosswire/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/kalash33/crosswire/releases/tag/v0.1.0
[0.1.0-alpha.2]: https://github.com/kalash33/crosswire/tree/05bc968
[0.1.0-alpha.1]: https://github.com/kalash33/crosswire/tree/f44ec2a
