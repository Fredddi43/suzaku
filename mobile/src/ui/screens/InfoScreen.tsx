import { tr, useT } from "../../i18n/index.ts";
import { resetThumbnailAvailability } from "../api.ts";
import { readOnlyMessage, watchReadOnly } from "../readOnly.ts";
import { RatingScrubber } from "./RatingScrubber.tsx";
import { Row } from "./ToolSheet.tsx";
import { ImageTools } from "./ImageTools.tsx";
import type { InspectorBodyProps, WorkspaceIntent } from "../studioContracts.ts";
import { drafts, editMembership, guardInspector, inspectorPatch, inspectorSwatches, registerInspector, similarItems, sourceLink, tagIntent, type InspectorDraft } from "../viewer/inspector.ts";
import { timecode } from "../videoSession.ts";
import {
  appendTimestampToDraft,
  extractTimestamps,
  formatJumpTimestamp,
  getActiveVideoController,
  subscribeActiveVideoController,
} from "../videoPowerTools.ts";
import { localSimilarity } from "../similarity.ts";
import { compileSearch } from "../search.ts";
import { useTextSize } from "../accessibility.ts";
import { useLayoutEffect, useEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { ScrollView, ScrollViewContent, View, useKeyboardInset, useSafeAreaInsets } from "nitro-ui-renderer";
import { Platform } from "nitro-ui-core";
import { Linking } from "nitro-links";
import { useNavigation, useRoute, type StackNavigationProp } from "nitro-ui-navigation";
import {
  FAVOURITE_TAG,
  buildGpsMapsUrl,
  formatBytes,
  formatGpsCoordinates,
  formatGpsCopyText,
  type CameraExifInfo,
  type PhoenixItem,
} from "../protocol.ts";
import { anchorFromComment, commentBadgeText, parseCommentTimestamp, type CommentAnchor, type ItemComment } from "../comments.ts";
import { colorFamilyFor, isFavourite, tagCounts, withTag, type InfoDraft, type InfoTouched } from "../logic.ts";
import { choose, copyText, dismissKeyboard, triggerHaptic } from "../nativeBridge.ts";
import { useFrameUndo } from "../chrome/ChromeContext.tsx";
import { useSheetDragGestures, useSheetSurfaceTransparent } from "../chrome/ContentSheet.tsx";
import { usePanelScrollEdge, usePanelScrollViewEdge } from "../chrome/PanelScrollEdge.tsx";
import { Field } from "../inputs.tsx";
import { SvgIcon } from "../icons.tsx";
import {
  EmptyState, HScroll, Label, Tap, Thumb, css, formatDate, useJump, useTheme, useToast, useViewportWidth, withAlpha,
} from "../kit.tsx";
import type { RootRoutes } from "../routes.ts";
import { usePhoenix } from "../store.tsx";

type Touched = { [K in keyof InfoTouched]: boolean };
const draftOf = (item: PhoenixItem): InspectorDraft => ({ name: item.name, note: item.annotation, url: item.url });

const centered = { justifyContent: "center", alignItems: "center" } as const;

function Hairline() {
  const { palette } = useTheme();
  // Transform a full layout point so Yoga can't round the separator down to zero.
  return <View layout={{ height: 1 }} style={{ scaleY: 1 / 3, background: css(palette.hair) }} />;
}

function Section({ title, add, adding, children }: {
  title: string;
  add?: () => void;
  adding?: boolean;
  children: ReactNode;
}) {
  const t = useT();
  const { palette } = useTheme();
  return (
    <View>
      <Hairline />
      <View layout={{ flexDirection: "row", alignItems: "center", minHeight: add ? 44 : 34, paddingTop: add ? 0 : 6 }}>
        <View layout={{ flex: 1 }}>
          <Label role="meta" weight={600} oneLine color={palette.text2}>{title}</Label>
        </View>
        {add ? (
          <Tap onTap={add} label={t(adding ? "info.cancel_adding_to_section" : "info.add_to_section", { section: title })}
            layout={{ minWidth: 44, height: 44, flexDirection: "row", alignItems: "center", justifyContent: "flex-end", gap: 4 }}>
            {!adding ? <SvgIcon name="plus" size={14} color={palette.accent} /> : null}
            <Label role="body" weight={500} oneLine color={palette.accent}>{adding ? t("common.cancel") : t("common.add")}</Label>
          </Tap>
        ) : null}
      </View>
      <View layout={{ paddingBottom: 10 }}>{children}</View>
    </View>
  );
}

function TagChip({ label, tint, icon, tone, onTap, onRemove }: { readonly label: string; readonly tint?: string; readonly icon?: Parameters<typeof SvgIcon>[0]["name"]; readonly tone: "neutral" | "suggest"; readonly onTap: () => void; readonly onRemove?: () => void }) {
  const t = useT();
  const { palette } = useTheme();
  const fg = tone === "suggest" ? palette.accent : palette.text;
  return (
    <View
      layout={{ flexDirection: "row", alignItems: "center", maxWidth:"100%", height: 44, marginRight: 6 }}
      style={{
        cornerRadius: 16,
      }}
    >
      <View layout={{position:"absolute",left:0,right:0,top:6,bottom:6}} style={{cornerRadius:12,background:tint && /^#[a-f0-9]{6}$/i.test(tint)? "rgba("+[1,3,5].map(i=>parseInt(tint.slice(i,i+2),16)).join(",")+",0.21)":css(palette.ctl)}}/>
      <Tap onTap={onTap} layout={{ flexShrink: 1, minWidth: 0, height: 44, paddingLeft: 11, paddingRight: onRemove === undefined ? 11 : 2, flexDirection: "row", alignItems: "center", gap: 6 }}>
        {icon === undefined ? null : <SvgIcon name={icon} color={palette.text2} size={14} />}
        <View layout={{ flexShrink: 1, minWidth: 0 }}>
          <Label role="meta" weight={tone === "suggest" ? 600 : 500} oneLine color={fg}>
            {label}
          </Label>
        </View>
      </Tap>
      {onRemove === undefined ? null : (
        <Tap label={t("info.remove_named",{name:label})} onTap={onRemove} layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}>
          <SvgIcon name="xmark" color={palette.text3} size={13} />
        </Tap>
      )}
    </View>
  );
}

function Spec({ label, value }: { label: string; value: string }) {
  const { palette } = useTheme();
  return (
    <View layout={{ flexDirection: "row", alignItems: "center", minHeight: 32, gap: 12 }}>
      <Label role="meta" oneLine color={palette.text2}>{label}</Label>
      <View layout={{ flex: 1 }}>
        <Label role="meta" weight={500} align="end" color={palette.text}>{value || "—"}</Label>
      </View>
    </View>
  );
}

export interface InfoScreenProps {
  /** Provided when rendered inside ContentSheet (already bounded to AppFrame's content rect). */
  readonly itemId?: string;
  readonly sheetWidth?: number;
  readonly onClose?: () => void;
  readonly onNavigate?: (intent: WorkspaceIntent) => void;
}

/** Compatibility entry for the stack route and route-keyed phone sheet. */
export function InfoScreen({ itemId: propItemId, sheetWidth, onClose, onNavigate }: InfoScreenProps = {}) {
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const route = useRoute();
  const itemId = propItemId ?? (route.params as RootRoutes["Info"]).itemId;
  const viewportWidth = useViewportWidth();
  const insets = useSafeAreaInsets();
  return <InspectorBody itemId={itemId} width={sheetWidth ?? Math.min(600,viewportWidth-insets.left-insets.right)}
    onClose={onClose ?? (()=>navigation.goBack())} onNavigate={onNavigate}/>;
}

export function InspectorBody(props: InspectorBodyProps) {
  const store = usePhoenix();
  const key = JSON.stringify([store.demoMode,store.serverUrl,store.libraryStats.name,props.itemId]);
  return <InspectorForm key={key} {...props} draftKey={key}/>;
}

function InspectorForm({itemId,width,docked,onClose:close,onDismiss,onNavigate,draftKey}: InspectorBodyProps & {draftKey:string}) {
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const store = usePhoenix();
  const t = useT();
  const { palette } = useTheme();
  const keyboard = useKeyboardInset();
  const insets = useSafeAreaInsets();
  const headerWidth = width, contentWidth = width;
  const swatchFont = useTextSize(13, true);
  const route = useRoute();
  const inSheet = docked || route.name !== "Info";
  const glassDocked = useSheetSurfaceTransparent(inSheet);
  const headerDrag = useSheetDragGestures();
  const rawJump = useJump();
  const canRank = store.connectionStatus === "connected" && !!store.libraryStats.similarVersion;
  const navigate = (intent: WorkspaceIntent, fallback: ()=>void) => void guardInspector(() => {
    close();
    if (onNavigate) onNavigate(intent); else fallback();
  });
  const jump = {
    folder:(folderId:string,name:string) => navigate({kind:"openFolder",folderId,name},()=>rawJump.folder(folderId,name)),
    search:(query:string,digest?:string) => void guardInspector(()=>{
      close();
      rawJump.search(query, { omit: itemId, digest });
    }),
    tag:(tag:string) => navigate(tagIntent(tag),()=>rawJump.tag(tag)),
    libraryColor:(family:ReturnType<typeof colorFamilyFor>) => navigate({kind:"openCollection",
      query:{base:{kind:"all"},colorFamily:family,sort:{key:"created",direction:"desc"}}},()=>rawJump.libraryColor(family)),
  };
  const { toast, show } = useToast({ solid: glassDocked, dark: false });
  // This sheet covers the app-wide notice.
  useEffect(() => watchReadOnly(show), [show]);
  const undo = useFrameUndo();
  const item = store.getItem(itemId);
  const activeVideo = useSyncExternalStore(
    subscribeActiveVideoController,
    () => (item?.kind === "video" ? getActiveVideoController(itemId) : null),
  );
  const jumpToVideoTimestamp = (ms: number) => {
    if (!activeVideo) return;
    if (!activeVideo.seekToMs(ms)) return;
    void triggerHaptic("selection");
    if (!docked) {
      void guardInspector(() => {
        void dismissKeyboard();
        close();
      });
    }
  };
  const insertTimestampIntoNote = () => {
    if (!activeVideo) return;
    void triggerHaptic("selection");
    edit("note", appendTimestampToDraft(draft.note, activeVideo.getPositionMs()));
  };
  const applyCurrentCommentTimestamp = () => {
    if (!activeVideo) return;
    void triggerHaptic("selection");
    setCommentTimeDraft(formatJumpTimestamp(activeVideo.getPositionMs()));
  };
  const insertTimestampIntoComment = () => {
    if (!activeVideo) return;
    void triggerHaptic("selection");
    setCommentDraft((prev) => appendTimestampToDraft(prev, activeVideo.getPositionMs()));
  };

  const [draft, setDraft] = useState<InspectorDraft>(() => drafts.get(draftKey)?.draft ?? (item === undefined ? { name: "", note: "", url: "" } : draftOf(item)));
  const [touched, setTouched] = useState<Touched>(() => drafts.get(draftKey)?.touched ?? { name: false, note: false, url: false });
  const [tagDraft, setTagDraft] = useState("");
  const [addingTag, setAddingTag] = useState(false);
  const [folderQuery, setFolderQuery] = useState("");
  const [addingFolder, setAddingFolder] = useState(false);
  const [confirmTrash, setConfirmTrash] = useState(false);
  const [trashed, setTrashed] = useState(false);
  const [comments, setComments] = useState<readonly ItemComment[]>([]);
  const [commentsLoaded, setCommentsLoaded] = useState(false);
  const [loadedExif, setLoadedExif] = useState<CameraExifInfo | null>(null);
  const [loadedOcrText, setLoadedOcrText] = useState<string | null>(null);
  const [addingComment, setAddingComment] = useState(false);
  const [commentDraft, setCommentDraft] = useState("");
  const [commentTimeDraft, setCommentTimeDraft] = useState("");
  const [reviseCommentId, setReviseCommentId] = useState<string | null>(null);
  const [reviseCommentText, setReviseCommentText] = useState("");
  const [confirmDeleteCommentId, setConfirmDeleteCommentId] = useState<string | null>(null);
  const [commentBusy, setCommentBusy] = useState(false);
  const [resetThumbBusy, setResetThumbBusy] = useState(false);
  const loadedItemIdRef = useRef<string | null>(null);
  const { loadComments, loadItemExif, loadItemOcrText, commentsRevision } = store;

  useEffect(() => {
    let active = true;
    const switchedItem = loadedItemIdRef.current !== itemId;
    loadedItemIdRef.current = itemId;
    if (switchedItem) {
      setCommentsLoaded(false);
      setReviseCommentId(null);
      setConfirmDeleteCommentId(null);
      setAddingComment(false);
    }
    void loadComments(itemId).then((list) => {
      if (!active) return;
      setComments(list);
      setCommentsLoaded(true);
    }).catch(() => {
      if (active) setCommentsLoaded(true);
    });
    return () => { active = false; };
  }, [itemId, loadComments, commentsRevision]);

  useEffect(() => {
    let active = true;
    setLoadedExif(null);
    setLoadedOcrText(null);
    void loadItemExif(itemId).then((exif) => {
      if (active) setLoadedExif(exif);
      return loadItemOcrText?.(itemId);
    }).then((ocr) => {
      if (active && ocr) setLoadedOcrText(ocr);
    }).catch(() => {});
    return () => { active = false; };
  }, [itemId, loadItemExif, loadItemOcrText]);

  const submitNewComment = async () => {
    const text = commentDraft.trim();
    if (!text || commentBusy) return;
    let anchor: CommentAnchor = { kind: "item" };
    if (commentTimeDraft.trim()) {
      const secs = parseCommentTimestamp(commentTimeDraft);
      if (secs === null) {
        void triggerHaptic("warning");
        show(tr("info.invalid_timestamp"));
        return;
      }
      anchor = { kind: "time", duration: secs };
    }
    setCommentBusy(true);
    try {
      const created = await store.addComment(itemId, text, anchor);
      if (created) {
        setComments((prev) => (prev.some((c) => c.id === created.id) ? prev : [...prev, created]));
        setCommentDraft("");
        setCommentTimeDraft("");
        setAddingComment(false);
      }
    } catch (error) {
      show(error instanceof Error ? error.message : tr("info.could_not_add_comment"));
    } finally {
      setCommentBusy(false);
    }
  };

  const submitEditComment = async (commentId: string) => {
    const text = reviseCommentText.trim();
    if (!text || commentBusy) return;
    setCommentBusy(true);
    try {
      const updated = await store.updateComment(itemId, commentId, { annotation: text });
      if (updated) {
        setComments((prev) => prev.map((c) => (c.id === commentId ? updated : c)));
        setReviseCommentId(null);
      }
    } catch (error) {
      show(error instanceof Error ? error.message : tr("info.could_not_update_comment"));
    } finally {
      setCommentBusy(false);
    }
  };

  const deleteComment = async (comment: ItemComment) => {
    if (commentBusy) return;
    if (confirmDeleteCommentId !== comment.id) {
      setConfirmDeleteCommentId(comment.id);
      void triggerHaptic("warning");
      return;
    }
    setConfirmDeleteCommentId(null);
    setCommentBusy(true);
    try {
      await store.removeComment(itemId, comment.id);
      setComments((prev) => prev.filter((c) => c.id !== comment.id));
      if (reviseCommentId === comment.id) setReviseCommentId(null);
      void triggerHaptic("success");
      const restoredAnchor = anchorFromComment(comment);
      undo.show(tr("info.comment_deleted"), () => {
        void store.addComment(itemId, comment.annotation, restoredAnchor).then((restored) => {
          if (restored) {
            setComments((prev) => (prev.some((c) => c.id === restored.id) ? prev : [...prev, restored]));
          }
        }).catch(() => {
          show(tr("info.could_not_restore_comment"));
        });
      });
    } catch (error) {
      show(error instanceof Error ? error.message : tr("info.could_not_delete_comment"));
    } finally {
      setCommentBusy(false);
    }
  };

  const resetThumbState = resetThumbnailAvailability({
    demoMode: store.demoMode,
    online: store.connectionStatus === "connected",
    readOnlyMode: store.readOnlyMode,
    trashed: item?.trashed,
  });

  const runResetThumbnail = async () => {
    if (!item || resetThumbBusy || store.demoMode || item.trashed) return;
    if (store.connectionStatus !== "connected") {
      show(tr("error.connect_to_reset_thumbnail"));
      return;
    }
    if (store.readOnlyMode) {
      show(readOnlyMessage());
      return;
    }
    setResetThumbBusy(true);
    try {
      await store.resetItemThumbnail?.(item.id);
      void triggerHaptic("success");
      show(tr(item.kind === "video" ? "viewerui.cover_restored" : "viewerui.thumbnail_reset"));
    } catch (err) {
      void triggerHaptic("error");
      show(err instanceof Error ? err.message : tr("viewerui.could_not_reset_thumbnail"));
    } finally {
      setResetThumbBusy(false);
    }
  };

  const edit = (field: keyof InfoDraft, value: string) => {
    setDraft((d) => ({ ...d, [field]: value }));
    setTouched((t) => ({ ...t, [field]: true }));
  };
  const patch = item && inspectorPatch(draft, touched, item);
  const dirty = patch !== undefined && Object.keys(patch).length > 0;
  const draftTags = patch?.tags ?? item?.tags;
  const draftFolders = patch?.folders ?? item?.folders;

  useEffect(() => {
    if (item === undefined) return;
    setDraft((d) => ({
      ...d,
      name: touched.name ? d.name : item.name,
      note: touched.note ? d.note : item.annotation,
      url: touched.url ? d.url : item.url,
    }));
  }, [item?.name, item?.annotation, item?.url]); // eslint-disable-line react-hooks/exhaustive-deps

  const prompting = useRef(false);
  const save = () => {
    const current = store.getItem(itemId);
    if (!current) return false;
    try {
      const patch = inspectorPatch(draft, touched, current);
      if (Object.keys(patch).length && !store.updateItem(itemId,patch)) return false;
    } catch {
      show(tr("info.could_not_save_draft"));
      return false;
    }
    drafts.delete(draftKey);
    setTouched({name:false,note:false,url:false});
    setDraft(draftOf(store.getItem(itemId) ?? current));
    void dismissKeyboard();
    void triggerHaptic("success");
    show(tr("info.saved"));
    return true;
  };
  useLayoutEffect(() => {
    if (!item) return;
    if (!dirty) { drafts.delete(draftKey); return; }
    drafts.set(draftKey,{draft,touched});
    return registerInspector(async () => {
      if (prompting.current) return false;
      prompting.current = true;
      try {
        const saveLabel = tr("common.save"), discardLabel = tr("common.discard");
        const decision = await choose(tr("info.save_changes_title"),[saveLabel,discardLabel],discardLabel,item?.name,tr("info.stay"));
        if (drafts.get(draftKey)?.draft !== draft) return false;
        if (decision === saveLabel) return save();
        if (decision !== discardLabel) return false;
        drafts.delete(draftKey);
        if (item) setDraft(draftOf(item));
        setTouched({name:false,note:false,url:false});
        return true;
      } finally { prompting.current = false; }
    });
  },[dirty,draft,touched,draftKey,item]);

  const [results,setResults] = useState<{local:boolean;rows:PhoenixItem[]}>();
  useEffect(() => {
    const controller = new AbortController();
    const current = () => !controller.signal.aborted;
    setResults(undefined);
    void (async () => {
      const ranked = canRank ? await store.searchSimilar(itemId,controller,24).catch(()=>undefined) : undefined;
      if (!current()) return;
      const fallback = localSimilarity(item,{omit:itemId});
      const rows = ranked ?? (fallback ? await store.searchIndex({
        ...compileSearch("",store.folders,Date.now(),fallback.filters).options,colorFamily:fallback.colorFamily,
      },32,current).catch(()=>[]) : []);
      if (current()) setResults({local:!ranked,rows:similarItems(itemId,rows)});
    })();
    return () => controller.abort();
  },[itemId,canRank,item?.width,item?.height,item?.palettes[0]?.color.join(",")]);

  const folderMatches = useMemo(() => {
    const words = folderQuery.toLowerCase().split(/\s+/).filter((word) => word !== "");
    if (!draftFolders || words.length === 0) return [];
    return store.folders
      .filter((folder) => !draftFolders.includes(folder.id) && words.every((word) => folder.name.toLowerCase().includes(word)))
      .slice(0, 6);
  }, [folderQuery, store.folders, draftFolders]);

  const tagSuggestions = useMemo(() => {
    if (!draftTags || !addingTag) return [];
    const existing = new Set(draftTags.map((t) => t.toLowerCase()));
    const q = tagDraft.trim().toLowerCase();
    return tagCounts(store.items, store.libraryStats.tagParents)
      .filter((entry) => !existing.has(entry.tag.toLowerCase()) && (q === "" || entry.tag.toLowerCase().includes(q)))
      .slice(0, 6);
  }, [draftTags, addingTag, tagDraft, store.items, store.libraryStats.tagParents]);

  const panelEdge = usePanelScrollEdge();
  const scrollEdge = usePanelScrollViewEdge([
    itemId,
    Boolean(item),
    comments.length,
    addingTag,
    addingFolder,
    addingComment,
    reviseCommentId,
    results?.rows.length ?? 0,
    keyboard,
    width,
    draftTags?.length ?? 0,
    draftFolders?.length ?? 0,
  ]);
  const missingItem = !item || !draftTags || !draftFolders;
  useEffect(() => {
    if (!missingItem || !panelEdge) return;
    panelEdge.reportAtBottom(true);
    return () => {
      panelEdge.reportAtBottom(false);
    };
  }, [missingItem, panelEdge]);

  if (!item || !draftTags || !draftFolders) {
    return (
      <View layout={{ flex: 1 }} style={{ background: glassDocked ? "transparent" : css(palette.panel) }}>
        <Tap label={t("common.close")} onTap={close} layout={{height:44,alignItems:"center",justifyContent:"center"}}>
          <Label role="body" color={palette.accent}>{t("common.close")}</Label>
        </Tap>
        <EmptyState title={trashed ? t("info.moved_to_trash") : t("info.item_unavailable")} detail={trashed ? t("info.restore_from_trash_hint") : t("info.item_no_longer_in_library")} />
      </View>
    );
  }

  const closeInspector = () => void guardInspector(() => { void dismissKeyboard(); (onDismiss ?? close)(); });
  const addTag = (value?: string) => {
    const next = (value ?? tagDraft).trim();
    if (next === "") return;
    const { tags } = withTag({ ...item, tags: draftTags }, next);
    setDraft(d => editMembership(d, item, { tags }));
    void triggerHaptic("selection");
    setTagDraft("");
    setAddingTag(false);
    void dismissKeyboard();
  };
  const removeTag = (tag: string) => {
    void triggerHaptic("selection");
    setDraft(d => editMembership(d, item, { tags: draftTags.filter(existing => existing !== tag) }));
  };
  const removeFolder = (folderId: string) => {
    void triggerHaptic("selection");
    setDraft(d => editMembership(d, item, { folders: draftFolders.filter(existing => existing !== folderId) }));
  };
  // Close the other picker when focus changes to keep the active field above the keyboard.
  const toggleAddingTag = () => {
    setAddingFolder(false);
    setAddingTag((open) => !open);
  };
  const toggleAddingFolder = () => {
    setAddingTag(false);
    setAddingFolder((open) => !open);
  };
  const focusDetails = () => {
    setAddingTag(false);
    setAddingFolder(false);
  };
  const addFolder = (folderId: string) => {
    void triggerHaptic("selection");
    setDraft(d => editMembership(d, item, { folders: [...draftFolders, folderId] }));
    setFolderQuery("");
    setAddingFolder(false);
    void dismissKeyboard();
  };
  const trash = () => {
    if (!confirmTrash) {
      setConfirmTrash(true);
      void triggerHaptic("warning");
      return;
    }
    const trashedId = item.id;
    try {
      if (!store.trashItems([trashedId])) return;
    } catch {
      show(tr("info.could_not_move_to_trash"));
      return;
    }
    drafts.delete(draftKey);
    setTrashed(true);
    void triggerHaptic("success");
    undo.show(tr("info.moved_to_trash"), () => store.restoreItems([trashedId]));
    if (inSheet) {
      close();
      if (route.name === "Viewer" && navigation.canGoBack()) navigation.goBack();
    } else if (navigation.canGoBack()) {
      const { routes } = navigation.getState();
      navigation.pop(routes[routes.length - 2]?.name === "Viewer" ? 2 : 1);
    }
  };

  const favourite = isFavourite(item);
  const tags = draftTags.filter((tag) => tag !== FAVOURITE_TAG);
  const remaining = new Set(tags);
  const groups = (store.libraryStats.tagGroups ?? []).map(group => ({
    ...group, tags: [...remaining].filter(tag =>
      group.tags.some(name => name.toLowerCase() === tag.toLowerCase()) && remaining.delete(tag)),
  })).filter(group => group.tags.length > 0);
  const source = sourceLink(draft.url);
  const swatches = inspectorSwatches(item);
  const itemFolders = draftFolders
    .map((folderId) => ({ id: folderId, name: store.folders.find((entry) => entry.id === folderId)?.name ?? "" }))
    .filter((entry) => entry.name !== "");
  const ext = item.ext === "" ? t("info.no_extension") : item.ext.toUpperCase();
  const dims = item.width > 0 && item.height > 0 ? `${item.width} × ${item.height}` : "";
  const kind = item.kind === "animated_image" ? t("info.kind_animated") : item.kind === "video" ? t("info.kind_video") : item.kind === "image" ? t("info.kind_image") : t("info.kind_file");
  const scrollBottom = keyboard > 0 ? 48 : 24 + insets.bottom;
  // Stable editor keys keep the focused native input mounted when the keyboard opens.
  const editingDetails = keyboard > 0 && !addingTag && !addingFolder;
  const hideSummary = keyboard > 0;
  const hideTags = editingDetails || (keyboard > 0 && addingFolder);
  const hideFolders = editingDetails;
  const splitRating = width < 340;
  const swatchWidth = Math.max(Math.ceil(swatchFont * 5.35), Math.floor((contentWidth - 32) / Math.max(1, swatches.length)));
  const headerSlot = { width: 72, height: 44, justifyContent: "center" } as const;
  const metadata = [ext === "JPG" ? "JPEG" : ext, dims, formatBytes(item.size)].filter(Boolean).join(" · ");
  const openSource = () => {
    if (source) void Linking.openURL(source).catch(() => show(tr("info.could_not_open_link")));
  };

  return (
    <View layout={{ flex: 1, paddingTop: inSheet ? 0 : Math.max(insets.top + 8, 18) }}
      style={{ background: glassDocked ? "transparent" : css(palette.panel) }}>
      <View
        layout={{ alignItems: "center", paddingLeft: inSheet ? 0 : insets.left, paddingRight: inSheet ? 0 : insets.right }}
        gestureRecognizers={inSheet && !docked ? headerDrag : undefined}
      >
        <View layout={{ width: headerWidth, flexDirection: "row", alignItems: "center", paddingHorizontal: 12, height: 52 }}>
          <View layout={{ ...headerSlot, alignItems: "flex-start" }}>
            <Tap label={t("common.close")} haptic="light" onTap={closeInspector} layout={{ width: 44, height: 44, ...centered }}>
              <View layout={{ width: 32, height: 32, ...centered }} style={{ cornerRadius: 16, background: css(palette.ctl) }}>
                <SvgIcon name="xmark" color={palette.text} size={16} />
              </View>
            </Tap>
          </View>
          <View layout={{ flex: 1 }}>
            <Label role="title" weight={600} oneLine align="center" color={palette.text}>{t("viewer.info")}</Label>
          </View>
          <View layout={{ minWidth: headerSlot.width, height: headerSlot.height, justifyContent: "center", alignItems: "flex-end" }}>
            {dirty ? (
              <Tap label={t("common.save")} onTap={save} layout={{ height: 44, justifyContent: "center" }}>
                <View layout={{ minHeight: 32, paddingHorizontal: 14, ...centered }} style={{ cornerRadius: 16, background: css(palette.accentFill) }}>
                  <Label role="body" weight={600} oneLine color={palette.onAccent}>{t("common.save")}</Label>
                </View>
              </Tap>
            ) : null}
          </View>
        </View>
      </View>
      <Hairline />

      <ScrollView
        ref={scrollEdge.scrollRef}
        contentInsetAdjustmentBehavior="never"
        onScroll={scrollEdge.onScroll}
        layout={{ flex: 1, marginBottom: keyboard > 0 ? keyboard + insets.bottom : 0 }}
      >
        <ScrollViewContent ref={scrollEdge.contentRef} layout={{ alignItems: "center", paddingBottom: scrollBottom }}>
          <View layout={{ width: contentWidth, paddingHorizontal: 16, paddingTop: hideSummary ? 4 : 16 }}>
            {hideSummary ? (
              <View key="summary-line" layout={{ flexDirection: "row", alignItems: "center", height: 44, gap: 8 }}>
                <View layout={{ width: 28, height: 28 }}>
                  <Thumb item={item} cornerRadius={6} height={28} badges={false} />
                </View>
                <View layout={{ flex: 1 }}>
                  <Label role="meta" weight={600} oneLine color={palette.text}>{item.name + " · " + ext}</Label>
                </View>
                <Tap label={t("info.dismiss_keyboard")} onTap={() => void dismissKeyboard()} layout={{ width: 44, height: 44, ...centered }}>
                  <SvgIcon name="chevron-down" color={palette.text2} size={16} />
                </Tap>
              </View>
            ) : (
              <View key="summary" layout={{ paddingBottom: 12 }}>
                <View layout={{ flexDirection: "row", alignItems: "center", gap: 12 }}>
                  <View layout={{ width: 60, height: 60, overflow: "hidden" }} style={{ cornerRadius: 10, cornerCurve: "continuous" }}>
                    <Thumb item={item} cornerRadius={10} height={60} badges={false} />
                  </View>
                  <View layout={{ flex: 1, minWidth: 0 }}>
                    <Label role="title" weight={600} lines={2} color={palette.text}>{item.name}</Label>
                    <Label role="meta" lines={2} color={palette.text2} marginTop={4}>{metadata}</Label>
                  </View>
                </View>
                {itemFolders.length > 0 ? (
                  <View layout={{ flexDirection: "row", flexWrap: "wrap", gap: 6, marginTop: 10 }}>
                    {itemFolders.map((entry) => (
                      <Tap
                        key={entry.id}
                        label={`${t("viewerui.jump_to_folder")}: ${entry.name}`}
                        haptic="selection"
                        onTap={() => jump.folder(entry.id, entry.name)}
                        layout={{ minHeight: 36, maxWidth: "100%", paddingHorizontal: 11, flexDirection: "row", alignItems: "center", gap: 6 }}
                        style={{ cornerRadius: 12, background: css(palette.ctl) }}
                      >
                        <SvgIcon name="folder" color={palette.accent} size={14} />
                        <View layout={{ flexShrink: 1, minWidth: 0 }}>
                          <Label role="meta" weight={600} oneLine color={palette.text}>{entry.name}</Label>
                        </View>
                        <SvgIcon name="chevron-right" color={palette.text3} size={12} />
                      </Tap>
                    ))}
                  </View>
                ) : null}
              </View>
            )}
            {!hideSummary ? <>
              {swatches.length ? (
                <View layout={{ paddingBottom: 8 }}>
                  <View layout={{ height: 12, flexDirection: "row", overflow: "hidden" }} style={{ cornerRadius: 6 }}>
                    {swatches.map(({ hex, share }, i) => <View key={i} layout={{ flex: share }} style={{ background: hex }} />)}
                  </View>
                  <HScroll paddingHorizontal={0}>
                    {swatches.map(({ hex, share, family }, i) => (
                      <Tap key={i} label={t("info.filter_by_color", { color: hex, share: Math.round(share * 100) })}
                        onTap={() => jump.libraryColor(family)} haptic="selection"
                        layout={{ width: swatchWidth, minHeight: 48, ...centered }}>
                        <View layout={{ flexDirection: "row", alignItems: "center", gap: 5 }}>
                          <View layout={{ width: 8, height: 8 }} style={{ cornerRadius: 4, background: hex }} />
                          <Label role="meta" weight={600} oneLine color={palette.text}>{hex}</Label>
                        </View>
                        <Label role="meta" oneLine color={palette.text2}>{Math.round(share * 100) + "%"}</Label>
                      </Tap>
                    ))}
                  </HScroll>
                </View>
              ) : null}
              <Hairline />
              <View layout={{ flexDirection: splitRating ? "column" : "row", alignItems: "center", justifyContent: "space-between" }}>
                <RatingScrubber rating={item.star} onRate={star => store.setRating(item.id, star)} flat />
                <Tap label={favourite ? t("batch.remove_favorite") : t("batch.favorite")} selected={favourite}
                  onTap={() => store.toggleFavourite(item.id)} haptic="selection"
                  layout={{ height: 48, minWidth: 44, flexDirection: "row", alignItems: "center",
                    alignSelf: "stretch", justifyContent: splitRating ? "space-between" : "center" }}>
                  {splitRating ? <Label role="body" color={palette.text}>{t("batch.favorite")}</Label> : null}
                  <SvgIcon name={favourite ? "heart" : "heart-outline"} color={favourite ? palette.heart : palette.text2} size={22} />
                </Tap>
              </View>
            </> : null}
            {hideTags ? null : (
              <View key="tags">
                <Section title={`${t("inspector.tags")} · ${tags.length}`} add={toggleAddingTag} adding={addingTag}>
                  {addingTag ? (
                    <View layout={{ marginBottom: 10 }}>
                      <View layout={{ flexDirection: "row", alignItems: "center" }}>
                        <View layout={{ flex: 1, marginRight: 8 }}>
                          <Field inset value={tagDraft} onChange={setTagDraft} onSubmit={() => addTag()} placeholder={t("info.tag_name_placeholder")} minHeight={44} />
                        </View>
                        <Tap
                          pulse
                          onTap={() => addTag()}
                          layout={{ height: 44, paddingHorizontal: 16, justifyContent: "center" }}
                          style={{ cornerRadius: 22, background: css(tagDraft.trim() === "" ? palette.ctlStrong : palette.accentFill) }}
                        >
                          <Label role="meta" weight={600} oneLine color={tagDraft.trim() === "" ? palette.text3 : palette.onAccent}>
                            {t("common.add")}
                          </Label>
                        </Tap>
                      </View>
                      {tagSuggestions.length > 0 ? (
                        <View layout={{ flexDirection: "row", flexWrap: "wrap", marginTop: 8 }}>
                          {tagSuggestions.map((entry) => (
                            <TagChip key={entry.tag} tone="suggest" label={`+ ${entry.tag}`} onTap={() => addTag(entry.tag)} />
                          ))}
                        </View>
                      ) : null}
                    </View>
                  ) : null}
                  <View layout={{ flexDirection: "row", flexWrap: "wrap" }}>
                    {[...remaining].map((tag) => <TagChip key={tag} tone="neutral" label={tag} onTap={() => jump.tag(tag)} onRemove={() => removeTag(tag)} />)}
                  </View>
                  {groups.map(group => (
                    <View key={group.name} layout={{ flexDirection: "row", alignItems: "flex-start", gap: 10, marginTop: 2 }}>
                      <View layout={{ flexDirection: "row", alignItems: "center", width: 112, flexShrink: 0, minHeight: 44, paddingVertical: 6 }}>
                        <View layout={{ width: 10, height: 10, marginRight: 7, flexShrink: 0 }} style={{ cornerRadius: 5, background: group.color }} />
                        <View layout={{ flex: 1, minWidth: 0 }}>
                          <Label role="meta" weight={600} lines={2} color={palette.text2}>{group.name}</Label>
                        </View>
                      </View>
                      <View layout={{ flex: 1, minWidth: 0, flexDirection: "row", flexWrap: "wrap" }}>
                        {group.tags.map(tag => <TagChip tint={group.color} key={tag} tone="neutral" label={tag} onTap={() => jump.tag(tag)} onRemove={() => removeTag(tag)} />)}
                      </View>
                    </View>
                  ))}
                </Section>
              </View>
            )}

            {!(keyboard > 0 && addingFolder) ? <View key="edit-details">
              <Section title={t("info.filename")}>
                <Field inset value={draft.name} onChange={name => edit("name", name)} onFocus={focusDetails} placeholder={t("inspector.name")} />
              </Section>
              <Section title={t("inspector.notes")}>
                <Field inset value={draft.note} onChange={note => edit("note", note)} onFocus={focusDetails}
                  placeholder={t("info.add_note_placeholder")} multiline minHeight={76} />
                {item.kind === "video" && activeVideo ? (() => {
                  const videoDurationMs = activeVideo.getDurationMs() || item.durationMs;
                  const noteStamps = extractTimestamps(draft.note, videoDurationMs).filter(
                    (s, idx, arr) => arr.findIndex((other) => other.ms === s.ms) === idx,
                  );
                  return (
                    <View layout={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 6, marginTop: 8 }}>
                      <Tap
                        label={t("info.insert_timestamp_into_note")}
                        onTap={insertTimestampIntoNote}
                        layout={{ minHeight: 32, paddingHorizontal: 10, flexDirection: "row", alignItems: "center", gap: 5 }}
                        style={{ cornerRadius: 10, background: css(palette.ctl) }}
                      >
                        <SvgIcon name="clock" color={palette.accent} size={13} />
                        <Label role="meta" weight={600} oneLine color={palette.accent}>{t("info.insert_current_time")}</Label>
                      </Tap>
                      {noteStamps.map((stamp, idx) => (
                        <Tap
                          key={`${stamp.ms}-${idx}`}
                          label={t("info.jump_to_time", { time: stamp.text })}
                          onTap={() => jumpToVideoTimestamp(stamp.ms)}
                          layout={{ minHeight: 32, paddingHorizontal: 10, flexDirection: "row", alignItems: "center", gap: 4 }}
                          style={{ cornerRadius: 10, background: css(withAlpha(palette.accent, 0.16)) }}
                        >
                          <SvgIcon name="play" color={palette.accent} size={11} />
                          <Label role="meta" weight={600} oneLine color={palette.accent}>{stamp.text}</Label>
                        </Tap>
                      ))}
                    </View>
                  );
                })() : null}
              </Section>
              <Section title={`${t("inspector.comments")} · ${comments.length}`} add={() => setAddingComment((v) => !v)} adding={addingComment}>
                {addingComment ? (
                  <View layout={{ marginBottom: 10, gap: 8 }}>
                    <Field inset value={commentDraft} onChange={setCommentDraft} placeholder={t("info.write_comment_placeholder")} multiline minHeight={60} />
                    {item.durationMs || item.kind === "video" ? (
                      <View layout={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
                        <View layout={{ flex: 1 }}>
                          <Field inset value={commentTimeDraft} onChange={setCommentTimeDraft} placeholder={t("info.timestamp_placeholder")} minHeight={40} />
                        </View>
                        {activeVideo ? (
                          <Tap
                            label={t("info.use_current_timestamp")}
                            onTap={applyCurrentCommentTimestamp}
                            layout={{ height: 40, paddingHorizontal: 11, flexDirection: "row", alignItems: "center", gap: 5 }}
                            style={{ cornerRadius: 12, background: css(palette.ctl) }}
                          >
                            <SvgIcon name="clock" color={palette.accent} size={14} />
                            <Label role="meta" weight={600} oneLine color={palette.accent}>{t("info.current_time")}</Label>
                          </Tap>
                        ) : null}
                      </View>
                    ) : null}
                    <View layout={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center", justifyContent: activeVideo ? "space-between" : "flex-end", gap: 8 }}>
                      {activeVideo ? (
                        <Tap
                          label={t("info.insert_timestamp_into_comment")}
                          onTap={insertTimestampIntoComment}
                          layout={{ minHeight: 36, paddingHorizontal: 10, flexDirection: "row", alignItems: "center", gap: 5 }}
                          style={{ cornerRadius: 10, background: css(palette.ctl) }}
                        >
                          <SvgIcon name="plus" color={palette.accent} size={13} />
                          <Label role="meta" weight={600} oneLine color={palette.accent}>{t("info.insert_time")}</Label>
                        </Tap>
                      ) : null}
                      <Tap pulse onTap={() => void submitNewComment()}
                        layout={{ height: 40, paddingHorizontal: 16, justifyContent: "center" }}
                        style={{ cornerRadius: 20, background: css(commentDraft.trim() === "" ? palette.ctlStrong : palette.accentFill) }}>
                        <Label role="meta" weight={600} color={commentDraft.trim() === "" ? palette.text3 : palette.onAccent}>{t("info.add_comment")}</Label>
                      </Tap>
                    </View>
                  </View>
                ) : null}
                {comments.length === 0 && !addingComment ? (
                  <Label role="meta" color={palette.text2}>{commentsLoaded ? t("info.no_comments") : t("info.loading_comments")}</Label>
                ) : null}
                {comments.map((comment) => {
                  const revising = reviseCommentId === comment.id;
                  const anchorMs =
                    item.kind === "video" && comment.kind === "time" && comment.duration !== undefined
                      ? Math.round(comment.duration * 1000)
                      : null;
                  const videoDurationMs = activeVideo?.getDurationMs() || item.durationMs;
                  const inlineStamps = item.kind === "video"
                    ? extractTimestamps(comment.annotation, videoDurationMs).filter(
                        (s, idx, arr) =>
                          (anchorMs === null || Math.abs(s.ms - anchorMs) >= 500) &&
                          arr.findIndex((other) => other.ms === s.ms) === idx,
                      )
                    : [];
                  return (
                    <View key={comment.id} layout={{ paddingVertical: 8, gap: 6 }}>
                      <View layout={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
                        {anchorMs !== null && activeVideo ? (
                          <Tap
                            label={t("info.jump_to_time", { time: commentBadgeText(comment) })}
                            onTap={() => jumpToVideoTimestamp(anchorMs)}
                            layout={{ minHeight: 44, paddingHorizontal: 10, flexDirection: "row", alignItems: "center", gap: 4 }}
                            style={{ cornerRadius: 12, background: css(withAlpha(palette.accent, 0.16)) }}
                          >
                            <SvgIcon name="play" color={palette.accent} size={11} />
                            <Label role="meta" weight={600} oneLine color={palette.accent}>{commentBadgeText(comment)}</Label>
                          </Tap>
                        ) : (
                          <View layout={{ paddingHorizontal: 8, paddingVertical: 2 }} style={{ cornerRadius: 8, background: css(palette.ctl) }}>
                            <Label role="meta" weight={600} oneLine color={palette.text2}>{commentBadgeText(comment)}</Label>
                          </View>
                        )}
                        <View layout={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
                          <Tap label={revising ? t("info.cancel_edit") : t("info.edit_comment")} onTap={() => {
                            setConfirmDeleteCommentId(null);
                            if (revising) { setReviseCommentId(null); }
                            else { setReviseCommentId(comment.id); setReviseCommentText(comment.annotation); }
                          }} layout={{ minHeight: 44, paddingHorizontal: 8, justifyContent: "center" }}>
                            <Label role="meta" weight={500} color={palette.accent}>{revising ? t("common.cancel") : t("viewer.edit")}</Label>
                          </Tap>
                          {confirmDeleteCommentId === comment.id ? (
                            <Tap label={t("info.cancel_delete_comment")} onTap={() => setConfirmDeleteCommentId(null)}
                              layout={{ minHeight: 44, paddingHorizontal: 8, justifyContent: "center" }}>
                              <Label role="meta" weight={500} color={palette.text2}>{t("info.keep_comment")}</Label>
                            </Tap>
                          ) : null}
                          <Tap label={confirmDeleteCommentId === comment.id ? t("info.confirm_delete_comment") : t("info.delete_comment")} onTap={() => void deleteComment(comment)}
                            layout={{ minHeight: 44, paddingHorizontal: 8, justifyContent: "center" }}>
                            <Label role="meta" weight={confirmDeleteCommentId === comment.id ? 600 : 500} color={palette.danger}>{confirmDeleteCommentId === comment.id ? t("common.confirm") : t("common.delete")}</Label>
                          </Tap>
                        </View>
                      </View>
                      {revising ? (
                        <View layout={{ gap: 6 }}>
                          <Field inset value={reviseCommentText} onChange={setReviseCommentText} placeholder={t("info.edit_comment_placeholder")} multiline minHeight={56} />
                          <Tap pulse onTap={() => void submitEditComment(comment.id)}
                            layout={{ height: 44, paddingHorizontal: 16, alignSelf: "flex-end", justifyContent: "center" }}
                            style={{ cornerRadius: 22, background: css(reviseCommentText.trim() === "" ? palette.ctlStrong : palette.accentFill) }}>
                            <Label role="meta" weight={600} color={reviseCommentText.trim() === "" ? palette.text3 : palette.onAccent}>{t("common.save")}</Label>
                          </Tap>
                        </View>
                      ) : (
                        <>
                          <Label role="body" color={palette.text}>{comment.annotation}</Label>
                          {inlineStamps.length > 0 && activeVideo ? (
                            <View layout={{ flexDirection: "row", flexWrap: "wrap", gap: 6, marginTop: 2 }}>
                              {inlineStamps.map((stamp, idx) => (
                                <Tap
                                  key={`${comment.id}-${stamp.ms}-${idx}`}
                                  label={t("info.jump_to_time", { time: stamp.text })}
                                  onTap={() => jumpToVideoTimestamp(stamp.ms)}
                                  layout={{ minHeight: 44, paddingHorizontal: 10, flexDirection: "row", alignItems: "center", gap: 4 }}
                                  style={{ cornerRadius: 12, background: css(withAlpha(palette.accent, 0.16)) }}
                                >
                                  <SvgIcon name="play" color={palette.accent} size={11} />
                                  <Label role="meta" weight={600} oneLine color={palette.accent}>{stamp.text}</Label>
                                </Tap>
                              ))}
                            </View>
                          ) : null}
                        </>
                      )}
                    </View>
                  );
                })}
              </Section>
              <Section title={t("inspector.source_url")}>
                <Field inset address value={draft.url} onChange={url => edit("url", url)} onFocus={focusDetails} placeholder="https://…" />
                {source ? (
                  <Tap label={t("info.open_url", { url: source })} onTap={openSource} layout={{ minHeight: 44, justifyContent: "center" }}>
                    <Label role="body" color={palette.accent}>{t("info.open_link")}</Label>
                  </Tap>
                ) : null}
              </Section>
            </View> : null}
            {hideFolders ? null : (
              <View key="folders">
                <Section title={`${t("inspector.folders")} · ${itemFolders.length}`} add={toggleAddingFolder} adding={addingFolder}>
                  {addingFolder ? (
                    <View layout={{ marginBottom: 10 }}>
                      <Field inset value={folderQuery} onChange={setFolderQuery} placeholder={t("info.find_folder_placeholder")} minHeight={44} />
                      <View layout={{ flexDirection: "row", flexWrap: "wrap", marginTop: 8 }}>
                        {folderMatches.map((folder) => <TagChip key={folder.id} icon="folder" tone="suggest" label={folder.name} onTap={() => addFolder(folder.id)} />)}
                      </View>
                    </View>
                  ) : null}
                  <View layout={{ flexDirection: "row", flexWrap: "wrap" }}>
                    {itemFolders.map((entry) => <TagChip key={entry.id} icon="folder" tone="neutral" label={entry.name} onTap={() => jump.folder(entry.id, entry.name)} onRemove={() => removeFolder(entry.id)} />)}
                  </View>
                </Section>
              </View>
            )}

            {(() => {
              const exif = item.exif ?? loadedExif;
              if (!exif) return null;
              const camera = exif.camera ?? [exif.make, exif.model].filter(Boolean).join(" ").trim();
              const focal = exif.focalLengthLabel ?? (exif.focalLengthMm ? `${Math.round(exif.focalLengthMm)} mm` : "");
              const aperture = exif.apertureLabel ?? (exif.aperture ? `f/${exif.aperture.toFixed(1)}` : "");
              const shutter = exif.exposureLabel ?? (exif.exposureSecs ? `${exif.exposureSecs} s` : "");
              const hasGps =
                typeof exif.gpsLatitude === "number" &&
                typeof exif.gpsLongitude === "number" &&
                Number.isFinite(exif.gpsLatitude) &&
                Number.isFinite(exif.gpsLongitude);
              const locationLabel = hasGps
                ? formatGpsCoordinates(exif.gpsLatitude!, exif.gpsLongitude!, exif.gpsAltitudeM)
                : "";
              if (!camera && !exif.lensModel && !focal && !aperture && !shutter && !exif.iso && !exif.takenAt && !hasGps) {
                return null;
              }
              const copyLocation = () => {
                if (!hasGps) return;
                void copyText(formatGpsCopyText(exif.gpsLatitude!, exif.gpsLongitude!)).then((ok) => {
                  if (ok) {
                    void triggerHaptic("selection");
                    show(tr("info.coordinates_copied"));
                  }
                });
              };
              const openMaps = () => {
                if (!hasGps) return;
                const { primary, fallback } = buildGpsMapsUrl(exif.gpsLatitude!, exif.gpsLongitude!, Platform.OS);
                void Linking.openURL(primary).catch(() =>
                  primary === fallback
                    ? show(tr("info.could_not_open_link"))
                    : Linking.openURL(fallback).catch(() => show(tr("info.could_not_open_link"))),
                );
              };
              return (
                <Section title={t("info.camera_and_exif")}>
                  {camera ? <Spec label={t("inspector.camera")} value={camera} /> : null}
                  {exif.lensModel ? <Spec label={t("inspector.lens")} value={exif.lensModel} /> : null}
                  {focal ? <Spec label={t("info.focal_length")} value={focal} /> : null}
                  {aperture ? <Spec label={t("info.aperture")} value={aperture} /> : null}
                  {shutter ? <Spec label={t("info.shutter")} value={shutter} /> : null}
                  {exif.iso ? <Spec label={t("info.iso")} value={String(exif.iso)} /> : null}
                  {exif.takenAt ? <Spec label={t("info.taken")} value={exif.takenAt} /> : null}
                  {hasGps ? (
                    <View>
                      <Spec label={t("info.location")} value={locationLabel} />
                      <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "flex-end", gap: 16 }}>
                        <Tap label={t("info.copy_coordinates")} onTap={copyLocation} layout={{ minHeight: 44, justifyContent: "center" }}>
                          <Label role="meta" weight={500} color={palette.accent}>{t("info.copy_coordinates")}</Label>
                        </Tap>
                        <Tap label={t("info.open_in_maps")} onTap={openMaps} layout={{ minHeight: 44, justifyContent: "center" }}>
                          <Label role="meta" weight={500} color={palette.accent}>{t("info.open_in_maps")}</Label>
                        </Tap>
                      </View>
                    </View>
                  ) : null}
                </Section>
              );
            })()}
            {(() => {
              const ocrText = item.ocrText ?? loadedOcrText;
              if (!ocrText) return null;
              return (
                <Section title={t("smartui.text")}>
                  <View layout={{ padding: 10, gap: 6 }} style={{ cornerRadius: 12, background: css(palette.ctl) }}>
                    <Label role="body" lines={12} color={palette.text}>{ocrText}</Label>
                    <View layout={{ flexDirection: "row", justifyContent: "flex-end" }}>
                      <Tap
                        label={t("common.copy")}
                        haptic="selection"
                        onTap={() => {
                          void copyText(ocrText).then((ok) => {
                            if (ok) {
                              void triggerHaptic("selection");
                              show(t("assistant.copied"));
                            } else {
                              show(t("assistant.copy_unavailable"));
                            }
                          });
                        }}
                        layout={{ minWidth: 44, minHeight: 44, paddingHorizontal: 10, flexDirection: "row", alignItems: "center", justifyContent: "center", gap: 5 }}
                      >
                        <SvgIcon name="copy" color={palette.accent} size={14} />
                        <Label role="meta" weight={600} oneLine color={palette.accent}>{t("common.copy")}</Label>
                      </Tap>
                    </View>
                  </View>
                </Section>
              );
            })()}
            <Section title={t("info.file_details")}>
              <Spec label={t("inspector.dimensions")} value={dims} />
              <Spec label={t("sort.size")} value={formatBytes(item.size)} />
              <Spec label={t("info.extension")} value={ext} />
              <Spec label={t("info.kind")} value={kind} />
              {item.durationMs ? <Spec label={t("info.duration")} value={timecode(item.durationMs)} /> : null}
              <Spec label={t("info.seen")} value={item.seen ? t("info.yes") : t("info.no")} />
              <Spec label={t("info.imported")} value={formatDate(item.createdAt)} />
              <Spec label={t("inspector.modified")} value={formatDate(item.modifiedAt)} />
            </Section>
            <Section title={t("info.similar_color_and_shape")}>
              {!results || !results.rows.length ? <Label role="body" color={palette.text2}>{results?t("info.no_matches"):t("info.looking_for_matches")}</Label> :
                <View layout={{ marginHorizontal: -16 }}>
                  <HScroll paddingHorizontal={16}>
                    {results.rows.map((row,index)=><Tap key={row.id} label={row.name}
                      layout={{width:72,height:72,marginRight:8,marginTop:8}} onTap={()=>{
                        const sequence = {ids:results.rows.map(r=>r.id),index};
                        navigate({kind:"openViewer",sequence},()=>navigation.push("Viewer",sequence));
                      }}>
                      <Thumb item={row} height={72} badges={false} cornerRadius={8}/>
                    </Tap>)}
                  </HScroll>
                </View>}
            </Section>
            <Hairline />
            <View>
              {!dirty ? <ImageTools key={item.id} item={item} close={close}/> : null}
              {resetThumbState.visible ? (
                <Row
                  icon="restore"
                  title={t(item.kind === "video" ? "viewerui.restore_original_cover" : "viewerui.reset_thumbnail")}
                  detail={
                    resetThumbBusy
                      ? t("viewerui.resetting_thumbnail")
                      : resetThumbState.reason === "readOnly"
                        ? t("error.read_only_mode_on")
                        : resetThumbState.reason === "offline"
                          ? t("error.connect_to_reset_thumbnail")
                          : undefined
                  }
                  onTap={resetThumbBusy || resetThumbState.reason === "offline" ? undefined : () => void runResetThumbnail()}
                />
              ) : null}
              {canRank || (item.palettes.length && item.width && item.height)?<Row icon="similar" title={t("info.find_similar")} detail={canRank?t("info.desktop_ranking"):t("info.color_and_shape")} onTap={()=>{
                jump.search("");
              }}/>:null}
              {item.blake3?<Row icon="copy" title={t("info.find_exact_copies")} onTap={()=>{
                jump.search("",item.blake3);
              }}/>:null}
            </View>
            <Tap onTap={()=>void guardInspector(trash)} layout={{height:52,marginTop:12,justifyContent:"center",alignItems:"center"}}>
              <Label role="body" weight={600} color={palette.danger}>{confirmTrash?t("info.confirm_move_to_trash"):t("viewer.move_to_trash")}</Label>
            </Tap>
          </View>
        </ScrollViewContent>
      </ScrollView>

      {toast}
    </View>
  );
}
