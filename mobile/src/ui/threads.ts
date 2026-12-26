// Pure helpers behind the Assistant's conversation list: ordering, search, row preview and the
// short date label. Threads are local (MMKV); the daemon's assistant endpoint is stateless.

import type { AssistantMessage, AssistantThread } from "./store.tsx";
import type { KeyValueStore } from "./storage.ts";
import type { PhoenixItem } from "./protocol.ts";
import { tr, type TranslationKey } from "../i18n/core.ts";

/** Stored title of an unnamed chat, compared by the store. {@link threadTitle} shows it translated. */
export const DEFAULT_THREAD_TITLE = "New Chat";
/** The conversation list shows a search field once there are at least this many chats. */
export const THREAD_SEARCH_MIN = 6;
/** Normal budget for chats, subject to retaining every outstanding change. */
export const THREAD_LIMIT = 50;

/** Stop once the visible cells are filled. Each uncached file can require a disk read. */
export function previewItems<T>(ids: readonly string[], limit: number, resolve: (id: string) => T | undefined): T[] {
  const found: T[] = [];
  for (const id of ids) {
    if (found.length >= limit) break;
    const item = resolve(id);
    if (item !== undefined) found.push(item);
  }
  return found;
}

/** Only resolve the full set after a tap. The preview can have gaps if
 * some files are unavailable offline or removed between rendering and opening. */
export function previewTarget(ids: readonly string[], tapped: string, available: (id: string) => boolean) {
  const visible = ids.filter(available);
  const index = visible.indexOf(tapped);
  return index < 0 ? null : { ids: visible, index };
}

/**
 * Fetches missing assistant preview items (up to `limit`) in a single batched lookup,
 * deduplicating IDs and discarding trashed or unrequested entries.
 */
export async function fetchMissingPreviewItems(
  ids: readonly string[],
  limit: number,
  hasLocal: (id: string) => boolean,
  client: { itemInfos(ids: readonly string[], signal?: AbortSignal): Promise<readonly PhoenixItem[]> },
  signal?: AbortSignal,
): Promise<Map<string, PhoenixItem>> {
  const missing: string[] = [];
  const wanted = new Set<string>();
  const capped = Math.max(0, Math.trunc(limit));
  for (const id of ids.slice(0, capped)) {
    if (!id || wanted.has(id) || hasLocal(id)) continue;
    wanted.add(id);
    missing.push(id);
  }
  const rows = new Map<string, PhoenixItem>();
  if (missing.length === 0) return rows;
  const fetched = await client.itemInfos(missing, signal).catch(() => [] as readonly PhoenixItem[]);
  for (const item of fetched) {
    if (wanted.has(item.id) && !item.trashed) {
      rows.set(item.id, item);
    }
  }
  return rows;
}

const LEGACY_THREADS = "assistant/threads/v1";
const threadKey = (library: string) => "assistant/threads/v2/" + encodeURIComponent(library);

export function saveThreads(kv: KeyValueStore, library: string | null, threads: readonly AssistantThread[], active: string | null, verify = false) {
  if (!library) {
    if (verify) throw new Error(tr("assistant.no_library_selected"));
    return;
  }
  if (verify && library !== "sample" && !kv.durable) throw new Error(tr("assistant.device_storage_required"));
  const key = threadKey(library);
  const serialized = JSON.stringify(threadsToKeep(threads, THREAD_LIMIT, [active]));
  kv.set(key, serialized);
  if (verify && kv.getString(key) !== serialized) throw new Error(tr("assistant.could_not_verify_undo_history"));
}

/** The original history had no desktop identity. Migrate the conversations once
 * to the library selected at upgrade, keeping text but never old file actions. */
export function loadThreads(kv: KeyValueStore, library: string | null, upgrade = false): AssistantThread[] {
  const blank = (): AssistantThread[] => [{ id: "thread-" + Date.now(), title: DEFAULT_THREAD_TITLE, messages: [], updatedAt: Date.now() }];
  if (!library) return blank();
  try {
    const saved = kv.getString(threadKey(library));
    const legacy = !saved && upgrade;
    const raw = saved || (legacy ? kv.getString(LEGACY_THREADS) : undefined);
    if (!raw) return blank();
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return blank();
    const valid: AssistantThread[] = parsed.filter(thread => typeof thread?.id === "string"
      && typeof thread.title === "string" && Array.isArray(thread.messages));
    if (!valid.length) return blank();
    // The active thread may be the 51st entry in v2. It was already pinned at save time.
    const threads = (legacy ? threadsToKeep(valid) : valid).map(thread => {
      const messages = thread.messages.map((message, i) => {
        if (legacy) {
          return { id: thread.id + "-" + i, text: message.text, role: message.role, createdAt: message.createdAt, itemIds: [] };
        }
        // The sample catalogue and its in-memory changes reset with each run.
        if (library === "sample") return { ...message, proposal: undefined, applying: undefined, applied: undefined };
        return message;
      });
      return { ...thread, messages };
    });
    if (legacy) {
      saveThreads(kv, library, threads, null);
      kv.remove(LEGACY_THREADS);
    }
    return threads;
  } catch { return blank(); }
}

export interface Receipt {
  changeSetId: string;
  order: number;
}

export function outstanding(m: AssistantMessage) {
  return Boolean(m.applying || m.applied || m.proposal?.status === "applied");
}

/** Editing a prompt or retrying a reply replaces its suffix. Protect the earlier
 * checkpoints as well as the cards, even if an old menu invokes the action. */
export function changeHistory(messages: readonly AssistantMessage[], id: string, action: "delete" | "edit" | "retry" | "revert") {
  const at = messages.findIndex(m => m.id === id);
  if (at < 0) return null;
  const end = action === "revert" ? at + 1 : at;
  if (messages.slice(end).some(outstanding)) return null;
  return action === "delete" ? messages.filter((_, i) => i !== at) : messages.slice(0, end);
}

type Transition = "applying" | "proposed" | "rejected" | "applied" | "undone" | "dismissed";
export function withProposalStatus(threads: readonly AssistantThread[], id: string, status: Transition, receipt?: Receipt) {
  return threads.map(thread => {
    if (!thread.messages.some(m => m.proposal?.id === id)) return thread;
    const messages = thread.messages.map((m): AssistantMessage => {
      const proposal = m.proposal;
      if (proposal?.id !== id) return m;
      if (status === "undone") {
        if (proposal.status !== "applied" || m.applied?.changeSetId !== receipt?.changeSetId) return m;
        return { ...m, proposal: { ...proposal, status }, applied: undefined };
      }
      if (proposal.status !== "proposed" || m.applied) return m;
      if (status === "applying") return { ...m, applying: true };
      if (status === "dismissed" && m.applying) return m;
      if (status === "rejected") return { ...m, proposal: undefined, applying: undefined };
      return { ...m, proposal: { ...proposal, status }, applying: undefined, applied: receipt };
    });
    return { ...thread, messages };
  });
}

export function latestApplied(threads: readonly AssistantThread[]) {
  let latest: AssistantMessage | undefined;
  for (const thread of threads) for (const card of thread.messages) {
    if (card.proposal?.status === "applied" && card.applied?.changeSetId && Number.isSafeInteger(card.applied.order)
      && card.applied.order > (latest?.applied?.order ?? -1)) latest = card;
  }
  return latest;
}

/** Plan the entire suffix before sending anything. A proposal can be applied
 * long after a later message. Only the receipt identifies the inverse. */
export async function revertAfter(messages: readonly AssistantMessage[], checkpoint: string,
  current: () => boolean, undo: (id: string, receipt: Receipt) => Promise<void>) {
  const at = messages.findIndex(m => m.id === checkpoint);
  if (at < 0) return false;
  const effects = messages.slice(at + 1).filter(outstanding).map(card => {
    if (card.applying) throw new Error(tr("assistant.apply_unconfirmed_before_revert"));
    const receipt = card.applied;
    if (card.proposal?.status !== "applied" || !receipt?.changeSetId || !Number.isSafeInteger(receipt.order)) {
      throw new Error(tr("assistant.missing_undo_history"));
    }
    return { id: card.proposal.id, receipt };
  });
  effects.sort((a, b) => b.receipt.order - a.receipt.order);
  for (const effect of effects) {
    if (!current()) return false;
    await undo(effect.id, effect.receipt);
  }
  return current();
}

/** Text replies may be abandoned on navigation. A write owns its library
 * until the desktop responds, including across a reconnect or fork. */
export function assistantActivity() {
  const writing = new Set<string>();
  let reply: symbol | undefined;
  const busy = (key: string | null) => !!reply || (key !== null && writing.has(key));
  return {
    busy,
    leave() { reply = undefined; },
    start(key: string | null, write: boolean) {
      if (!key || busy(key)) return null;
      if (write) {
        writing.add(key);
        return () => { writing.delete(key); };
      }
      const ticket = Symbol();
      reply = ticket;
      return () => { if (reply === ticket) reply = undefined; };
    },
  };
}

/** Newest activity first. Stable for equal timestamps. */
export function sortThreads(threads: readonly AssistantThread[]): AssistantThread[] {
  return threads
    .map((thread, index) => ({ thread, index }))
    .sort((a, b) => b.thread.updatedAt - a.thread.updatedAt || a.index - b.index)
    .map((entry) => entry.thread);
}

/** Fill the remaining budget by recency without reordering the pinned chats. */
export function threadsToKeep(threads: readonly AssistantThread[], limit = THREAD_LIMIT, pinned: readonly (string | null)[] = []): AssistantThread[] {
  if (threads.length <= limit) return [...threads];
  const must = threads.filter(t => pinned.includes(t.id) || t.messages.some(outstanding)).map(t => t.id);
  const keep = new Set(must);
  for (const thread of sortThreads(threads)) {
    if (keep.size >= limit) break;
    keep.add(thread.id);
  }
  return threads.filter((thread) => keep.has(thread.id));
}

export function threadTitle(thread: AssistantThread): string {
  const title = thread.title.trim();
  return title === "" || title === DEFAULT_THREAD_TITLE ? tr("assistant.new_chat_title") : title;
}

const squash = (text: string) => text.replace(/\s+/g, " ").trim();

/** One line for the row: the last thing said, or what the last proposal was about. */
export function threadPreview(thread: AssistantThread, limit = 140): string {
  for (let i = thread.messages.length - 1; i >= 0; i -= 1) {
    const message = thread.messages[i]!;
    const text = squash(message.text ?? "") || squash(message.proposal?.summary ?? "");
    if (text === "") continue;
    const line = message.role === "user" ? tr("assistant.preview_you", { text }) : text;
    return line.length > limit ? `${line.slice(0, limit - 1)}…` : line;
  }
  return tr("assistant.no_messages_yet");
}

/** Case-insensitive search over the title and every message; all words must appear. */
export function filterThreads(threads: readonly AssistantThread[], query: string): AssistantThread[] {
  const words = squash(query).toLowerCase().split(" ").filter(Boolean);
  if (words.length === 0) return [...threads];
  return threads.filter((thread) => {
    const haystack = `${threadTitle(thread)}\n${thread.messages.map((message) => message.text ?? "").join("\n")}`.toLowerCase();
    return words.every((word) => haystack.includes(word));
  });
}

const MONTHS: readonly TranslationKey[] = [
  "assistant.month_short_jan", "assistant.month_short_feb", "assistant.month_short_mar",
  "assistant.month_short_apr", "assistant.month_short_may", "assistant.month_short_jun",
  "assistant.month_short_jul", "assistant.month_short_aug", "assistant.month_short_sep",
  "assistant.month_short_oct", "assistant.month_short_nov", "assistant.month_short_dec",
];
const WEEKDAYS: readonly TranslationKey[] = [
  "assistant.weekday_short_sun", "assistant.weekday_short_mon", "assistant.weekday_short_tue", "assistant.weekday_short_wed",
  "assistant.weekday_short_thu", "assistant.weekday_short_fri", "assistant.weekday_short_sat",
];
const startOfDay = (ms: number) => { const d = new Date(ms); d.setHours(0, 0, 0, 0); return d.getTime(); };

/** "14:05" today, "Yesterday", a weekday inside the last week, then "Dec 8" / "Dec 8, 2025". */
export function threadDateLabel(ms: number, now: number, formatTime: (ms: number) => string): string {
  if (!Number.isFinite(ms) || ms <= 0) return "";
  const days = Math.round((startOfDay(now) - startOfDay(ms)) / 86_400_000);
  if (days <= 0) return formatTime(ms) || tr("assistant.today");
  if (days === 1) return tr("assistant.yesterday");
  const date = new Date(ms);
  if (days < 7) return tr(WEEKDAYS[date.getDay()]!);
  const params = { month: tr(MONTHS[date.getMonth()]!), day: date.getDate() };
  const year = date.getFullYear();
  return new Date(now).getFullYear() === year ? tr("assistant.date_month_day", params) : tr("assistant.date_month_day_year", { ...params, year });
}

/** Puts a restored chat back (Undo) without duplicating it. */
export function insertThread(threads: readonly AssistantThread[], thread: AssistantThread): AssistantThread[] {
  return sortThreads([thread, ...threads.filter((entry) => entry.id !== thread.id)]);
}
