// Deterministic metadata for the sample library. DemoImages supplies the matching stills.
import { tr } from "../i18n/core.ts";
import type { ItemUpdate } from "./api.ts";
import { withTag } from "./logic.ts";
import { posterPalette } from "./demoArt.ts";
import type { AssistantReply, PhoenixFolder, PhoenixItem, PhoenixPlugin } from "./protocol.ts";
import { formatCount, kindFromExt } from "./protocol.ts";

// Each row is a leaf with a real path and six individually named studies.
const COLLECTIONS = [
  ["Photography/Field Notes/Coast", "jpg heic jpg png webp jpg", "Tide line|Salt marsh|Blue hour|Breakwater|Dune grass|Morning mist"],
  ["Architecture/Materials", "jpg png webp jpg pdf jpg", "Brick vault|Light well|Folded stairs|Atrium roof|Courtyard plan|Timber joints"],
  ["UI Design/Interaction", "png gif png svg webp gif", "Calendar picker|Focus transition|Library grid|Volume dial|Field notes form|Search expansion"],
  ["3D Art/Studies", "png jpg webp png glb png", "Clay vessels|Glass knot|Paper lantern|Copper mesh|Stone arch|Ceramic tiles"],
  ["Motion Clips/Loops", "mp4 mp4 mp4 mp4 mp4 mp4", "Water caustics|Crossing lights|Cloud drift|Turning pages|River current|Transit lines"],
  ["Typography/Specimens", "png svg pdf jpg png webp", "Ink traps|Variable widths|Type specimen|Street lettering|Numeral grid|Counterforms"],
] as const;
const CLIP_BYTES = [135663, 150698, 217178, 145691, 153374, 241298] as const;
const BASE_TIME_MS = 1_760_000_000_000;

/** Small deterministic PRNG (mulberry32). */
function prng(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** HSL (`h` 0..360, `s`/`l` 0..1) to sRGB `0..=255`. */
export function hslToRgb(h: number, s: number, l: number): [number, number, number] {
  const hue = (((h % 360) + 360) % 360) / 360;
  const q = l < 0.5 ? l * (1 + s) : l + s - l * s;
  const p = 2 * l - q;
  const channel = (t: number): number => {
    let x = t;
    if (x < 0) x += 1;
    if (x > 1) x -= 1;
    if (x < 1 / 6) return p + (q - p) * 6 * x;
    if (x < 1 / 2) return q;
    if (x < 2 / 3) return p + (q - p) * (2 / 3 - x) * 6;
    return p;
  };
  return [
    Math.round(channel(hue + 1 / 3) * 255),
    Math.round(channel(hue) * 255),
    Math.round(channel(hue - 1 / 3) * 255),
  ];
}

const folders: PhoenixFolder[] = [];
const items: PhoenixItem[] = [];
for (const [path, formats, titles] of COLLECTIONS) {
  const parts = path.split("/");
  const ids = parts.map((_, i) => parts.slice(0, i + 1).join("-").toLowerCase().replace(/ /g, "-"));
  const first = items.length;
  parts.forEach((name, depth) => {
    const parent = ids[depth - 1] ?? null;
    const leaf = depth === parts.length - 1;
    folders.push({
      id: ids[depth]!, name, parent, parentId: parent, modifiedAt: BASE_TIME_MS,
      itemCount: leaf ? 6 : 0, recursiveItemCount: 6, childCount: leaf ? 0 : 1,
      coverItemId: `demo-${first + 1}`,
    });
  });
  const extensions = formats.split(" ");
  titles.split("|").forEach((name, i) => {
    const index = items.length;
    const rand = prng(index + 100);
    const ext = extensions[i]!, kind = kindFromExt(ext);
    const createdAt = BASE_TIME_MS - index * 4_320_000;
    items.push({
      id: `demo-${index + 1}`, name, ext, kind, folders: [ids[ids.length - 1]!],
      width: (i % 3 === 0 ? 2 : 3) * (kind === "video" ? 180 : 800),
      height: (i % 3 === 1 ? 2 : 3) * (kind === "video" ? 180 : 800),
      size: kind === "video" ? CLIP_BYTES[i]! : Math.round(650_000 * (1 + rand())),
      durationMs: kind === "video" ? 6000 : undefined,
      star: index % 6, favourite: index % 5 === 2, seen: index % 3 !== 0,
      tags: i === 0 ? [] : [parts[0]!.toLowerCase(), i % 2 ? "reference" : "study"],
      palettes: posterPalette(index), url: "", createdAt, modifiedAt: createdAt + 3600,
      annotation: i % 2 ? `Reference for the ${parts.at(-1)!.toLowerCase()} collection.` : "",
    });
  });
}
export const DEMO_FOLDERS: readonly PhoenixFolder[] = folders;
export const DEMO_ITEMS: readonly PhoenixItem[] = items;
export const DEMO_PLUGINS: readonly PhoenixPlugin[] = [];

/** Plugin compatibility tier as a short label for the Library hub. */
export function compatLabel(compat: string): string {
  switch (compat) {
    case "NativeBuiltin":
      return tr("store.plugin_built_in");
    case "WebShim":
      return tr("store.plugin_web_shim");
    case "ApiBridge":
      return tr("store.plugin_api_bridge");
    case "ElectronOnly":
      return tr("store.plugin_needs_electron");
    default:
      return compat;
  }
}


export interface DemoChange {
  id: string;
  before: ItemUpdate;
  after: ItemUpdate;
}
// The demo assistant reads English, so the example it offers stays as it is in every language.
const TAG_PROMPT = "Tag untagged items as inbox";
export function demoAssistant(text: string, items: readonly PhoenixItem[], selected: readonly string[], proposalId: string):
    { reply: AssistantReply; changes: DemoChange[] } {
  const prompt = text.toLowerCase();
  let targets = items.filter(item => !item.trashed);
  if (selected.length) {
    const ids = new Set(selected);
    targets = targets.filter(item => ids.has(item.id));
  }
  if (/video|clip/.test(prompt)) targets = targets.filter(item => item.kind === "video");
  if (/untagged/.test(prompt)) targets = targets.filter(item => !item.tags.length);
  if (/unseen/.test(prompt)) targets = targets.filter(item => !item.seen);
  if (/top.rated|highly rated/.test(prompt)) targets = targets.filter(item => item.star >= 4);

  const rating = /(?:rate.*?([0-5])|([0-5])\s*stars?)/i.exec(text);
  const tag = /(?:\bas|\bwith|\btag)\s+["“']([^"”']+)["”']\s*$/i.exec(text)?.[1] ??
    /(?:\bas|\bwith)\s+([\w-]+)\s*$/i.exec(text)?.[1];
  let label = "";
  const changes: DemoChange[] = [];
  for (const item of targets) {
    if (/\btag\b/i.test(text) && tag) {
      label = tr("store.demo_add_tag", { tag });
      if (!item.tags.some(t => t.toLowerCase() === tag.toLowerCase())) changes.push({
        id: item.id, before: { tags: item.tags }, after: { tags: [...item.tags, tag] },
      });
    } else if (rating) {
      const star = Number(rating[1] ?? rating[2]);
      label = tr("store.demo_set_rating", { count: star });
      if (item.star !== star) changes.push({ id: item.id, before: { star: item.star }, after: { star } });
    } else if (/^(?:please\s+)?(?:favou?rite|unfavou?rite|mark .*favou?rite|save )/i.test(text)) {
      const favourite = !/unfavou?rite/i.test(text);
      label = tr(favourite ? "store.demo_mark_favorites" : "store.demo_remove_favorites");
      if (item.favourite !== favourite) changes.push({ id: item.id, before: { favourite: item.favourite }, after: { favourite } });
    }
  }
  const itemIds = targets.map(i => i.id);
  if (changes.length) {
    return {
      changes,
      reply: {
        text: /untagged/.test(prompt)
          ? tr("store.demo_found_untagged")
          : tr(selected.length ? "store.demo_matched_selection" : "store.demo_matched_request"),
        itemIds: [],
        proposal: { id: proposalId, summary: label, itemIds: changes.map(c => c.id), status: "proposed" },
      },
    };
  }
  if (label) {
    return { changes: [], reply: { text: tr("store.demo_already_changed"), itemIds } };
  }
  if (/summary|overview|stats|how many/.test(prompt) && !/top.rated|highly rated/.test(prompt)) {
    const videos = targets.filter(i => i.kind === "video").length;
    const photos = targets.filter(i => i.kind === "image" || i.kind === "animated_image").length;
    const docs = Math.max(0, targets.length - videos - photos);
    const untagged = targets.filter(i => i.tags.length === 0).length;
    const favs = targets.filter(i => i.favourite).length;
    const topRated = targets.filter(i => i.star >= 4).length;
    const lines = [
      tr(docs > 0 ? "store.demo_library_summary_documents" : "store.demo_library_summary",
        { images: formatCount(photos), videos: formatCount(videos), documents: formatCount(docs) }),
      tr("store.demo_library_details",
        { favorites: formatCount(favs), rated: formatCount(topRated), untagged: formatCount(untagged) }),
    ];
    return {
      changes: [],
      reply: {
        text: lines.join("\n"),
        itemIds,
      },
    };
  }
  if (/duplicate/.test(prompt)) {
    return {
      changes: [],
      reply: { text: tr("store.demo_no_duplicates"), itemIds: [] },
    };
  }
  if (/largest|biggest|heavy|size/.test(prompt)) {
    const sorted = [...targets].sort((a, b) => b.size - a.size).slice(0, 8);
    const topMb = sorted[0] ? (sorted[0].size / 1_000_000).toFixed(1) : "0";
    return {
      changes: [],
      reply: {
        text: tr("store.demo_largest_files", { count: sorted.length, name: sorted[0]?.name ?? "—", size: topMb }),
        itemIds: sorted.map(i => i.id),
      },
    };
  }
  if (/untagged/.test(prompt)) {
    return {
      changes: [],
      reply: {
        text: targets.length === 0 ? tr("store.demo_all_tagged") : tr("store.demo_untagged_files", { count: targets.length, prompt: TAG_PROMPT }),
        itemIds,
      },
    };
  }
  if (/unseen/.test(prompt)) {
    return {
      changes: [],
      reply: {
        text: targets.length === 0 ? tr("store.demo_no_unseen") : tr(/video|clip/.test(prompt) ? "store.demo_unseen_videos" : "store.demo_unseen_items", { count: targets.length }),
        itemIds,
      },
    };
  }
  if (/top.rated|highly rated|best/.test(prompt)) {
    return {
      changes: [],
      reply: {
        text: targets.length === 0 ? tr("store.demo_no_top_rated") : tr("store.demo_top_rated", { count: formatCount(targets.length) }),
        itemIds,
      },
    };
  }
  return {
    changes: [],
    reply: {
      text: tr(selected.length ? "store.demo_found_in_selection" : "store.demo_found_items", { count: targets.length }),
      itemIds,
    },
  };
}


// Apply against the current values and record only the fields Undo needs.
export function applyDemoChanges(items: readonly PhoenixItem[], changes: readonly DemoChange[]) {
  const byId = new Map(changes.map(c => [c.id, c]));
  const applied: DemoChange[] = [];
  const updated = items.map(item => {
    const change = byId.get(item.id);
    if (!change) return item;
    const { tags, star, favourite } = change.after;
    if (tags?.length) {
      const tag = tags[tags.length - 1]!;
      const after = withTag(item, tag);
      applied.push({ id: item.id, before: { tags: item.tags }, after: { tags: after.tags } });
      return after;
    }
    if (star !== undefined) {
      applied.push({ id: item.id, before: { star: item.star }, after: { star } });
      return { ...item, star };
    }
    if (favourite !== undefined) {
      applied.push({ id: item.id, before: { favourite: item.favourite }, after: { favourite } });
      return { ...item, favourite };
    }
    return item;
  });
  return { items: updated, applied };
}

export function undoDemoChanges(items: readonly PhoenixItem[], changes: readonly DemoChange[]): PhoenixItem[] {
  const byId = new Map(changes.map(c => [c.id, c]));
  return items.map(item => {
    const change = byId.get(item.id);
    if (!change) return item;
    const { before, after } = change;
    if (after.tags && before.tags) {
      const added = after.tags.filter(tag => !before.tags!.includes(tag));
      return { ...item, tags: item.tags.filter(tag => !added.includes(tag)) };
    }
    if (after.star === item.star && before.star !== undefined) return { ...item, star: before.star };
    if (after.favourite === item.favourite && before.favourite !== undefined) return { ...item, favourite: before.favourite };
    return item;
  });
}
