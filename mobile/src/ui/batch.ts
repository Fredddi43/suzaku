import { tr, type TranslationKey } from "../i18n/core.ts";
import { NetworkError } from "./api.ts";
import { batchActionName, findLostEdit, isBatchId, type LostEdit } from "./changeset.ts";
import { choose } from "./nativeBridge.ts";
import { formatCount, type ChangeSetState, type ChangeSetStatus } from "./protocol.ts";
import { storage } from "./storage.ts";
import { desktopQuery, humanQuery, tagToken, type MatchAction } from "./search.ts";
import type { WallFilters } from "./screens/wallFilters.tsx";
import type { PhoenixCoreStore } from "./store.tsx";

export type Scope = { scope?: "all" | "trash"; folderId?: string; recursive?: boolean; dsl?: string };
export type BatchRequest = Scope & {
  action?: MatchAction;
  stars?: number;
  expected?: number;
  expectedChanges?: number;
  preview?: boolean;
};
/**
 * `status` is present only when the desktop applied the edit in a worker (`batchStatusVersion`);
 * the store then resolves once the batch settled, so `status` is `complete`, `failed` or `partial`.
 * A desktop that applies the edit before it answers sends `changed` and `changeSetId` alone.
 */
export type BatchResult = {
  count: number;
  changed?: number;
  changeSetId?: string;
  status?: ChangeSetState;
  total?: number;
  done?: number;
  error?: string | null;
};
type Store = PhoenixCoreStore;
export const supportsBatch = (store: Store) =>
  store.connectionStatus === "connected" &&
  !!store.bearerToken &&
  (store.libraryStats.mobileSearchVersion ?? 0) >= 2;

export function gridScope(
  filters: WallFilters,
  base: Scope,
  color: string | null,
  shape?: string | null,
): Scope | undefined {
  const { tagFilter, formats, minRating, kind } = filters;
  const effectiveShape = filters.shape ?? shape ?? null;
  const rating = filters.rating;
  const kinds = filters.kinds;
  if (
    color ||
    effectiveShape === "panoramic" ||
    tagFilter.rule === "or" ||
    [...tagFilter.include, ...tagFilter.exclude].some((t) => t.includes('"'))
  )
    return;
  const kindTokens = kinds?.length
    ? kinds.map((k) => "kind:" + (k === "animated_image" ? "gif" : k))
    : kind
      ? ["kind:" + (kind === "animated_image" ? "gif" : kind)]
      : [];
  const ratingToken = rating && rating.mode === "exact"
    ? "rating:=" + rating.stars
    : rating && rating.mode === "min"
      ? "rating:" + rating.stars
      : minRating
        ? "rating:" + minRating
        : undefined;
  const dsl = [
    base.dsl,
    effectiveShape && "shape:" + effectiveShape,
    ...kindTokens,
    ratingToken,
    filters.unseenOnly ? "is:unseen" : undefined,
    filters.favoritesOnly ? "is:favorite" : undefined,
    ...formats.map((f) => "ext:" + f),
    ...tagFilter.include.map(tagToken),
    ...tagFilter.exclude.map((t) => "-" + tagToken(t)),
  ]
    .filter(Boolean)
    .join(" ");
  return { ...base, dsl };
}

export { compileCollectionQuery } from "./collections/query.ts";

// Choices are stable ids: the history stores them. `matchingLabel` gives the text to show.
export const matchingGroups = [
  { title: "Favorite", choices: ["Favorite", "Unfavorite"] },
  { title: "Seen", choices: ["Mark seen", "Mark unseen"] },
  { title: "Rate", choices: ["5 stars", "4 stars", "3 stars", "2 stars", "1 star", "Clear rating"] },
];
export const matchingChoices = [...matchingGroups.flatMap((g) => g.choices), "Move to Trash"];
const actions: Record<string, MatchAction> = {
  Favorite: "favorite",
  Unfavorite: "unfavorite",
  "Mark seen": "seen",
  "Mark unseen": "unseen",
  "Move to Trash": "trash",
  Restore: "restore",
};
const labelKeys: Record<string, TranslationKey> = {
  Favorite: "batch.favorite",
  Unfavorite: "batch.unfavorite",
  "Mark seen": "batch.mark_seen",
  "Mark unseen": "batch.mark_unseen",
  "Clear rating": "batch.clear_rating",
  "Move to Trash": "viewer.move_to_trash",
  Restore: "viewer.restore",
};
export function matchingLabel(choice: string) {
  const stars = choice.match(/^([1-5]) stars?$/)?.[1];
  if (stars) return tr("batch.stars", { count: Number(stars) });
  const key = Object.hasOwn(labelKeys, choice) ? labelKeys[choice] : undefined;
  return key ? tr(key) : choice;
}
const groupKeys: TranslationKey[] = ["batch.group_favorite", "batch.group_seen", "batch.group_rate"];
/** Menu texts in the UI language; `editMatches` accepts either these or the ids. */
export const matchingMenu = () => ({
  groups: matchingGroups.map((group, i) => ({ title: tr(groupKeys[i]!), choices: group.choices.map(matchingLabel) })),
  choices: matchingChoices.map(matchingLabel),
});
type Target = { trash?: boolean; folder?: string; recursive?: boolean; dsl?: string };
export type Change = {
  id: string;
  label: string;
  scope: string;
  target?: Target;
  changed: number;
  at: number;
  partial?: boolean;
  phase?: "running" | "undoing" | "checking";
  total?: number;
  request?: LostEdit;
  local?: boolean;
};
const historyKey = (server: string) => "changes/v1/" + encodeURIComponent(server);
export function changes(server: string, now = Date.now()): Change[] {
  try {
    const rows = JSON.parse(storage.getString(historyKey(server)) ?? "[]");
    if (Array.isArray(rows))
      return rows.filter(
        (r) =>
          typeof r?.id === "string" &&
          typeof r.label === "string" &&
          typeof r.scope === "string" &&
          // Earlier releases cached other clients' history with this fallback scope.
          !(isBatchId(r.id) && r.scope === "Desktop" && !r.local) &&
          Number.isSafeInteger(r.changed) &&
          r.at > now - 30 * 86400000,
      );
  } catch {
    /* Damaged local history cannot prevent the queue from opening. */
  }
  return [];
}
type Event = { server: string; message: string; change?: Change; busy?: boolean; historyOnly?: boolean };
const listeners = new Set<(event: Event) => void>();
export function watchChanges(fn: (event: Event) => void) {
  listeners.add(fn);
  return () => {
    listeners.delete(fn);
  };
}
const pending = new Map<string, string>();
export const batchProgress = (server: string) => pending.get(server);
function publish(server: string, message: string, change?: Change, busy = false) {
  if (busy) pending.set(server, message);
  else pending.delete(server);
  for (const fn of listeners) fn({ server, message, change, busy });
}
function persist(server: string, history: Change[]) {
  storage.set(historyKey(server), JSON.stringify(history.map(row => ({ ...row, local: true }))));
}
function replace(server: string, id: string, next?: Change) {
  const rest = changes(server).filter((row) => row.id !== id && row.id !== next?.id);
  persist(server, next ? [next, ...rest] : rest);
}

function fromDesktop(status: ChangeSetStatus, local: Change): Change | undefined {
  if (status.status === "undone" || status.status === "failed") return;
  const working = status.status === "running" || status.status === "undoing";
  return {
    id: status.changeSetId,
    local: true,
    label: local.label,
    scope: local.scope,
    ...(local.target ? { target: local.target } : {}),
    changed: working || status.status === "partial" ? status.done : status.changed,
    at: local.at,
    ...(working ? { phase: status.status as "running" | "undoing", total: status.total } : {}),
    ...(status.status === "partial" ? { partial: true } : {}),
  };
}
type HistorySource = Pick<import("./api.ts").PhoenixClient, "changeSetHistory" | "changeSetStatus">;

// The local draft is durable before the POST. The first server response replaces
// its temporary key. A killed process may leave either representation behind.
export async function reconcileHistory(server: string, source: HistorySource, current = () => true) {
  if (pending.has(server)) return false;
  const before = storage.getString(historyKey(server));
  const local = changes(server);
  if (!local.some(c => c.request || isBatchId(c.id))) return false;
  const remote = (await source.changeSetHistory(100)).filter((s) => isBatchId(s.changeSetId));
  const rows = new Map(remote.map((s) => [s.changeSetId, s]));
  for (const entry of local) {
    if (!current() || pending.has(server)) return false;
    if (isBatchId(entry.id) && !rows.has(entry.id)) {
      const status = await source.changeSetStatus(entry.id);
      if (status) rows.set(entry.id, status);
    }
  }
  if (!current() || pending.has(server) || storage.getString(historyKey(server)) !== before) return false;
  const known = new Map(local.map((row) => [row.id, row]));
  const recovered: Change[] = [];
  for (const draft of local.filter((c) => c.request)) {
    const found = findLostEdit(
      remote.filter((s) => !known.has(s.changeSetId)),
      draft.request!,
    );
    if (found) known.set(found.changeSetId, draft);
    // Planning can take several minutes before the desktop allocates a key.
    else if (Date.now() - draft.at < 10 * 60_000) recovered.push(draft);
  }
  for (const status of rows.values()) {
    // A shared desktop's history is a lookup table, not this phone's Undo list.
    const own = known.get(status.changeSetId);
    if (!own) continue;
    const entry = fromDesktop(status, own);
    if (entry) recovered.push(entry);
  }
  recovered.push(...local.filter((c) => !c.request && !isBatchId(c.id)));
  recovered.sort((a, b) => b.at - a.at);
  if (JSON.stringify(recovered) === JSON.stringify(local)) return false;
  persist(server, recovered);
  for (const fn of listeners) fn({ server, message: "", historyOnly: true });
  return true;
}

function remember(server: string, change: Change) {
  replace(server, change.id, change);
  publish(
    server,
    tr(change.partial ? "batch.interrupted_after" : "batch.updated", { count: formatCount(change.changed) }),
    change,
  );
}
/** Live progress line; an unchanged line is not republished. */
function progress(server: string, message: string) {
  if (pending.get(server) !== message) publish(server, message, undefined, true);
}
export async function undoChange(store: Store, change: Change) {
  const server = store.serverUrl;
  if (pending.has(server) || !changes(server).some((row) => row.id === change.id)) return;
  const action = matchingLabel(change.label);
  publish(server, tr("batch.undoing_action", { action }), undefined, true);
  try {
    if (change.request) throw Error(tr("batch.waiting_for_desktop"));
    if (store.libraryStats?.batchStatusVersion && isBatchId(change.id)) {
      const live = await store.batchStatus(change.id);
      const latest = live && fromDesktop(live, change);
      replace(server, change.id, latest ?? undefined);
      if (!latest) {
        publish(server, tr("batch.change_unavailable"));
        return;
      }
      if (latest.phase) {
        publish(server, tr(latest.phase === "undoing" ? "batch.still_undoing" : "batch.still_applying"));
        return;
      }
    }
    const skipped = await store.undoBatch(change.id, (status) => {
      if (status.status === "undoing" || status.status === "partial")
        replace(server, change.id, fromDesktop({ ...status, changeSetId: change.id }, change));
      if (status.total)
        progress(
          server,
          tr("batch.undoing_progress", {
            action,
            done: formatCount(status.done),
            count: formatCount(status.total),
          }),
        );
    });
    storage.set(historyKey(server), JSON.stringify(changes(server).filter((row) => row.id !== change.id)));
    publish(server, skipped ? tr("batch.undone_with_kept", { count: formatCount(skipped) }) : tr("batch.changes_undone"));
  } catch (error) {
    publish(server, "");
    await choose(
      tr("batch.could_not_finish_undo"),
      [],
      "",
      error instanceof Error ? error.message : tr("batch.reconnect_and_retry"),
      tr("common.ok"),
    );
  }
}
function targetOf(store: Store, scope: Scope): Target {
  return {
    trash: scope.scope === "trash",
    folder: scope.folderId
      ? (store.folders.find((f) => f.id === scope.folderId)?.name ?? scope.folderId)
      : "",
    recursive: scope.recursive,
    dsl: scope.dsl,
  };
}
function describeTarget({ trash, folder, recursive, dsl }: Target) {
  return [
    folder
      ? recursive
        ? tr("batch.folder_and_subfolders", { folder })
        : folder
      : tr(trash ? "nav.trash" : "batch.all_files"),
    humanQuery(dsl ?? ""),
  ]
    .filter(Boolean)
    .join(" · ");
}

/** Rows saved by earlier releases hold only the finished text. */
export const changeScope = (change: Change) =>
  change.target ? describeTarget(change.target) : change.scope;

/** Count and preview use the same scope and action as the guarded write. */
export async function editMatches(store: Store, scope: Scope, refresh?: () => void, picked = "Restore") {
  const server = store.serverUrl;
  if (pending.has(server)) return;
  const label = [...matchingChoices, "Restore"].find((id) => id === picked || matchingLabel(id) === picked) ?? picked;
  const shown = matchingLabel(label);
  const action = actions[label] ?? "rate";
  if (scope.scope === "trash" ? label !== "Restore" : !matchingChoices.includes(label)) return;
  const stars = action === "rate" ? (label === "Clear rating" ? 0 : Number(label[0])) : undefined;
  const target = targetOf(store, scope);
  const scopeText = describeTarget(target);
  let writing = false;
  let draft: Change | undefined;
  const followed: { status?: ChangeSetStatus } = {};
  let recorded = false;
  try {
    const query = { ...scope, ...desktopQuery(scope.dsl ?? "", 2) };
    const { count } = await store.updateMatching(query);
    if (!count) {
      await choose(tr("batch.no_matching_files"), [], "", "", tr("common.ok"));
      return;
    }
    const request = { ...query, action, stars };
    const check = await store.updateMatching({ ...request, preview: true });
    if (check.count !== count || check.changed === undefined)
      throw Error(tr("batch.matches_changed"));
    if (!check.changed) {
      await choose(tr("batch.no_changes_needed"), [], "", "", tr("common.ok"));
      return;
    }
    const message =
      scopeText +
      "\n" +
      tr("batch.files_will_change", { changed: formatCount(check.changed), count: formatCount(count) });
    if (!(await choose(tr("batch.confirm_action", { action: shown }), [shown], action === "trash" ? shown : "", message))) return;
    if (pending.has(server)) return;
    writing = true;
    const at = Date.now();
    draft = {
      id: "request-" + at,
      at,
      label,
      scope: scopeText,
      target,
      changed: 0,
      phase: "running",
      total: check.changed,
      request: { action: batchActionName(action, stars), changed: check.changed, startedAt: at },
    };
    replace(server, draft.id, draft);
    publish(server, tr("batch.updating", { count: formatCount(check.changed) }), undefined, true);
    const result = await store.updateMatching(
      { ...request, expected: count, expectedChanges: check.changed },
      (status) => {
        if (draft && status.status === "running") {
          recorded = true;
          replace(server, draft.id, {
            ...draft,
            request: undefined,
            id: status.changeSetId,
            changed: status.done,
          });
        }
        followed.status = status;
        progress(
          server,
          tr("batch.updating_progress", {
            done: formatCount(status.done),
            count: formatCount(status.total || check.changed!),
          }),
        );
      },
    );
    if (!recorded || result.status === "failed" || result.status === "undone")
      replace(server, recorded ? followed.status!.changeSetId : draft.id);
    if (result.status === "failed") {
      // Stopped and rolled back: nothing changed and there is nothing to undo.
      publish(server, "");
      refresh?.();
      await choose(
        tr("batch.could_not_edit_files"),
        [],
        "",
        result.error || tr("batch.edit_rolled_back"),
        tr("common.ok"),
      );
      return;
    }
    if (result.status === "partial" && result.changeSetId) {
      // A rollback that could not finish: keep the recovery key so Undo can be asked again.
      remember(server, {
        id: result.changeSetId,
        label,
        scope: scopeText,
        target,
        changed: result.done || result.changed || 0,
        at: Date.now(),
        partial: true,
      });
      refresh?.();
      await choose(
        tr("batch.undo_in_uploads_and_edits"),
        [],
        "",
        result.error || tr("batch.some_not_restored"),
        tr("common.ok"),
      );
      return;
    }
    if (result.status && result.status !== "complete") {
      publish(server, "");
      refresh?.();
      await choose(tr("batch.could_not_edit_files"), [], "", tr("batch.undone_on_desktop"), tr("common.ok"));
      return;
    }
    if (result.changeSetId)
      remember(server, {
        id: result.changeSetId,
        label,
        scope: scopeText,
        target,
        changed: result.changed ?? 0,
        at: Date.now(),
      });
    else publish(server, tr("batch.changes_saved"));
    refresh?.();
  } catch (error) {
    const message = error instanceof Error ? error.message : tr("batch.check_connection");
    // A stopped batch normally rolls back automatically. Only a failed
    // rollback returns an explicit recovery key in the daemon error.
    const id = message.match(/Undo change set (batch-[A-Za-z0-9_-]+)/)?.[1];
    const changed = Number(message.match(/stopped after (\d+)/)?.[1] ?? 0);
    if (!id && writing && followed.status && draft) {
      const row = fromDesktop(followed.status, draft);
      replace(
        server,
        followed.status.changeSetId,
        row && { ...row, phase: row.phase ? "checking" : undefined },
      );
      publish(server, "");
      refresh?.();
      await choose(
        tr("batch.checking_desktop_progress"),
        [],
        "",
        tr("batch.lost_contact"),
        tr("common.ok"),
      );
      return;
    }
    if (draft && !(error instanceof NetworkError && store.libraryStats?.batchStatusVersion))
      replace(server, draft.id);
    if (id && writing) {
      remember(server, { id, label, scope: scopeText, target, changed, at: Date.now(), partial: true });
      refresh?.();
    } else if (writing) publish(server, "");
    await choose(id ? tr("batch.undo_in_uploads_and_edits") : tr("batch.could_not_edit_files"), [], "", message, tr("common.ok"));
  }
}
