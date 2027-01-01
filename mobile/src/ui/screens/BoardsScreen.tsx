// Reference Moodboards list & interactive infinite-canvas screen.
// Supports browsing cached boards offline, creating/renaming/deleting boards, smooth pan & pinch
// zoom, card drag-to-reposition, sticky notes & card captions, z-order bring-to-front, auto-arrange
// grid, tapping image cards to open in Viewer, locked-item safety, and Read-Only Mode (423) guards.

import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  GestureRecognizerState,
  PanGestureRecognizer,
  ScrollView,
  ScrollViewContent,
  View,
  useKeyboardInset,
  type ViewRef,
} from "nitro-ui-renderer";
import { useT } from "../../i18n/index.ts";
import { rgba } from "../../theme.ts";
import {
  BOARD_BACKGROUND_SWATCHES,
  addLibraryItemsToBoard,
  addStickyNoteToBoard,
  autoArrangeBoardGrid,
  bringItemToFront,
  clampBoardCoord,
  createEmptyBoard,
  cullBoardItems,
  fitAllViewport,
  focalZoom,
  isStickyNoteItem,
  moveBoardItem,
  nextBoardItemOpacity,
  pinchFocusToCanvasPoint,
  removeBoardItem,
  renameBoard,
  resetViewport,
  resizeBoardItem,
  rotateBoardItem90,
  sanitizeBoardName,
  setBoardBackground,
  setBoardItemOpacity,
  setBoardViewport,
  toggleBoardItemFlipH,
  toggleBoardItemGrayscale,
  updateBoardItemNote,
  worldToScreen,
  type BoardItem,
  type BoardViewport,
  type Moodboard,
} from "../boards.ts";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { useFrameInfo } from "../chrome/ChromeContext.tsx";
import { SvgIcon } from "../icons.tsx";
import { Field, SearchField } from "../inputs.tsx";
import {
  EmptyState,
  GlassButton,
  HScroll,
  Label,
  Pill,
  Tap,
  Thumb,
  css,
  formatAgo,
  useTheme,
  useToast,
} from "../kit.tsx";
import { choose, dismissKeyboard, setPinchHandler, triggerHaptic } from "../nativeBridge.ts";
import { formatCount, type PhoenixItem } from "../protocol.ts";
import { usePhoenix } from "../store.tsx";
import type { WorkspaceIntent } from "../studioContracts.ts";

export interface BoardsBodyProps {
  readonly initialBoardId?: string;
  readonly boardNavSeq?: number;
  readonly onActiveBoardChange?: (boardId: string | null) => void;
  readonly onNavigate?: (intent: WorkspaceIntent) => void;
  readonly onClose?: () => void;
}

const CANVAS_TOOLBAR_HEIGHT = 52;
const MIN_CARD_SCREEN_PX = 20;

interface BoardCardContentProps {
  readonly item: BoardItem;
  readonly resolved: PhoenixItem | undefined;
  readonly isLockedOrHidden: boolean;
  readonly width: number;
  readonly height: number;
  readonly onTap: () => void;
}

const BoardCardContent = memo(function BoardCardContent({
  item,
  resolved,
  isLockedOrHidden,
  width,
  height,
  onTap,
}: BoardCardContentProps) {
  const t = useT();
  const { mode, palette } = useTheme();
  const isNote = isStickyNoteItem(item);
  const noteInk = mode === "dark" ? rgba(254, 243, 199, 0.96) : rgba(69, 44, 6, 0.95);

  return (
    <Tap
      label={
        isNote
          ? item.note ?? t("boards.add_note")
          : resolved && !isLockedOrHidden
            ? resolved.name
            : t("boards.item_unavailable")
      }
      onTap={onTap}
      layout={{ width, height }}
    >
      {isNote ? (
        <View layout={{ flex: 1, padding: 10, justifyContent: "flex-start" }}>
          <View layout={{ flexDirection: "row", alignItems: "center", gap: 5, marginBottom: 4 }}>
            <SvgIcon name="note" size={13} color={noteInk} />
            <Label role="micro" weight={600} oneLine color={noteInk}>
              {t("inspector.notes")}
            </Label>
          </View>
          <Label role="meta" lines={Math.max(2, Math.floor((height - 34) / 17))} color={noteInk}>
            {item.note ?? ""}
          </Label>
        </View>
      ) : resolved && !isLockedOrHidden ? (
        <View layout={{ width, height, overflow: "hidden" }}>
          <View
            layout={{ width, height, overflow: "hidden" }}
            style={{
              scaleX: item.flip_h ? -1 : 1,
              rotate: item.rotation_deg,
              opacity: item.grayscale ? 0.72 : 1,
            }}
          >
            <Thumb item={resolved} contain fullResolution={false} badges={false} cornerRadius={0} height={height} />
          </View>
          {item.grayscale ? (
            <View
              isUserInteractionEnabled={false}
              layout={{ position: "absolute", top: 0, left: 0, right: 0, bottom: 0 }}
              style={{ background: "rgba(128, 128, 128, 0.34)" }}
            />
          ) : null}
          {item.grayscale || item.rotation_deg !== 0 ? (
            <View
              isUserInteractionEnabled={false}
              layout={{ position: "absolute", top: 6, right: 6, paddingHorizontal: 6, paddingVertical: 2 }}
              style={{ cornerRadius: 6, background: "rgba(12, 13, 16, 0.72)" }}
            >
              <Label role="micro" oneLine color={palette.onScrim}>
                {[item.grayscale ? "B&W" : "", item.rotation_deg ? `${Math.round(item.rotation_deg)}°` : ""]
                  .filter(Boolean)
                  .join(" · ")}
              </Label>
            </View>
          ) : null}
        </View>
      ) : (
        <View
          layout={{ flex: 1, padding: 8, alignItems: "center", justifyContent: "center", gap: 4 }}
          style={{ background: css(palette.ctlStrong) }}
        >
          <SvgIcon name="lock" size={16} color={palette.text3} />
          <Label role="micro" align="center" lines={2} color={palette.text3}>
            {t("boards.item_unavailable")}
          </Label>
        </View>
      )}

      {!isNote && item.note && width >= 60 ? (
        <View
          isUserInteractionEnabled={false}
          layout={{
            position: "absolute",
            left: 6,
            right: 6,
            bottom: 6,
            paddingHorizontal: 7,
            paddingVertical: 3,
          }}
          style={{ cornerRadius: 6, background: "rgba(12, 13, 16, 0.76)" }}
        >
          <Label role="micro" oneLine color={palette.onScrim}>
            {item.note}
          </Label>
        </View>
      ) : null}
    </Tap>
  );
});

interface BoardCardProps {
  readonly item: BoardItem;
  readonly resolved: PhoenixItem | undefined;
  readonly isLockedOrHidden: boolean;
  readonly screenX: number;
  readonly screenY: number;
  readonly screenWidth: number;
  readonly screenHeight: number;
  readonly zoom: number;
  readonly selected: boolean;
  readonly canEdit: boolean;
  readonly onSelect: (placementId: string) => void;
  readonly onOpenViewer: (itemId: string) => void;
  readonly onDragStateChange: (placementId: string, dragging: boolean) => void;
  readonly onMoveEnd: (placementId: string, nextX: number, nextY: number) => void;
  readonly onBlockedEdit: () => void;
}

const BoardCanvasCard = memo(function BoardCanvasCard({
  item,
  resolved,
  isLockedOrHidden,
  screenX,
  screenY,
  screenWidth,
  screenHeight,
  zoom,
  selected,
  canEdit,
  onSelect,
  onOpenViewer,
  onDragStateChange,
  onMoveEnd,
  onBlockedEdit,
}: BoardCardProps) {
  const { mode, palette } = useTheme();
  const isNote = isStickyNoteItem(item);

  const [dragDelta, setDragDelta] = useState<{ readonly dx: number; readonly dy: number } | null>(null);
  const dragActiveRef = useRef(false);
  const liveRef = useRef({
    item,
    zoom,
    selected,
    canEdit,
    isNote,
    isLockedOrHidden,
    resolved,
    onSelect,
    onOpenViewer,
    onDragStateChange,
    onMoveEnd,
    onBlockedEdit,
  });
  liveRef.current = {
    item,
    zoom,
    selected,
    canEdit,
    isNote,
    isLockedOrHidden,
    resolved,
    onSelect,
    onOpenViewer,
    onDragStateChange,
    onMoveEnd,
    onBlockedEdit,
  };

  useEffect(
    () => () => {
      if (dragActiveRef.current) {
        dragActiveRef.current = false;
        liveRef.current.onDragStateChange(liveRef.current.item.id, false);
      }
    },
    [],
  );

  const dragGesture = useMemo(() => {
    const pan = new PanGestureRecognizer();
    pan.maximumNumberOfTouches = 1;
    pan.onPan = (recognizer, view) => {
      const cur = liveRef.current;
      const state = recognizer.state;
      if (state === GestureRecognizerState.Began) {
        if (!cur.canEdit) {
          cur.onBlockedEdit();
          return;
        }
        dragActiveRef.current = true;
        cur.onDragStateChange(cur.item.id, true);
        cur.onSelect(cur.item.id);
        setDragDelta({ dx: 0, dy: 0 });
        return;
      }
      if (!dragActiveRef.current) return;
      const tr = recognizer.translation(view);
      if (state === GestureRecognizerState.Changed) {
        setDragDelta({ dx: tr.x, dy: tr.y });
        return;
      }
      if (
        state === GestureRecognizerState.Ended ||
        state === GestureRecognizerState.Cancelled ||
        state === GestureRecognizerState.Failed
      ) {
        dragActiveRef.current = false;
        cur.onDragStateChange(cur.item.id, false);
        setDragDelta(null);
        if (state === GestureRecognizerState.Ended && (Math.abs(tr.x) > 1 || Math.abs(tr.y) > 1)) {
          const z = Math.max(0.05, cur.zoom);
          cur.onMoveEnd(
            cur.item.id,
            clampBoardCoord(cur.item.x + tr.x / z, cur.item.x),
            clampBoardCoord(cur.item.y + tr.y / z, cur.item.y),
          );
        }
      }
    };
    return [pan];
  }, []);

  const left = screenX + Math.round(dragDelta?.dx ?? 0);
  const top = screenY + Math.round(dragDelta?.dy ?? 0);

  const borderColor = selected
    ? css(palette.accent)
    : isNote
      ? mode === "dark"
        ? "rgba(250, 204, 21, 0.38)"
        : "rgba(180, 130, 12, 0.35)"
      : mode === "dark"
        ? "rgba(255, 255, 255, 0.14)"
        : "rgba(0, 0, 0, 0.12)";

  const noteBg = mode === "dark" ? "rgb(66, 56, 26)" : "rgb(254, 243, 199)";
  const cardBg = isNote ? noteBg : css(palette.panel);

  const handleTap = useCallback(() => {
    const cur = liveRef.current;
    if (cur.selected && !cur.isNote && cur.resolved && !cur.isLockedOrHidden) {
      cur.onOpenViewer(cur.resolved.id);
    } else {
      void triggerHaptic("selection");
      cur.onSelect(cur.item.id);
    }
  }, []);

  return (
    <View
      gestureRecognizers={dragGesture}
      layout={{
        position: "absolute",
        left,
        top,
        width: screenWidth,
        height: screenHeight,
        borderWidth: selected ? 2.5 : 1,
        overflow: "hidden",
      }}
      style={{
        cornerRadius: 8,
        cornerCurve: "continuous",
        background: cardBg,
        borderColor,
        opacity: item.opacity,
        boxShadow: selected
          ? [{ offsetX: 0, offsetY: 4, blurRadius: 14, color: "rgba(0, 0, 0, 0.35)" }]
          : [{ offsetX: 0, offsetY: 2, blurRadius: 8, color: "rgba(0, 0, 0, 0.22)" }],
      }}
    >
      <BoardCardContent
        item={item}
        resolved={resolved}
        isLockedOrHidden={isLockedOrHidden}
        width={screenWidth}
        height={screenHeight}
        onTap={handleTap}
      />
    </View>
  );
});

export function BoardsBody({ initialBoardId, boardNavSeq, onActiveBoardChange, onNavigate }: BoardsBodyProps = {}) {
  const t = useT();
  const { mode, palette } = useTheme();
  const store = usePhoenix();
  const frame = useFrameInfo();
  const keyboard = useKeyboardInset();
  const { toast, show } = useToast();

  const { boards, boardsLoading, boardsOffline, readOnlyMode, demoMode, connectionStatus } = store;
  const isOffline = !demoMode && (boardsOffline || connectionStatus !== "connected");
  const canEdit = demoMode || (!readOnlyMode && !isOffline);

  const [activeBoardId, setActiveBoardId] = useState<string | null>(initialBoardId ?? null);
  const [selectedPlacementId, setSelectedPlacementId] = useState<string | null>(null);
  const [draggingPlacementId, setDraggingPlacementId] = useState<string | null>(null);
  const [viewport, setViewport] = useState<BoardViewport>(() => resetViewport());
  const [canvasSize, setCanvasSize] = useState<{ readonly width: number; readonly height: number }>({
    width: Math.max(240, frame.width),
    height: Math.max(240, frame.height - frame.scrollTop - frame.scrollBottom - CANVAS_TOOLBAR_HEIGHT),
  });

  // Modals / composers
  const [nameModal, setNameModal] = useState<
    | { readonly mode: "create"; readonly value: string }
    | { readonly mode: "rename"; readonly board: Moodboard; readonly value: string }
    | null
  >(null);
  const [noteModal, setNoteModal] = useState<
    | { readonly mode: "new"; readonly value: string }
    | { readonly mode: "edit"; readonly placementId: string; readonly isSticky: boolean; readonly value: string }
    | null
  >(null);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [pickerQuery, setPickerQuery] = useState("");
  const [pickerSelectedIds, setPickerSelectedIds] = useState<readonly string[]>([]);
  const [saving, setSaving] = useState(false);

  const canvasHostRef = useRef<ViewRef>(null);
  const canvasSizeRef = useRef(canvasSize);
  canvasSizeRef.current = canvasSize;
  const viewportRef = useRef<BoardViewport>(viewport);
  viewportRef.current = viewport;
  const panStartVpRef = useRef<BoardViewport | null>(null);
  const pinchBaseVpRef = useRef<BoardViewport | null>(null);

  // Sync external navigation from Sidebar: re-opens the same board after backing out to list,
  // and returns to the Boards list when Sidebar's Boards "+" clears initialBoardId.
  const lastNavSeqRef = useRef<number | undefined>(boardNavSeq);
  useEffect(() => {
    if (boardNavSeq !== lastNavSeqRef.current) {
      lastNavSeqRef.current = boardNavSeq;
      setActiveBoardId(initialBoardId ?? null);
      setSelectedPlacementId(null);
      setDraggingPlacementId(null);
      return;
    }
    if (initialBoardId) {
      setActiveBoardId(initialBoardId);
      setSelectedPlacementId(null);
      setDraggingPlacementId(null);
    }
  }, [initialBoardId, boardNavSeq]);

  useEffect(() => {
    onActiveBoardChange?.(activeBoardId);
  }, [activeBoardId, onActiveBoardChange]);
  useEffect(() => () => onActiveBoardChange?.(null), [onActiveBoardChange]);

  const activeBoard = useMemo(
    () => (activeBoardId ? boards.find((entry) => entry.id === activeBoardId) ?? null : null),
    [boards, activeBoardId],
  );
  // Track the latest optimistic board synchronously so rapid edits in the same frame never overwrite each other.
  const activeBoardRef = useRef<Moodboard | null>(activeBoard);
  activeBoardRef.current = activeBoard;
  const savingCountRef = useRef(0);

  // Reset viewport to board's saved viewport (or fit-all) when switching opened boards
  const lastOpenedBoardRef = useRef<string | null>(null);
  useEffect(() => {
    if (!activeBoard) {
      lastOpenedBoardRef.current = null;
      setSelectedPlacementId(null);
      setDraggingPlacementId(null);
      return;
    }
    if (lastOpenedBoardRef.current === activeBoard.id) return;
    lastOpenedBoardRef.current = activeBoard.id;
    setSelectedPlacementId(null);
    setDraggingPlacementId(null);
    const nextW = Math.max(240, frame.width);
    const nextH = Math.max(240, frame.height - frame.scrollTop - frame.scrollBottom - CANVAS_TOOLBAR_HEIGHT);
    setCanvasSize({ width: nextW, height: nextH });
    if (
      activeBoard.viewport_x !== 0 ||
      activeBoard.viewport_y !== 0 ||
      activeBoard.viewport_zoom !== 1
    ) {
      setViewport({
        x: activeBoard.viewport_x,
        y: activeBoard.viewport_y,
        zoom: activeBoard.viewport_zoom,
      });
    } else if (activeBoard.items.length > 0) {
      setViewport(fitAllViewport(activeBoard.items, nextW, nextH));
    } else {
      setViewport(resetViewport());
    }
  }, [activeBoard, frame.width, frame.height, frame.scrollTop, frame.scrollBottom]);

  // Keep canvas size updated with frame changes
  useEffect(() => {
    setCanvasSize({
      width: Math.max(240, frame.width),
      height: Math.max(240, frame.height - frame.scrollTop - frame.scrollBottom - CANVAS_TOOLBAR_HEIGHT),
    });
  }, [frame.width, frame.height, frame.scrollTop, frame.scrollBottom]);

  // Pinch-to-zoom handler on the canvas stage
  useLayoutEffect(() => {
    const host = canvasHostRef.current;
    if (!host || !activeBoard) return;
    let mounted = true;
    setPinchHandler(host, (scale, ended, x, y) => {
      if (!mounted) return;
      if (pinchBaseVpRef.current === null) {
        if (ended) return;
        pinchBaseVpRef.current = viewportRef.current;
      }
      const focus = pinchFocusToCanvasPoint({ x, y }, canvasSizeRef.current);
      const next = focalZoom(pinchBaseVpRef.current, scale, focus);
      setViewport(next);
      if (ended) {
        pinchBaseVpRef.current = null;
      }
    });
    return () => {
      mounted = false;
      pinchBaseVpRef.current = null;
      setPinchHandler(host);
    };
  }, [activeBoard?.id]);

  // Background pan gesture on canvas stage
  const canvasGestures = useMemo(() => {
    const pan = new PanGestureRecognizer();
    pan.maximumNumberOfTouches = 1;
    pan.onPan = (recognizer, view) => {
      if (pinchBaseVpRef.current !== null) return;
      const state = recognizer.state;
      if (state === GestureRecognizerState.Began) {
        panStartVpRef.current = viewportRef.current;
        return;
      }
      const start = panStartVpRef.current;
      if (!start) return;
      const tr = recognizer.translation(view);
      if (state === GestureRecognizerState.Changed) {
        const z = Math.max(0.05, start.zoom);
        setViewport({
          x: clampBoardCoord(start.x - tr.x / z, start.x),
          y: clampBoardCoord(start.y - tr.y / z, start.y),
          zoom: start.zoom,
        });
        return;
      }
      if (
        state === GestureRecognizerState.Ended ||
        state === GestureRecognizerState.Cancelled ||
        state === GestureRecognizerState.Failed
      ) {
        panStartVpRef.current = null;
      }
    };
    return [pan];
  }, []);

  const notifyBlocked = useCallback(() => {
    void triggerHaptic("warning");
    if (readOnlyMode) show(t("boards.read_only_notice"));
    else if (isOffline) show(t("boards.offline_notice"));
  }, [readOnlyMode, isOffline, show, t]);

  const persistBoard = useCallback(
    async (nextBoard: Moodboard, successToast?: string): Promise<Moodboard | null> => {
      if (!canEdit) {
        notifyBlocked();
        return null;
      }
      if (nextBoard.id && activeBoardRef.current?.id === nextBoard.id) {
        activeBoardRef.current = nextBoard;
      }
      savingCountRef.current += 1;
      setSaving(true);
      try {
        const result = await store.saveBoard(nextBoard);
        if (!result.ok || !result.board) {
          void triggerHaptic("error");
          show(result.message ?? t("boards.save_failed"));
          return null;
        }
        if (successToast) show(successToast);
        return result.board;
      } finally {
        savingCountRef.current = Math.max(0, savingCountRef.current - 1);
        if (savingCountRef.current === 0) setSaving(false);
      }
    },
    [canEdit, notifyBlocked, store, show, t],
  );

  const handleCreateOrRename = async () => {
    if (!nameModal || saving) return;
    const clean = sanitizeBoardName(nameModal.value);
    if (!clean) {
      show(t("boards.enter_name"));
      return;
    }
    void dismissKeyboard();
    if (nameModal.mode === "create") {
      const draft = createEmptyBoard(clean);
      const saved = await persistBoard(draft, t("boards.created", { name: clean }));
      if (saved) {
        setNameModal(null);
        setActiveBoardId(saved.id);
      }
    } else {
      const updated = renameBoard(nameModal.board, clean);
      const saved = await persistBoard(updated, t("toast.saved_item", { name: clean }));
      if (saved) setNameModal(null);
    }
  };

  const handleDeleteBoard = useCallback(
    async (board: Moodboard) => {
      if (!canEdit) {
        notifyBlocked();
        return;
      }
      void triggerHaptic("warning");
      const confirmed = await choose(
        t("confirm.delete_title", { name: board.name }),
        [t("common.delete")],
        t("common.delete"),
        t("boards.delete_detail"),
      );
      if (!confirmed) return;
      const result = await store.deleteBoard(board.id);
      if (!result.ok) {
        void triggerHaptic("error");
        show(result.message ?? t("boards.delete_failed"));
        return;
      }
      void triggerHaptic("success");
      if (activeBoardId === board.id) setActiveBoardId(null);
      show(t("toast.deleted_item", { name: board.name }));
    },
    [canEdit, notifyBlocked, store, activeBoardId, show, t],
  );

  // Ordered items for rendering (ascending z_index) and viewer sequence
  const sortedItems = useMemo(() => {
    if (!activeBoard) return [] as readonly BoardItem[];
    return [...activeBoard.items].sort((a, b) => a.z_index - b.z_index);
  }, [activeBoard]);

  const visibleItems = useMemo(
    () =>
      cullBoardItems(sortedItems, viewport, canvasSize, {
        keepIds: [selectedPlacementId, draggingPlacementId],
      }),
    [sortedItems, viewport, canvasSize, selectedPlacementId, draggingPlacementId],
  );

  const isLocked = useCallback(
    (itemId: string) => store.isItemLocked?.(itemId) ?? false,
    [store],
  );

  const resolvedItemMap = useMemo(() => {
    const map = new Map<string, PhoenixItem>();
    for (const placement of sortedItems) {
      if (isStickyNoteItem(placement)) continue;
      if (isLocked(placement.item_id)) continue;
      const found = store.getItem(placement.item_id);
      if (found && !found.trashed) map.set(placement.item_id, found);
    }
    return map;
  }, [sortedItems, store, isLocked]);

  const boardViewerIds = useMemo(() => {
    const ids: string[] = [];
    const seen = new Set<string>();
    for (const placement of sortedItems) {
      if (isStickyNoteItem(placement)) continue;
      const resolved = resolvedItemMap.get(placement.item_id);
      if (!resolved || seen.has(resolved.id)) continue;
      seen.add(resolved.id);
      ids.push(resolved.id);
    }
    return ids;
  }, [sortedItems, resolvedItemMap]);

  const openItemInViewer = useCallback(
    (itemId: string) => {
      if (!onNavigate) return;
      const index = boardViewerIds.indexOf(itemId);
      const ids = index >= 0 ? boardViewerIds : [itemId];
      void triggerHaptic("selection");
      onNavigate({
        kind: "openViewer",
        sequence: {
          ids,
          index: Math.max(0, index),
          title: activeBoard?.name,
        },
      });
    },
    [onNavigate, boardViewerIds, activeBoard?.name],
  );

  const selectedPlacement = useMemo(
    () => (activeBoard && selectedPlacementId ? activeBoard.items.find((i) => i.id === selectedPlacementId) ?? null : null),
    [activeBoard, selectedPlacementId],
  );

  const handleMoveEnd = useCallback(
    (placementId: string, nextX: number, nextY: number) => {
      const current = activeBoardRef.current;
      if (!current) return;
      const moved = moveBoardItem(setBoardViewport(current, viewportRef.current), placementId, nextX, nextY);
      void persistBoard(moved);
    },
    [persistBoard],
  );

  // Stable callback refs so React.memo on BoardCanvasCard is never defeated by store/handler churn.
  const cardActionsRef = useRef({
    openItemInViewer,
    handleMoveEnd,
    notifyBlocked,
  });
  cardActionsRef.current = {
    openItemInViewer,
    handleMoveEnd,
    notifyBlocked,
  };
  const stableOpenItemInViewer = useCallback((itemId: string) => {
    cardActionsRef.current.openItemInViewer(itemId);
  }, []);
  const stableMoveEnd = useCallback((placementId: string, nextX: number, nextY: number) => {
    cardActionsRef.current.handleMoveEnd(placementId, nextX, nextY);
  }, []);
  const stableBlockedEdit = useCallback(() => {
    cardActionsRef.current.notifyBlocked();
  }, []);
  const handleDragStateChange = useCallback((placementId: string, dragging: boolean) => {
    setDraggingPlacementId((prev) => (dragging ? placementId : prev === placementId ? null : prev));
  }, []);

  const handleBringToFront = () => {
    const current = activeBoardRef.current;
    if (!current || !selectedPlacementId) return;
    void triggerHaptic("selection");
    void persistBoard(bringItemToFront(current, selectedPlacementId));
  };

  const handleResizeSelected = (factor: number) => {
    const current = activeBoardRef.current;
    const placement = current && selectedPlacementId ? current.items.find((i) => i.id === selectedPlacementId) : null;
    if (!current || !placement) return;
    void triggerHaptic("selection");
    const next = resizeBoardItem(
      current,
      placement.id,
      Math.round(placement.width * factor),
      Math.round(placement.height * factor),
    );
    void persistBoard(next);
  };

  const handleFlipSelected = () => {
    const current = activeBoardRef.current;
    if (!current || !selectedPlacementId) return;
    void triggerHaptic("selection");
    void persistBoard(toggleBoardItemFlipH(current, selectedPlacementId));
  };

  const handleRotateSelected = () => {
    const current = activeBoardRef.current;
    if (!current || !selectedPlacementId) return;
    void triggerHaptic("selection");
    void persistBoard(rotateBoardItem90(current, selectedPlacementId));
  };

  const handleGrayscaleSelected = () => {
    const current = activeBoardRef.current;
    if (!current || !selectedPlacementId) return;
    void triggerHaptic("selection");
    void persistBoard(toggleBoardItemGrayscale(current, selectedPlacementId));
  };

  const handleCycleOpacitySelected = () => {
    const current = activeBoardRef.current;
    const placement = current && selectedPlacementId ? current.items.find((i) => i.id === selectedPlacementId) : null;
    if (!current || !placement) return;
    void triggerHaptic("selection");
    void persistBoard(setBoardItemOpacity(current, placement.id, nextBoardItemOpacity(placement.opacity)));
  };

  const handleRemoveSelected = async () => {
    const current = activeBoardRef.current;
    if (!current || !selectedPlacementId) return;
    void triggerHaptic("selection");
    const next = removeBoardItem(current, selectedPlacementId);
    const saved = await persistBoard(next);
    if (saved) setSelectedPlacementId(null);
  };

  const handleSaveNote = async () => {
    if (!activeBoard || !noteModal || saving) return;
    void dismissKeyboard();
    if (noteModal.mode === "new") {
      if (!noteModal.value.trim()) {
        show(t("boards.enter_note"));
        return;
      }
      const centerWorldX = viewport.x + canvasSize.width / (2 * Math.max(0.05, viewport.zoom)) - 120;
      const centerWorldY = viewport.y + canvasSize.height / (2 * Math.max(0.05, viewport.zoom)) - 80;
      const updated = addStickyNoteToBoard(activeBoard, noteModal.value, { x: centerWorldX, y: centerWorldY });
      const saved = await persistBoard(updated);
      if (saved) setNoteModal(null);
    } else {
      const updated = updateBoardItemNote(activeBoard, noteModal.placementId, noteModal.value);
      const saved = await persistBoard(updated);
      if (saved) {
        if (noteModal.isSticky && !noteModal.value.trim()) setSelectedPlacementId(null);
        setNoteModal(null);
      }
    }
  };

  const handleZoomStep = (factor: number) => {
    void triggerHaptic("selection");
    setViewport((prev) =>
      focalZoom(prev, factor, { x: canvasSize.width * 0.5, y: canvasSize.height * 0.5 }),
    );
  };

  const handleFitAll = () => {
    if (!activeBoard) return;
    void triggerHaptic("selection");
    setViewport(fitAllViewport(activeBoard.items, canvasSize.width, canvasSize.height));
  };

  const handleResetZoom = () => {
    void triggerHaptic("selection");
    setViewport(resetViewport());
  };

  const handleAutoArrange = async () => {
    if (!activeBoard) return;
    const arranged = autoArrangeBoardGrid(activeBoard);
    const nextVp = fitAllViewport(arranged.items, canvasSize.width, canvasSize.height);
    const saved = await persistBoard(setBoardViewport(arranged, nextVp), t("boards.auto_arranged"));
    if (saved) setViewport(nextVp);
  };

  const handleBoardMoreMenu = async () => {
    if (!activeBoard) return;
    const renameOpt = t("boards.rename_board");
    const arrangeOpt = t("boards.auto_arrange");
    const bgOpt = t("boards.background");
    const deleteOpt = t("common.delete");
    const choices = canEdit ? [renameOpt, arrangeOpt, bgOpt, deleteOpt] : [t("boards.fit_all")];
    const picked = await choose(activeBoard.name, choices, canEdit ? deleteOpt : undefined);
    if (!picked) return;
    if (picked === t("boards.fit_all")) handleFitAll();
    else if (picked === renameOpt) setNameModal({ mode: "rename", board: activeBoard, value: activeBoard.name });
    else if (picked === arrangeOpt) void handleAutoArrange();
    else if (picked === bgOpt) {
      const labels = BOARD_BACKGROUND_SWATCHES.map((s) => t(s.labelKey));
      const bgPick = await choose(t("boards.background"), labels);
      if (!bgPick) return;
      const swatch = BOARD_BACKGROUND_SWATCHES[labels.indexOf(bgPick)];
      if (swatch) void persistBoard(setBoardBackground(activeBoard, swatch.hex));
    } else if (picked === deleteOpt) {
      void handleDeleteBoard(activeBoard);
    }
  };

  // Library item picker candidates (unlocked, non-trashed items matching search)
  const pickerCandidates = useMemo(() => {
    if (!pickerOpen) return [] as readonly PhoenixItem[];
    const needle = pickerQuery.trim().toLowerCase();
    const list: PhoenixItem[] = [];
    for (const entry of store.items) {
      if (entry.trashed || isLocked(entry.id)) continue;
      if (
        needle &&
        !entry.name.toLowerCase().includes(needle) &&
        !entry.tags.some((tag) => tag.toLowerCase().includes(needle))
      ) {
        continue;
      }
      list.push(entry);
      if (list.length >= 80) break;
    }
    return list;
  }, [pickerOpen, pickerQuery, store, isLocked]);

  const togglePickerItem = (id: string) => {
    void triggerHaptic("selection");
    setPickerSelectedIds((prev) =>
      prev.includes(id) ? prev.filter((entry) => entry !== id) : [...prev, id],
    );
  };

  const commitPickerItems = async () => {
    if (!activeBoard || pickerSelectedIds.length === 0) return;
    const chosen = pickerSelectedIds
      .map((id) => store.getItem(id))
      .filter((entry): entry is PhoenixItem => entry !== undefined && !entry.trashed && !isLocked(entry.id));
    if (chosen.length === 0) return;
    const centerWorld = {
      x: viewport.x + canvasSize.width / (2 * Math.max(0.05, viewport.zoom)) - 140,
      y: viewport.y + canvasSize.height / (2 * Math.max(0.05, viewport.zoom)) - 140,
    };
    const updated = addLibraryItemsToBoard(activeBoard, chosen, centerWorld);
    const saved = await persistBoard(
      updated,
      t("boards.added_items", { count: formatCount(chosen.length), name: activeBoard.name }),
    );
    if (saved) {
      setPickerOpen(false);
      setPickerQuery("");
      setPickerSelectedIds([]);
    }
  };

  // -------------------------------------------------------------------------
  // Render: Interactive Canvas View (when a board is opened)
  // -------------------------------------------------------------------------

  if (activeBoard) {
    const canvasBg = activeBoard.background_hex ?? (mode === "dark" ? "#141518" : "#F3F4F6");
    const zoomPct = `${Math.round(viewport.zoom * 100)}%`;

    return (
      <View layout={{ flex: 1, paddingTop: frame.scrollTop }}>
        {/* Canvas top bar */}
        <View
          layout={{
            height: CANVAS_TOOLBAR_HEIGHT,
            paddingHorizontal: 12,
            flexDirection: "row",
            alignItems: "center",
            gap: 8,
          }}
          style={{ background: css(palette.panel) }}
        >
          <Tap
            label={t("nav.boards")}
            onTap={() => {
              setSelectedPlacementId(null);
              setActiveBoardId(null);
            }}
            layout={{ height: 44, paddingHorizontal: 8, flexDirection: "row", alignItems: "center", gap: 4 }}
          >
            <SvgIcon name="chevron-left" size={18} color={palette.accent} />
            <Label role="meta" weight={600} oneLine color={palette.accent}>
              {t("nav.boards")}
            </Label>
          </Tap>

          <Tap
            label={activeBoard.name}
            disabled={!canEdit}
            onTap={() => setNameModal({ mode: "rename", board: activeBoard, value: activeBoard.name })}
            layout={{ flex: 1, height: 44, justifyContent: "center" }}
          >
            <Label role="body" weight={600} oneLine color={palette.text}>
              {activeBoard.name}
            </Label>
            <Label role="micro" oneLine color={palette.text3}>
              {t("count.items", { count: formatCount(activeBoard.items.length) })}
            </Label>
          </Tap>

          <Tap
            label={t("boards.add_items")}
            onTap={() => {
              if (!canEdit) {
                notifyBlocked();
                return;
              }
              setPickerSelectedIds([]);
              setPickerQuery("");
              setPickerOpen(true);
            }}
            layout={{ height: 44, paddingHorizontal: 12, flexDirection: "row", alignItems: "center", gap: 5 }}
            style={{
              cornerRadius: 22,
              background: css(canEdit ? palette.accentSoft : palette.ctl),
              opacity: canEdit ? 1 : 0.55,
            }}
          >
            <SvgIcon name="plus" size={15} color={canEdit ? palette.accent : palette.text3} />
            <Label role="micro" weight={600} oneLine color={canEdit ? palette.accent : palette.text3}>
              {t("boards.add_items")}
            </Label>
          </Tap>

          <Tap
            label={t("boards.add_note")}
            onTap={() => {
              if (!canEdit) {
                notifyBlocked();
                return;
              }
              setNoteModal({ mode: "new", value: "" });
            }}
            layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}
            style={{ cornerRadius: 22, background: css(palette.ctl), opacity: canEdit ? 1 : 0.55 }}
          >
            <SvgIcon name="note" size={18} color={canEdit ? palette.text : palette.text3} />
          </Tap>

          <Tap
            label={t("boards.options")}
            onTap={() => void handleBoardMoreMenu()}
            layout={{ width: 40, height: 40, alignItems: "center", justifyContent: "center" }}
          >
            <SvgIcon name="ellipsis" size={18} color={palette.text2} />
          </Tap>
        </View>
        <View layout={{ height: 1 }} style={{ background: css(palette.hair) }} />

        {/* Read-Only / Offline strip */}
        {readOnlyMode || isOffline ? (
          <View
            layout={{
              paddingHorizontal: 14,
              paddingVertical: 6,
              flexDirection: "row",
              alignItems: "center",
              gap: 8,
            }}
            style={{ background: css(palette.ctlStrong) }}
          >
            <SvgIcon name={readOnlyMode ? "lock" : "offline"} size={14} color={palette.warn} />
            <View layout={{ flex: 1 }}>
              <Label role="micro" oneLine color={palette.text2}>
                {readOnlyMode ? t("boards.read_only_notice") : t("boards.offline_notice")}
              </Label>
            </View>
          </View>
        ) : null}

        {/* Interactive Infinite Canvas Stage */}
        <View
          ref={canvasHostRef}
          gestureRecognizers={canvasGestures}
          layout={{ flex: 1, overflow: "hidden" }}
          style={{ background: canvasBg }}
        >
          {/* Background tap clears card selection */}
          <Tap
            label={t("boards.canvas_background")}
            onTap={() => setSelectedPlacementId(null)}
            layout={{ position: "absolute", top: 0, left: 0, right: 0, bottom: 0 }}
          >
            <View layout={{ flex: 1 }} />
          </Tap>

          {sortedItems.length === 0 ? (
            <View layout={{ flex: 1, justifyContent: "center", alignItems: "center", paddingHorizontal: 24 }}>
              <EmptyState
                title={activeBoard.name}
                detail={t("boards.empty_canvas")}
                action={
                  canEdit ? (
                    <GlassButton
                      primary
                      label={t("boards.add_items")}
                      onTap={() => {
                        setPickerSelectedIds([]);
                        setPickerQuery("");
                        setPickerOpen(true);
                      }}
                    />
                  ) : undefined
                }
              />
            </View>
          ) : (
            visibleItems.map((placement) => {
              const screenPos = worldToScreen(placement.x, placement.y, viewport);
              const screenWidth = Math.max(MIN_CARD_SCREEN_PX, Math.round(placement.width * viewport.zoom));
              const screenHeight = Math.max(MIN_CARD_SCREEN_PX, Math.round(placement.height * viewport.zoom));
              return (
                <BoardCanvasCard
                  key={placement.id}
                  item={placement}
                  resolved={resolvedItemMap.get(placement.item_id)}
                  isLockedOrHidden={
                    !isStickyNoteItem(placement) && isLocked(placement.item_id)
                  }
                  screenX={Math.round(screenPos.x)}
                  screenY={Math.round(screenPos.y)}
                  screenWidth={screenWidth}
                  screenHeight={screenHeight}
                  zoom={viewport.zoom}
                  selected={selectedPlacementId === placement.id}
                  canEdit={canEdit}
                  onSelect={setSelectedPlacementId}
                  onOpenViewer={stableOpenItemInViewer}
                  onDragStateChange={handleDragStateChange}
                  onMoveEnd={stableMoveEnd}
                  onBlockedEdit={stableBlockedEdit}
                />
              );
            })
          )}

          {/* Floating Viewport Controls (Zoom − / % / + / Fit All / Auto-Arrange) */}
          <View
            layout={{
              position: "absolute",
              left: 12,
              right: 12,
              bottom: (selectedPlacement ? 72 : 12) + frame.scrollBottom,
              flexDirection: "row",
              alignItems: "center",
              justifyContent: "space-between",
            }}
          >
            <GlassSurface
              radius={22}
              layout={{ flexDirection: "row", alignItems: "center", height: 44, paddingHorizontal: 4, gap: 2 }}
            >
              <Tap
                label={t("boards.zoom_out")}
                onTap={() => handleZoomStep(0.8)}
                layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}
              >
                <SvgIcon name="minus" size={16} color={palette.text} />
              </Tap>
              <Tap
                label={`${t("common.reset")} (${zoomPct})`}
                onTap={handleResetZoom}
                layout={{ minWidth: 44, height: 44, paddingHorizontal: 8, alignItems: "center", justifyContent: "center" }}
              >
                <Label role="micro" weight={600} oneLine color={palette.text}>
                  {zoomPct}
                </Label>
              </Tap>
              <Tap
                label={t("boards.zoom_in")}
                onTap={() => handleZoomStep(1.25)}
                layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}
              >
                <SvgIcon name="plus" size={16} color={palette.text} />
              </Tap>
            </GlassSurface>

            <GlassSurface
              radius={22}
              layout={{ flexDirection: "row", alignItems: "center", height: 44, paddingHorizontal: 6, gap: 4 }}
            >
              <Tap
                label={t("boards.fit_all")}
                onTap={handleFitAll}
                layout={{ height: 44, paddingHorizontal: 10, flexDirection: "row", alignItems: "center", gap: 5 }}
              >
                <SvgIcon name="aspect" size={15} color={palette.text} />
                <Label role="micro" weight={600} oneLine color={palette.text}>
                  {t("boards.fit_all")}
                </Label>
              </Tap>
              {canEdit && sortedItems.length > 1 ? (
                <Tap
                  label={t("boards.auto_arrange")}
                  onTap={() => void handleAutoArrange()}
                  layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}
                >
                  <SvgIcon name="grid" size={15} color={palette.accent} />
                </Tap>
              ) : null}
            </GlassSurface>
          </View>

          {/* Selected Card Floating Action Dock */}
          {selectedPlacement ? (
            <View
              layout={{
                position: "absolute",
                left: 12,
                right: 12,
                bottom: 12 + frame.scrollBottom,
              }}
            >
              <GlassSurface radius={22} layout={{ paddingVertical: 6, paddingHorizontal: 8 }}>
                <HScroll paddingHorizontal={4}>
                  <View layout={{ flexDirection: "row", alignItems: "center", gap: 6 }}>
                    {!isStickyNoteItem(selectedPlacement) &&
                    resolvedItemMap.has(selectedPlacement.item_id) ? (
                      <Tap
                        label={t("boards.open_viewer")}
                        onTap={() => openItemInViewer(selectedPlacement.item_id)}
                        layout={{
                          height: 44,
                          paddingHorizontal: 12,
                          flexDirection: "row",
                          alignItems: "center",
                          gap: 6,
                        }}
                        style={{ cornerRadius: 22, background: css(palette.accentSoft) }}
                      >
                        <SvgIcon name="eye" size={15} color={palette.accent} />
                        <Label role="micro" weight={600} oneLine color={palette.accent}>
                          {t("boards.open_viewer")}
                        </Label>
                      </Tap>
                    ) : null}

                    <Tap
                      label={t("boards.edit_note")}
                      onTap={() => {
                        if (!canEdit) {
                          notifyBlocked();
                          return;
                        }
                        setNoteModal({
                          mode: "edit",
                          placementId: selectedPlacement.id,
                          isSticky: isStickyNoteItem(selectedPlacement),
                          value: selectedPlacement.note ?? "",
                        });
                      }}
                      layout={{
                        height: 44,
                        paddingHorizontal: 10,
                        flexDirection: "row",
                        alignItems: "center",
                        gap: 5,
                      }}
                      style={{ cornerRadius: 22, background: css(palette.ctl), opacity: canEdit ? 1 : 0.5 }}
                    >
                      <SvgIcon name="note" size={15} color={palette.text} />
                      <Label role="micro" weight={500} oneLine color={palette.text}>
                        {t("boards.edit_note")}
                      </Label>
                    </Tap>

                    <Tap
                      label={t("boards.bring_to_front")}
                      onTap={handleBringToFront}
                      layout={{
                        height: 44,
                        paddingHorizontal: 10,
                        flexDirection: "row",
                        alignItems: "center",
                        gap: 5,
                      }}
                      style={{ cornerRadius: 22, background: css(palette.ctl), opacity: canEdit ? 1 : 0.5 }}
                    >
                      <SvgIcon name="arrow-up" size={15} color={palette.text} />
                      <Label role="micro" weight={500} oneLine color={palette.text}>
                        {t("boards.bring_to_front")}
                      </Label>
                    </Tap>

                    <Tap
                      label={t("boards.shrink_card")}
                      onTap={() => handleResizeSelected(0.85)}
                      layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}
                      style={{ cornerRadius: 22, background: css(palette.ctl), opacity: canEdit ? 1 : 0.5 }}
                    >
                      <SvgIcon name="minus" size={15} color={palette.text} />
                    </Tap>
                    <Tap
                      label={t("boards.enlarge_card")}
                      onTap={() => handleResizeSelected(1.18)}
                      layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}
                      style={{ cornerRadius: 22, background: css(palette.ctl), opacity: canEdit ? 1 : 0.5 }}
                    >
                      <SvgIcon name="plus" size={15} color={palette.text} />
                    </Tap>

                    <Tap
                      label={`${Math.round(selectedPlacement.opacity * 100)}%`}
                      onTap={handleCycleOpacitySelected}
                      layout={{ minWidth: 44, height: 44, paddingHorizontal: 10, alignItems: "center", justifyContent: "center" }}
                      style={{
                        cornerRadius: 22,
                        background: css(selectedPlacement.opacity < 0.99 ? palette.accentSoft : palette.ctl),
                        opacity: canEdit ? 1 : 0.5,
                      }}
                    >
                      <Label
                        role="micro"
                        weight={600}
                        oneLine
                        color={selectedPlacement.opacity < 0.99 ? palette.accent : palette.text}
                      >
                        {`${Math.round(selectedPlacement.opacity * 100)}%`}
                      </Label>
                    </Tap>

                    {!isStickyNoteItem(selectedPlacement) ? (
                      <>
                        <Tap
                          label={t("viewer.grayscale")}
                          selected={selectedPlacement.grayscale}
                          onTap={handleGrayscaleSelected}
                          layout={{ minWidth: 44, height: 44, paddingHorizontal: 10, alignItems: "center", justifyContent: "center" }}
                          style={{
                            cornerRadius: 22,
                            background: css(selectedPlacement.grayscale ? palette.accentSoft : palette.ctl),
                            opacity: canEdit ? 1 : 0.5,
                          }}
                        >
                          <Label
                            role="micro"
                            weight={600}
                            oneLine
                            color={selectedPlacement.grayscale ? palette.accent : palette.text}
                          >
                            {t("viewer.grayscale")}
                          </Label>
                        </Tap>
                        <Tap
                          label={t("viewer.flip_horizontal")}
                          onTap={handleFlipSelected}
                          layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}
                          style={{ cornerRadius: 22, background: css(palette.ctl), opacity: canEdit ? 1 : 0.5 }}
                        >
                          <SvgIcon name="flip" size={15} color={palette.text} />
                        </Tap>
                        <Tap
                          label={t("viewer.rotate_right")}
                          onTap={handleRotateSelected}
                          layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}
                          style={{ cornerRadius: 22, background: css(palette.ctl), opacity: canEdit ? 1 : 0.5 }}
                        >
                          <SvgIcon name="rotate" size={15} color={palette.text} />
                        </Tap>
                      </>
                    ) : null}

                    <Tap
                      label={t("boards.remove_from_board")}
                      onTap={() => void handleRemoveSelected()}
                      layout={{
                        height: 44,
                        paddingHorizontal: 10,
                        flexDirection: "row",
                        alignItems: "center",
                        gap: 5,
                      }}
                      style={{ cornerRadius: 22, background: css(palette.ctl), opacity: canEdit ? 1 : 0.5 }}
                    >
                      <SvgIcon name="xmark" size={15} color={palette.text2} />
                      <Label role="micro" weight={500} oneLine color={palette.text}>
                        {t("boards.remove_from_board")}
                      </Label>
                    </Tap>
                  </View>
                </HScroll>
              </GlassSurface>
            </View>
          ) : null}
        </View>

        {/* Add Items from Library Overlay */}
        {pickerOpen ? (
          <View
            layout={{
              position: "absolute",
              top: frame.scrollTop,
              left: 0,
              right: 0,
              bottom: 0,
              padding: 16,
              paddingBottom: (keyboard > 0 ? keyboard + frame.metrics.safeBottom : frame.scrollBottom) + 16,
              justifyContent: "center",
            }}
            style={{ background: "rgba(0, 0, 0, 0.52)" }}
          >
            <View
              layout={{ flex: 1, maxHeight: 560, padding: 16, gap: 12, overflow: "hidden" }}
              style={{ background: css(palette.panel), cornerRadius: 20, cornerCurve: "continuous" }}
            >
              <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between" }}>
                <Label role="title" weight={600} oneLine color={palette.text}>
                  {t("boards.add_items")}
                </Label>
                <Tap
                  label={t("common.close")}
                  onTap={() => setPickerOpen(false)}
                  layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}
                >
                  <SvgIcon name="xmark" size={18} color={palette.text2} />
                </Tap>
              </View>

              <SearchField
                value={pickerQuery}
                onChange={setPickerQuery}
                placeholder={t("toolbar.search_placeholder")}
              />

              <ScrollView layout={{ flex: 1 }}>
                <ScrollViewContent layout={{ gap: 6, paddingBottom: 8 }}>
                  {pickerCandidates.length === 0 ? (
                    <Label role="meta" align="center" color={palette.text3} marginTop={24}>
                      {t("empty.no_items")}
                    </Label>
                  ) : (
                    pickerCandidates.map((candidate) => {
                      const picked = pickerSelectedIds.includes(candidate.id);
                      return (
                        <Tap
                          key={candidate.id}
                          label={candidate.name}
                          selected={picked}
                          onTap={() => togglePickerItem(candidate.id)}
                          layout={{
                            height: 58,
                            paddingHorizontal: 8,
                            flexDirection: "row",
                            alignItems: "center",
                            gap: 10,
                          }}
                          style={{
                            cornerRadius: 12,
                            background: css(picked ? palette.accentSoft : palette.ctl),
                          }}
                        >
                          <View layout={{ width: 44, height: 44, overflow: "hidden" }} style={{ cornerRadius: 8 }}>
                            <Thumb item={candidate} fullResolution={false} badges={false} cornerRadius={8} height={44} />
                          </View>
                          <View layout={{ flex: 1 }}>
                            <Label role="body" weight={500} oneLine color={palette.text}>
                              {candidate.name}
                            </Label>
                            <Label role="micro" oneLine color={palette.text3}>
                              {candidate.ext.toUpperCase()}
                            </Label>
                          </View>
                          <SvgIcon
                            name={picked ? "check" : "plus"}
                            size={18}
                            color={picked ? palette.accent : palette.text3}
                          />
                        </Tap>
                      );
                    })
                  )}
                </ScrollViewContent>
              </ScrollView>

              <View layout={{ flexDirection: "row", gap: 10 }}>
                <View layout={{ flex: 1 }}>
                  <GlassButton label={t("common.cancel")} onTap={() => setPickerOpen(false)} />
                </View>
                <View layout={{ flex: 1 }}>
                  <GlassButton
                    primary
                    disabled={pickerSelectedIds.length === 0 || saving}
                    label={
                      pickerSelectedIds.length > 0
                        ? `${t("common.add")} (${pickerSelectedIds.length})`
                        : t("common.add")
                    }
                    onTap={() => void commitPickerItems()}
                  />
                </View>
              </View>
            </View>
          </View>
        ) : null}

        {/* Sticky Note / Caption Composer Overlay */}
        {noteModal ? (
          <View
            layout={{
              position: "absolute",
              top: frame.scrollTop,
              left: 0,
              right: 0,
              bottom: 0,
              padding: 20,
              paddingBottom: (keyboard > 0 ? keyboard + frame.metrics.safeBottom : frame.scrollBottom) + 20,
              justifyContent: "center",
              alignItems: "center",
            }}
            style={{ background: "rgba(0, 0, 0, 0.52)" }}
          >
            <View
              layout={{ width: Math.min(420, Math.max(260, frame.width - 40)), padding: 18, gap: 12 }}
              style={{ background: css(palette.panel), cornerRadius: 20, cornerCurve: "continuous" }}
            >
              <Label role="title" weight={600} oneLine color={palette.text}>
                {noteModal.mode === "new" ? t("boards.add_note") : t("boards.edit_note")}
              </Label>
              <Field
                inset
                multiline
                minHeight={96}
                value={noteModal.value}
                onChange={(value) => setNoteModal({ ...noteModal, value })}
                placeholder={t("boards.note_placeholder")}
              />
              <View layout={{ flexDirection: "row", gap: 10 }}>
                <View layout={{ flex: 1 }}>
                  <GlassButton label={t("common.cancel")} onTap={() => setNoteModal(null)} />
                </View>
                <View layout={{ flex: 1 }}>
                  <GlassButton
                    primary
                    disabled={saving}
                    label={t("common.save")}
                    onTap={() => void handleSaveNote()}
                  />
                </View>
              </View>
            </View>
          </View>
        ) : null}

        {/* Rename Board Modal Overlay */}
        {nameModal ? (
          <View
            layout={{
              position: "absolute",
              top: frame.scrollTop,
              left: 0,
              right: 0,
              bottom: 0,
              padding: 20,
              paddingBottom: (keyboard > 0 ? keyboard + frame.metrics.safeBottom : frame.scrollBottom) + 20,
              justifyContent: "center",
              alignItems: "center",
            }}
            style={{ background: "rgba(0, 0, 0, 0.52)" }}
          >
            <View
              layout={{ width: Math.min(400, Math.max(260, frame.width - 40)), padding: 18, gap: 12 }}
              style={{ background: css(palette.panel), cornerRadius: 20, cornerCurve: "continuous" }}
            >
              <Label role="title" weight={600} oneLine color={palette.text}>
                {nameModal.mode === "create" ? t("boards.new_board") : t("boards.rename_board")}
              </Label>
              <Field
                inset
                value={nameModal.value}
                onChange={(value) => setNameModal({ ...nameModal, value })}
                placeholder={t("boards.name_placeholder")}
                onSubmit={() => void handleCreateOrRename()}
              />
              <View layout={{ flexDirection: "row", gap: 10 }}>
                <View layout={{ flex: 1 }}>
                  <GlassButton label={t("common.cancel")} onTap={() => setNameModal(null)} />
                </View>
                <View layout={{ flex: 1 }}>
                  <GlassButton
                    primary
                    disabled={saving || sanitizeBoardName(nameModal.value).length === 0}
                    label={t("common.save")}
                    onTap={() => void handleCreateOrRename()}
                  />
                </View>
              </View>
            </View>
          </View>
        ) : null}

        {toast}
      </View>
    );
  }

  // -------------------------------------------------------------------------
  // Render: Boards List View
  // -------------------------------------------------------------------------

  return (
    <View layout={{ flex: 1, paddingTop: frame.scrollTop }}>
      <ScrollView layout={{ flex: 1 }}>
        <ScrollViewContent
          layout={{
            paddingHorizontal: 16,
            paddingTop: 8,
            paddingBottom: (keyboard > 0 ? keyboard + frame.metrics.safeBottom : frame.scrollBottom) + 24,
            gap: 12,
          }}
        >
          {/* Header Row */}
          <View layout={{ flexDirection: "row", alignItems: "center", gap: 10 }}>
            <View layout={{ flex: 1 }}>
              {frame.titleInContent ? (
                <Label role="hero" oneLine color={palette.text}>
                  {t("nav.boards")}
                </Label>
              ) : (
                <Label role="meta" weight={600} oneLine color={palette.text2}>
                  {t("count.items", { count: formatCount(boards.length) })}
                </Label>
              )}
            </View>

            <Tap
              label={t("common.refresh")}
              disabled={boardsLoading}
              onTap={() => void store.loadBoards(true)}
              layout={{ width: 40, height: 40, alignItems: "center", justifyContent: "center" }}
              style={{ cornerRadius: 20, background: css(palette.ctl) }}
            >
              <SvgIcon name="sync" size={18} color={palette.text2} />
            </Tap>

            <Tap
              label={t("boards.new_board")}
              onTap={() => {
                if (!canEdit) {
                  notifyBlocked();
                  return;
                }
                setNameModal({ mode: "create", value: "" });
              }}
              layout={{
                height: 40,
                paddingHorizontal: 14,
                flexDirection: "row",
                alignItems: "center",
                gap: 6,
              }}
              style={{
                cornerRadius: 20,
                background: css(canEdit ? palette.accent : palette.ctl),
                opacity: canEdit ? 1 : 0.55,
              }}
            >
              <SvgIcon name="plus" size={16} color={canEdit ? palette.onAccent : palette.text3} />
              <Label role="meta" weight={600} oneLine color={canEdit ? palette.onAccent : palette.text3}>
                {t("boards.new_board")}
              </Label>
            </Tap>
          </View>

          {/* Status Notices */}
          {readOnlyMode ? (
            <View
              layout={{ padding: 12, flexDirection: "row", alignItems: "center", gap: 10 }}
              style={{ cornerRadius: 14, background: css(palette.panel) }}
            >
              <Pill label={t("lock.read_only_mode")} tone="warn" />
              <View layout={{ flex: 1 }}>
                <Label role="meta" lines={2} color={palette.text2}>
                  {t("boards.read_only_notice")}
                </Label>
              </View>
            </View>
          ) : isOffline ? (
            <View
              layout={{ padding: 12, flexDirection: "row", alignItems: "center", gap: 10 }}
              style={{ cornerRadius: 14, background: css(palette.panel) }}
            >
              <Pill label={t("sync.offline")} tone="neutral" />
              <View layout={{ flex: 1 }}>
                <Label role="meta" lines={2} color={palette.text2}>
                  {t("boards.offline_notice")}
                </Label>
              </View>
            </View>
          ) : null}

          {/* Board Cards */}
          {boards.length === 0 ? (
            <View layout={{ marginTop: 28 }}>
              <EmptyState
                title={t("boards.empty_title")}
                detail={t("boards.empty_detail")}
                action={
                  canEdit ? (
                    <GlassButton
                      primary
                      label={t("boards.new_board")}
                      onTap={() => setNameModal({ mode: "create", value: "" })}
                    />
                  ) : undefined
                }
              />
            </View>
          ) : (
            boards.map((board) => {
              const previewSeen = new Set<string>();
              const previewItems: { readonly key: string; readonly item: PhoenixItem }[] = [];
              for (const entry of board.items) {
                if (previewItems.length >= 3) break;
                if (isStickyNoteItem(entry) || isLocked(entry.item_id) || previewSeen.has(entry.item_id)) continue;
                const found = store.getItem(entry.item_id);
                if (!found || found.trashed) continue;
                previewSeen.add(entry.item_id);
                previewItems.push({ key: entry.id, item: found });
              }
              const noteCount = board.items.filter(isStickyNoteItem).length;
              const metaParts = [
                t("count.items", { count: formatCount(board.items.length) }),
                noteCount > 0 ? t("boards.note_count", { count: formatCount(noteCount) }) : "",
                board.updated_at_ms > 0 ? formatAgo(board.updated_at_ms) : "",
              ].filter(Boolean);
              const cardLabel = [board.name, ...metaParts].join(", ");

              return (
                <View
                  key={board.id}
                  layout={{ padding: 12, gap: 10 }}
                  style={{ cornerRadius: 16, cornerCurve: "continuous", background: css(palette.panel) }}
                >
                  <Tap
                    label={cardLabel}
                    onTap={() => {
                      void triggerHaptic("selection");
                      setActiveBoardId(board.id);
                    }}
                    layout={{ gap: 10 }}
                  >
                    {/* Preview Strip */}
                    <View
                      layout={{ height: 92, flexDirection: "row", gap: 6, overflow: "hidden" }}
                      style={{
                        cornerRadius: 12,
                        background: board.background_hex ?? css(palette.ctlStrong),
                      }}
                    >
                      {previewItems.length > 0 ? (
                        previewItems.map(({ key, item: preview }) => (
                          <View
                            key={key}
                            layout={{ flex: 1, height: 92, overflow: "hidden" }}
                            style={{ cornerRadius: 8 }}
                          >
                            <Thumb item={preview} fullResolution={false} badges={false} cornerRadius={8} height={92} />
                          </View>
                        ))
                      ) : (
                        <View layout={{ flex: 1, alignItems: "center", justifyContent: "center", gap: 4 }}>
                          <SvgIcon name="shape" size={22} color={palette.text3} />
                          <Label role="micro" color={palette.text3}>
                            {board.items.length > 0 ? t("inspector.notes") : t("empty.no_items")}
                          </Label>
                        </View>
                      )}
                    </View>

                    {/* Title + Metadata */}
                    <View layout={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
                      <View layout={{ flex: 1 }}>
                        <Label role="body" weight={600} oneLine color={palette.text}>
                          {board.name}
                        </Label>
                        <Label role="meta" oneLine color={palette.text3} marginTop={2}>
                          {metaParts.join(" · ")}
                        </Label>
                      </View>
                      <SvgIcon name="chevron-right" size={16} color={palette.text3} />
                    </View>
                  </Tap>

                  {/* Card Footer Actions */}
                  <View layout={{ height: 1 }} style={{ background: css(palette.hair) }} />
                  <View
                    layout={{
                      flexDirection: "row",
                      alignItems: "center",
                      justifyContent: "flex-end",
                      gap: 8,
                    }}
                  >
                    <Tap
                      label={`${t("common.rename")} ${board.name}`}
                      onTap={() => {
                        if (!canEdit) {
                          notifyBlocked();
                          return;
                        }
                        setNameModal({ mode: "rename", board, value: board.name });
                      }}
                      layout={{
                        height: 36,
                        paddingHorizontal: 12,
                        flexDirection: "row",
                        alignItems: "center",
                        gap: 5,
                      }}
                      style={{ cornerRadius: 12, background: css(palette.ctl), opacity: canEdit ? 1 : 0.5 }}
                    >
                      <SvgIcon name="compose" size={14} color={palette.text2} />
                      <Label role="micro" weight={500} oneLine color={palette.text2}>
                        {t("common.rename")}
                      </Label>
                    </Tap>

                    <Tap
                      label={`${t("common.delete")} ${board.name}`}
                      onTap={() => void handleDeleteBoard(board)}
                      layout={{
                        height: 36,
                        paddingHorizontal: 12,
                        flexDirection: "row",
                        alignItems: "center",
                        gap: 5,
                      }}
                      style={{ cornerRadius: 12, background: css(palette.ctl), opacity: canEdit ? 1 : 0.5 }}
                    >
                      <SvgIcon name="trash" size={14} color={canEdit ? palette.danger : palette.text3} />
                      <Label role="micro" weight={500} oneLine color={canEdit ? palette.danger : palette.text3}>
                        {t("common.delete")}
                      </Label>
                    </Tap>
                  </View>
                </View>
              );
            })
          )}
        </ScrollViewContent>
      </ScrollView>

      {/* Create / Rename Board Modal */}
      {nameModal ? (
        <View
          layout={{
            position: "absolute",
            top: frame.scrollTop,
            left: 0,
            right: 0,
            bottom: 0,
            padding: 20,
            paddingBottom: (keyboard > 0 ? keyboard + frame.metrics.safeBottom : frame.scrollBottom) + 20,
            justifyContent: "center",
            alignItems: "center",
          }}
          style={{ background: "rgba(0, 0, 0, 0.52)" }}
        >
          <View
            layout={{ width: Math.min(400, Math.max(260, frame.width - 40)), padding: 18, gap: 12 }}
            style={{ background: css(palette.panel), cornerRadius: 20, cornerCurve: "continuous" }}
          >
            <Label role="title" weight={600} oneLine color={palette.text}>
              {nameModal.mode === "create" ? t("boards.new_board") : t("boards.rename_board")}
            </Label>
            <Field
              inset
              value={nameModal.value}
              onChange={(value) => setNameModal({ ...nameModal, value })}
              placeholder={t("boards.name_placeholder")}
              onSubmit={() => void handleCreateOrRename()}
            />
            <View layout={{ flexDirection: "row", gap: 10 }}>
              <View layout={{ flex: 1 }}>
                <GlassButton label={t("common.cancel")} onTap={() => setNameModal(null)} />
              </View>
              <View layout={{ flex: 1 }}>
                <GlassButton
                  primary
                  disabled={saving || sanitizeBoardName(nameModal.value).length === 0}
                  label={t("common.save")}
                  onTap={() => void handleCreateOrRename()}
                />
              </View>
            </View>
          </View>
        </View>
      ) : null}

      {toast}
    </View>
  );
}
