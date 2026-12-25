import { useMemo, useRef } from "react";
import { clearQueryFilters, compileSearch, editQuery, fields, replaceKindTokens, replaceShapeToken, setStatusToken, tagToken } from "../search.ts";
import type { MediaKind } from "../protocol.ts";
import type { RatingFilter, ShapeFilter } from "../studioContracts.ts";
import type { WallFilters, RatingChoice } from "./wallFilters.tsx";

// Search owns a single expression. The sheet edits just its family of tokens, retaining
// unknown expressions, quoted phrases and sort order. Keep sequential writes atomic.
export function useQueryFilters(query: string, write: (s: string) => void, any: boolean, setAny: (v: boolean) => void): WallFilters {
  const live = useRef(query);
  live.current = query;
  return useMemo(() => {
    const update = (field: keyof typeof fields, values: string[]) => {
      live.current = editQuery(live.current, field, values);
      write(live.current);
    };
    const commit = (next: string) => {
      live.current = next;
      write(next);
    };
    const compiled = compileSearch(query, []);
    const c = compiled.options.constraints!;
    const tagFilter = { include: c.include, exclude: c.exclude, rule: any ? ("or" as const) : ("and" as const) };
    const kinds = c.kinds as MediaKind[];
    const kind = (kinds.length === 1 ? kinds[0] : undefined) as WallFilters["kind"];
    const minRating = c.min as RatingChoice;
    const rating: RatingFilter =
      c.min > 0 && c.min === c.max
        ? { mode: "exact", stars: c.min as 0 | 1 | 2 | 3 | 4 | 5 }
        : c.max === 0
          ? { mode: "exact", stars: 0 }
          : c.min > 0
            ? { mode: "min", stars: Math.min(5, Math.max(1, c.min)) as 1 | 2 | 3 | 4 | 5 }
            : { mode: "any" };
    const rawShape = compiled.options.shape ?? compiled.options.orientation ?? null;
    const shape: ShapeFilter | null = rawShape;
    const unseenOnly = c.unseen;
    const favoritesOnly = c.fav;
    const hasDate = Number.isFinite(c.after) || Number.isFinite(c.before);
    const result: WallFilters = {
      tagFilter,
      kind,
      kinds,
      minRating,
      rating,
      shape,
      unseenOnly,
      favoritesOnly,
      formats: c.extensions,
      active:
        Number(!!(c.include.length + c.exclude.length)) +
        Number(!!(c.extensions.length + kinds.length)) +
        Number(rating.mode !== "any") +
        Number(shape !== null) +
        Number(unseenOnly) +
        Number(favoritesOnly) +
        Number(c.untagged) +
        Number(c.unsorted) +
        Number(hasDate) +
        Number(!!c.scope),
      options: {
        tagFilter,
        kind,
        kinds: kinds.length > 0 ? kinds : undefined,
        minRating: rating.mode === "min" ? rating.stars : undefined,
        rating: rating.mode === "any" ? undefined : rating,
        shape: shape ?? undefined,
        formats: c.extensions,
        unseenOnly: unseenOnly || undefined,
        favourite: favoritesOnly ? true : undefined,
      },
      setTagFilter(next) {
        setAny(next.rule === "or");
        update("tags", [...next.include.map(tagToken), ...next.exclude.map((t) => "-" + tagToken(t))]);
      },
      setFormats: (values) => update("formats", values.map((ext) => "ext:" + ext)),
      setMinRating: (n) => update("rating", n ? ["rating:" + n] : []),
      setRating: (next) => {
        if (next.mode === "any") update("rating", []);
        else if (next.mode === "exact") update("rating", ["rating:=" + next.stars]);
        else update("rating", ["rating:" + next.stars]);
      },
      setKind: (k) => commit(replaceKindTokens(live.current, k ? [k] : [])),
      setKinds: (next) => commit(replaceKindTokens(live.current, next)),
      setShape: (next) => commit(replaceShapeToken(live.current, next)),
      setUnseenOnly: (on) => commit(setStatusToken(live.current, "unseen", on)),
      setFavoritesOnly: (on) => commit(setStatusToken(live.current, "favorite", on)),
      cycleKind: () => result.setKind(kind === "video" ? undefined : kind ? "video" : "image"),
      cycleRating: () => result.setMinRating(minRating === 5 ? 0 : minRating === 4 ? 5 : 4),
      clear: () => {
        setAny(false);
        commit(clearQueryFilters(live.current));
      },
    };
    return result;
  }, [query, any, write, setAny]);
}
