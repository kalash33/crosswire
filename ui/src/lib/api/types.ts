// Hand-written mirror of the named component schemas in
// docs/api/openapi.json (the only response/request shapes the document types).
// Exchange rows, scope, and WebSocket events are NOT typed there; their
// consuming modules define them from the server DTOs / spec.
// client.test.ts loads the real document and checks MIRRORED_SCHEMAS against it.

export const MIRRORED_SCHEMAS = [
  'ChangeDto',
  'CountsDto',
  'CreateBody',
  'EnabledBody',
  'ForwardBody',
  'HealthResponse',
  'ImportBody',
  'PatchBody',
  'ProjectInfo',
  'RuleDto',
  'RuleMatchDto',
  'RuleTestBody',
  'RuleTestReport',
  'RuleTestResult',
  'RuleTestSource',
  'RulesDocDto',
  'RulesDto',
  'RulesImportBody',
  'RulesImportResult',
  'RulesImportSkip',
  'SendBody',
  'SendOutcomeDto',
  'SessionRequest',
  'SessionResponse',
] as const;

/** Project totals. */
export interface CountsDto {
  bytes_inline: number;
  bytes_packs: number;
  committed: number;
  error: number;
  exchanges: number;
  history: number;
  intruder: number;
  markers: number;
  repeater: number;
}

/** The `POST /tokens` body. */
export interface CreateBody {
  name: string;
  /** `read`, `send`, `admin`. */
  scopes: string[];
}

/** The `PUT /intercept/enabled` body. */
export interface EnabledBody {
  enabled: boolean;
}

/** The `POST /intercept/held/{id}/forward` body. Base64 (standard). */
export interface ForwardBody {
  body?: string | null;
  head?: string | null;
  /** On a held request: also hold its response, once. `true` on a held response is 400 `not_a_request`. */
  intercept_response?: boolean | null;
}

/** The health response body. */
export interface HealthResponse {
  /** Always `"ok"` while the API is serving. */
  status: string;
  /** The wire-format version of recorded Messages and Exchanges. */
  schema_version: number;
  /** The project database format (`user_version`) this build reads and writes. */
  format_version: number;
  /** The proxy's bound address as `host:port` (`[v6]:port` for IPv6), when known. */
  proxy_addr?: string;
  /** The project the server records into, when it names one. */
  project?: ProjectInfo;
}

/** The project a server is attached to (display text only). */
export interface ProjectInfo {
  /** The project directory's name (its last path component). */
  name: string;
  /** The project directory's absolute path. */
  path: string;
}

/** The `POST /scope/import` body. */
export interface ImportBody {
  text: string;
}

/** The `PATCH /exchanges/{id}` body. */
export interface PatchBody {
  notes?: string | null;
  tags?: string[] | null;
}

/** One match-and-replace rule (`PUT /rules`). */
export interface RuleDto {
  /** `in-scope` (default) or `all`. */
  applies_to?: string;
  /** Free-form note, at most 1 KiB. */
  comment?: string;
  enabled?: boolean;
  /** A ULID, stable across edits. */
  id: string;
  match: RuleMatchDto;
  /** Display name, at most 128 bytes. */
  name?: string;
  /** Replacement template (`$$`, `$N`, `${N}`). */
  replace?: string;
  /** `request-first-line`, `request-header`, `request-body`, `response-first-line`, `response-header` or `response-body`. */
  target: string;
}

/** The `match` part of a match-and-replace rule. */
export interface RuleMatchDto {
  case_insensitive?: boolean;
  /** `literal` or `regex`. */
  type: string;
  /** The literal text or the regex pattern, at most 4 KiB. */
  pattern?: string;
}

/** The `POST /rules/test` body: run a draft or the live set on one message. */
export interface RuleTestBody {
  /** Run disabled rules too. */
  include_disabled?: boolean;
  /** Run only these rule ids (default: every enabled rule of the set). */
  only?: string[] | null;
  /** An unsaved draft; omitted, the live set runs. */
  rules?: RulesDocDto | null;
  /** `in`, `out`, `empty` or `host-mismatch` (default: the exchange's, or `in`). */
  scope_state?: string | null;
  source: RuleTestSource;
}

/** Where a rule-test message comes from: one side of an exchange, or raw bytes. */
export type RuleTestSource =
  | {
      /** The exchange id. */
      exchange: string;
      /** `request` or `response`. */
      side: string;
    }
  | {
      /** `request` or `response`. */
      kind: string;
      /** For a response, the method of the request it answers (default `GET`). */
      method?: string | null;
      /** The message bytes (head and body as framed), base64, at most 4 MiB decoded. */
      raw: string;
    };

/** One rule's part in a rule-test preview. */
export interface RuleTestReport {
  /** For `skipped`, why (`too-large`, `encoded`, ...); for `failed`, what broke. */
  detail?: string | null;
  /** Replacements made (`applied` only). */
  hits: number;
  id: string;
  /** `applied`, `no-match`, `skipped`, `failed` or `capped`. */
  outcome: string;
}

/** What a rule-test preview produced; nothing was sent or recorded. */
export interface RuleTestResult {
  /** At most the first 10,000 changes. */
  changes: ChangeDto[];
  /** `changes` was cut at 10,000; `output` and `per_rule` are complete. */
  changes_truncated: boolean;
  /** Time spent applying the rules, microseconds. */
  elapsed_us: number;
  /** The message after every stage and fix-up, base64. */
  output: string;
  per_rule: RuleTestReport[];
  /** The input was not the whole message (over the 4 MiB cap, or a cut capture). */
  truncated_input: boolean;
}

/** The match-and-replace rules document (`PUT /rules` body). */
export interface RulesDocDto {
  /** The master switch. */
  enabled?: boolean;
  /** `crosswire.match-replace`. */
  format?: string | null;
  /** The rules, in application order. */
  rules?: RuleDto[];
  /** Document version; only `1`. */
  version: number;
}

/** The `POST /rules/import` body. */
export interface RulesImportBody {
  /** A rules document (the `GET /rules/export` file), or a Burp user-options JSON (its `proxy.match_replace_rules`). */
  document: Record<string, unknown>;
  /** `append` (after the current rules) or `replace` (instead of them). */
  mode: string;
}

/** What `POST /rules/import` did; every imported rule arrives disabled. */
export interface RulesImportResult {
  /** Rules added to the set. */
  imported: number;
  /** Source entries that were not imported, and why. */
  skipped: RulesImportSkip[];
}

/** One source entry an import left out. */
export interface RulesImportSkip {
  /** The entry's position in the source's rule list. */
  index: number;
  /** Why it was left out. */
  reason: string;
}

/** The intercept rules, over the wire. */
export interface RulesDto {
  /** Hold every response that is not skipped, not only those asked for with `intercept_response`. Defaults to `false`. */
  hold_responses?: boolean;
  /** `forward` or `respond-504` on a request hold timeout. */
  on_timeout: string;
  /** `forward-newest` or `forward-oldest` on a full queue. */
  overflow: string;
  /** `forward` or `drop` on a response hold timeout. Defaults to `forward`. */
  response_on_timeout?: string;
  skip_extensions: string[];
  /** Response media type prefixes never held by rule. */
  skip_mime_types?: string[];
  skip_out_of_scope: boolean;
}

/** The `POST /repeater/send` body. */
export interface SendBody {
  allow_out_of_scope?: boolean;
  /** `off` (default), `in-scope` or `always`. */
  follow?: string | null;
  host: string;
  /** `assisted` or `raw` (default `raw`). */
  mode?: string | null;
  port: number;
  /** Raw request bytes, base64 (standard). */
  raw: string;
  reuse?: boolean;
  sni?: string | null;
  source?: string | null;
  tls?: boolean;
  /** `web-pki` (default) or `accept-invalid`. */
  verify?: string | null;
}

/** The bootstrap request body. */
export interface SessionRequest {
  bootstrap: string;
}

/** The bootstrap response body. */
export interface SessionResponse {
  /** Seconds until the session expires if idle. */
  expires_in: number;
}

/**
 * One recorded edit from a repeater send (`SendOutcomeDto.changes`) or a
 * rule-test preview (`RuleTestResult.changes`), from `routes/repeater.rs`.
 * The codes are the frozen core serde codes.
 */
export interface ChangeDto {
  /** `insert`, `delete`, `replace` or `unknown`. */
  op: string;
  /**
   * A kebab string (`hop-by-hop`, `content-length`, `intercept-edit`,
   * `unknown`) or a single-key object (`{"match-replace":{"rule":"x"}}`,
   * `{"intruder-position":3}`, `{"custom":"why"}`). Unrecognised codes mean unknown.
   */
  reason: string | Record<string, unknown>;
  /** Byte offset where the change starts (in the sent bytes). */
  start: number;
  /** Byte offset where the change ends. */
  end: number;
}

/** The extra field `GET /scope` returns beside the scope document. */
export interface ScopeStrictFlag {
  /** Whether strict scope enforcement is on. */
  enforce_strict: boolean;
}
