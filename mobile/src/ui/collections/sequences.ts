// Bounded Viewer sequence session registry. Holds a bounded ID window and adjacent
// page cursors so Viewer can page cleanly across large collections without loading
// every item ID into route params.

import type { CollectionPage, CollectionQuery, ViewerSequence } from "../studioContracts.ts";

export const MAX_SEQUENCE_WINDOW = 1_200;
const MAX_SESSIONS = 12;

export interface SequenceSession {
  readonly key: string;
  readonly query?: CollectionQuery;
  ids: string[];
  windowStart: number;
  previousCursor: string | null;
  nextCursor: string | null;
  total: number | null;
  title?: string;
  returnFolderId?: string;
}

export class SequenceRegistry {
  private readonly sessions = new Map<string, SequenceSession>();
  private counter = 0;

  register(
    sequence: ViewerSequence,
    meta?: {
      readonly query?: CollectionQuery;
      readonly previousCursor?: string | null;
      readonly nextCursor?: string | null;
    },
  ): ViewerSequence {
    const key = sequence.sessionKey ?? `seq-${Date.now()}-${++this.counter}`;
    const totalIds = sequence.ids.length;
    const clampedIndex = Math.min(Math.max(0, sequence.index), Math.max(0, totalIds - 1));
    const sliceStart =
      totalIds > MAX_SEQUENCE_WINDOW
        ? Math.max(0, Math.min(totalIds - MAX_SEQUENCE_WINDOW, clampedIndex - Math.floor(MAX_SEQUENCE_WINDOW / 2)))
        : 0;
    const boundedIds = sequence.ids.slice(sliceStart, sliceStart + MAX_SEQUENCE_WINDOW);
    const baseWindowStart = sequence.windowStart ?? 0;
    const windowStart = baseWindowStart + sliceStart;
    const localIndex = Math.max(0, clampedIndex - sliceStart);
    const pageStep = 120;
    const previousCursor =
      windowStart > 0
        ? String(Math.max(0, windowStart - pageStep))
        : (meta?.previousCursor ?? null);
    const nextCursor =
      sliceStart + boundedIds.length < totalIds
        ? String(windowStart + boundedIds.length)
        : (meta?.nextCursor ?? null);

    const session: SequenceSession = {
      key,
      query: meta?.query,
      ids: [...boundedIds],
      windowStart,
      previousCursor,
      nextCursor,
      total: sequence.total ?? null,
      title: sequence.title,
      returnFolderId: sequence.returnFolderId,
    };
    this.sessions.delete(key);
    this.sessions.set(key, session);
    if (this.sessions.size > MAX_SESSIONS) {
      const oldest = this.sessions.keys().next();
      if (!oldest.done) this.sessions.delete(oldest.value);
    }
    return {
      ...sequence,
      ids: session.ids,
      index: localIndex,
      sessionKey: key,
      windowStart: session.windowStart,
      ...(session.total !== null ? { total: session.total } : {}),
    };
  }

  get(key: string): SequenceSession | undefined {
    return this.sessions.get(key);
  }

  async extend(
    key: string,
    direction: "next" | "previous",
    fetchPage: (query: CollectionQuery, cursor: string) => Promise<CollectionPage>,
  ): Promise<ViewerSequence | null> {
    const session = this.sessions.get(key);
    if (!session || !session.query) return null;
    const cursor = direction === "next" ? session.nextCursor : session.previousCursor;
    if (!cursor) return null;
    const page = await fetchPage(session.query, cursor);
    const incoming = page.items.map((item) => item.id);
    if (incoming.length === 0) return null;
    const existing = new Set(session.ids);
    const fresh = incoming.filter((id) => !existing.has(id));
    if (fresh.length === 0) return null;

    const pageSize = Math.max(1, page.items.length);
    if (direction === "next") {
      const combined = [...session.ids, ...fresh];
      const trim = Math.max(0, combined.length - MAX_SEQUENCE_WINDOW);
      session.ids = trim > 0 ? combined.slice(trim) : combined;
      session.windowStart += trim;
      session.nextCursor = page.nextCursor;
      if (trim > 0) {
        session.previousCursor =
          session.windowStart > 0 ? String(Math.max(0, session.windowStart - pageSize)) : null;
      }
    } else {
      const combined = [...fresh, ...session.ids];
      const trim = Math.max(0, combined.length - MAX_SEQUENCE_WINDOW);
      session.ids = trim > 0 ? combined.slice(0, MAX_SEQUENCE_WINDOW) : combined;
      session.windowStart = Math.max(0, session.windowStart - fresh.length);
      session.previousCursor =
        session.windowStart > 0 ? String(Math.max(0, session.windowStart - pageSize)) : null;
      if (trim > 0) {
        session.nextCursor = String(session.windowStart + session.ids.length);
      }
    }
    if (page.total !== null) session.total = page.total;
    return {
      ids: [...session.ids],
      index: 0,
      sessionKey: session.key,
      windowStart: session.windowStart,
      ...(session.total !== null ? { total: session.total } : {}),
      ...(session.title ? { title: session.title } : {}),
      ...(session.returnFolderId ? { returnFolderId: session.returnFolderId } : {}),
    };
  }

  clear(): void {
    this.sessions.clear();
  }
}
