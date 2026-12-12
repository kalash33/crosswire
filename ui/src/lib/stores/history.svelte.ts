// The history store: the recorded-exchange list with filters, keyset paging
// and live updates. It wires the Task 3 API client and the Task 5 event
// stream into the Task 8 History view.
//
// alpha.2 exact shapes (the server handlers own these; openapi.json leaves the
// exchange rows/events untyped, so they are defined here from the DTOs):
//
//   GET /api/v1/exchanges  ->  PageDto<ExchangeRowDto>
//   query params = ExchangeFilter (+ limit/after)
//
// A ROW is an ExchangeRowDto plus a local `uncommitted` flag the live stream
// toggles (a `received` event marks it, a `committed` event clears it).
//
// Event frames carry only ids, so a row that arrives live starts as a
// placeholder (no method, host, path or status). Once its `committed` event
// arrives the row is readable, and the store reads its summary back from
// `GET /exchanges` (the same filter, from the first page) to fill it in.

import { apiGet, type QueryParams } from '../api/client';
import { patchExchange, type DiffDto } from '../api/exchanges';
import type { PatchBody } from '../api/types';
import { addTag } from '../tags';
import { tagSavePending, tagSavesSettled } from './tag-saves';
import { buildIndex, newIndex } from './row-index';
import { FillScan, idSet } from './live-fill';
import { events, type Event } from './events.svelte';

/** One history row, exactly the fields alpha.2 provides (no mime/tls/ms). */
export interface ExchangeRowDto {
  id: string;
  /** Creation time, unix MILLIS. */
  created_at: number;
  method: string | null;
  host: string | null;
  path: string | null;
  status: number | null;
  /** Response body length. */
  resp_len: number | null;
  /** Recording state wire name (`received`/`committed`/`error`). */
  state: string;
  tags: string[];
}

/** A row as the store holds it: the DTO plus the live uncommitted flag. */
export interface Row extends ExchangeRowDto {
  /** True while the exchange has not been durably committed. */
  uncommitted: boolean;
}

/**
 * Client-side search over the loaded rows: a case-insensitive substring match
 * on host, path and tags. A blank query keeps every row. Pure, text only.
 */
export function clientFilter<T extends { host: string | null; path: string | null; tags: readonly string[] }>(
  rows: readonly T[],
  q: string,
): readonly T[] {
  const needle = q.trim().toLowerCase();
  if (needle === '') return rows;
  return rows.filter(
    (r) =>
      (r.host ?? '').toLowerCase().includes(needle) ||
      (r.path ?? '').toLowerCase().includes(needle) ||
      r.tags.some((t) => t.toLowerCase().includes(needle)),
  );
}

/** One page of rows, keyed by an opaque keyset cursor. */
export interface PageDto<T> {
  items: T[];
  /** Pass as `after` for the next page; null at the end. */
  next_cursor: string | null;
}

/** The `GET /exchanges` filter fields (all optional). */
export interface ExchangeFilter {
  method?: string;
  host?: string;
  host_contains?: string;
  status_min?: number;
  status_max?: number;
  namespace?: string;
  state?: string;
  scope_state?: string;
  tag?: string;
}

export interface HistoryOptions {
  /** Injectable JSON GET (defaults to the Task 3 client). */
  get?: <T>(path: string, params?: QueryParams) => Promise<T>;
  /** Injectable event subscription (defaults to the Task 5 store). */
  subscribe?: (onEvent: (e: Event) => void, onLagged: () => void) => () => void;
  /** Page size / live-row cap tuning. */
  pageSize?: number;
  /** Upper bound on retained rows, applied to paging and live prepends. */
  maxRows?: number;
  /** Injectable frame scheduler for live-event coalescing (default rAF). */
  schedule?: (fn: () => void) => void;
  /** Injectable `PATCH /exchanges/{id}` (defaults to the API helper). */
  patch?: (id: string, body: PatchBody) => Promise<void>;
  /** Injectable `GET /exchanges/{id}` for a row whose tags are not trusted. */
  getExchange?: (id: string) => Promise<{ tags?: string[] }>;
  /** Injectable "is a detail-editor tag save in flight" check and wait. */
  savePending?: (id: string) => boolean;
  saveSettled?: (id: string) => Promise<void>;
}

/** The outcome of a bulk tag: ids saved, and ids that failed with the reason. */
export interface BulkTagResult {
  ok: string[];
  failed: { id: string; error: string }[];
}

const EXCHANGES = '/api/v1/exchanges';

function toRow(dto: ExchangeRowDto): Row {
  return { ...dto, uncommitted: dto.state !== 'committed' };
}

/** A minimal placeholder row for a `received` event we have no row for yet. */
function placeholderRow(id: string): Row {
  return {
    id,
    created_at: Date.now(),
    method: null,
    host: null,
    path: null,
    status: null,
    resp_len: null,
    state: 'received',
    tags: [],
    uncommitted: true,
  };
}

export function createHistory(opts: HistoryOptions = {}) {
  const get = opts.get ?? apiGet;
  const subscribe = opts.subscribe ?? ((oe, ol) => events.subscribe(oe, ol));
  const pageSize = opts.pageSize ?? 100;
  const maxRows = opts.maxRows ?? 50_000;
  const schedule =
    opts.schedule ??
    ((fn: () => void) => {
      if (typeof requestAnimationFrame === 'function') requestAnimationFrame(() => fn());
      else setTimeout(fn, 16);
    });
  const patch = opts.patch ?? patchExchange;
  const getExchange =
    opts.getExchange ?? ((id: string) => get<{ tags?: string[] }>(`${EXCHANGES}/${encodeURIComponent(id)}`));
  const savePending = opts.savePending ?? tagSavePending;
  const saveSettled = opts.saveSettled ?? tagSavesSettled;

  // `$state.raw`: every update replaces the array (and any changed row object),
  // so deep proxies over tens of thousands of rows would only cost.
  let rows = $state.raw<Row[]>([]);
  // Bumped on every replace (applyFilter/reload), never on append or prepend.
  let generation = $state(0);
  // id -> index, cached by array identity and rebuilt lazily when `rows` changes.
  let indexRows: readonly Row[] | null = null;
  let indexMap = newIndex();
  function ids(): Map<string, number> {
    const cur = rows;
    if (indexRows !== cur) {
      indexMap = buildIndex(cur);
      indexRows = cur;
    }
    return indexMap;
  }
  let seq = 0;
  // Bumped whenever a live flush trims the tail at the cap.
  let trimmed = 0;
  let disposed = false;
  let activeFilter = $state<ExchangeFilter>({});
  let loading = $state(false);
  let error = $state<string | null>(null);
  // Paging cursor: null means "no more / not yet loaded". Reactive, because
  // `hasMore` drives the Load more button: as a plain variable an expression
  // like `!hasMore || loading` short-circuited on the first (empty) render,
  // tracked nothing, and left the button disabled for good.
  let nextCursor = $state<string | null>(null);
  let loaded = false;
  // Ids of live placeholder rows not filled in yet, and the committed subset
  // waiting for a read-back (see fill()).
  const placeholders = idSet();
  const wanted = idSet();
  let filling = false;

  function params(after: string | undefined): QueryParams {
    const f = activeFilter;
    // undefined/null values are dropped by the client's query serializer.
    return {
      limit: pageSize,
      after,
      method: f.method,
      host: f.host,
      host_contains: f.host_contains,
      status_min: f.status_min,
      status_max: f.status_max,
      namespace: f.namespace,
      state: f.state,
      scope_state: f.scope_state,
      tag: f.tag,
    };
  }

  async function fetchPage(after: string | undefined, append: boolean): Promise<void> {
    const mine = ++seq;
    const trimmedAtStart = trimmed;
    loading = true;
    error = null;
    try {
      const page = await get<PageDto<ExchangeRowDto>>(EXCHANGES, params(after));
      // A newer fetch (a replace) superseded this one: drop its result.
      if (mine !== seq) return;
      // A live flush trimmed the tail while this page was in flight: appending
      // now would leave a gap past the trimmed rows (and exceed the cap).
      if (append && trimmed !== trimmedAtStart) return;
      if (append) {
        // Dedupe against loaded rows (and within the page); a page that
        // crosses the cap is appended whole.
        const have = ids();
        const fresh: Row[] = [];
        for (const dto of page.items) {
          if (have.has(dto.id)) continue;
          have.set(dto.id, -1);
          fresh.push(toRow(dto));
        }
        indexRows = null;
        if (fresh.length > 0) rows = [...rows, ...fresh];
      } else {
        rows = page.items.map(toRow);
        generation++;
        // The page is the server's view: whatever placeholders were shown
        // are either in it, complete, or excluded by the filter.
        placeholders.clear();
        wanted.clear();
      }
      nextCursor = page.next_cursor;
      loaded = true;
    } catch (e) {
      if (mine === seq) error = e instanceof Error ? e.message : 'failed to load history';
    } finally {
      if (mine === seq) loading = false;
    }
  }

  /** Replace the filter and reload from the first page. */
  async function applyFilter(filter: ExchangeFilter): Promise<void> {
    activeFilter = { ...filter };
    nextCursor = null;
    loaded = false;
    await fetchPage(undefined, false);
  }

  /** Reload the current view from the first page (keeps the filter). */
  async function reload(): Promise<void> {
    nextCursor = null;
    await fetchPage(undefined, false);
  }

  /** Append the next keyset page, using the stored `next_cursor` as `after`. */
  async function loadMore(): Promise<void> {
    if (loading || !loaded || nextCursor === null || rows.length >= maxRows) return;
    await fetchPage(nextCursor, true);
  }

  // Live events are queued and applied once per frame, so a flood costs one
  // `rows` update per frame instead of one per event.
  let queue: Event[] = [];
  let scheduled = false;

  function flush(): void {
    scheduled = false;
    const batch = queue;
    queue = [];
    if (disposed || batch.length === 0) return;
    const base = rows.slice();
    const at = buildIndex(base);
    // New rows in arrival order; the newest ends up first.
    const fresh: Row[] = [];
    const freshAt = newIndex();
    let changed = false;
    for (const ev of batch) {
      if (ev.type === 'received') {
        const f = freshAt.get(ev.id);
        const b = at.get(ev.id);
        if (f !== undefined) {
          if (!fresh[f].uncommitted) fresh[f] = { ...fresh[f], uncommitted: true };
        } else if (b !== undefined) {
          if (!base[b].uncommitted) {
            base[b] = { ...base[b], uncommitted: true };
            changed = true;
          }
        } else {
          freshAt.set(ev.id, fresh.length);
          fresh.push(placeholderRow(ev.id));
          placeholders.add(ev.id);
          changed = true;
        }
      } else if (ev.type === 'committed') {
        for (const id of ev.ids) {
          if (placeholders.has(id)) wanted.add(id);
          const f = freshAt.get(id);
          if (f !== undefined) {
            fresh[f] = { ...fresh[f], uncommitted: false, state: 'committed' };
            continue;
          }
          const b = at.get(id);
          if (b !== undefined && (base[b].uncommitted || base[b].state !== 'committed')) {
            base[b] = { ...base[b], uncommitted: false, state: 'committed' };
            changed = true;
          }
        }
      }
    }
    if (changed) {
      fresh.reverse();
      if (fresh.length === 0) {
        rows = base;
      } else {
        const merged = [...fresh, ...base];
        if (merged.length > maxRows) trimmed++;
        rows = merged.slice(0, maxRows);
      }
    }
    if (wanted.size > 0) void fill();
  }

  /**
   * Read the summaries of committed placeholder rows back from the server and
   * put them in place. The list is newest first by id (a ULID), so this pages
   * from the first page under the active filter until every wanted id is seen
   * or a page goes past the oldest of them; a wanted id not seen by then is
   * excluded by the filter and its placeholder is dropped. One read runs at a
   * time and takes every id that committed meanwhile. A failed read leaves the
   * placeholders for the next live event (or a reload) to retry; a replace
   * while the read is in flight wins.
   */
  async function fill(): Promise<void> {
    if (filling) return;
    filling = true;
    try {
      while (wanted.size > 0 && !disposed) {
        const want = idSet(wanted);
        wanted.clear();
        const gen = generation;
        const scan = new FillScan<ExchangeRowDto>(want);
        let after: string | undefined;
        try {
          for (;;) {
            const page = await get<PageDto<ExchangeRowDto>>(EXCHANGES, params(after));
            if (gen !== generation || disposed) break;
            // Bounded: a pathological backlog is left to a reload.
            const done = scan.take(page.items, page.next_cursor);
            if (done || page.items.length === 0 || scan.scanned >= maxRows) break;
            after = page.next_cursor ?? undefined;
          }
        } catch {
          // Keep the placeholders; the next live event or a reload retries.
          for (const id of want) if (placeholders.has(id)) wanted.add(id);
          break;
        }
        if (gen !== generation || disposed) continue;
        // Fill in what was found; drop what the filter excludes.
        const next: Row[] = [];
        let edited = false;
        for (const r of rows) {
          const mine = want.has(r.id) && placeholders.has(r.id);
          const dto = mine ? scan.found.get(r.id) : undefined;
          if (dto) {
            next.push(toRow(dto));
            edited = true;
          } else if (mine && scan.settled) {
            // Excluded by the active filter: dropped.
            edited = true;
          } else {
            next.push(r);
          }
        }
        for (const id of want) if (scan.settled || scan.found.has(id)) placeholders.delete(id);
        if (edited) rows = next;
      }
    } finally {
      filling = false;
    }
  }

  function onEvent(ev: Event): void {
    queue.push(ev);
    if (!scheduled) {
      scheduled = true;
      schedule(flush);
    }
  }

  // On lagged/reconnect the delta we missed is unknown, so refetch the view
  // rather than assume continuity.
  const unsubscribe = subscribe(onEvent, () => void reload());

  return {
    get rows(): readonly Row[] {
      return rows;
    },
    get filter(): ExchangeFilter {
      return activeFilter;
    },
    get loading(): boolean {
      return loading;
    },
    get error(): string | null {
      return error;
    },
    get hasMore(): boolean {
      return nextCursor !== null;
    },
    /** True once `maxRows` rows are loaded: paging stops. */
    get capped(): boolean {
      return rows.length >= maxRows;
    },
    /** Increments on every replace (applyFilter/reload), not on append. */
    get generation(): number {
      return generation;
    },
    /** Index of a loaded row in `rows`, or -1. */
    indexOf(id: string): number {
      return ids().get(id) ?? -1;
    },
    byId(id: string): Row | null {
      const i = ids().get(id);
      return i === undefined ? null : rows[i];
    },
    /** Patch one in-memory row (after a tags/notes save); a miss is a no-op. */
    patchRow(id: string, patch: { tags?: string[]; notes?: string }): void {
      const idx = rows.findIndex((r) => r.id === id);
      if (idx < 0) return;
      const next = rows.slice();
      next[idx] = { ...next[idx], ...(patch.tags !== undefined ? { tags: patch.tags } : {}) };
      rows = next;
    },
    /**
     * Add `tag` to every id, one PATCH at a time in the given order. The PATCH
     * REPLACES the whole tag list, so a list is only ever built from tags we
     * trust:
     *  - every target's tags are snapshotted BEFORE the first await, so a row
     *    trimmed by the live-row cap mid-run still gets its own tags;
     *  - an id with no loaded row is reported failed (never PATCHed from []);
     *  - a live placeholder / uncommitted row, or one whose detail editor has a
     *    tag save in flight (after waiting for it), is read from the server
     *    first, and fails if that read fails.
     * The new tag is appended and the list deduped. A failure is recorded and
     * the run continues. An invalid tag throws before any request.
     */
    async bulkTag(ids: readonly string[], tag: string): Promise<BulkTagResult> {
      const probe = addTag([], tag);
      if (!probe.ok) throw new Error(probe.error);
      const clean = probe.tags[0];
      const plan = ids.map((id) => {
        const r = rows.find((x) => x.id === id);
        return {
          id,
          tags: r ? [...r.tags] : null,
          untrusted: r ? r.uncommitted || r.method === null : false,
        };
      });
      const res: BulkTagResult = { ok: [], failed: [] };
      for (const p of plan) {
        const { id } = p;
        if (p.tags === null) {
          res.failed.push({ id, error: 'row no longer loaded; reload and retry' });
          continue;
        }
        let base = p.tags;
        let fetch = p.untrusted;
        if (savePending(id)) {
          await saveSettled(id);
          fetch = true;
        }
        if (fetch) {
          try {
            base = (await getExchange(id)).tags ?? [];
          } catch (e) {
            res.failed.push({ id, error: `could not read current tags: ${e instanceof Error ? e.message : 'read failed'}` });
            continue;
          }
        }
        const current = base.filter((t, i) => base.indexOf(t) === i);
        let next: string[];
        if (current.includes(clean)) next = current;
        else {
          const added = addTag(current, clean);
          if (!added.ok) {
            res.failed.push({ id, error: added.error });
            continue;
          }
          next = added.tags;
        }
        try {
          await patch(id, { tags: next });
        } catch (e) {
          res.failed.push({ id, error: e instanceof Error ? e.message : 'failed to save tags' });
          continue;
        }
        res.ok.push(id);
        const idx = rows.findIndex((r) => r.id === id);
        if (idx >= 0) {
          const copy = rows.slice();
          copy[idx] = { ...copy[idx], tags: next };
          rows = copy;
        }
      }
      return res;
    },
    /** The distinct hosts of the given rows, in first-seen order (for scope). */
    bulkAddHosts(ids: readonly string[]): string[] {
      const hosts: string[] = [];
      for (const id of ids) {
        const host = rows.find((r) => r.id === id)?.host;
        if (host && !hosts.includes(host)) hosts.push(host);
      }
      return hosts;
    },
    applyFilter,
    reload,
    loadMore,
    dispose(): void {
      disposed = true;
      queue = [];
      unsubscribe();
    },
  };
}

/** The shared history store for the app. */
export const history = createHistory();

// ---------------------------------------------------------------------------
// Detail-view types (a pragmatic subset of crosswire_model::Exchange, rendered
// by ExchangeDetail). Byte payloads (head bytes, normalized header values)
// arrive base64-encoded per the model's bytes_serde wire choice.
// ---------------------------------------------------------------------------

/** One header field's spans into the raw head bytes. */
export interface HeaderSpanDto {
  name: { start: number; end: number };
  value: { start: number; end: number };
  line: { start: number; end: number };
}

/** The head of a message (serde-tagged by `type`). */
export type HeadDto =
  | {
      type: 'http1-raw';
      /** Raw head bytes (base64), including the terminating empty line. */
      bytes: string;
      spans?: unknown;
      parser_version?: number;
    }
  | {
      type: 'normalized';
      /** `[name, valueBytesBase64][]` in order. */
      map?: [string, string][];
    }
  | {
      type: 'tunnel';
      bytes_in: number;
      bytes_out: number;
      duration_ms: number;
      reason: string;
    };

/** A parse finding on the message. */
export interface DiagnosticDto {
  code: string;
  span: { start: number; end: number };
  severity: string;
}

/** The body of a message (serde-tagged by `type`). */
export interface BodyDto {
  type: string;
  truncated_at?: number | null;
}

/** One recorded request or response. */
export interface MessageDto {
  kind: string;
  fidelity: string;
  head: HeadDto;
  diagnostics?: DiagnosticDto[];
  body: BodyDto;
  /** Recorded edits; absent on records written before diffs existed. */
  diffs?: DiffDto[];
  /** Connection facts (crosswire_model::ConnectionInfo); absent on old records. */
  connection?: ConnectionDto;
}

/** The subset of ConnectionInfo the UI reads (Copy URL, send to Repeater). */
export interface ConnectionDto {
  target_addr?: string;
  port?: number;
  sni?: string | null;
  tls_version?: string | null;
}

/** The full exchange returned by `GET /exchanges/{id}`. */
export interface ExchangeDto {
  id: string;
  request: MessageDto;
  response?: MessageDto | null;
  scope_state?: string;
  state?: string;
  tags?: string[];
  notes?: string;
}
