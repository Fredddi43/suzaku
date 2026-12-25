// The Assistant's conversation list: title, last-message preview and date, newest first, the
// current chat marked, a search field once there are many, inline rename, and swipe-to-delete.
// It is a bottom sheet on compact widths (`ThreadSheet`) and a permanent left column on wide ones.

import { useEffect, useMemo, useState, type ReactNode } from "react";
import {
  GestureRecognizerState,
  PanGestureRecognizer,
  ScrollView,
  ScrollViewContent,
  View,
  useKeyboardInset,
  useSafeAreaInsets,
} from "nitro-ui-renderer";
import { isLiquidGlassSupported } from "nitro-ui-glass";
import { useAccessibility } from "../accessibility.ts";
import { FrameOverlayPortal, useFrameInfo } from "../chrome/ChromeContext.tsx";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { Label, Tap, css, useTheme } from "../kit.tsx";
import { SvgIcon } from "../icons.tsx";
import { Field, SearchField } from "../inputs.tsx";
import { AnimatedPresence } from "../motion.tsx";
import { clockTime } from "../nativeBridge.ts";
import { useT } from "../../i18n/index.ts";
import type { AssistantThread } from "../store.tsx";
import { THREAD_SEARCH_MIN, filterThreads, sortThreads, threadDateLabel, threadPreview, threadTitle } from "../threads.ts";
import { Menu } from "./ToolSheet.tsx";

/** At or above this content width the list is a permanent column instead of a sheet. */
export const THREAD_COLUMN_MIN_WIDTH = 840;
export const THREAD_COLUMN_WIDTH = 300;

/** Height of the sheet that fits `count` chats (header, optional search, rows), before it is capped. */
export function threadSheetContentHeight(count: number): number {
  return 52 + (count >= THREAD_SEARCH_MIN ? 56 : 0) + Math.max(1, count) * 70 + 16;
}

export interface ThreadListProps {
  readonly threads: readonly AssistantThread[];
  readonly activeId: string;
  readonly onOpen: (id: string) => void;
  readonly onNew: () => void;
  readonly onRename: (id: string, title: string) => void;
  readonly onDelete: (thread: AssistantThread) => void;
  /** Shows a Done button (sheet mode). */
  readonly onClose?: () => void;
  /** Starts with this chat's title in edit mode (the header's "Rename chat"). */
  readonly initialRenamingId?: string | null;
}

export function ThreadList({ threads, activeId, onOpen, onNew, onRename, onDelete, onClose, initialRenamingId = null }: ThreadListProps) {
  const t = useT();
  const { palette } = useTheme();
  const { reduceTransparency } = useAccessibility();
  const inGlassSheet = onClose !== undefined && isLiquidGlassSupported && !reduceTransparency;
  const [query, setQuery] = useState("");
  const [renamingId, setRenamingId] = useState<string | null>(initialRenamingId);
  const [revealedId, setRevealedId] = useState<string | null>(null);
  const sorted = useMemo(() => sortThreads(threads), [threads]);
  const shown = useMemo(() => filterThreads(sorted, query), [sorted, query]);
  const searching = query.trim() !== "";
  const blank = threads.every((thread) => thread.messages.length === 0);
  const now = Date.now();
  return (
    <View layout={{ flex: 1 }}>
      <View layout={{ height: 52, paddingLeft: 16, paddingRight: 8, flexDirection: "row", alignItems: "center" }}>
        <View layout={{ flex: 1 }}>
          <Label role="title" weight={600} oneLine color={palette.text}>{t("assistant.chats")}</Label>
        </View>
        <Tap label={t("assistant.new_chat")} haptic="selection" onTap={onNew} layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}>
          <SvgIcon name="compose" size={21} color={palette.accent} />
        </Tap>
        {onClose === undefined ? null : (
          <Tap label={t("assistant.close_chats")} haptic="selection" onTap={onClose} layout={{ minWidth: 56, height: 44, paddingHorizontal: 8, justifyContent: "center", alignItems: "center" }}>
            <Label role="body" weight={600} oneLine color={palette.accent}>{t("common.done")}</Label>
          </Tap>
        )}
      </View>
      {threads.length >= THREAD_SEARCH_MIN ? (
        <View layout={{ paddingHorizontal: 16, paddingBottom: 8 }}>
          <SearchField embedded={inGlassSheet} value={query} onChange={setQuery} placeholder={t("assistant.search_chats")} />
        </View>
      ) : null}
      {shown.length === 0 ? (
        <View layout={{ flex: 1, paddingHorizontal: 32, justifyContent: "center", alignItems: "center" }}>
          <SvgIcon name={searching ? "search" : "compose"} size={26} color={palette.text3} />
          <Label role="body" weight={600} align="center" color={palette.text2} marginTop={10}>
            {searching ? t("assistant.no_chats_match") : t("assistant.no_chats_yet")}
          </Label>
          <Label role="meta" lines={3} align="center" color={palette.text3} marginTop={4}>
            {searching ? t("assistant.no_chats_mention", { query: query.trim() }) : t("assistant.chats_empty_hint")}
          </Label>
        </View>
      ) : (
        <ScrollView layout={{ flex: 1 }}>
          <ScrollViewContent layout={{ paddingHorizontal: 8, paddingBottom: 12 }}>
            {blank && !searching ? (
              <View layout={{ paddingHorizontal: 12, paddingVertical: 6 }}>
                <Label role="meta" lines={2} color={palette.text3}>{t("assistant.chats_empty_hint")}</Label>
              </View>
            ) : null}
            {shown.map((thread) => (
              <ThreadRow
                key={thread.id}
                thread={thread}
                active={thread.id === activeId}
                now={now}
                renaming={renamingId === thread.id}
                revealed={revealedId === thread.id}
                onReveal={(open) => setRevealedId(open ? thread.id : null)}
                onOpen={() => {
                  if (revealedId !== null) { setRevealedId(null); return; }
                  onOpen(thread.id);
                }}
                onStartRename={() => { setRevealedId(null); setRenamingId(thread.id); }}
                onFinishRename={(title) => {
                  setRenamingId(null);
                  if (title !== null && title.trim() !== "" && title.trim() !== threadTitle(thread)) onRename(thread.id, title.trim());
                }}
                onDelete={() => { setRevealedId(null); onDelete(thread); }}
              />
            ))}
          </ScrollViewContent>
        </ScrollView>
      )}
    </View>
  );
}

interface ThreadRowProps {
  readonly thread: AssistantThread;
  readonly active: boolean;
  readonly now: number;
  readonly renaming: boolean;
  readonly revealed: boolean;
  readonly onReveal: (open: boolean) => void;
  readonly onOpen: () => void;
  readonly onStartRename: () => void;
  readonly onFinishRename: (title: string | null) => void;
  readonly onDelete: () => void;
}

function ThreadRow({ thread, active, now, renaming, revealed, onReveal, onOpen, onStartRename, onFinishRename, onDelete }: ThreadRowProps) {
  const t = useT();
  const { palette } = useTheme();
  const swipe = useMemo(() => {
    const pan = new PanGestureRecognizer();
    pan.maximumNumberOfTouches = 1;
    pan.gestureRecognizerShouldBegin = (recognizer, view) => {
      const v = recognizer.velocity(view);
      return Math.abs(v.x) > Math.abs(v.y) * 1.5;
    };
    pan.onPan = (recognizer, view) => {
      if (recognizer.state !== GestureRecognizerState.Ended) return;
      const x = recognizer.translation(view).x;
      if (x < -36) onReveal(true);
      else if (x > 24) onReveal(false);
    };
    return [pan];
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  if (renaming) return <RenameRow initial={threadTitle(thread)} onFinish={onFinishRename} />;

  const title = threadTitle(thread);
  const preview = threadPreview(thread, 80);
  const date = threadDateLabel(thread.updatedAt, now, clockTime);
  return (
    <View gestureRecognizers={swipe} layout={{ minHeight: 68, flexDirection: "row", alignItems: "center" }} style={{ cornerRadius: 14, background: active ? css(palette.accentSoft) : "transparent" }}>
      <Tap
        label={active ? t("assistant.current_chat_row", { title, preview }) : `${title}. ${preview}`}
        onTap={onOpen}
        layout={{ flex: 1, minHeight: 68, paddingLeft: 12, paddingVertical: 10, flexDirection: "row", alignItems: "center" }}
      >
        <View layout={{ width: 22, marginRight: 8, alignItems: "center", flexShrink: 0 }}>
          {active ? <SvgIcon name="check" size={16} color={palette.accent} /> : null}
        </View>
        <View layout={{ flex: 1 }}>
          <View layout={{ flexDirection: "row", alignItems: "center" }}>
            <View layout={{ flex: 1, marginRight: 8 }}>
              <Label role="body" weight={active ? 600 : 500} oneLine color={active ? palette.accent : palette.text}>{title}</Label>
            </View>
            {date === "" ? null : <Label role="meta" oneLine color={palette.text3}>{date}</Label>}
          </View>
          <Label role="meta" oneLine color={palette.text2} marginTop={2}>{threadPreview(thread)}</Label>
        </View>
      </Tap>
      {revealed ? (
        <Tap
          label={t("assistant.delete_chat_named", { title })}
          haptic="warning"
          onTap={onDelete}
          layout={{ height: 44, minWidth: 72, marginRight: 6, paddingHorizontal: 14, justifyContent: "center", alignItems: "center" }}
          style={{ cornerRadius: 22, background: css(palette.danger) }}
        >
          <Label role="body" weight={600} oneLine color={palette.onAccent}>{t("common.delete")}</Label>
        </Tap>
      ) : (
        <Menu
          title={title}
          label={t("assistant.more_for_chat", { title })}
          choices={[t("common.rename"), t("common.delete")]}
          destructive={t("common.delete")}
          onPick={(label) => { if (label === t("common.rename")) onStartRename(); else onDelete(); }}
          layout={{ width: 44, height: 44, marginRight: 2, alignItems: "center", justifyContent: "center" }}
        >
          <SvgIcon name="ellipsis" size={19} color={palette.text3} />
        </Menu>
      )}
    </View>
  );
}

function RenameRow({ initial, onFinish }: { readonly initial: string; readonly onFinish: (title: string | null) => void }) {
  const t = useT();
  const { palette } = useTheme();
  const [draft, setDraft] = useState(initial);
  return (
    <View layout={{ paddingHorizontal: 12, paddingVertical: 8 }}>
      <Field value={draft} onChange={setDraft} placeholder={t("assistant.chat_name")} onSubmit={() => onFinish(draft)} />
      <View layout={{ flexDirection: "row", justifyContent: "flex-end", paddingTop: 6 }}>
        <Tap label={t("assistant.cancel_rename")} onTap={() => onFinish(null)} layout={{ height: 40, paddingHorizontal: 14, justifyContent: "center" }}>
          <Label role="body" oneLine color={palette.text2}>{t("common.cancel")}</Label>
        </Tap>
        <Tap label={t("assistant.save_name")} haptic="selection" onTap={() => onFinish(draft)} layout={{ height: 40, paddingHorizontal: 14, justifyContent: "center" }}>
          <Label role="body" weight={600} oneLine color={palette.accent}>{t("common.save")}</Label>
        </Tap>
      </View>
    </View>
  );
}

/** Bottom sheet over the Assistant (compact widths). Close on scrim tap or Done. */
export function ThreadSheet({ show, onClose, bottom, availableHeight, contentHeight, children }: {
  readonly show: boolean;
  readonly onClose: () => void;
  /** Distance from the bottom of the Assistant pane: clears the tab dock, or sits above the keyboard. */
  readonly bottom: number;
  /** Height between the top chrome and `bottom`. */
  readonly availableHeight: number;
  /** What the list needs; the sheet is no taller than this. */
  readonly contentHeight: number;
  readonly children: ReactNode;
}) {
  const t = useT();
  const frame = useFrameInfo();
  const keyboard = useKeyboardInset();
  const insets = useSafeAreaInsets();
  const [mounted, setMounted] = useState(show);
  useEffect(() => {
    if (show) {
      setMounted(true);
      return;
    }
    const timer = setTimeout(() => setMounted(false), 185);
    return () => clearTimeout(timer);
  }, [show]);
  const lift = keyboard > 0 ? keyboard + insets.bottom + 8 : bottom;
  const maxHeight = Math.max(120, availableHeight - Math.max(0, lift - bottom) - 8);
  const height = Math.min(maxHeight, Math.max(Math.min(220, maxHeight), Math.min(600, contentHeight)));
  return (
    <FrameOverlayPortal active={show || mounted}>
      <AnimatedPresence show={show} from="fade" preset="snap" exitMs={150} modal layout={{ position: "absolute", left: 0, right: 0, top: 0, bottom: 0 }}>
        <Tap label={t("assistant.dismiss_chats")} onTap={onClose} layout={{ position: "absolute", left: 0, right: 0, top: 0, bottom: 0 }} style={{ background: "rgba(0, 0, 0, 0.28)" }}>
          <View />
        </Tap>
        <AnimatedPresence
          show={show}
          from="sheet"
          preset="sheet"
          travel={height}
          exitMs={165}
          layout={{ position: "absolute", left: frame.contentX + 16, width: Math.max(200, frame.contentW - 32), bottom: lift, alignItems: "center" }}
        >
          <GlassSurface
            variant="sheet"
            radius={26}
            layout={{ width: "100%", maxWidth: 520, height, overflow: "hidden" }}
          >
            {children}
          </GlassSurface>
        </AnimatedPresence>
      </AnimatedPresence>
    </FrameOverlayPortal>
  );
}
