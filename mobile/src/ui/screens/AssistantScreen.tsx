import { Platform } from "nitro-ui-core";
import { storage } from "../storage.ts";
import {clockTime} from "../nativeBridge.ts";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { List, ScrollView, ScrollViewContent, View, ListDataSource, useKeyboardInset, useSafeAreaInsets, type ListItem, type ListRenderers } from "nitro-ui-renderer";
import { useNavigation, type StackNavigationProp } from "nitro-ui-navigation";
import { useTextSize } from "../accessibility.ts";
import { formatCount, type PhoenixItem } from "../protocol.ts";
import type { AssistantMessage } from "../store.tsx";
import { GlassButton, HScroll, Label, StatusBanner, Tap, Thumb, css, useTheme, useToast, useUndoToast } from "../kit.tsx";
import { Field } from "../inputs.tsx";
import { SvgIcon, type IconName } from "../icons.tsx";
import { ThinkingDots } from "../motion.tsx";
import { copyText, dismissKeyboard, triggerHaptic } from "../nativeBridge.ts";
import { AppFrame } from "../chrome/AppFrame.tsx";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { FrameOverlayPortal, useChromePrefs, useDismissOnNavigate, useFrameInfo, useScreenChrome, type ChromeAction } from "../chrome/ChromeContext.tsx";
import type { RootRoutes } from "../routes.ts";
import { usePhoenix, usePhoenixAssistant, usePhoenixCore, useMediaClient } from "../store.tsx";
import { PhoenixClient } from "../api.ts";
import { useRouteFocused } from "./useRouteFocused.ts";
import { changeHistory, fetchMissingPreviewItems, previewItems, previewTarget, threadTitle } from "../threads.ts";
import { THREAD_COLUMN_MIN_WIDTH, THREAD_COLUMN_WIDTH, ThreadList, ThreadSheet, threadSheetContentHeight } from "./ThreadList.tsx";
import { Menu } from "./ToolSheet.tsx";
import { useT, type TranslationKey } from "../../i18n/index.ts";

const PROTECTED: TranslationKey = "assistant.history_protected";
const STARTERS: readonly [IconName, TranslationKey, string][] = [
  ["assistant", "assistant.summarize_library", "Library summary"],
  ["tag", "assistant.untagged_files", "Find untagged items"],
  ["video", "filter.unseen_videos", "Find unseen videos"],
  ["star", "filter.top_rated", "Show top-rated files"],
  ["size", "assistant.largest_files", "Largest files"],
  ["tag", "assistant.preview_inbox_tags", "Tag untagged items as inbox"],
];

type Rows = {
  empty: { readonly connected: boolean; readonly selectedCount: number };
  message: {
    readonly message: AssistantMessage;
    readonly undoable: boolean;
    /** This message is loaded into the composer for editing (outlined). */
    readonly editing: boolean;
  };
  typing: { readonly on: boolean };
};

function formatTime(ms?: number): string {
  if (ms === undefined || ms <= 0) return "";
  return clockTime(ms);
}

function proposalIcon(summary: string): IconName {
  const lower = summary.toLowerCase();
  if (lower.includes("tag")) return "tag";
  if (lower.includes("rate") || lower.includes("star")) return "star";
  if (lower.includes("fav")) return "heart";
  return "folder";
}

function ProposalCard({ message, undoable }: { readonly message: AssistantMessage; readonly undoable: boolean }) {
  const t = useT();
  const { palette } = useTheme();
  const store = usePhoenix();
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const [applying, setApplying] = useState<string>();
  const submitting = useRef(false);
  const connected = store.demoMode || store.connectionStatus === "connected";
  const canApply = store.demoMode || storage.durable;
  const proposal = message.proposal;
  if (proposal === undefined) return null;
  const count = proposal.itemIds.length;
  const countLabel = t("count.items", { count: formatCount(count) });
  const result = store.demoMode ? `${proposal.summary} · ${countLabel}` : proposal.summary;
  const icon = proposalIcon(proposal.summary);
  const destructive = /\b(trash|delete|remove|replace)\b/i.test(proposal.summary);
  const execute = async (undo = false) => {
    if (submitting.current || store.assistantBusy || !connected || (!undo && !canApply)) return;
    submitting.current = true;
    setApplying(proposal.id);
    try {
      if (undo) await store.undoLastChangeSet(proposal.id);
      else await store.applyAssistantProposal(proposal.id);
    } finally {
      submitting.current = false;
      setApplying(undefined);
    }
  };

  if (message.applying) {
    return <Label role="meta" lines={3} color={palette.text} marginTop={8}>
      {applying === proposal.id ? t("assistant.applying") : t("assistant.apply_unconfirmed")}
    </Label>;
  }
  if (proposal.status === "applied") {
    return (
      <View
        layout={{ marginTop: 10, paddingHorizontal: 14, paddingVertical: 10, flexDirection: "row", alignItems: "center", borderWidth: 1 }}
        style={{ cornerRadius: 16, background: css(palette.row), borderColor: css(palette.hair) }}
      >
        <View layout={{ width: 24, height: 24, marginRight: 10, justifyContent: "center", alignItems: "center" }} style={{ cornerRadius: 12, background: css(palette.accentSoft) }}>
          <SvgIcon name="check" color={palette.accent} size={14} />
        </View>
        <View layout={{ flex: 1, marginRight: 8 }}>
          <Label role="meta" weight={600} lines={3} color={palette.text}>
            {`${t("assistant.applied")} · ${result}`}
          </Label>
        </View>
        {undoable ? (
          <Tap
            label={t("common.undo")}
            disabled={store.assistantBusy || !!applying}
            haptic="light"
            onTap={() => void execute(true)}
            layout={{ height: 44, paddingHorizontal: 12, justifyContent: "center" }}
            style={{ cornerRadius: 16, background: css(palette.ctlStrong) }}
          >
            <Label role="meta" weight={600} oneLine color={palette.accent}>
              {t("common.undo")}
            </Label>
          </Tap>
        ) : null}
      </View>
    );
  }

  if (proposal.status === "undone" || proposal.status === "dismissed") {
    return (
      <View
        layout={{ marginTop: 10, paddingHorizontal: 14, paddingVertical: 10, flexDirection: "row", alignItems: "center", borderWidth: 1 }}
        style={{ cornerRadius: 16, background: css(palette.row), borderColor: css(palette.hair), opacity: 0.72 }}
      >
        <Label role="meta" weight={500} lines={3} color={palette.text3}>
          {`${proposal.status === "undone" ? t("assistant.undone") : t("assistant.rejected")} · ${result}`}
        </Label>
      </View>
    );
  }

  const openPreview = (tapped: string) => {
    const target = previewTarget(proposal.itemIds, tapped, id => !!store.getItem(id));
    if (target) navigation.push("Viewer", target);
  };

  return (
    <View
      layout={{ marginTop: 10, padding: 14, borderWidth: 1 }}
      style={{ cornerRadius: 16, cornerCurve: "continuous", background: css(palette.row), borderColor: css(palette.hair) }}
    >
      <View layout={{ flexDirection: "row", alignItems: "center" }}>
        <View layout={{ width: 32, height: 32, marginRight: 10, justifyContent: "center", alignItems: "center" }} style={{ cornerRadius: 16, background: css(palette.accentSoft) }}>
          <SvgIcon name={icon} color={palette.accent} size={16} />
        </View>
        <View layout={{ flex: 1 }}>
          <Label role="body" weight={600} lines={2} color={palette.text}>
            {proposal.summary}
          </Label>
          <Label role="meta" oneLine color={palette.text3} marginTop={2}>
            {count ? countLabel : t("assistant.review_changes")}
          </Label>
        </View>
      </View>
      {!canApply ? <Label role="meta" color={palette.danger} lines={3} marginTop={8}>
        {t("assistant.restart_before_applying")}
      </Label> : destructive ? <Label role="meta" weight={600} color={palette.danger} marginTop={8}>
        {t("assistant.changes_existing_data")}
      </Label> : null}
      <PreviewStrip ids={proposal.itemIds} onOpen={openPreview} />
      <View layout={{ flexDirection: "row", marginTop: 12 }}>
        <GlassButton
          compact
          flex={1}
          disabled={store.assistantBusy || !!applying}
          label={t("assistant.reject")}
          onTap={() => { if (!submitting.current) store.dismissAssistantProposal(proposal.id); }}
        />
        <View layout={{ width: 8 }} />
        <GlassButton
          compact
          primary
          flex={1.4}
          disabled={store.assistantBusy || !!applying || !connected || !canApply}
          label={applying === proposal.id ? t("assistant.applying") : t("common.apply")}
          onTap={() => void execute()}
        />
      </View>
    </View>
  );
}

// History may contain just the returned IDs, before this part of the index
// has synced. Limit lookups to visible tiles and never cross a profile switch.
function usePreviewItems(ids:readonly string[],limit:number) {
  const store = usePhoenix();
  const client = useMediaClient();
  const focused = useRouteFocused();
  const [extra,setExtra] = useState<{client:PhoenixClient;rows:Map<string,PhoenixItem>}>();
  const live = useRef(0);
  useEffect(()=>{
    if (!focused || !(client instanceof PhoenixClient) || store.connectionStatus !== "connected") return;
    const generation = ++live.current;
    const controller = new AbortController();
    const missing = ids.slice(0,limit).filter(id=>!store.getItem(id));
    if (missing.length) void fetchMissingPreviewItems(
      ids,
      limit,
      id => Boolean(store.getItem(id)),
      client,
      controller.signal,
    ).then((rows)=>{
      if (generation === live.current) setExtra({client,rows});
    });
    return ()=>{
      ++live.current;
      controller.abort();
    };
  },[client,ids,limit,focused,store.connectionStatus]);
  const found = previewItems(ids,limit,id=>{
    const item = store.getItem(id) ?? (extra && extra.client === client ? extra.rows.get(id) : undefined);
    return item?.trashed ? undefined : item;
  });
  const open = async (item:PhoenixItem,onOpen:(id:string)=>void)=>{
    if (!store.getItem(item.id)) {
      // Let the store hydrate its own editable record. Never select by name.
      const generation = live.current;
      const current = () => live.current === generation;
      await store.searchRemote(item.name,0,current).catch(()=>[]);
      if (!current() || !store.getItem(item.id)) return;
    }
    onOpen(item.id);
  };
  return {found,open};
}

/** Visual ChangeSet preview: the first items a proposal touches, as 56pt tiles. */
function PreviewStrip({ ids, onOpen }: { readonly ids: readonly string[]; readonly onOpen: (id: string) => void }) {
  const t = useT();
  const {found,open} = usePreviewItems(ids,8);
  if (found.length === 0) return null;
  return (
    <View layout={{ height: 60, marginTop: 10 }}>
      <HScroll paddingHorizontal={0}>
        {found.map((item) => (
          <Tap key={item.id} label={t("assistant.preview_item", { name: item.name })} onTap={() => void open(item,onOpen)}
            layout={{ width: 56, height: 56, marginRight: 6, flexShrink: 0 }}>
            <Thumb item={item} height={56} cornerRadius={12} badges={false} />
          </Tap>
        ))}
      </HScroll>
    </View>
  );
}

/** Six visible matches and one lookahead to decide whether to show Browse. */
function ResultGrid({ ids }: { readonly ids: readonly string[] }) {
  const t = useT();
  const { palette } = useTheme();
  const store = usePhoenix();
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const {found:matches,open:resolve} = usePreviewItems(ids,7);
  const first = matches[0];
  if (!first) return null;
  const shown = matches.slice(0, 6);
  const open = (tapped: string) => {
    const target = previewTarget(ids, tapped, id => !!store.getItem(id));
    if (target) navigation.push("Viewer", target);
  };
  const rows: (typeof shown)[] = [];
  for (let i = 0; i < shown.length; i += 3) rows.push(shown.slice(i, i + 3));

  return (
    <View layout={{ marginTop: 10 }}>
      {rows.map((row, rIdx) => (
        <View key={rIdx} layout={{ flexDirection: "row", marginBottom: rIdx === rows.length - 1 ? 0 : 6 }}>
          {row.map((item, cIdx) => (
            <Tap
              key={item.id}
              label={t("assistant.open_item", { name: item.name })}
              onTap={() => void resolve(item,open)}
              layout={{ flex: 1, height: 92, marginRight: cIdx === 2 ? 0 : 6 }}
            >
              <Thumb item={item} height={92} cornerRadius={12} badges={false} />
            </Tap>
          ))}
          {row.length < 3 ? Array.from({ length: 3 - row.length }).map((_, pad) => (
            <View key={`pad-${pad}`} layout={{ flex: 1, marginRight: row.length + pad === 2 ? 0 : 6 }} />
          )) : null}
        </View>
      ))}
      {matches.length > 6 ? (
        <Tap
          pulse
          haptic="selection"
          label={t("assistant.browse_matches")}
          onTap={() => void resolve(first,open)}
          layout={{ marginTop: 8, height: 44, paddingHorizontal: 14, alignSelf: "flex-start", flexDirection: "row", alignItems: "center" }}
          style={{ cornerRadius: 22, background: css(palette.ctl) }}
        >
          <Label role="meta" weight={600} oneLine color={palette.accent}>
            {t("assistant.browse_matches")}
          </Label>
          <View layout={{ marginLeft: 4 }}>
            <SvgIcon name="chevron-right" color={palette.accent} size={13} />
          </View>
        </Tap>
      ) : null}
    </View>
  );
}

/** The response menu: one 44pt target instead of a row of tiny text actions. */
function MenuTrigger({ onTap, tint }: { readonly onTap: () => void; readonly tint: ReturnType<typeof useTheme>["palette"]["text"] }) {
  const t = useT();
  return (
    <Tap label={t("assistant.response_actions")} haptic="selection" onTap={onTap} layout={{ paddingHorizontal: 12, height: 44, justifyContent: "center" }}>
      <SvgIcon name="ellipsis" size={20} color={tint}/>
    </Tap>
  );
}

function MessageRow({ message, undoable, editing, onMenu }: {
  readonly message: AssistantMessage;
  readonly undoable: boolean;
  readonly editing: boolean;
  readonly onMenu: (message: AssistantMessage) => void;
}) {
  const t = useT();
  const { palette } = useTheme();
  const mine = message.role === "user";
  const time = formatTime(message.createdAt);

  if (mine) {
    return (
      <View layout={{ paddingHorizontal: 16, paddingTop: 8, alignItems: "center",justifyContent:"flex-end",flexDirection:"row" }}>
        <Tap label={t("assistant.message_with_actions", { text: message.text })} onTap={()=>onMenu(message)} onLongPress={()=>onMenu(message)}
          layout={{ maxWidth: "82%", paddingHorizontal: 15, paddingVertical: 10, borderWidth: editing ? 2 : 0 }}
          style={{ cornerRadius: 16, cornerCurve: "continuous", background: css(palette.ctlStrong), borderColor: css(palette.accent) }}
        >
          <Label role="body" color={palette.text}>
            {message.text}
          </Label>
        </Tap>
        <View layout={{ flexDirection: "row", alignItems: "center" }}>
          {editing ? (
            <Label role="meta" weight={600} oneLine color={palette.accent}>
              {t("assistant.editing")}
            </Label>
          ) : null}
        </View>
      </View>
    );
  }

  return (
    <View layout={{ paddingHorizontal: 16, paddingTop: 8 }}>
      <Label role="body" color={palette.text}>
        {message.text}
      </Label>
      {!message.proposal ? <ResultGrid ids={message.itemIds} /> : null}
      <ProposalCard message={message} undoable={undoable} />
      <View layout={{ flexDirection: "row", alignItems: "center" }}>
        {time === "" ? null : (
          <Label role="meta" weight={400} oneLine color={palette.text3}>
            {time}
          </Label>
        )}
        <MenuTrigger tint={palette.text3} onTap={() => onMenu(message)} />
      </View>
    </View>
  );
}

interface SheetAction {
  readonly label: string;
  readonly danger?: boolean;
  /** Asks "Are you sure?" inside the sheet before running. */
  readonly confirm?: string;
  readonly run: () => void;
}

/** Bottom action sheet for a message or a thread, with an inline confirmation step. */
function ActionSheet({ title, actions, onClose, bottom, maxHeight }: {
  readonly title: string;
  readonly actions: readonly SheetAction[];
  readonly onClose: () => void;
  readonly bottom: number;
  readonly maxHeight: number;
}) {
  const t = useT();
  const { palette } = useTheme();
  const [pending, setPending] = useState<SheetAction | null>(null);
  const row = (label: string, onTap: () => void, tone: "danger" | "accent" | "plain", key: string) => (
    <Tap
      key={key}
      pulse
      haptic={tone === "danger" ? "warning" : "selection"}
      onTap={onTap}
      layout={{ height: 50, paddingHorizontal: 16, justifyContent: "center" }}
    >
      <Label role="body" weight={tone === "plain" ? 400 : 600} oneLine color={tone === "danger" ? palette.danger : tone === "accent" ? palette.accent : palette.text}>
        {label}
      </Label>
    </Tap>
  );
  const frame = useFrameInfo();
  const listHeight = Math.min(Math.max(120, maxHeight - 104), (pending === null ? actions.length : 1) * 50);
  return (
    <FrameOverlayPortal active>
      <View layout={{ position: "absolute", left: 0, right: 0, top: 0, bottom: 0 }}>
        <Tap onTap={onClose} layout={{ position: "absolute", left: 0, right: 0, top: 0, bottom: 0 }} style={{ background: "rgba(0, 0, 0, 0.28)" }}>
          <View />
        </Tap>
        <View layout={{ position: "absolute", left: frame.contentX + 16, width: Math.max(200, frame.contentW - 32), bottom, alignItems: "center" }}>
          <GlassSurface variant="sheet" radius={22} layout={{ width: "100%", maxWidth: 420, paddingVertical: 6, overflow: "hidden" }}>
            <View layout={{ paddingHorizontal: 16, paddingTop: 8, paddingBottom: 6 }}>
              <Label role="meta" weight={500} lines={2} color={palette.text3}>
                {pending?.confirm ?? title}
              </Label>
            </View>
            <ScrollView contentInsetAdjustmentBehavior="never" layout={{ height: listHeight }}>
              <ScrollViewContent>
                {pending === null
                  ? actions.map((action) => row(action.label, () => {
                    if (action.confirm !== undefined) { setPending(action); return; }
                    onClose();
                    action.run();
                  }, action.danger === true ? "danger" : "plain", action.label))
                  : [row(pending.label, () => { onClose(); pending.run(); }, "danger", "confirm")]}
              </ScrollViewContent>
            </ScrollView>
            <View layout={{ height: 1, marginHorizontal: 16, marginVertical: 2 }} style={{ background: css(palette.hair) }} />
            {row(t("common.cancel"), pending === null ? onClose : () => setPending(null), "accent", "cancel")}
          </GlassSurface>
        </View>
      </View>
    </FrameOverlayPortal>
  );
}

const EMPTY_ASSISTANT_ACTIONS: readonly ChromeAction[] = [];

/** Shared helper returning Assistant's New Chat chrome action (used by WorkspaceScreen & AssistantScreen). */
export function useAssistantChromeActions(): readonly ChromeAction[] {
  const t = useT();
  const { newAssistantChat } = usePhoenixCore();
  const { assistantMessages } = usePhoenixAssistant();
  const hasMessages = assistantMessages.length > 0;
  const hasPending = assistantMessages.some((m) => m.proposal?.status === "proposed" && !m.applying);

  return useMemo<readonly ChromeAction[]>(() => {
    if (!hasMessages) return EMPTY_ASSISTANT_ACTIONS;
    if (hasPending) {
      return [
        {
          id: "new-chat",
          label: t("assistant.new_chat"),
          icon: "compose",
          prominent: true,
          menu: [
            {
              label: t("assistant.discard_and_start_new"),
              icon: "compose",
              onPress: () => {
                void triggerHaptic("light");
                void dismissKeyboard();
                newAssistantChat();
              },
            },
          ],
        },
      ];
    }
    return [
      {
        id: "new-chat",
        label: t("assistant.new_chat"),
        icon: "compose",
        prominent: true,
        onPress: () => {
          void triggerHaptic("light");
          void dismissKeyboard();
          newAssistantChat();
        },
      },
    ];
  }, [t, hasMessages, hasPending, newAssistantChat]);
}

/** Assistant (a section root): focused full-width conversation without a folder sidebar. */
export function AssistantScreen() {
  const t = useT();
  const actions = useAssistantChromeActions();
  const chrome = useScreenChrome({ title: t("nav.assistant"), back: false, activeSection: "assistant", sidebar: false, actions });
  return (
    <AppFrame chrome={chrome}>
      <AssistantBody />
    </AppFrame>
  );
}

export function AssistantBody() {
  const t = useT();
  const { palette } = useTheme();
  const store = usePhoenix();
  const prefs = useChromePrefs();
  const frame = useFrameInfo();
  const insets = useSafeAreaInsets();
  const keyboard = useKeyboardInset();
  const { toast, show } = useToast();
  const wide = frame.width >= THREAD_COLUMN_MIN_WIDTH && frame.width - THREAD_COLUMN_WIDTH >= 360;
  const columnWidth = Math.min(640, wide ? frame.width - THREAD_COLUMN_WIDTH : frame.width);
  const draftKey = "assistant/draft/" + JSON.stringify([store.demoMode,store.serverUrl,store.libraryStats.name,store.activeAssistantThreadId]);
  const [draft, updateDraft] = useState(() => storage.getString(draftKey) ?? "");
  const [editingMessageId, setEditingMessageId] = useState<string | null>(null);
  const setDraft = (text:string) => {
    updateDraft(text);
    if (text) storage.set(draftKey,text); else storage.remove(draftKey);
  };
  const { assistantMessages, assistantThreads, activeAssistantThreadId, assistantBusy, connectionStatus, demoMode, selectedIds } = store;
  const ready = demoMode || connectionStatus === "connected";
  const canSend = draft.trim() !== "" && !assistantBusy && ready;


  const undoableProposalId = store.undoableProposalId;

  const send = (text: string) => {
    const trimmed = text.trim();
    if (trimmed === "" || assistantBusy || !ready) return;
    if (editingMessageId && !changeHistory(assistantMessages, editingMessageId, "edit")) {
      show(t(PROTECTED));
      return;
    }
    void triggerHaptic("light");
    void dismissKeyboard();
    setDraft("");
    const editId = editingMessageId;
    setEditingMessageId(null);
    if (editId !== null) {
      void store.editAssistantMessage(editId, trimmed);
    } else {
      void store.sendAssistantPrompt(trimmed);
    }
  };

  const sendPrompt = useRef(send);
  sendPrompt.current = send;

  const handleEdit = (msg: AssistantMessage) => {
    void triggerHaptic("selection");
    setEditingMessageId(msg.id);
    setDraft(msg.text);
  };
  const handleRegenerate = (id: string) => {
    void triggerHaptic("light");
    void store.regenerateAssistantMessage(id);
  };
  const handleFork = (id: string) => {
    void triggerHaptic("selection");
    store.forkAssistantThread(id);
    show(t("assistant.forked"));
  };
  const handleRevert = (id: string) => {
    void triggerHaptic("light");
    void store.revertAssistantToMessage(id).then(ok => show(ok ? t("assistant.reverted") : t("assistant.revert_incomplete")));
  };
  const handleDelete = (id: string) => {
    void triggerHaptic("light");
    if (!store.deleteAssistantMessage(id)) { show(t(PROTECTED)); return; }
    if (editingMessageId === id) setEditingMessageId(null);
  };

  const handleCopy = async (text: string): Promise<boolean> => {
    const ok = await copyText(text);
    if (ok) { void triggerHaptic("selection"); show(t("assistant.copied")); }
    else show(t("assistant.copy_unavailable"));
    return ok;
  };

  // One action sheet for the whole conversation, outside the List, so rows stay simple and the
  // sheet always calls the latest handlers.
  const [sheet, setSheet] = useState<{ readonly title: string; readonly actions: readonly SheetAction[] } | null>(null);
  const messageActions = (message: AssistantMessage, editable: boolean): SheetAction[] => {
    const shared: SheetAction[] = [
      { label: t("assistant.fork"), run: () => handleFork(message.id) },
      { label: t("assistant.revert_to_here"), danger: true, confirm: t("assistant.revert_confirm"), run: () => handleRevert(message.id) },
    ];
    if (editable) {
      shared.push({ label: t("assistant.delete_message"), danger: true, confirm: t("assistant.delete_message_confirm"), run: () => handleDelete(message.id) });
      shared.unshift(message.role === "user"
        ? { label: t("viewer.edit"), run: () => handleEdit(message) }
        : { label: t("common.retry"), run: () => handleRegenerate(message.id) });
    }
    if (message.role === "assistant") shared.unshift({ label: t("common.copy"), run: () => void handleCopy(message.text) });
    return shared;
  };
  const openMenuRef = useRef((message: AssistantMessage) => { void message; });
  openMenuRef.current = (message: AssistantMessage) => {
    void dismissKeyboard();
    const editable = !!changeHistory(assistantMessages, message.id, "delete");
    const title = message.text.length > 80 ? `${message.text.slice(0, 80)}…` : message.text;
    setSheet({ title: editable ? title : t(PROTECTED), actions: messageActions(message, editable) });
  };
  const openMenu = useMemo(() => (message: AssistantMessage) => openMenuRef.current(message), []);
  // Conversation list: a sheet on compact widths, a permanent column on wide ones.
  const [managerOpen, setManagerOpen] = useState(false);
  const [renameRequest, setRenameRequest] = useState<string | null>(null);
  useDismissOnNavigate(() => { setManagerOpen(false); setSheet(null); });
  useLayoutEffect(() => {
    setEditingMessageId(null);
    updateDraft(storage.getString(draftKey) ?? "");
    setSheet(null);
    setManagerOpen(false);
    setRenameRequest(null);
  }, [draftKey]);
  const { toast: undoToast, show: showUndo } = useUndoToast(Math.max(frame.scrollBottom - insets.bottom, 12) + 10);
  const hasPendingProposal = assistantMessages.some((m) => m.proposal?.status === "proposed" && !m.applying);
  const startNewChat = () => {
    const go = () => {
      void triggerHaptic("light");
      void dismissKeyboard();
      setEditingMessageId(null);
      setManagerOpen(false);
      store.newAssistantChat();
    };
    if (hasPendingProposal) {
      setSheet({ title: t("assistant.unapplied_change"), actions: [{ label: t("assistant.discard_and_start_new"), danger: true, run: go }] });
    } else go();
  };
  const openThread = (id: string) => {
    void dismissKeyboard();
    setEditingMessageId(null);
    setManagerOpen(false);
    if (id !== activeAssistantThreadId) store.switchAssistantThread(id);
  };
  const deleteThread = (thread: (typeof assistantThreads)[number]) => {
    const wasActive = thread.id === activeAssistantThreadId;
    void dismissKeyboard();
    if (!store.deleteAssistantThread(thread.id)) { show(t(PROTECTED)); return; }
    if (wasActive) setEditingMessageId(null);
    showUndo(t("assistant.deleted_chat", { title: threadTitle(thread) }), () => store.restoreAssistantThread(thread, wasActive));
  };
  const openManager = (renameId: string | null = null) => {
    void dismissKeyboard();
    setRenameRequest(renameId);
    setManagerOpen(true);
  };
  const threadList = (onClose?: () => void) => (
    <ThreadList
      key={renameRequest ?? "list"}
      threads={assistantThreads}
      activeId={activeAssistantThreadId}
      onOpen={openThread}
      onNew={startNewChat}
      onRename={store.renameAssistantThread}
      onDelete={deleteThread}
      onClose={onClose}
      initialRenamingId={renameRequest}
    />
  );
  const currentThread = assistantThreads.find((thread) => thread.id === activeAssistantThreadId);

  const rows = useMemo(() => {
    const list: ListItem<Rows>[] = [];
    if (assistantMessages.length === 0) {
      list.push({
        type: "empty",
        key: "empty",
        data: { connected: ready, selectedCount: selectedIds.length },
      });
    } else {
      for (const message of assistantMessages) {
        list.push({
          type: "message",
          key: message.id,
          data: {
            message,
            undoable: ready && message.proposal?.status === "applied" && message.proposal.id === undoableProposalId && message.applied?.changeSetId === store.lastChangeSetId,
            editing: editingMessageId === message.id,
          },
        });
      }
      list.push({ type: "typing", key: "typing", data: { on: assistantBusy } });
    }
    return list;
  }, [assistantMessages, assistantBusy, ready, undoableProposalId, store.lastChangeSetId, selectedIds.length, editingMessageId]);

  const [source] = useState(() => {
    const created = new ListDataSource<Rows>({
      isContentEqualByType: {
        empty: (a, b) => a.data.connected === b.data.connected && a.data.selectedCount === b.data.selectedCount,
        message: (a, b) => a.data.message === b.data.message && a.data.undoable === b.data.undoable && a.data.editing === b.data.editing,
        typing: (a, b) => a.data.on === b.data.on,
      },
    });
    created.replaceData(rows, false);
    return created;
  });
  useLayoutEffect(() => {
    source.replaceData(rows, false);
  }, [source, rows]);
  const libraryName = demoMode ? t("sync.sample_library") : storage.getString("desktop/name/" + store.serverUrl) || store.libraryStats.name || "Suzaku Desktop";
  const roomForColumns = useTextSize(15, false) <= 19 && columnWidth >= 374;

  const renderers = useMemo<ListRenderers<Rows>>(
    () => ({
      empty: ({ item }) => (
        <View layout={{ paddingHorizontal: 16, paddingTop: frame.titleInContent ? 10 : 4, paddingBottom: 16 }}>
          {item.data.connected ? (
            <>
              <Tap label={t(STARTERS[0]![1])} onTap={() => sendPrompt.current(STARTERS[0]![2])}
                layout={{marginTop:frame.titleInContent ? 16 : 4,minHeight:84,paddingHorizontal:16,paddingVertical:12,flexDirection:"row",gap:12,alignItems:"center"}}
                style={{background:css(palette.accentSoft),cornerRadius:16,cornerCurve:"continuous"}}>
                <View layout={{width:42,height:42,alignItems:"center",justifyContent:"center"}} style={{background:css(palette.accentFill),cornerRadius:14}}>
                  <SvgIcon name="assistant" size={24} color={palette.onAccent}/>
                </View>
                <View layout={{flex:1,gap:4}}>
                  <Label role="body" weight={600} color={palette.text}>{item.data.selectedCount ? t("assistant.summarize_selection") : t(STARTERS[0]![1])}</Label>
                  <Label role="meta" oneLine color={palette.text2}>{libraryName + " · " + t("count.files", { count: formatCount(item.data.selectedCount || store.libraryStats.totalItems) })}</Label>
                </View>
                <SvgIcon name="chevron-right" size={15} color={palette.accent}/>
              </Tap>
              <View layout={{ marginTop: 22 }}>
                <Label role="meta" weight={600} color={palette.text2}>{t("assistant.find_files")}</Label>
                <View layout={{marginTop:8,flexDirection:"row",flexWrap:"wrap",overflow:"hidden"}}
                  style={{background:css(palette.row),cornerRadius:16,cornerCurve:"continuous"}}>
                  {STARTERS.slice(1, 5).map(([icon, title, prompt], index) =>
                    <Tap key={prompt} label={t(title)} onTap={() => sendPrompt.current(prompt)}
                      layout={{width:roomForColumns ? "50%" : "100%",minHeight:56,paddingHorizontal:14,paddingVertical:8,flexDirection:"row",alignItems:"center",gap:10}}>
                      <SvgIcon name={icon} color={icon === "star" ? palette.star : palette.text2} size={21} />
                      <View layout={{flex:1}}><Label role="body" weight={500} color={palette.text}>{t(title)}</Label></View>
                      {roomForColumns ? null : <SvgIcon name="chevron-right" color={palette.text3} size={14}/>}
                      {index >= (roomForColumns ? 2 : 1) ? <View layout={{position:"absolute",left:14,top:0,right:14,height:1}} style={{background:css(palette.hair)}}/> : null}
                    </Tap>)}
                </View>
                <Label role="meta" weight={600} color={palette.text2} marginTop={22}>{t("assistant.organize")}</Label>
                <Tap label={t(STARTERS[5]![1])} onTap={() => sendPrompt.current(STARTERS[5]![2])}
                  layout={{minHeight:76,marginTop:8,marginBottom:10,paddingHorizontal:14,paddingVertical:12,flexDirection:"row",alignItems:"center",gap:10}}
                  style={{background:css(palette.row),cornerRadius:16,cornerCurve:"continuous"}}>
                  <SvgIcon name="tag" size={21} color={palette.accent}/>
                  <View layout={{flex:1,gap:4}}>
                    <Label role="body" weight={500} color={palette.text}>{t(STARTERS[5]![1])}</Label>
                    <Label role="meta" color={palette.text2}>{t("assistant.inbox_tags_hint")}</Label>
                  </View>
                  <SvgIcon name="chevron-right" color={palette.text3} size={14}/>
                </Tap>
                {item.data.selectedCount > 0 ? (
                  <Tap
                    pulse
                    haptic="selection"
                    onTap={() => setDraft(`Tag selected items as `)}
                    layout={{ minHeight: 54, paddingHorizontal: 14, paddingVertical: 10, flexDirection: "row", alignItems: "center", borderWidth: 1 }}
                    style={{ cornerRadius: 16, cornerCurve: "continuous", background: css(palette.accentSoft), borderColor: css(palette.hair) }}
                  >
                    <SvgIcon name="tag" color={palette.accent} size={18} />
                    <View layout={{ flex: 1, marginLeft: 10 }}>
                      <Label role="body" weight={600} oneLine color={palette.accent}>
                        {t("assistant.tag_selected", { count: formatCount(item.data.selectedCount) })}
                      </Label>
                    </View>
                  </Tap>
                ) : null}
              </View>
            </>
          ) : (
            <View
              layout={{ marginTop: 18, padding: 16, borderWidth: 1 }}
              style={{ cornerRadius: 16, cornerCurve: "continuous", background: css(palette.row), borderColor: css(palette.hair) }}
            >
              <Label role="body" lines={3} color={palette.text2}>
                {t("assistant.pair_hint")}
              </Label>
              <View layout={{ marginTop: 14 }}>
                <GlassButton primary label={t("settings.pair_desktop")} onTap={prefs.openWorkspaceLibrary} />
              </View>
            </View>
          )}
        </View>
      ),
      message: ({ item }) => (
        <MessageRow message={item.data.message} undoable={item.data.undoable} editing={item.data.editing} onMenu={openMenu} />
      ),
      typing: ({ item }) =>
        item.data.on ? (
          <View layout={{ paddingHorizontal: 16, paddingVertical: 10 }}>
            <ThinkingDots color={css(palette.text3)} />
          </View>
        ) : (
          <View layout={{ height: 12 }} />
        ),
    }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [t, palette, libraryName, roomForColumns, store.libraryStats.totalItems, frame.titleInContent],
  );

  const last = rows[rows.length - 1];
  const anchor = assistantMessages.length > 0 && last !== undefined ? { type: last.type, key: last.key, alignment: 1 } : undefined;
  // useKeyboardInset excludes the bottom safe area.
  const composerBottom = Math.max(keyboard + insets.bottom, insets.bottom) + 8;

  const showHeader = !wide;
  const sheetBottom = Math.max(frame.scrollBottom, insets.bottom + 12);

  return (
    <View style={{background:css(palette.bg)}} layout={{ flex: 1, paddingTop: frame.scrollTop, flexDirection: wide ? "row" : "column" }}>
      {wide ? (
        <View layout={{ width: THREAD_COLUMN_WIDTH, flexShrink: 0, paddingBottom: keyboard > 0 ? keyboard + insets.bottom : frame.scrollBottom }}>
          {threadList()}
          <View layout={{ position: "absolute", top: 0, bottom: 0, right: 0, width: 1 }} style={{ background: css(palette.hair) }} />
        </View>
      ) : null}
      <View layout={{ flex: 1 }}>
      <StatusBanner />
      <View layout={{ flex: 1, width: columnWidth, alignSelf: "center" }}>
        {showHeader ? (
          <View layout={{paddingLeft:16,paddingRight:8,height:50,flexDirection:"row",alignItems:"center"}}>
            <Tap label={currentThread ? t("assistant.chats_current", { title: threadTitle(currentThread) }) : t("assistant.chats")} onTap={() => openManager()} layout={{height:44,flex:1,flexDirection:"row",alignItems:"center"}}>
              <View layout={{flexShrink:1}}>
                <Label role="body" weight={500} oneLine color={palette.text}>{currentThread ? threadTitle(currentThread) : t("assistant.chats")}</Label>
              </View>
              <View layout={{marginLeft:6}}><SvgIcon name="chevron-down" size={14} color={palette.text2}/></View>
            </Tap>
            <Tap label={t("assistant.new_chat_title")} onTap={startNewChat} layout={{height:44,paddingHorizontal:8,alignItems:"center",flexDirection:"row",gap:4}}>
              <SvgIcon name="plus" size={16} color={palette.accent}/>
              <Label role="meta" oneLine color={palette.accent} weight={600}>{t("assistant.new_chat_title")}</Label>
            </Tap>
            <Menu title={currentThread ? threadTitle(currentThread) : t("assistant.chat")} label={currentThread ? t("assistant.more_for_chat", { title: threadTitle(currentThread) }) : t("assistant.more_for_this_chat")} choices={[t("common.rename"),t("common.delete")]} destructive={t("common.delete")}
              onPick={(label) => {
                if (!currentThread) return;
                if (label === t("common.rename")) openManager(currentThread.id); else deleteThread(currentThread);
              }}
              layout={{width:44,height:44,alignItems:"center",justifyContent:"center"}}>
              <SvgIcon name="ellipsis" size={19} color={palette.text2}/>
            </Menu>
          </View>
        ) : null}
        <List
          dataSource={source}
          renderers={renderers}
          anchorItem={anchor}
          layout={{ flex: 1 }}
          estimatedItemSize={88}
          contentPadding={{ top: 4, bottom: 12 }}
        />
          <View layout={{ flexShrink: 0, paddingHorizontal: 16, paddingTop: 8, paddingBottom: composerBottom }}>
            {!ready || selectedIds.length ? <Label role="meta" color={palette.text2}>
              {!ready ? `${t("sync.offline")} · ${t("assistant.draft_saved")}` : t("count.selected", { count: formatCount(selectedIds.length) })}
            </Label> : null}
            {editingMessageId !== null ? (
              <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", paddingLeft: 10, height: 44 }}>
                <Label role="meta" weight={600} oneLine color={palette.accent}>{t("assistant.editing_message")}</Label>
                <Tap onTap={() => { setEditingMessageId(null); setDraft(""); }} layout={{ height: 44, paddingHorizontal: 12, justifyContent: "center" }}>
                  <Label role="meta" weight={600} oneLine color={palette.text3}>{t("common.cancel")}</Label>
                </Tap>
              </View>
            ) : null}
            <GlassSurface
              radius={26}
              interactive
              layout={{ flexDirection: "row", alignItems: "center", paddingLeft: 14, paddingRight: 6, paddingVertical: 5, minHeight: 52 }}
            >
              {keyboard > 0 && Platform.OS !== "ios" ? (
                <Tap
                  label={t("assistant.dismiss_keyboard")}
                  haptic="selection"
                  onTap={() => void dismissKeyboard()}
                  layout={{ width: 44, height: 44, marginRight: 4, justifyContent: "center", alignItems: "center", flexShrink: 0 }}
                  style={{ cornerRadius: 22, background: css(palette.ctl) }}
                >
                  <SvgIcon name="chevron-down" color={palette.text2} size={18} />
                </Tap>
              ) : null}
              <View layout={{ flex: 1, marginRight: 6 }}>
                <Field inset multiline value={draft} onChange={setDraft} placeholder={t("assistant.composer_placeholder")} minHeight={44}/>
              </View>
              <View layout={{ width: 44, height: 44, flexShrink: 0 }}>
                {assistantBusy && store.stopAssistantReply ? (
                  <Tap
                    label={t("common.cancel")}
                    haptic="light"
                    onTap={() => store.stopAssistantReply?.()}
                    layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
                    style={{ cornerRadius: 22, background: css(palette.danger) }}
                  >
                    <SvgIcon name="xmark" color={palette.onAccent} size={19} />
                  </Tap>
                ) : (
                  <Tap
                    label={t("assistant.send_message")}
                    disabled={!canSend}
                    onTap={() => send(draft)}
                    layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
                    style={{ cornerRadius: 22, background: css(canSend ? palette.accentFill : palette.ctlStrong), opacity: canSend ? 1 : 0.65 }}
                  >
                    <SvgIcon name="arrow-up" color={canSend ? palette.onAccent : palette.text3} size={21} />
                  </Tap>
                )}
              </View>
            </GlassSurface>
          </View>
      </View>
      </View>
      {wide ? null : (
        <ThreadSheet show={managerOpen} onClose={() => setManagerOpen(false)} bottom={sheetBottom} availableHeight={frame.height - frame.scrollTop - sheetBottom} contentHeight={threadSheetContentHeight(assistantThreads.length)}>
          {threadList(() => setManagerOpen(false))}
        </ThreadSheet>
      )}
      {sheet === null ? null : (
        <ActionSheet
          title={sheet.title}
          actions={sheet.actions}
          onClose={() => setSheet(null)}
          bottom={sheetBottom}
          maxHeight={Math.max(180, frame.height - frame.scrollTop - sheetBottom - 16)}
        />
      )}
      {undoToast}
      {toast}
    </View>
  );
}
