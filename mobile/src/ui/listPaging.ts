// Keyset paging for `/api/item/list`. Pagers keep counting in offsets (a page can also come from
// the SQLite catalog, which pages by offset); the server's `nextCursor` is remembered as "this
// query continues at offset N" and sent in place of that offset. An offset seeks nothing:
// phoenixd re-reads every row before it, a cursor starts at the next row.
import type { PhoenixClient } from "./api.ts";
import { ITEM_PAGE_SIZE, SuzakuApiError, type ItemListPage, type ItemListQuery, type PhoenixItem } from "./protocol.ts";

export type PageClient = Pick<PhoenixClient, "items"> & Partial<Pick<PhoenixClient, "itemsPage">>;
export interface ListPage { items: PhoenixItem[]; hasMore: boolean }

/** Remembered continuations per client, most recent last. */
const MAX_CURSORS = 256;
interface ClientCursors { legacy: boolean; next: Map<string, string> }
const state = new WeakMap<object, ClientCursors>();

/** The whole query except where it starts: a cursor is only valid for the filter and order it was made for. */
function queryKey(query: ItemListQuery) {
  const { offset: _offset, limit: _limit, cursor: _cursor, ...rest } = query;
  return JSON.stringify(Object.keys(rest).sort().map(k => [k, rest[k as keyof typeof rest]]));
}

/** One page of `query` from `query.offset`. Uses keyset paging when the server has it, and offset
 * paging for an older phoenixd, an offset with no remembered cursor, or a refused cursor. */
export async function listPage(client: PageClient, query: ItemListQuery): Promise<ListPage> {
  const limit = query.limit ?? ITEM_PAGE_SIZE;
  const offset = query.offset ?? 0;
  const byOffset = async (): Promise<ListPage> => {
    const items = await client.items({ ...query, offset, cursor: undefined });
    return { items, hasMore: items.length >= limit };
  };
  let cursors = state.get(client);
  if (!cursors) {
    cursors = { legacy: false, next: new Map() };
    state.set(client, cursors);
  }
  if (!client.itemsPage) return byOffset();
  // A first page always asks for keyset paging (an older daemon answers it like an offset page),
  // so a phoenixd upgraded while the app runs is picked up again.
  if (cursors.legacy && offset !== 0) return byOffset();
  const key = queryKey(query) + "@" + offset;
  const cursor = offset === 0 ? "" : cursors.next.get(key);
  if (cursor === undefined) return byOffset();
  // Most recently used last, so eviction drops the oldest walk.
  if (cursor) { cursors.next.delete(key); cursors.next.set(key, cursor); }
  let page: ItemListPage;
  try {
    page = await client.itemsPage({ ...query, offset: undefined, cursor });
  } catch (error) {
    // A cursor the server no longer accepts (another order, a restarted daemon's format) pages by offset.
    if (cursor && error instanceof SuzakuApiError && error.status === 400) {
      cursors.next.delete(key);
      return byOffset();
    }
    throw error;
  }
  if (!page.keyset) {
    // An older phoenixd ignored the cursor and answered offset 0.
    cursors.legacy = true;
    cursors.next.clear();
    return cursor ? byOffset() : { items: page.items, hasMore: page.items.length >= limit };
  }
  cursors.legacy = false;
  // The used cursor stays: a page asked for again (a retry, a cancelled load) seeks the same row.
  if (page.nextCursor) {
    const next = queryKey(query) + "@" + (offset + page.items.length);
    cursors.next.delete(next);
    cursors.next.set(next, page.nextCursor);
    if (cursors.next.size > MAX_CURSORS) cursors.next.delete(cursors.next.keys().next().value!);
  }
  return { items: page.items, hasMore: page.nextCursor !== null };
}
