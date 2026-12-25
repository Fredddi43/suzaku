// Filter state shared by the Wall, folder view and Search: desktop-parity facets
// (Color, Tags include/exclude AND/OR, Shape incl. panoramic, Rating min/exact,
// Types & Formats, Unseen, Favorites) plus split read/write contexts feeding the
// native TagFilter modal sheet so publisher screens NEVER re-render on scope sync.

import { createContext, useCallback, useContext, useMemo, useRef, useState, type ReactNode } from "react";
import { EMPTY_TAG_FILTER, tagFilterActive, type BrowseOptions, type TagFilter } from "../logic.ts";
import type { MediaKind, PhoenixItem } from "../protocol.ts";
import type { RatingFilter, ShapeFilter } from "../studioContracts.ts";

export type RatingChoice = 0 | 1 | 2 | 3 | 4 | 5;
const RATING_CYCLE: readonly RatingChoice[] = [0, 3, 4, 5];
const KIND_CYCLE: readonly (MediaKind | undefined)[] = [undefined, "image", "video", "animated_image"];
const ANY_RATING: RatingFilter = { mode: "any" };

export interface WallFilters {
  readonly tagFilter: TagFilter;
  readonly formats: readonly string[];
  readonly minRating: RatingChoice;
  readonly rating: RatingFilter;
  readonly kind: MediaKind | undefined;
  readonly kinds: readonly MediaKind[];
  readonly shape: ShapeFilter | null;
  readonly unseenOnly: boolean;
  readonly favoritesOnly: boolean;
  setTagFilter(value: TagFilter): void;
  setFormats(value: readonly string[]): void;
  setMinRating(value: RatingChoice): void;
  setRating(value: RatingFilter): void;
  setKind(value: MediaKind | undefined): void;
  setKinds(value: readonly MediaKind[]): void;
  setShape(value: ShapeFilter | null): void;
  setUnseenOnly(value: boolean): void;
  setFavoritesOnly(value: boolean): void;
  cycleRating(): void;
  cycleKind(): void;
  /** `browseItems` options for the active filters. */
  readonly options: BrowseOptions;
  /** Number of active filter facets. */
  readonly active: number;
  clear(): void;
}

const EMPTY_FORMATS: readonly string[] = [];
const EMPTY_KINDS: readonly MediaKind[] = [];

export function useWallFilters(): WallFilters {
  const [tagFilter, setTagFilter] = useState<TagFilter>(EMPTY_TAG_FILTER);
  const [formats, setFormats] = useState<readonly string[]>(EMPTY_FORMATS);
  const [rating, setRatingState] = useState<RatingFilter>(ANY_RATING);
  const [kinds, setKindsState] = useState<readonly MediaKind[]>(EMPTY_KINDS);
  const [shape, setShape] = useState<ShapeFilter | null>(null);
  const [unseenOnly, setUnseenOnly] = useState(false);
  const [favoritesOnly, setFavoritesOnly] = useState(false);

  const minRating: RatingChoice = rating.mode === "min" ? rating.stars : 0;
  const kind: MediaKind | undefined = kinds.length === 1 ? kinds[0] : undefined;

  const setRating = useCallback((value: RatingFilter) => {
    setRatingState(value.mode === "any" ? ANY_RATING : value);
  }, []);
  const setMinRating = useCallback((value: RatingChoice) => {
    setRatingState(value === 0 ? ANY_RATING : { mode: "min", stars: value });
  }, []);
  const setKinds = useCallback((value: readonly MediaKind[]) => {
    setKindsState(value.length === 0 ? EMPTY_KINDS : [...new Set(value)]);
  }, []);
  const setKind = useCallback((value: MediaKind | undefined) => {
    setKindsState(value === undefined ? EMPTY_KINDS : [value]);
  }, []);

  const cycleRating = useCallback(() => {
    setRatingState((prev) => {
      const current: RatingChoice = prev.mode === "min" ? prev.stars : 0;
      const next = RATING_CYCLE[(RATING_CYCLE.indexOf(current) + 1) % RATING_CYCLE.length] ?? 0;
      return next === 0 ? ANY_RATING : { mode: "min", stars: next };
    });
  }, []);
  const cycleKind = useCallback(() => {
    setKindsState((prev) => {
      const current = prev.length === 1 ? prev[0] : undefined;
      const next = KIND_CYCLE[(KIND_CYCLE.indexOf(current) + 1) % KIND_CYCLE.length];
      return next === undefined ? EMPTY_KINDS : [next];
    });
  }, []);
  const clear = useCallback(() => {
    setTagFilter((prev) => (prev === EMPTY_TAG_FILTER ? prev : EMPTY_TAG_FILTER));
    setFormats((prev) => (prev.length === 0 ? prev : EMPTY_FORMATS));
    setRatingState((prev) => (prev === ANY_RATING ? prev : ANY_RATING));
    setKindsState((prev) => (prev.length === 0 ? prev : EMPTY_KINDS));
    setShape((prev) => (prev === null ? prev : null));
    setUnseenOnly((prev) => (prev ? false : prev));
    setFavoritesOnly((prev) => (prev ? false : prev));
  }, []);

  const options = useMemo<BrowseOptions>(() => ({
    tagFilter: tagFilterActive(tagFilter) ? tagFilter : undefined,
    formats: formats.length > 0 ? formats : undefined,
    rating: rating.mode === "any" ? undefined : rating,
    minRating: rating.mode === "min" ? rating.stars : undefined,
    kind,
    kinds: kinds.length > 0 ? kinds : undefined,
    shape: shape ?? undefined,
    unseenOnly: unseenOnly || undefined,
    favourite: favoritesOnly ? true : undefined,
  }), [tagFilter, formats, rating, kind, kinds, shape, unseenOnly, favoritesOnly]);

  const active =
    (tagFilterActive(tagFilter) ? 1 : 0) +
    (formats.length > 0 || kinds.length > 0 ? 1 : 0) +
    (rating.mode !== "any" ? 1 : 0) +
    (shape !== null ? 1 : 0) +
    (unseenOnly ? 1 : 0) +
    (favoritesOnly ? 1 : 0);

  return useMemo<WallFilters>(
    () => ({
      tagFilter,
      formats,
      minRating,
      rating,
      kind,
      kinds,
      shape,
      unseenOnly,
      favoritesOnly,
      setTagFilter,
      setFormats,
      setMinRating,
      setRating,
      setKind,
      setKinds,
      setShape,
      setUnseenOnly,
      setFavoritesOnly,
      cycleRating,
      cycleKind,
      options,
      active,
      clear,
    }),
    [
      tagFilter,
      formats,
      minRating,
      rating,
      kind,
      kinds,
      shape,
      unseenOnly,
      favoritesOnly,
      setMinRating,
      setRating,
      setKind,
      setKinds,
      cycleRating,
      cycleKind,
      options,
      active,
      clear,
    ],
  );
}

/* ---------------------------------------------------------------------------------------
 * Split read/write contexts for the native TagFilter modal sheet
 * ------------------------------------------------------------------------------------- */

export interface TagFilterSession {
  readonly items: readonly PhoenixItem[];
  readonly filters: WallFilters;
}

interface TagFilterSetter {
  readonly open: (owner: string, next: TagFilterSession) => void;
  readonly sync: (owner: string, next: TagFilterSession) => void;
}

const TagFilterSessionContext = createContext<TagFilterSession | null | undefined>(undefined);
const TagFilterSetterContext = createContext<TagFilterSetter | null>(null);

export function TagFilterProvider({ children }: { readonly children: ReactNode }) {
  const [session, setSessionState] = useState<TagFilterSession | null>(null);
  const ownerRef = useRef<string | null>(null);
  const open = useCallback((owner: string, next: TagFilterSession) => {
    ownerRef.current = owner;
    setSessionState(next);
  }, []);
  const sync = useCallback((owner: string, next: TagFilterSession) => {
    if (ownerRef.current === owner) setSessionState(next);
  }, []);
  const setter = useMemo<TagFilterSetter>(() => ({ open, sync }), [open, sync]);
  return (
    <TagFilterSetterContext value={setter}>
      <TagFilterSessionContext value={session}>
        {children}
      </TagFilterSessionContext>
    </TagFilterSetterContext>
  );
}

/** Read-only subscription used ONLY by TagFilterModalScreen. */
export function useTagFilterSession(): TagFilterSession | null {
  const session = useContext(TagFilterSessionContext);
  if (session === undefined) throw new Error("useTagFilterSession must be used inside TagFilterProvider");
  return session;
}

/** Stable setter hook used by wall screens (never triggers re-renders on session updates). */
export function useSetTagFilterSession(): TagFilterSetter {
  const setter = useContext(TagFilterSetterContext);
  if (setter === null) throw new Error("useSetTagFilterSession must be used inside TagFilterProvider");
  return setter;
}
