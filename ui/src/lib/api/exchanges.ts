import { apiGet, apiSend } from './client';
import type { PatchBody } from './types';

/**
 * `PATCH /exchanges/{id}` — REPLACE semantics: a present `tags` is the whole
 * new tag list, a present `notes` is the whole new note. The real route answers 200 with an
 * empty body, so this resolves with nothing.
 */
export function patchExchange(id: string, body: PatchBody): Promise<void> {
  return apiSend<void>('PATCH', `/api/v1/exchanges/${encodeURIComponent(id)}`, body);
}

/**
 * A recorded edit (`crosswire_model::Diff`): `before` and `after` are base64
 * (the model's bytes_serde wire form), `reason` is a kebab-case string or a
 * single-key object (`{"match-replace":{"rule":"<ULID>"}}`, `{"custom":"why"}`,
 * `{"intruder-position":3}`).
 */
export interface DiffDto {
  op: string;
  span: { start: number; end: number };
  before: string;
  after: string;
  reason: string | Record<string, unknown>;
}

/** The slice of `GET /rules` that names rules: id to name. */
interface RulesNamesDto {
  rules?: { id: string; name: string }[];
}

/** Rule names by id, for resolving a recorded `match-replace` reason. */
export async function ruleNames(): Promise<Record<string, string>> {
  const doc = await apiGet<RulesNamesDto>('/api/v1/rules');
  const out: Record<string, string> = {};
  for (const r of doc.rules ?? []) out[r.id] = r.name;
  return out;
}
