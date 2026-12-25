import { useMemo, useState } from "react";
import { View } from "nitro-ui-renderer";
import { useRoute } from "nitro-ui-navigation";
import { useT } from "../../i18n/index.ts";
import { actionPlan, templates } from "../actions.ts";
import { addLibraryItemsToBoard, createEmptyBoard } from "../boards.ts";
import { choose, triggerHaptic } from "../nativeBridge.ts";
import { usePhoenix } from "../store.tsx";
import { GlassButton, Label, useTheme } from "../kit.tsx";
import type { RootRoutes } from "../routes.ts";
import type { IconName } from "../icons.tsx";
import { Group, Row, ToolSheet, useTools } from "./ToolSheet.tsx";
import { QuickJump } from "./QuickJump.tsx";
import { RatingScrubber } from "./RatingScrubber.tsx";
import { SearchField } from "../inputs.tsx";

const symbols: Record<string, IconName> = {
  set_favourite: "heart",
  set_seen: "eye",
  set_rating: "star",
  clear_rating: "star",
  set_annotation: "note",
  set_url: "link",
  move_to_trash: "trash",
  add_to_folder: "folder",
  remove_from_folder: "folder",
  move_to_folder: "folder",
};
const symbol = (type: string): IconName => symbols[type] ?? "tag";

export function SelectionTools() {
  const { tool } = useRoute().params as RootRoutes["Selection"];
  const { close } = useTools(),
    store = usePhoenix(),
    { palette: p } = useTheme();
  const t = useT();
  const [tag, setTag] = useState("");
  const count = store.selectedIds.length;
  if (tool === "folder") return <QuickJump assign />;
  if (tool === "actions") return <Actions />;
  if (tool === "rate")
    return (
      <ToolSheet title={t("info.rate_files")}>
        <View layout={{ alignItems: "center", marginTop: 12, gap: 12 }}>
          <Label role="body" color={p.text2}>
            {t("count.selected", { count })}
          </Label>
          <RatingScrubber
            rating={0}
            flat
            onRate={(n) => {
              store.batchSetRating(n);
              close();
            }}
          />
          <Label role="meta" color={p.text2}>
            {t("info.rate_hint")}
          </Label>
        </View>
      </ToolSheet>
    );
  const add = (value: string) => {
    if (value.trim()) {
      store.batchAddTag(value.trim());
      close();
    }
  };
  const suggestions = [...new Set(store.items.slice(0, 100).flatMap((i) => i.tags))]
    .filter((name) => name.toLowerCase().includes(tag.toLowerCase()))
    .slice(0, 20);
  return (
    <ToolSheet
      title={t("info.add_tag")}
      apply={tag.trim() ? () => add(tag) : undefined}
      header={<SearchField value={tag} onChange={setTag} placeholder={t("info.find_or_create_tag")} />}
    >
      {suggestions.length ? (
        <Group title={t("info.tags_in_recent_files")}>
          {suggestions.map((name) => (
            <Row add key={name} icon="tag" title={name} onTap={() => add(name)} />
          ))}
        </Group>
      ) : null}
    </ToolSheet>
  );
}

function Actions() {
  const { nav, close } = useTools();
  const store = usePhoenix();
  const t = useT();
  const { palette: p } = useTheme();
  const [plan, choosePlan] = useState<ReturnType<typeof actionPlan>>();
  const [boardMessage, setBoardMessage] = useState("");
  const count = store.selectedIds.length;
  const openCompare = () => {
    const ids = [...store.selectedIds];
    if (ids.length < 2) return;
    close();
    setTimeout(() => nav.push("Compare", { ids }), 240);
  };
  const addSelectionToBoard = async () => {
    setBoardMessage("");
    if (count === 0) return;
    const prep = await store.prepareBoardsForEdit();
    if (!prep.ok) {
      setBoardMessage(prep.message ?? t("boards.connect_to_edit"));
      return;
    }
    const available = prep.boards;
    const createOpt = `+ ${t("boards.new_board")}`;
    const labels = available.map((b, i) => `${i + 1} · ${b.name}`);
    const picked = await choose(t("boards.add_to_board"), [...labels, createOpt]);
    if (!picked) return;
    if (picked === createOpt) {
      const items = store.selectedIds
        .map((id) => store.getItem(id))
        .filter((entry): entry is NonNullable<typeof entry> => entry !== undefined && !entry.trashed);
      if (items.length === 0) {
        setBoardMessage(t("boards.no_items_to_add"));
        return;
      }
      const draft = addLibraryItemsToBoard(createEmptyBoard(t("boards.reference_board")), items);
      const result = await store.saveBoard(draft);
      if (!result.ok) {
        setBoardMessage(result.message ?? t("boards.create_failed"));
        return;
      }
      void triggerHaptic("success");
      close();
      store.clearSelection();
      return;
    }
    const board = available[labels.indexOf(picked)];
    if (!board) return;
    const result = await store.addItemsToBoard(board.id, store.selectedIds);
    if (!result.ok) {
      setBoardMessage(result.message ?? t("boards.add_items_failed"));
      return;
    }
    void triggerHaptic("success");
    close();
    store.clearSelection();
  };
  const list = useMemo(
    () =>
      [...(store.libraryStats.actions ?? []), ...templates].map((raw) => ({
        name: String((raw as { name?: string })?.name ?? t("info.action_unnamed")),
        plan: actionPlan(raw, store.folders),
      })),
    [store.libraryStats.actions, store.folders, t],
  );
  const warning =
    count > 100
      ? t("info.choose_up_to_files", { count: 100 })
      : !count
        ? t("info.select_files_first")
        : store.selectedIds.some((id) => !store.getItem(id))
          ? t("info.files_still_syncing")
          : "";
  function apply() {
    if (!plan || warning) return;
    const edited = store.editMany(store.selectedIds, plan.patch);
    close();
    if (edited) store.clearSelection();
  }
  const row = (a: (typeof list)[number], i: number) => (
    <Row
      key={i}
      title={a.name}
      icon={a.plan ? symbol(a.plan.steps[0]!.type) : "server"}
      detail={a.plan?.steps.map((step) => step.label).join(" · ") ?? t("info.desktop_only")}
      onTap={a.plan ? () => choosePlan(a.plan) : undefined}
    />
  );
  return (
    <ToolSheet
      title={plan ? t("info.review_action") : t("info.actions")}
      back={plan ? () => choosePlan(undefined) : undefined}
      footer={
        plan ? (
          <GlassButton
            primary
            disabled={!!warning}
            label={t("info.apply_to_files", { count })}
            onTap={apply}
          />
        ) : null
      }
    >
      {warning ? (
        <Label role="meta" color={p.warn} marginTop={10}>
          {warning}
        </Label>
      ) : null}
      {boardMessage ? (
        <Label role="meta" color={p.warn} marginTop={8}>
          {boardMessage}
        </Label>
      ) : null}
      {plan ? (
        <>
          <Group title={plan.name}>
            {plan.steps.map((step, i) => (
              <Row key={i} title={step.label} icon={symbol(step.type)} danger={step.destructive} />
            ))}
          </Group>
          {plan.steps.some((step) => step.destructive) ? (
            <Label role="body" color={p.warn} marginTop={16}>
              {t("info.destructive_action_warning")}
            </Label>
          ) : null}
        </>
      ) : (
        <>
          {count >= 1 ? (
            <Group title={t("nav.boards")}>
              <Row
                title={t("boards.add_to_board")}
                icon="shape"
                detail={
                  !store.demoMode && store.readOnlyMode
                    ? t("lock.read_only_mode")
                    : t("info.compare_selected_files", { count })
                }
                onTap={() => void addSelectionToBoard()}
              />
            </Group>
          ) : null}
          {count >= 2 ? (
            <Group title={t("viewer.compare")}>
              <Row
                title={t("info.compare_side_by_side")}
                icon="compare"
                detail={t(count === 2 ? "info.compare_selected_files" : "info.compare_candidates", { count })}
                onTap={openCompare}
              />
            </Group>
          ) : null}
          {list.length > templates.length ? (
            <Group title={t("info.actions_from_desktop")}>{list.slice(0, -templates.length).map(row)}</Group>
          ) : null}
          <Group title={t("info.action_templates")}>{list.slice(-templates.length).map(row)}</Group>
        </>
      )}
    </ToolSheet>
  );
}
