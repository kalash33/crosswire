// Typed wrappers over the match-and-replace routes
// (crates/crosswire-api/src/routes/rules.rs). The request shapes are the
// mirrored schemas in ./types; the `GET /rules` view (the document plus
// `stats` and `load_error`) is not in openapi.json, so this module owns it.
// Rule names, comments, patterns, replacements, validation messages and
// import-skip reasons are all attacker-influenced (a hostile project or an
// imported file): render them as text only (§11.1).
import { apiGet, apiSend } from './client';
import type {
  RuleDto,
  RuleMatchDto,
  RuleTestBody,
  RuleTestResult,
  RulesDocDto,
  RulesImportBody,
  RulesImportResult,
} from './types';

export type {
  RuleDto,
  RuleMatchDto,
  RuleTestBody,
  RuleTestResult,
  RulesDocDto,
  RulesImportBody,
  RulesImportResult,
};

/** One rule's counters since the set was last compiled (they restart at zero on every save). */
export interface RuleStatsDto {
  hits: number;
  messages: number;
  failed: number;
  capped: number;
  skipped: {
    too_large: number;
    encoded: number;
    streaming: number;
    expect_continue: number;
    budget: number;
  };
}

/** `GET /rules`: the document, counters of the enabled rules by id, and the stored value's load error. */
export interface RulesView {
  format?: string | null;
  version: number;
  enabled: boolean;
  rules: RuleDto[];
  stats: Record<string, RuleStatsDto>;
  /** Set when the stored rules could not be read at start; `PUT /rules` replaces them. */
  load_error?: string;
}

const BASE = '/api/v1/rules';

/** The static download link of the rules document (no fetch needed). */
export const EXPORT_URL = `${BASE}/export`;

export function getRules(): Promise<RulesView> {
  return apiGet<RulesView>(BASE);
}
export function putRules(doc: RulesDocDto): Promise<void> {
  return apiSend<void>('PUT', BASE, doc);
}
/** `409 rules_load_error` while the stored rules did not load. */
export function putRulesEnabled(enabled: boolean): Promise<void> {
  return apiSend<void>('PUT', `${BASE}/enabled`, { enabled });
}
export function testRules(body: RuleTestBody): Promise<RuleTestResult> {
  return apiSend<RuleTestResult>('POST', `${BASE}/test`, body);
}
export function importRules(body: RulesImportBody): Promise<RulesImportResult> {
  return apiSend<RulesImportResult>('POST', `${BASE}/import`, body);
}

/** One recorded exchange as the test pane's picker lists it. */
export interface PickRow {
  id: string;
  method: string | null;
  host: string | null;
  path: string | null;
  status: number | null;
}

/** The newest recorded exchanges, for picking a rule-test message. */
export async function recentExchanges(limit = 50): Promise<PickRow[]> {
  const page = await apiGet<{ items: PickRow[] }>('/api/v1/exchanges', { limit });
  return page.items ?? [];
}
