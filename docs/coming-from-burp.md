# Coming from Burp Suite

Crosswire covers the daily core of a Burp workflow: capture, inspect, resend,
scope, decode. It is a younger and smaller tool, so this page maps what you know
to where it lives here and says plainly what is missing. For install and first
run, see the [README](../README.md).

## Where things are

| In Burp | In Crosswire | Notes |
|---|---|---|
| Proxy (intercept) | **Intercept** | Hold, edit, forward, drop and forward-all for requests and responses. Starts disabled. Tick **Intercept response** on a held request (Alt+R), or turn on **Hold responses** in the rules. |
| Proxy > Match and replace | **Match & replace** | Ordered rules on the start line, header lines or body of either side, literal or regex. Burp's rules import directly; see below. |
| Proxy > HTTP history | **History** | Every exchange, byte for byte, with Pretty, Raw, Headers and Hex tabs, search, filters, tags and notes. |
| Repeater | **Repeater** | Raw and assisted modes, tabs, a send history per tab. |
| Comparer | **Repeater: Compare with previous** | Line diff of two responses from the same tab (capped at 2 MiB a side). There is no free-form two-item comparer. |
| Target > Scope | **Scope** | Include and exclude rules; every exchange records its verdict. |
| Decoder | **Decoder** | A route of its own, and a pane for the selected message. |
| Intruder | Not yet | Planned for 0.3. |
| Extensions, BApp Store | Not yet | There is no extension API in 0.x. |
| Collaborator | Not planned for 0.x | |

## Setting up the CA

Like Burp, Crosswire reads HTTPS by terminating TLS with a certificate from its
own local CA, so a browser has to trust that CA. Two ways:

- **Let Crosswire launch the browser.** `crosswire app --project ./demo`, or
  `crosswire browser --project ./demo --proxy 127.0.0.1:8080` while `serve` is
  running, starts Chrome, Chromium, Edge or Brave with a dedicated profile that
  pins the CA. There is nothing to install and the system trust store is not
  touched.
- **Use your own browser.** Point its proxy at `127.0.0.1:8080`, open
  `http://crosswire/` through the proxy (the equivalent of Burp's
  `http://burpsuite`), download the CA and trust it. Steps for each browser and
  OS, including Firefox, Android and iOS, are in [ca-install.md](ca-install.md).

Crosswire never installs or removes the CA for you. The CA is generated per
machine and its key stays in your config directory (`crosswire ca path` prints
it).

## Three differences

1. **Byte-exact raw editing and diagnostics.** What you send is sent byte for
   byte, and what comes back is recorded exactly as received, so malformed and
   ambiguous HTTP survives the round trip. Where a message departs from the HTTP
   RFCs, the deviation is recorded as a diagnostic with the exact byte span
   instead of being silently fixed.
2. **Scope first, enforced.** Scope is part of the project, not an afterthought.
   Every exchange carries an in/out-of-scope verdict, History can filter and bulk
   add to scope, and with `--enforce-scope-strictly` the repeater refuses
   out-of-scope sends outright instead of recording them with an audit row.
3. **One binary, a local project.** The web UI is embedded in the `crosswire`
   binary, so there is no JVM, no separate UI to install and no account. A
   project is a directory (SQLite plus content packs) that survives a crash;
   copy it, archive it or open it again later.

## Match and replace

The **Match & replace** view (`/rules`) works much like Burp's table: each
rule has a target (request or response first line, header or body), a
literal or a regex, a replacement and its own on/off switch, and the rules
run in list order. A few things differ:

- **Scope.** A rule applies to in-scope traffic by default (and to
  everything while no scope is set); set **Applies to** to `all` to apply a
  rule to every message. Burp's rules apply to all proxied traffic unless you
  tick its own "only apply to in-scope items" option for the whole table.
- **Regex dialect.** Patterns are Rust `regex` syntax, which runs in linear
  time: no look-around and no back-references. A replacement uses `$1` or
  `${1}` for a group and `$$` for a literal `$`.
- **Header rules** match one field line at a time (`^` and `$` anchor the
  line). An empty pattern adds the replacement as a new header, as in Burp,
  and a header line that ends up empty is removed.
- **Body rules** see the de-chunked body and leave it alone when it is
  compressed, larger than 4 MiB, a stream (`text/event-stream`) or a chunked
  request; each skip is counted next to the rule. After a change the
  `Content-Length` is fixed for you.
- **Every change is recorded.** History shows what each rule changed in a
  collapsible **Edits** section under the exchange, and the bytes the browser
  sent or received can be recovered from them (up to 1 MiB of recorded
  changes per message; past that the list is marked as cut).
- **Test before you enable.** The test pane runs your unsaved draft on a
  recorded exchange or pasted bytes and shows the output, each change and what
  every rule did, without sending anything (Ctrl+Enter).
- **One master switch** turns every rule off at once, and the status bar shows
  `M&R: N active` whenever rules are live.

Keys in the view: Alt+N adds a rule, Alt+E switches the selected rule on or
off, Alt+Up and Alt+Down move it.

### Importing Burp rules

**Import…** in the Match & replace view takes a Burp Suite user- or
project-options JSON file (the file Burp saves its user or project settings
to) and reads its `proxy.match_replace_rules`. Export
from Crosswire with **Export** (`crosswire-rules.json`), which imports back
into another project the same way.

Every imported rule arrives **disabled**, whatever it was in Burp: read
through them, then switch on the ones you want. **Append** adds them after
your rules; **Replace** swaps the list.

| Burp | Crosswire |
|---|---|
| Request / response first line, header, body | the same target |
| Request parameter name or value, WebSocket rule types | skipped, with the reason listed |
| Literal (`is_simple_match`) | `literal`, case-sensitive; each `$` in the replacement is doubled |
| Regex | `regex`, case-sensitive (an inline `(?i)` still works); Java's `\$` and `\\` in the replacement are rewritten |
| A regex Rust cannot run (look-around, back-references) or a `${name}` group | skipped, with the reason listed |
| Comment | the rule's comment and its name |
| Enabled | ignored: imported rules are disabled |
| (no per-rule scope in Burp) | `in-scope` |

### Getting uncompressed bodies

Body rules skip compressed responses, because a rule on gzip bytes would
match nothing useful. Burp users often add a rule that removes
`Accept-Encoding` from requests so servers answer uncompressed. In
Crosswire it is one click: **New rule > Strip Accept-Encoding (in scope)**
adds a request-header rule matching `^Accept-Encoding:.*$` with an empty
replacement, which removes the header. It arrives disabled; switch it on
together with the body rules that need it.

## Keyboard shortcuts

Defaults follow Burp's where the browser allows it. The Burp column is from
Burp's default hotkeys as we know them; check **Settings > Suite > Hotkeys** in
your copy, and a dash means we have not confirmed a Burp default. Ctrl is the
modifier on every platform (not Cmd). Press `?` for the in-app sheet. Every one of these can be
remapped in **Settings**, which refuses browser-reserved chords, bare keys and
conflicts.

| Action | Default | Burp equivalent |
|---|---|---|
| Send to Repeater | Ctrl+R | Ctrl+R |
| Send (in Repeater) | Ctrl+Space | Ctrl+Space |
| Forward (Intercept) | Ctrl+F | Ctrl+F |
| Drop (Intercept) | Ctrl+D | Ctrl+D |
| Intercept response (on a held request) | Alt+R | |
| Toggle intercept | Ctrl+I | Ctrl+T, which browsers reserve for a new tab |
| Decode selection | Ctrl+Shift+D | — |
| Next / previous tab | Ctrl+Shift+] / Ctrl+Shift+[ | — |
| Copy as curl | Ctrl+Shift+C | — |
| Copy raw | Ctrl+Shift+S | |
| Shortcut sheet | ? | |

Inside a message viewer, Ctrl+F is the viewer's own find. The two copy shortcuts
copy the data unredacted, so a request can be replayed; the share-safe, redacted
variants are menu-only.

In History, `/` focuses the search box, and `j`, `k` and the arrow keys move
between rows.

## Where Crosswire is stricter

- **The destination gate.** After DNS resolution, the proxy and the repeater
  refuse loopback, link-local, cloud-metadata (for example `169.254.169.254`),
  unspecified, multicast and broadcast addresses, and Crosswire's own ports. If
  you are testing something on `localhost`, that is refused by default. Pass
  `--allow HOST:PORT` to `serve` (or `app`) to lift only the loopback and
  link-local refusals for that destination; each allowance is audited. Metadata
  addresses and Crosswire's own ports cannot be allowed at all.
- **Upstream certificates are verified.** A bad upstream certificate fails the
  request unless you name the host with `--accept-invalid-cert HOST`, which is
  recorded on the exchange and audited.
- **Intercept starts off,** and skips out-of-scope traffic and static file
  extensions by default.
- **Old pre-release projects are refused.** A project written by a pre-release
  build is refused on open, before anything is touched; re-record the traffic.

The design behind these rules, and the test that proves each one, is in
[security-gates.md](security-gates.md).
