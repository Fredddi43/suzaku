// Smart Folders manager: view immutable built-ins, read-only desktop presets (with "Desktop"
// badge, "Save a copy", and "Open on desktop" for unsupported predicates), plus full create,
// edit, duplicate, update-from-filters and delete-with-Undo for local presets. The editor lists
// every rule of the draft as a removable chip and edits text, tag, color, folder and extension
// rules inline. A copy opens in the editor with a confirmation toast. Opening a preset always
// goes through workspace collection navigation, so the whole preset query applies.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ScrollView, ScrollViewContent, View, useKeyboardInset, useSafeAreaInsets } from "nitro-ui-renderer";
import { useT, type TranslationKey } from "../../i18n/index.ts";
import { formatCount, type MediaKind } from "../protocol.ts";
import { COLOR_FAMILIES, colorFamilyLabel, GlassButton, Label, Pill, Tap, Toggle, css, useTheme, useToast, useUndoToast } from "../kit.tsx";
import { Field } from "../inputs.tsx";
import { SvgIcon } from "../icons.tsx";
import { choose, dismissKeyboard, triggerHaptic } from "../nativeBridge.ts";
import { useChromePrefs, useFrameInfo } from "../chrome/ChromeContext.tsx";
import {
  addSmartExtensionRule,
  addSmartTagRule,
  createCollectionQuery,
  duplicateSmartPreset,
  editSmartPresetDraft,
  flattenSmartDraftQuery,
  normalizeCollectionQuery,
  removeSmartRule,
  setSmartColorRule,
  setSmartFolderRule,
  setSmartTagMatchRule,
  smartFolderScope,
  smartPresetName,
  smartPresetOpenIntent,
  smartRuleChips,
  summarizeCollectionQuery,
  type SmartFolderDraft,
} from "../collections/index.ts";
import { SORT_KEYS, defaultDirectionForSort } from "../logic.ts";
import { usePhoenix } from "../store.tsx";
import type {
  CollectionQuery,
  RatingFilter,
  ShapeFilter,
  SmartFolderPreset,
  SortKey,
  WorkspaceIntent,
} from "../studioContracts.ts";

export interface SmartFoldersBodyProps {
  readonly onNavigate?: (intent: WorkspaceIntent) => void;
  readonly initialDraftQuery?: CollectionQuery;
}

const RATING_PRESETS: readonly { readonly labelKey?: TranslationKey; readonly label?: string; readonly value: RatingFilter }[] = [
  { labelKey: "filter.any", value: { mode: "any" } },
  { label: "≥3 ★", value: { mode: "min", stars: 3 } },
  { label: "≥4 ★", value: { mode: "min", stars: 4 } },
  { label: "5 ★", value: { mode: "exact", stars: 5 } },
  { labelKey: "filter.unrated", value: { mode: "exact", stars: 0 } },
];

const SHAPE_PRESETS: readonly { readonly labelKey: TranslationKey; readonly value: ShapeFilter | null }[] = [
  { labelKey: "filter.any", value: null },
  { labelKey: "filter.portrait", value: "portrait" },
  { labelKey: "filter.landscape", value: "landscape" },
  { labelKey: "filter.square", value: "square" },
  { labelKey: "filter.panoramic", value: "panoramic" },
];

const KIND_PRESETS: readonly { readonly labelKey: TranslationKey; readonly value: MediaKind }[] = [
  { labelKey: "filter.photos", value: "image" },
  { labelKey: "filter.gifs", value: "animated_image" },
  { labelKey: "nav.videos", value: "video" },
  { labelKey: "filter.other", value: "other" },
];

const SORT_LABELS: Readonly<Record<SortKey, TranslationKey>> = {
  manual: "smartui.sort_manual_order",
  created: "smartui.sort_date_created",
  modified: "smartui.sort_date_modified",
  name: "sort.name",
  size: "smartui.sort_file_size",
  rating: "sort.rating",
  random: "sort.random",
};

export function SmartFoldersBody({ onNavigate, initialDraftQuery }: SmartFoldersBodyProps = {}) {
  const t = useT();
  const { palette } = useTheme();
  const store = usePhoenix();
  const prefs = useChromePrefs();
  const frame = useFrameInfo();
  const keyboard = useKeyboardInset();
  const insets = useSafeAreaInsets();
  const undo = useUndoToast(16);
  const copied = useToast();
  const [tagInput, setTagInput] = useState("");
  const [extInput, setExtInput] = useState("");
  const [folderInput, setFolderInput] = useState("");
  const savingRef = useRef(false);
  const storeRef = useRef(store);
  storeRef.current = store;

  const [editing, setEditing] = useState<SmartFolderDraft | null>(() =>
    initialDraftQuery ? { id: null, name: "", query: flattenSmartDraftQuery(initialDraftQuery, store.smartPresets) } : null,
  );
  const [previewCount, setPreviewCount] = useState<{ readonly count: number; readonly hasMore: boolean } | null>(null);

  useEffect(() => {
    if (!editing) { setPreviewCount(null); return; }
    let alive = true;
    const timer = setTimeout(() => {
      void storeRef.current.readPage(editing.query, null, 1).then(
        (page) => {
          if (!alive) return;
          if (page.total !== null) setPreviewCount({ count: page.total, hasMore: false });
          else setPreviewCount({ count: page.items.length, hasMore: page.nextCursor !== null });
        },
        () => { if (alive) setPreviewCount(null); },
      );
    }, 100);
    return () => { alive = false; clearTimeout(timer); };
  }, [editing]);

  const builtins = useMemo(() => store.smartPresets.filter((p) => p.origin === "builtin"), [store.smartPresets]);
  const desktop = useMemo(() => store.smartPresets.filter((p) => p.origin === "desktop"), [store.smartPresets]);
  const local = useMemo(() => store.smartPresets.filter((p) => p.origin === "local"), [store.smartPresets]);

  const openPreset = useCallback((preset: SmartFolderPreset) => {
    if (!preset.supported) return;
    void triggerHaptic("selection");
    const intent = smartPresetOpenIntent(preset);
    // Without a host navigator (the standalone screen) open it as a workspace collection too:
    // `openDestination` swaps the root workspace view and only pops to the root screen.
    if (onNavigate) onNavigate(intent);
    else prefs.openDestination(intent);
  }, [onNavigate, prefs]);

  const startCreate = () => {
    void triggerHaptic("selection");
    setEditing({
      id: null,
      name: "",
      query: createCollectionQuery({ kind: "all" }),
    });
  };

  const duplicatePreset = (preset: SmartFolderPreset) => {
    if (savingRef.current) return;
    savingRef.current = true;
    void triggerHaptic("success");
    const { copy, draft, toast } = duplicateSmartPreset(preset, store.smartPresets);
    const keepLocal = preset.origin === "local";
    const task = keepLocal ? store.savePreset(copy, { localOnly: true }) : store.savePreset(copy);
    void task.then((result) => {
      if (!result.ok) {
        copied.show(result.message ?? t("toast.could_not_save_copy"));
        return;
      }
      if (result.synced && result.preset) {
        setEditing({ id: result.preset.id, name: result.preset.name, query: result.preset.query });
        copied.show(t("toast.saved_to_library", { name: result.preset.name }));
      } else {
        setEditing(draft);
        if (result.message) copied.show(result.message);
        else copied.show(toast);
      }
    }).finally(() => {
      savingRef.current = false;
    });
  };

  const folderLabel = useCallback(
    (folderId: string) => store.folders.find((f) => f.id === folderId)?.name,
    [store.folders],
  );
  const presetLabel = useCallback(
    (presetId: string) => {
      const preset = store.smartPresets.find((p) => p.id === presetId);
      return preset && smartPresetName(preset);
    },
    [store.smartPresets],
  );
  const folderMatches = useMemo(() => {
    const needle = folderInput.trim().toLowerCase();
    if (!needle) return [];
    return store.folders.filter((f) => f.name.toLowerCase().includes(needle)).slice(0, 6);
  }, [folderInput, store.folders]);

  const deleteLocal = async (preset: SmartFolderPreset) => {
    void triggerHaptic("warning");
    const ok = await choose(
      t("confirm.delete_title", { name: preset.name }),
      [t("common.delete")],
      t("common.delete"),
      preset.origin === "desktop"
        ? t("smartui.delete_from_library")
        : t("smartui.delete_can_undo"),
    );
    if (!ok) return;
    const result = await store.deletePreset(preset.id);
    if (!result.ok) {
      copied.show(result.message ?? t("toast.could_not_delete_smart_folder"));
      return;
    }
    if (preset.origin === "local") {
      undo.show(t("toast.deleted_item", { name: preset.name }), () => {
        void storeRef.current.savePreset(preset, { localOnly: true });
      });
    } else if (preset.supported && preset.editable !== false) {
      const restored: SmartFolderPreset = { ...preset, id: `local:${Date.now()}`, origin: "local" };
      undo.show(t("toast.deleted_item", { name: preset.name }), () => { void storeRef.current.savePreset(restored); });
    } else {
      copied.show(t("toast.deleted_item", { name: preset.name }));
    }
  };

  const commitDraft = async () => {
    if (!editing || savingRef.current) return;
    savingRef.current = true;
    try {
      void dismissKeyboard();
      void triggerHaptic("success");
      const cleanName = editing.name.trim() || summarizeCollectionQuery(editing.query);
      const isSynced = Boolean(editing.id?.startsWith("desktop:"));
      const isExistingLocal = Boolean(editing.id?.startsWith("local:"));
      const saved: SmartFolderPreset = {
        id: editing.id ?? `local:${Date.now()}`,
        name: cleanName,
        origin: isSynced ? "desktop" : "local",
        query: normalizeCollectionQuery(editing.query),
        supported: true,
      };
      const result = await store.savePreset(saved, isExistingLocal ? { localOnly: true } : undefined);
      if (!result.ok) {
        copied.show(result.message ?? t("smartui.could_not_save"));
        return;
      }
      closeEditor();
      if (result.message) copied.show(result.message);
      else if (result.synced) copied.show(t("smartui.synced_named", { name: result.preset?.name ?? cleanName }));
    } finally {
      savingRef.current = false;
    }
  };

  const patchDraftQuery = (patch: Partial<CollectionQuery>) => {
    setEditing((prev) => prev ? { ...prev, query: { ...prev.query, ...patch } } : prev);
  };

  const updateDraftQuery = (update: (query: CollectionQuery) => CollectionQuery) => {
    setEditing((prev) => prev ? { ...prev, query: update(prev.query) } : prev);
  };

  const addDraftTag = (mode: "include" | "exclude") => {
    const tag = tagInput.trim();
    if (!tag) return;
    updateDraftQuery((q) => addSmartTagRule(q, tag, mode));
    setTagInput("");
  };

  const addDraftExtension = () => {
    if (!extInput.trim()) return;
    updateDraftQuery((q) => addSmartExtensionRule(q, extInput));
    setExtInput("");
  };

  const closeEditor = () => {
    setEditing(null);
    setTagInput("");
    setExtInput("");
    setFolderInput("");
  };

  const toggleDraftKind = (kind: MediaKind) => {
    if (!editing) return;
    const current = editing.query.kinds ?? [];
    const next = current.includes(kind) ? current.filter((k) => k !== kind) : [...current, kind];
    patchDraftQuery({ kinds: next.length ? next : undefined });
  };

  const chip = (key: string, label: string, selected: boolean, onTap: () => void, a11y = label) => (
    <Tap
      key={key}
      label={a11y}
      selected={selected}
      onTap={onTap}
      layout={{ minHeight: 44, paddingHorizontal: 14, justifyContent: "center" }}
      style={{ cornerRadius: 22, background: css(selected ? palette.accentSoft : palette.ctl) }}
    >
      <Label role="meta" weight={selected ? 600 : 500} color={selected ? palette.accent : palette.text}>
        {label}
      </Label>
    </Tap>
  );

  const renderRuleEditor = (draft: SmartFolderDraft) => {
    const query = draft.query;
    const rules = smartRuleChips(query, folderLabel, presetLabel);
    const folder = smartFolderScope(query);
    // A base that still references a Smart Folder has no folder form: picking one would drop it.
    const basedOnPreset = query.base.kind === "smart";
    const anyTag = query.tagFilter?.rule === "or";
    return (
      <>
        <Label role="meta" weight={600} color={palette.text2} marginTop={12}>{t("smartui.rules")}</Label>
        <View layout={{ flexDirection: "row", flexWrap: "wrap", marginTop: 6, gap: 6 }}>
          {rules.length === 0 ? (
            <Label role="meta" color={palette.text3}>{t("smartui.no_rules")}</Label>
          ) : rules.map((rule) => (
            <Tap
              key={rule.id}
              label={t("smartui.remove_rule", { rule: rule.label })}
              onTap={() => updateDraftQuery((q) => removeSmartRule(q, rule.id))}
              layout={{ minHeight: 44, paddingLeft: 12, paddingRight: 10, flexDirection: "row", alignItems: "center", gap: 4 }}
              style={{ cornerRadius: 22, background: css(palette.accentSoft) }}
            >
              <Label role="meta" weight={600} color={palette.accent}>{rule.label}</Label>
              <SvgIcon name="xmark" color={palette.accent} size={12} />
            </Tap>
          ))}
        </View>

        <Label role="meta" weight={600} color={palette.text2} marginTop={12}>{t("smartui.text")}</Label>
        <View layout={{ marginTop: 6 }}>
          <Field
            inset
            value={query.searchText ?? ""}
            onChange={(text) => patchDraftQuery({ searchText: text })}
            placeholder={t("smartui.words_to_match")}
            minHeight={40}
          />
        </View>

        <Label role="meta" weight={600} color={palette.text2} marginTop={12}>{t("filter.tags")}</Label>
        <View layout={{ marginTop: 6 }}>
          <Field inset value={tagInput} onChange={setTagInput} placeholder={t("smartui.tag_name")} minHeight={40} onSubmit={() => addDraftTag("include")} />
        </View>
        <View layout={{ flexDirection: "row", flexWrap: "wrap", marginTop: 6, gap: 6 }}>
          {chip("tag-include", t("smartui.include"), false, () => addDraftTag("include"), t("smartui.include_tag"))}
          {chip("tag-exclude", t("smartui.exclude"), false, () => addDraftTag("exclude"), t("smartui.exclude_tag"))}
          {query.tagFilter ? chip("tag-all", t("smartui.match_all"), !anyTag, () => updateDraftQuery((q) => setSmartTagMatchRule(q, "and")), t("smartui.match_all_tags")) : null}
          {query.tagFilter ? chip("tag-any", t("smartui.match_any"), anyTag, () => updateDraftQuery((q) => setSmartTagMatchRule(q, "or")), t("smartui.match_any_tag")) : null}
        </View>

        <Label role="meta" weight={600} color={palette.text2} marginTop={12}>{t("filter.color")}</Label>
        <View layout={{ flexDirection: "row", flexWrap: "wrap", marginTop: 6, gap: 6 }}>
          {chip("color-any", t("filter.any"), !query.colorFamily, () => updateDraftQuery((q) => setSmartColorRule(q, null)), t("smartui.any_color"))}
          {COLOR_FAMILIES.map((entry) => {
            const selected = query.colorFamily === entry.id;
            return (
              <Tap
                key={entry.id}
                label={colorFamilyLabel(entry.id)}
                selected={selected}
                onTap={() => updateDraftQuery((q) => setSmartColorRule(q, selected ? null : entry.id))}
                layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
                style={{ cornerRadius: 22, background: css(selected ? palette.accentSoft : palette.ctl) }}
              >
                <View layout={{ width: 18, height: 18 }} style={{ cornerRadius: 9, background: entry.rgb }} />
              </Tap>
            );
          })}
        </View>

        <Label role="meta" weight={600} color={palette.text2} marginTop={12}>{t("searchui.folder")}</Label>
        <Label role="meta" color={palette.text3} marginTop={4}>
          {basedOnPreset
            ? t("smartui.remove_based_on")
            : folder ? t("smartui.only_in", { name: folderLabel(folder.folderId) ?? t("smartui.unknown_folder") }) : t("smartui.any_folder")}
        </Label>
        {folder ? (
          <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", height: 44 }}>
            <Label role="body" color={palette.text}>{t("settings.include_subfolders")}</Label>
            <Toggle
              label={t("settings.include_subfolders")}
              value={folder.recursive}
              onChange={(recursive) => updateDraftQuery((q) => setSmartFolderRule(q, { folderId: folder.folderId, recursive }))}
            />
          </View>
        ) : null}
        {basedOnPreset ? null : (
          <View layout={{ marginTop: 6 }}>
            <Field inset value={folderInput} onChange={setFolderInput} placeholder={t("smartui.find_a_folder")} minHeight={40} />
          </View>
        )}
        {!basedOnPreset && folderMatches.length > 0 ? (
          <View layout={{ flexDirection: "row", flexWrap: "wrap", marginTop: 6, gap: 6 }}>
            {folderMatches.map((match) =>
              chip(`folder-${match.id}`, match.name, folder?.folderId === match.id, () => {
                updateDraftQuery((q) => setSmartFolderRule(q, { folderId: match.id, recursive: folder?.recursive ?? true }));
                setFolderInput("");
              }, t("smartui.limit_to_folder", { name: match.name })),
            )}
          </View>
        ) : null}

        <Label role="meta" weight={600} color={palette.text2} marginTop={12}>{t("settings.extensions")}</Label>
        <View layout={{ flexDirection: "row", alignItems: "center", marginTop: 6, gap: 6 }}>
          <View layout={{ flex: 1 }}>
            <Field inset value={extInput} onChange={setExtInput} placeholder="jpg, png" minHeight={40} onSubmit={addDraftExtension} />
          </View>
          {chip("ext-add", t("common.add"), false, addDraftExtension, t("smartui.add_extension"))}
        </View>
      </>
    );
  };

  const renderPresetRow = (preset: SmartFolderPreset) => {
    const name = smartPresetName(preset);
    const summary = preset.supported
      ? summarizeCollectionQuery(preset.query)
      : t("smartui.open_on_desktop");
    return (
      <View
        key={preset.id}
        layout={{ paddingVertical: 10, paddingHorizontal: 16, marginBottom: 8 }}
        style={{ cornerRadius: 16, cornerCurve: "continuous", background: css(palette.row) }}
      >
        <View layout={{ flexDirection: "row", alignItems: "center" }}>
          <Tap
            label={`${name}, ${summary}`}
            disabled={!preset.supported}
            onTap={() => openPreset(preset)}
            layout={{ flex: 1, minWidth: 0, minHeight: 44, justifyContent: "center" }}
            style={{ opacity: preset.supported ? 1 : 0.65 }}
          >
            <View layout={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
              <View layout={{ flexShrink: 1, minWidth: 0 }}>
                <Label role="body" weight={600} oneLine color={palette.text}>{name}</Label>
              </View>
              {preset.origin === "desktop" ? <Pill small tone="neutral" label={t("smart.desktop_badge")} /> : null}
              {preset.origin === "builtin" ? <Pill small tone="accent" label={t("smart.built_in")} /> : null}
            </View>
            <Label role="meta" oneLine color={preset.supported ? palette.text3 : palette.warn} marginTop={2}>
              {summary}
            </Label>
          </Tap>
          {preset.origin === "desktop" && preset.supported ? (
            <View layout={{ flexDirection: "row", alignItems: "center" }}>
              {preset.editable !== false ? (
                <Tap
                  label={t("smartui.edit_named", { name })}
                  onTap={() => setEditing(editSmartPresetDraft(preset, store.smartPresets))}
                  layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
                >
                  <SvgIcon name="sliders" color={palette.text2} size={17} />
                </Tap>
              ) : null}
              {preset.editable !== false ? (
                <Tap
                  label={`${t("smart.save_a_copy")}: ${name}`}
                  onTap={() => duplicatePreset(preset)}
                  layout={{ height: 44, paddingHorizontal: 10, justifyContent: "center" }}
                >
                  <Label role="meta" weight={600} color={palette.accent}>{t("smart.save_a_copy")}</Label>
                </Tap>
              ) : null}
              <Tap
                label={t("smartui.delete_named", { name })}
                onTap={() => void deleteLocal(preset)}
                layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
              >
                <SvgIcon name="trash" color={palette.danger} size={17} />
              </Tap>
            </View>
          ) : null}
          {preset.origin === "local" ? (
            <View layout={{ flexDirection: "row", alignItems: "center" }}>
              <Tap
                label={t("smartui.edit_named", { name })}
                onTap={() => setEditing(editSmartPresetDraft(preset, store.smartPresets))}
                layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
              >
                <SvgIcon name="sliders" color={palette.text2} size={17} />
              </Tap>
              <Tap
                label={t("smartui.duplicate_named", { name })}
                onTap={() => duplicatePreset(preset)}
                layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
              >
                <SvgIcon name="copy" color={palette.text2} size={17} />
              </Tap>
              <Tap
                label={t("smartui.delete_named", { name })}
                onTap={() => void deleteLocal(preset)}
                layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
              >
                <SvgIcon name="trash" color={palette.danger} size={17} />
              </Tap>
            </View>
          ) : null}
        </View>
      </View>
    );
  };

  return (
    <View layout={{ flex: 1, paddingTop: frame.scrollTop }} style={{ background: css(palette.bg) }}>
      <ScrollView
        key={editing ? `editor:${editing.id ?? "new"}` : "list"}
        contentInsetAdjustmentBehavior="never"
        layout={{ flex: 1 }}
      >
        <ScrollViewContent layout={{ paddingHorizontal: 16, paddingBottom: keyboard > 0 ? keyboard + insets.bottom + 24 : frame.scrollBottom + 24 }}>
          <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", height: 48 }}>
            <Label role="meta" weight={600} color={palette.text2}>
              {t("smartui.count_smart_folders", { count: formatCount(store.smartPresets.length) })}
            </Label>
            {!editing ? (
              <Tap
                label={t("smartui.new_smart_folder")}
                haptic="selection"
                onTap={startCreate}
                layout={{ height: 44, paddingHorizontal: 14, flexDirection: "row", alignItems: "center", gap: 6 }}
                style={{ cornerRadius: 22, background: css(palette.accentSoft) }}
              >
                <SvgIcon name="plus" color={palette.accent} size={16} />
                <Label role="meta" weight={600} color={palette.accent}>{t("smartui.new")}</Label>
              </Tap>
            ) : null}
          </View>

          {editing ? (
            <View layout={{ padding: 16, marginBottom: 16 }} style={{ cornerRadius: 16, cornerCurve: "continuous", background: css(palette.row) }}>
              <Label role="title" color={palette.text}>
                {editing.id ? t("smart.edit_smart_folder") : t("smart.create_smart_folder")}
              </Label>
              <View layout={{ marginTop: 10 }}>
                <Field
                  inset
                  value={editing.name}
                  onChange={(name) => setEditing((prev) => prev ? { ...prev, name } : prev)}
                  placeholder={t("smart.name_placeholder")}
                  minHeight={44}
                />
              </View>
              <Label role="meta" color={palette.text3} marginTop={8}>
                {summarizeCollectionQuery(editing.query) + (previewCount !== null ? ` · ${t(previewCount.hasMore ? "smartui.count_matching_or_more" : "foldersui.count_matching", { count: formatCount(previewCount.count) })}` : "")}
              </Label>

              {renderRuleEditor(editing)}

              <Label role="meta" weight={600} color={palette.text2} marginTop={12}>{t("filter.rating")}</Label>
              <View layout={{ flexDirection: "row", flexWrap: "wrap", marginTop: 6, gap: 6 }}>
                {RATING_PRESETS.map((opt) => {
                  const optLabel = opt.labelKey ? t(opt.labelKey) : (opt.label ?? "");
                  const selected =
                    (opt.value.mode === "any" && (!editing.query.rating || editing.query.rating.mode === "any")) ||
                    (editing.query.rating?.mode === opt.value.mode &&
                      opt.value.mode !== "any" &&
                      editing.query.rating.mode !== "any" &&
                      editing.query.rating.stars === opt.value.stars);
                  return (
                    <Tap
                      key={opt.labelKey ?? opt.label ?? "rating"}
                      label={optLabel}
                      selected={selected}
                      onTap={() => patchDraftQuery({ rating: opt.value.mode === "any" ? undefined : opt.value })}
                      layout={{ minHeight: 44, paddingHorizontal: 14, justifyContent: "center" }}
                      style={{ cornerRadius: 22, background: css(selected ? palette.accentSoft : palette.ctl) }}
                    >
                      <Label role="meta" weight={selected ? 600 : 500} color={selected ? palette.accent : palette.text}>
                        {optLabel}
                      </Label>
                    </Tap>
                  );
                })}
              </View>

              <Label role="meta" weight={600} color={palette.text2} marginTop={12}>{t("filter.format")}</Label>
              <View layout={{ flexDirection: "row", flexWrap: "wrap", marginTop: 6, gap: 6 }}>
                {KIND_PRESETS.map((opt) => {
                  const optLabel = t(opt.labelKey);
                  const selected = Boolean(editing.query.kinds?.includes(opt.value));
                  return (
                    <Tap
                      key={opt.value}
                      label={optLabel}
                      selected={selected}
                      onTap={() => toggleDraftKind(opt.value)}
                      layout={{ minHeight: 44, paddingHorizontal: 14, justifyContent: "center" }}
                      style={{ cornerRadius: 22, background: css(selected ? palette.accentSoft : palette.ctl) }}
                    >
                      <Label role="meta" weight={selected ? 600 : 500} color={selected ? palette.accent : palette.text}>
                        {optLabel}
                      </Label>
                    </Tap>
                  );
                })}
              </View>

              <Label role="meta" weight={600} color={palette.text2} marginTop={12}>{t("filter.shape")}</Label>
              <View layout={{ flexDirection: "row", flexWrap: "wrap", marginTop: 6, gap: 6 }}>
                {SHAPE_PRESETS.map((opt) => {
                  const optLabel = t(opt.labelKey);
                  const selected = (editing.query.shape ?? null) === opt.value;
                  return (
                    <Tap
                      key={opt.labelKey}
                      label={optLabel}
                      selected={selected}
                      onTap={() => patchDraftQuery({ shape: opt.value ?? undefined })}
                      layout={{ minHeight: 44, paddingHorizontal: 14, justifyContent: "center" }}
                      style={{ cornerRadius: 22, background: css(selected ? palette.accentSoft : palette.ctl) }}
                    >
                      <Label role="meta" weight={selected ? 600 : 500} color={selected ? palette.accent : palette.text}>
                        {optLabel}
                      </Label>
                    </Tap>
                  );
                })}
              </View>

              <View layout={{ marginTop: 12, flexDirection: "row", alignItems: "center", justifyContent: "space-between", height: 44 }}>
                <Label role="body" color={palette.text}>{t("filter.unseen")}</Label>
                <Toggle label={t("filter.unseen")} value={Boolean(editing.query.unseenOnly)} onChange={(v) => patchDraftQuery({ unseenOnly: v || undefined })} />
              </View>
              <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", height: 44 }}>
                <Label role="body" color={palette.text}>{t("nav.favorites")}</Label>
                <Toggle label={t("nav.favorites")} value={Boolean(editing.query.favoritesOnly)} onChange={(v) => patchDraftQuery({ favoritesOnly: v || undefined })} />
              </View>

              <Label role="meta" weight={600} color={palette.text2} marginTop={10}>{t("toolbar.sort")}</Label>
              <View layout={{ flexDirection: "row", flexWrap: "wrap", marginTop: 6, gap: 6 }}>
                {SORT_KEYS.map((entry) => {
                  const selected = editing.query.sort.key === entry.key;
                  return (
                    <Tap
                      key={entry.key}
                      label={t(SORT_LABELS[entry.key])}
                      selected={selected}
                      onTap={() => {
                        const key: SortKey = entry.key;
                        patchDraftQuery({ sort: { key, direction: defaultDirectionForSort(key) } });
                      }}
                      layout={{ height: 36, paddingHorizontal: 12, justifyContent: "center" }}
                      style={{ cornerRadius: 18, background: css(selected ? palette.accentSoft : palette.ctl) }}
                    >
                      <Label role="meta" weight={selected ? 600 : 500} color={selected ? palette.accent : palette.text}>
                        {t(SORT_LABELS[entry.key])}
                      </Label>
                    </Tap>
                  );
                })}
              </View>

              <View layout={{ flexDirection: "row", justifyContent: "flex-end", marginTop: 14, gap: 8 }}>
                <GlassButton compact label={t("common.cancel")} onTap={closeEditor} />
                <GlassButton compact primary label={t("common.save")} onTap={() => void commitDraft()} />
              </View>
            </View>
          ) : null}

          <Label role="meta" weight={600} color={palette.text3} marginTop={8}>{t("smart.built_in")}</Label>
          <View layout={{ marginTop: 6 }}>{builtins.map(renderPresetRow)}</View>

          {desktop.length > 0 ? (
            <>
              <Label role="meta" weight={600} color={palette.text3} marginTop={14}>{t("smart.desktop_badge")}</Label>
              <View layout={{ marginTop: 6 }}>{desktop.map(renderPresetRow)}</View>
            </>
          ) : null}

          <Label role="meta" weight={600} color={palette.text3} marginTop={14}>{t("smart.on_this_device")}</Label>
          <View layout={{ marginTop: 6 }}>
            {local.length > 0 ? local.map(renderPresetRow) : (
              <Label role="meta" color={palette.text3}>{t("smartui.empty_local")}</Label>
            )}
          </View>
        </ScrollViewContent>
      </ScrollView>
      {undo.toast}
      {copied.toast}
    </View>
  );
}
