import { useMemo, useState } from "react";
import { View } from "nitro-ui-renderer";
import { useT, type TranslationKey } from "../../i18n/index.ts";
import { mediaKindLabel, shapeFilterLabel } from "../filterLabels.ts";
import { usePhoenix } from "../store.tsx";
import { COLOR_FAMILIES, Label, Tap, colorFamilyLabel, useTheme } from "../kit.tsx";
import type { ColorFamily } from "../logic.ts";
import type { MediaKind } from "../protocol.ts";
import type { ShapeFilter } from "../studioContracts.ts";
import { Field, SearchField } from "../inputs.tsx";
import { fields, periods, ranges, type FieldName, type Bound } from "../refine.ts";
import {
  clearQueryFilters,
  compileSearch,
  refineRatingState,
  replaceKindTokens,
  replaceShapeToken,
  setStatusToken,
  toggleRefineRating,
  type StatusFlag,
} from "../search.ts";
import { Group, Row, ToolSheet, useTools } from "./ToolSheet.tsx";
import { FolderIcon, folderPath } from "./QuickJump.tsx";

const units: Record<Bound, { readonly name: TranslationKey; readonly title: TranslationKey; readonly size: number }> = {
  width: { name: "refine.width", title: "refine.width_px", size: 1 },
  height: { name: "refine.height", title: "refine.height_px", size: 1 },
  size_bytes: { name: "refine.file_size", title: "refine.file_size_mb", size: 1e6 },
  duration_ms: { name: "refine.duration", title: "refine.duration_seconds", size: 1000 },
  ratio: { name: "refine.aspect_ratio", title: "refine.aspect_ratio_hint", size: 1 },
};
const dateKeys = (Object.keys(periods) as (keyof typeof periods)[]).filter((k) => k !== "Custom");
const shapes: readonly ShapeFilter[] = ["portrait", "square", "landscape", "panoramic"];
const mediaKinds: readonly MediaKind[] = ["image", "video", "animated_image", "other"];
const statusFlags: readonly { readonly labelKey: TranslationKey; readonly flag: StatusFlag }[] = [
  { labelKey: "filter.unseen", flag: "unseen" },
  { labelKey: "nav.favorites", flag: "favorite" },
  { labelKey: "nav.untagged", flag: "untagged" },
  { labelKey: "filter.unfiled", flag: "unsorted" },
];
const pageTitles = {
  scope: "refine.search_in",
  rating: "filter.rating",
  folders: "nav.folders",
  kind: "refine.media_type",
  status: "refine.status",
} satisfies Record<string, TranslationKey>;
const scopeKeys = Object.keys(fields) as FieldName[];

export function RefinePanel() {
  const t = useT();
  const store = usePhoenix(),
    { close } = useTools();
  const [x, set] = useState(store.refine);
  const [q, write] = useState(store.searchQuery);
  const [color, setColor] = useState<ColorFamily | null>(store.colorFamily);
  const [page, show] = useState<keyof typeof pageTitles>();
  const [filter, search] = useState("");
  const [error, say] = useState<Bound>();
  const { palette: p } = useTheme();
  const byId = useMemo(() => new Map(store.folders.map((f) => [f.id, f])), [store.folders]);
  const selected = new Set(x.folders);
  const compiled = useMemo(() => compileSearch(q, []), [q]);
  const constraints = compiled.options.constraints!;
  const activeShape = compiled.options.shape ?? compiled.options.orientation ?? null;
  const shapeLabel = activeShape ? shapeFilterLabel(activeShape) : t("filter.any");
  const activeKinds = constraints.kinds as MediaKind[];
  const kindSummary =
    activeKinds.length === 0
      ? t("filter.any")
      : mediaKinds
          .filter((kind) => activeKinds.includes(kind))
          .map(mediaKindLabel)
          .join(", ");
  const activeStatusSet = new Set<StatusFlag>();
  if (constraints.unseen) activeStatusSet.add("unseen");
  if (constraints.fav) activeStatusSet.add("favorite");
  if (constraints.untagged) activeStatusSet.add("untagged");
  if (constraints.unsorted) activeStatusSet.add("unsorted");
  const statusSummary =
    activeStatusSet.size === 0
      ? t("filter.any")
      : statusFlags
          .filter((s) => activeStatusSet.has(s.flag))
          .map((s) => t(s.labelKey))
          .join(", ");
  const ratingState = refineRatingState(x.rating_set, constraints.min, constraints.max);
  const ratings = ratingState.stars;
  function done() {
    for (const key of Object.keys(ranges) as Bound[]) {
      const b = x[key];
      if (
        b &&
        ([b.min, b.max].some(
          (n) => n != null && (!Number.isFinite(n) || n < 0 || (key !== "ratio" && !Number.isSafeInteger(n))),
        ) ||
          (b.min != null && b.max != null && b.min > b.max))
      ) {
        say(key);
        return;
      }
    }
    store.setColorFamily(store.refine.omit && !x.omit ? null : color);
    store.setRefine(x);
    store.setSearchQuery(q);
    close();
  }
  if (page) {
    const choices = [];
    for (const f of store.folders) {
      if (page !== "folders") break;
      if (
        f.numericId !== undefined &&
        (filter
          ? f.name.toLowerCase().includes(filter.toLowerCase())
          : !f.parentId || selected.has(f.numericId))
      )
        choices.push(f);
      if (choices.length >= 50) break;
    }
    return (
      <ToolSheet
        key={page}
        title={t(pageTitles[page])}
        back={() => show(undefined)}
        apply={() => show(undefined)}
        header={
          page === "folders" ? (
            <SearchField value={filter} onChange={search} placeholder={t("refine.search_folders")} />
          ) : null
        }
      >
        {page === "scope" ? (
          <Group title={t("refine.match_any_field")}>
            <Row title={t("refine.default_fields")} selected={!x.scope} onTap={() => set({ ...x, scope: undefined })} />
            {scopeKeys.map((k) => (
              <Row
                key={k}
                title={t(fields[k])}
                selected={!!x.scope?.[k]}
                onTap={() => {
                  const scope = { ...x.scope, [k]: !x.scope?.[k] };
                  set({ ...x, scope: Object.values(scope).some(Boolean) ? scope : undefined });
                }}
              />
            ))}
          </Group>
        ) : page === "rating" ? (
          <Group title={t("refine.match_any_rating")}>
            <Row
              title={t("filter.any")}
              selected={!ratingState.constrained}
              onTap={() => {
                const next = toggleRefineRating(q, x, null);
                write(next.query);
                set(next.refine);
              }}
            />
            {[0, 1, 2, 3, 4, 5].map((n) => (
              <Row
                key={n}
                icon={n ? "star" : "minus"}
                title={n ? t("refine.stars", { count: n }) : t("filter.unrated")}
                selected={ratings.includes(n)}
                onTap={() => {
                  const next = toggleRefineRating(q, x, n);
                  write(next.query);
                  set(next.refine);
                }}
              />
            ))}
          </Group>
        ) : page === "kind" ? (
          <Group title={t("refine.match_any_type")}>
            <Row title={t("filter.any")} selected={activeKinds.length === 0} onTap={() => write(replaceKindTokens(q, []))} />
            {mediaKinds.map((kind) => {
              const on = activeKinds.includes(kind);
              return (
                <Row
                  key={kind}
                  title={mediaKindLabel(kind)}
                  selected={on}
                  onTap={() => {
                    const next = on ? activeKinds.filter((k) => k !== kind) : [...activeKinds, kind];
                    write(replaceKindTokens(q, next));
                  }}
                />
              );
            })}
          </Group>
        ) : page === "status" ? (
          <Group title={t("refine.require_all")}>
            <Row
              title={t("filter.any")}
              selected={activeStatusSet.size === 0}
              onTap={() => {
                let next = q;
                for (const s of statusFlags) next = setStatusToken(next, s.flag, false);
                write(next);
              }}
            />
            {statusFlags.map((s) => {
              const on = activeStatusSet.has(s.flag);
              return (
                <Row
                  key={s.flag}
                  title={t(s.labelKey)}
                  selected={on}
                  onTap={() => write(setStatusToken(q, s.flag, !on))}
                />
              );
            })}
          </Group>
        ) : (
          <Group title={t("settings.include_subfolders")}>
            {choices.map((f) => (
              <Row
                key={f.id}
                title={f.name}
                detail={folderPath(f, byId)}
                leading={<FolderIcon folder={f} />}
                selected={selected.has(f.numericId!)}
                onTap={() => {
                  const id = f.numericId!;
                  if (selected.has(id)) selected.delete(id);
                  else selected.add(id);
                  set({ ...x, folders: [...selected] });
                }}
              />
            ))}
          </Group>
        )}
      </ToolSheet>
    );
  }
  return (
    <ToolSheet
      key="filters"
      title={t("toolbar.filters")}
      apply={done}
      header={
        error ? (
          <Label role="meta" color={p.danger}>
            {t("refine.check_range", { field: t(units[error].name) })}
          </Label>
        ) : null
      }
    >
      <Group title={t("refine.match")}>
        <Row
          title={t("refine.search_in")}
          icon="search"
          value={
            scopeKeys
              .filter((k) => x.scope?.[k])
              .map((k) => t(fields[k]))
              .join(", ") || t("refine.default")
          }
          onTap={() => show("scope")}
        />
        {store.folders.some((f) => f.numericId !== undefined) ? (
          <Row
            title={t("nav.folders")}
            icon="folder"
            value={selected.size ? t("count.selected", { count: selected.size }) : t("nav.all")}
            onTap={() => show("folders")}
          />
        ) : null}
        <Row
          title={t("filter.rating")}
          icon="star"
          value={ratingState.summary}
          onTap={() => show("rating")}
        />
        <Row
          title={t("filter.shape")}
          icon="shape"
          value={shapeLabel}
          menu={{
            choices: [t("filter.any"), ...shapes.map(shapeFilterLabel)],
            onPick: (label) => {
              write(replaceShapeToken(q, shapes.find((s) => shapeFilterLabel(s) === label) ?? null));
            },
          }}
        />
        <Row
          title={t("filter.color")}
          icon="sliders"
          value={color ? colorFamilyLabel(color) : t("filter.any")}
          menu={{
            choices: [t("filter.any"), ...COLOR_FAMILIES.map((c) => colorFamilyLabel(c.id))],
            onPick: (label) => {
              const found = COLOR_FAMILIES.find((c) => colorFamilyLabel(c.id) === label);
              setColor(found ? found.id : null);
            },
          }}
        />
        <Row title={t("refine.media_type")} icon="photos" value={kindSummary} onTap={() => show("kind")} />
        <Row title={t("refine.status")} icon="eye" value={statusSummary} onTap={() => show("status")} />
      </Group>
      <Group title={t("refine.dates")}>
        {(["added", "modified"] as const).map((k) => (
          <Row
            key={k}
            title={t(k === "added" ? "refine.date_added" : "refine.date_modified")}
            icon="calendar"
            value={x[k] ? t(periods[x[k].preset]) : t("filter.any")}
            menu={{
              choices: [t("filter.any"), ...dateKeys.map((key) => t(periods[key]))],
              onPick: (label) => {
                const preset = dateKeys.find((d) => t(periods[d]) === label);
                set({ ...x, [k]: preset ? { preset } : undefined });
              },
            }}
          />
        ))}
      </Group>
      <Group title={t("refine.details")}>
        {(["note", "url"] as const).map((k) => {
          const flag = `has_${k}` as const,
            text = `${k}_text` as const;
          return (
            <View key={k}>
              <Row
                title={t(k === "note" ? "inspector.notes" : "inspector.source_url")}
                icon={k === "note" ? "note" : "link"}
                value={t(x[flag] == null ? "filter.any" : x[flag] ? "refine.present" : "refine.missing")}
                menu={{
                  choices: [t("filter.any"), t("refine.present"), t("refine.missing")],
                  onPick: (v) =>
                    set({
                      ...x,
                      [flag]: v === t("filter.any") ? undefined : v === t("refine.present"),
                      [text]: v === t("refine.present") ? x[text] : "",
                    }),
                }}
              />
              {x[flag] ? (
                <View layout={{ marginVertical: 8 }}>
                  <Field
                    inset
                    placeholder={t("refine.contains")}
                    value={x[text] ?? ""}
                    onChange={(v) => set({ ...x, [text]: v })}
                  />
                </View>
              ) : null}
            </View>
          );
        })}
      </Group>
      <Group title={t("refine.size_and_duration")}>
        {(Object.keys(units) as Bound[]).map((k) => (
          <View key={k} layout={{ paddingVertical: 12 }}>
            <Label role="meta" color={p.text2} weight={600}>
              {t(units[k].title)}
            </Label>
            <View layout={{ flexDirection: "row", marginTop: 8, gap: 10 }}>
              {(["min", "max"] as const).map((b) => (
                <View key={b} layout={{ flex: 1 }}>
                  <NumberField
                    label={t(b === "min" ? "refine.minimum" : "refine.maximum")}
                    initial={x[k]?.[b]}
                    unit={units[k].size}
                    change={(n) => {
                      say(undefined);
                      set({ ...x, [k]: { ...x[k], [b]: n } });
                    }}
                  />
                </View>
              ))}
            </View>
          </View>
        ))}
      </Group>
      <Tap
        label={t("toolbar.clear_filters")}
        onTap={() => {
          store.setAnyTags(false);
          store.setRefine({});
          store.setColorFamily(null);
          store.setSearchFolderScope(null);
          store.setSearchQuery(clearQueryFilters(q));
          close();
        }}
        layout={{ height: 56, justifyContent: "center" }}
      >
        <Label role="body" align="center" color={p.accent}>
          {t("toolbar.clear_filters")}
        </Label>
      </Tap>
    </ToolSheet>
  );
}

function NumberField({
  initial,
  label,
  change,
  unit,
}: {
  initial?: number | null;
  label: string;
  change: (n?: number) => void;
  unit: number;
}) {
  const [value, set] = useState(initial == null ? "" : String(initial / unit));
  return (
    <Field
      inset
      value={value}
      placeholder={label}
      onChange={(s) => {
        set(s);
        const n = Number(s.replace(",", ".")) * unit;
        change(s.trim() ? (unit === 1 ? n : Math.round(n)) : undefined);
      }}
    />
  );
}
