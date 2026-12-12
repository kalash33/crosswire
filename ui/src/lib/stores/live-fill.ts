// Bookkeeping for filling in live placeholder rows in the history store. Kept
// out of the `.svelte.ts` store for the same reason as row-index.ts: these are
// plain, non-reactive id sets and lookups, not reactive state.

/** A plain set of exchange ids. */
export function idSet(ids: Iterable<string> = []): Set<string> {
  return new Set(ids);
}

/**
 * One read-back of wanted rows from `GET /exchanges`, page by page. The list
 * is newest first by id (a ULID, so string order is time order): the scan is
 * settled once every wanted id was seen, the list ended, or a page went past
 * the oldest wanted id. A wanted id still unseen by then is not in the
 * filtered list.
 */
export class FillScan<T extends { id: string }> {
  readonly found = new Map<string, T>();
  settled = false;
  scanned = 0;
  private readonly oldest: string;

  constructor(readonly want: ReadonlySet<string>) {
    let oldest = '';
    for (const id of want) if (oldest === '' || id < oldest) oldest = id;
    this.oldest = oldest;
  }

  /** Take one page; returns true when the scan is settled. */
  take(items: readonly T[], nextCursor: string | null): boolean {
    for (const r of items) if (this.want.has(r.id)) this.found.set(r.id, r);
    this.scanned += items.length;
    const last = items.length > 0 ? items[items.length - 1].id : undefined;
    this.settled =
      this.found.size === this.want.size || nextCursor === null || (last !== undefined && last < this.oldest);
    return this.settled;
  }
}
