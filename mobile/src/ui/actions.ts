import { tr } from "../i18n/core.ts";
import type { ItemUpdate } from "./api.ts";
import type { PhoenixItem, PhoenixFolder } from "./protocol.ts";
import { applyItemUpdate } from "./offline.ts";

// Desktop ActionDef / ActionStep. These three templates require no file,
// provider or plug-in access. Folder references resolve inside this library only.
export const templates = [
  {
    id: "favorite",
    get name() {
      return tr("batch.template_favorite_five_stars");
    },
    steps: [
      { type: "set_favourite", value: true },
      { type: "set_rating", rating: 5 },
    ],
  },
  {
    id: "reviewed",
    get name() {
      return tr("batch.template_mark_reviewed");
    },
    steps: [
      { type: "add_tags", tags: ["reviewed"] },
      { type: "set_seen", value: true },
    ],
  },
  {
    id: "edit",
    get name() {
      return tr("batch.template_needs_editing");
    },
    steps: [{ type: "add_tags", tags: ["to-edit"] }, { type: "clear_rating" }],
  },
];

type Step = { type: string; destructive: boolean; label: () => string; patch: (item: PhoenixItem) => ItemUpdate };
function step(raw: unknown, folders: readonly PhoenixFolder[]): Step | undefined {
  if (!raw || typeof raw !== "object") return;
  const { type, value, tags, text, url, rating, folder } = raw as Record<string, unknown>;
  const fixed = (label: () => string, fields: ItemUpdate, destructive = false) => ({
    type: String(type),
    destructive,
    label,
    patch: () => fields,
  });
  switch (type) {
    case "set_favourite":
      if (typeof value === "boolean")
        return fixed(() => tr(value ? "batch.favorite" : "batch.remove_favorite"), { favourite: value }, !value);
      break;
    case "set_seen":
      if (typeof value === "boolean") return fixed(() => tr(value ? "batch.mark_seen" : "batch.mark_unseen"), { seen: value });
      break;
    case "set_rating":
      if (typeof rating === "number" && Number.isInteger(rating) && rating >= 1 && rating <= 5)
        return fixed(() => tr("batch.stars", { count: rating }), { star: rating });
      break;
    case "clear_rating":
      return fixed(() => tr("batch.clear_rating"), { star: 0 }, true);
    case "set_annotation":
      if (typeof text === "string" && text.length <= 2000)
        return fixed(
          () => (text ? tr("batch.replace_notes", { text }) : tr("batch.clear_notes")),
          { annotation: text },
          true,
        );
      break;
    case "set_url":
      if (typeof url === "string" && url.length <= 2000)
        return fixed(() => (url ? tr("batch.replace_url", { url }) : tr("batch.clear_url")), { url }, true);
      break;
    case "move_to_trash":
      return fixed(() => tr("viewer.move_to_trash"), { trash: true }, true);
    case "add_tags":
    case "remove_tags": {
      if (
        !Array.isArray(tags) ||
        !tags.length ||
        tags.length > 50 ||
        !tags.every((t) => typeof t === "string" && t.trim() && t.length <= 80)
      )
        return;
      return {
        type,
        destructive: type === "remove_tags",
        label: () => tr(type === "add_tags" ? "batch.add_tags" : "batch.remove_tags", { tags: tags.join(", ") }),
        patch: (item) => {
          const all = new Map(item.tags.map((t) => [t.toLowerCase(), t]));
          for (const tag of tags) {
            const key = tag.toLowerCase();
            if (type === "remove_tags") all.delete(key);
            else if (!all.has(key)) all.set(key, tag);
          }
          return { tags: [...all.values()] };
        },
      };
    }
    case "add_to_folder":
    case "remove_from_folder":
    case "move_to_folder": {
      const ref = folder as { id?: number; name?: string };
      if (typeof ref?.id !== "number") return;
      const f = folders.find((f) => f.numericId === ref.id && f.name === ref.name);
      if (!f) return;
      const move = type === "move_to_folder",
        remove = type === "remove_from_folder";
      return {
        type,
        destructive: move || remove,
        label: () =>
          tr(
            move ? "batch.move_to_folder" : remove ? "batch.remove_from_folder" : "batch.add_to_folder",
            { folder: f.name },
          ),
        patch: (i) => ({
          folders: move
            ? [f.id]
            : remove
              ? i.folders.filter((id) => id !== f.id)
              : [...new Set([...i.folders, f.id])],
        }),
      };
    }
  }
}
export function actionPlan(raw: unknown, folders: readonly PhoenixFolder[]) {
  const def = raw as { name: string; steps: unknown[] };
  if (
    !def ||
    typeof def.name !== "string" ||
    !def.name.trim() ||
    !Array.isArray(def.steps) ||
    !def.steps.length ||
    def.steps.length > 32
  )
    return;
  const steps: Step[] = [];
  for (const value of def.steps) {
    const next = step(value, folders);
    if (!next) return;
    steps.push(next);
  }
  return {
    get name() {
      return def.name;
    },
    get steps() {
      return steps.map((s) => ({ type: s.type, destructive: s.destructive, label: s.label() }));
    },
    patch: (item: PhoenixItem) => {
      let update: ItemUpdate = {};
      for (const s of steps) {
        const fields = s.patch(item);
        update = { ...update, ...fields };
        item = applyItemUpdate(item, fields);
      }
      return update;
    },
  };
}
