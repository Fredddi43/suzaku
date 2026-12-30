import { activateCameraBackup, forgetCameraBackup, stopCameraBackup, type BackupDestination } from "./cameraBackup.ts";
import { tr, useT, type TranslationKey } from "../i18n/index.ts";
import { setPluginSession } from "../plugins/index.ts";
import { ExifInfoCache } from "./exifCache.ts";
import { errorText, failureText, localizedError, sameText, showText, type MessageText } from "./errorText.ts";
import {reconcileHistory,changes,batchProgress} from "./batch.ts";
import {intent} from "./listDelta.ts";
import { desktopQuery } from "./search.ts";
import { purgePersistedTagMetadata, recoverTransfers } from "./offline.ts";
import { resolveShareMediaSource, type ShareSourceResolution } from "./sharePrivacy.ts";
import { withUpdatedTagParent } from "./tagHierarchy.ts";
import {
  READ_ONLY_MESSAGE,
  announceReadOnly,
  isReadOnlyError,
  latchIfReadOnlyResult,
  runReadOnlyGuardedWrite,
} from "./readOnly.ts";
import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Application } from "nitro-ui-renderer";
import type { ImageLoader } from "nitro-ui-renderer/hybrids";
import { PhoenixClient, SuzakuApiError, NetworkError, clearImageLoaders, createMemoryImageLoader, deleteCachedThumbnails, evictImageLoaders, evictThumbnailLoader, flushRecentThumbnailCache, invalidateResetThumbnail, mediaPath, pinnedFolderSubtreeIds, prefetchThumbnailBytes, resetRecentThumbnailCache, setMediaDiskHints, type CaptureFrameResult, type ItemUpdate, type PendingUpload, type ResetThumbnailResult } from "./api.ts";
import type { CaptureFrameMode } from "./videoPowerTools.ts";
import {
  HEALTH_PROBE_TIMEOUT_MS,
  HealthReachabilityGate,
  OFFLINE_GRACE_MS,
  OfflineGraceController,
  TRANSIENT_RETRY_DELAYS_MS,
  abortableSleep,
  isTransientNetworkError,
  retryTransientNetwork,
  runStagedConnect,
} from "./connectionHealth.ts";
import { SAMPLE_ITEMS as DEMO_ITEMS, SAMPLE_FOLDERS as DEMO_FOLDERS, SAMPLE_TRASH, SAMPLE_MOVIES } from "./sample.ts";
import { demoAssistant, applyDemoChanges, undoDemoChanges, type DemoChange } from "./demo.ts";
import { browseItems, clampColumns, clampCompactColumns, clampWideColumns, folderSubtreeIds, retainNewest, nextSort, pairingSettings, withStar, withTag, itemsInFolder, legacySortFrom, sortFromLegacy,
  type BrowseOptions, type ConnectionSettings, type DisplayMode, type DisplayPrefs, type FilterId, type Orientation, type ColorFamily, type SortId, type ThumbnailAspect } from "./logic.ts";
import {
  addLibraryItemsToBoard,
  createBoardSaveQueue,
  isBoardItemCurrentlyLocked,
  isBoardItemProtectedForCache,
  loadCachedBoards,
  prepareLiveBoardsForEdit,
  purgeAllCachedBoards,
  purgeCachedBoards,
  purgeLockedItemsFromCachedBoards,
  stripLockedItemsFromBoards,
  syncDeleteBoard,
  syncLoadBoards,
  syncSaveBoard,
  type BoardDeleteResult,
  type BoardSaveQueue,
  type BoardWriteResult,
  type LiveBoardsEditPrep,
  type Moodboard,
} from "./boards.ts";
import {
  ITEM_PAGE_SIZE, blockingLockedFolder, classifyDeepLink, drainRelockedTrackedItems, isFolderPasswordProtectedInTree, lockedFolderSubtreeIds, normalizeServerUrl, parsePairingUri, type AssistantReply, type DeepLinkNoticeKey, type LibraryStats,
  type PairingTicket, type PhoenixFolder, type PhoenixItem, type PhoenixPlugin } from "./protocol.ts";
import {
  anchorFromComment,
  applyCommentAnchor,
  CommentsCache,
  CommentsSyncQueue,
  EMPTY_COMMENTS,
  type CommentAnchor,
  type CommentPatch,
  type ItemComment,
} from "./comments.ts";
import { applyItemUpdate, folderPageFromItems, loadFolderPage as pageFolder, OfflineLibrary, MAX_RESULT_ITEMS, protectedFolderSubtreeIds, reconcileSyncWindow,
  type FolderPage, type FolderPageOptions, type PinProgress, type QueueEntry } from "./offline.ts";
import { sameImageEdit } from "./imageEdit.ts";
import { listPage } from "./listPaging.ts";
import { wifiOnly, rollbackTransfer, waitingForWifi, demoVideo, clearCache, getCacheFileUri, subscribeBackground } from "./nativeBridge.ts";
import { subscribeToOpenURL } from "./linking.ts";
import {
  beginSessionConnect,
  forgetDesktopProfile,
  resetSessionConnectRefs,
  type SessionConnectRefs,
} from "./sessionLifecycle.ts";
import {
  checkLibraryFingerprint,
  loadBearerToken,
  loadPersisted,
  loadProfiles,
  loadProfileToken,
  removeProfile as removeStoredProfile,
  saveCollectionSort,
  savePreferences,
  saveProfile,
  saveSettings,
  saveStudioPrefs,
  storage,
} from "./storage.ts";
import { assistantActivity, changeHistory, insertThread, latestApplied, loadThreads, outstanding,
  type Receipt, revertAfter, saveThreads, sortThreads, withProposalStatus } from "./threads.ts";
import {
  allSmartFolderPresets,
  collectionQueryKey,
  compileCollectionQuery,
  duplicateClustersFromItems,
  pickRandomFolder,
  serverOrderBy,
  pickRandomImage,
  reconcileSidebarCounts,
  SequenceRegistry,
  sidebarCountsFromItems,
  syncDeleteSmartFolder,
  syncSaveSmartFolder,
  tagSummariesFromItems,
  type SmartFolderSyncResult,
} from "./collections/index.ts";
import type {
  CollectionPage,
  CollectionQuery,
  CollectionSort,
  DesktopProfileSummary,
  DuplicateCluster,
  SidebarCounts,
  SmartFolderPreset,
  StudioPreferences,
  TagSummaryEntry,
  ThemeChoice,
  ViewerSequence,
} from "./studioContracts.ts";

const isFolderLockError = (error: unknown) =>
  error instanceof SuzakuApiError && error.status === 403 && /password-locked|folder password/i.test(error.message);
/** The edit the viewer makes by itself when a picture opens. */
const marksSeenOnly = (update: ItemUpdate) => Object.keys(update).every(key => key === "seen");
const accessDenied = (error: unknown) =>
  error instanceof SuzakuApiError && (error.status === 401 || (error.status === 403 && !isFolderLockError(error)));
const describe = (error: unknown): string | MessageText => accessDenied(error)
  ? { key: "error.check_access_code" }
  : errorText(error);

/** Outcome of an import: only `uploaded` means the server has the file. */
export interface UploadResult {
  readonly status: "uploaded" | "queued" | "failed";
  readonly error?: string;
  /** Why a queued upload is waiting: no connection, or the server is refusing/failing for now. */
  readonly reason?: "offline" | "server";
}
export interface CacheClearResult { readonly ok: boolean; readonly message: string }

export type ConnectionStatus = "demo" | "connecting" | "connected" | "offline" | "error";

export interface AssistantMessage extends AssistantReply {
  applying?: boolean;
  applied?: Receipt;
  id: string;
  role: "user" | "assistant";
  createdAt?: number;
}
export interface AssistantThread {
  readonly id: string;
  readonly title: string;
  readonly messages: readonly AssistantMessage[];
  readonly updatedAt: number;
}
export interface PhoenixState {
  readonly displayMode: DisplayMode;
  readonly thumbnailAspect: ThumbnailAspect;
  readonly showFilenames: boolean;
  readonly showMetadata: boolean;
  readonly showExtension: boolean;
  readonly showBadges: boolean;
  readonly includeSubfolders: boolean;
  readonly showSubfoldersStrip: boolean;
  readonly compactColumns: number;
  readonly wideColumns: number;
  readonly scheme: ThemeChoice;
  readonly wideSidebarCollapsed: boolean;
  readonly studioPrefs: StudioPreferences;
  readonly sortSpec: CollectionSort;
  readonly profiles: readonly DesktopProfileSummary[];
  readonly smartPresets: readonly SmartFolderPreset[];
  readonly backupDestination: BackupDestination | null;
  readonly libraryFingerprintChanged: { readonly previous: string; readonly current: string } | null;
  readonly orientation: Orientation | null;
  readonly colorFamily: ColorFamily | null;
  readonly selectedIds: readonly string[];
  readonly selectionMode: boolean;
  readonly assistantMessages: readonly AssistantMessage[];
  readonly assistantThreads: readonly AssistantThread[];
  readonly activeAssistantThreadId: string;
  readonly assistantBusy: boolean;
  readonly lastChangeSetId: string | null;
  readonly undoableProposalId: string | null;
  readonly pinnedFolderIds: readonly string[];
  pinnedBytes(folderId:string):number;
  readonly pinProgress: PinProgress | null;
  readonly pendingPinFolderIds: readonly string[];
  readonly pendingQueue: readonly QueueEntry[];
  readonly lastSyncedAt: number;
  readonly serverUrl: string;
  readonly bearerToken: string;
  readonly demoMode: boolean;
  /** Stable for one session. Invalidates immediately on reset, even before React renders. */
  readonly isCurrentSession: () => boolean;
  readonly connectionStatus: ConnectionStatus;
  readonly indexedFiles: number;
  readonly indexStatus:string;
  readonly indexReady: boolean;
  readonly connectionMessage: string;
  /** The catalog key of `connectionMessage`, for code that depends on which message it is. */
  readonly connectionMessageKey: TranslationKey | null;
  readonly folders: readonly PhoenixFolder[];
  readonly unseenByFolder: ReadonlyMap<string,number>;
  readonly items: readonly PhoenixItem[];
  /** Trashed items, newest first (`items` never holds them). Refreshed by `loadTrash`. */
  readonly trashedItems: readonly PhoenixItem[];
  readonly plugins: readonly PhoenixPlugin[];
  readonly libraryStats: LibraryStats;
  /** True when Suzaku Desktop Read-Only Mode is active or recently returned 423 Locked. */
  readonly readOnlyMode: boolean;
  /** Reference moodboards for the active library (synced or offline cache). */
  readonly boards: readonly Moodboard[];
  readonly boardsLoading: boolean;
  readonly boardsOffline: boolean;
  readonly columns: number;
  readonly filter: FilterId;
  readonly sort: SortId;
  readonly searchQuery: string;
  readonly searchFolderScope: { readonly folderId: string; readonly name: string } | null;
  readonly anyTags:boolean;
  setAnyTags(any:boolean):void;
  readonly editRevision:number;
  readonly commentsRevision:number;
  readonly folderLockRevision: number;
  refreshImageEdit(id:string):Promise<void>;
  readonly refine:import("./refine.ts").Refine;
  setRefine(value:import("./refine.ts").Refine):void;
  readonly selectedFolderId: string | null;
  readonly inboxRevision: number;
  readonly pendingPairing: PairingTicket | null;
  readonly linkNotice: { readonly id: number; readonly key: DeepLinkNoticeKey } | null;
  readonly hasMore: boolean;
  readonly loadingMore: boolean;
}

export interface PhoenixActions {
  /** Merges into the persisted display options (columns are clamped to 2..5). */
  setDisplay(patch: Partial<DisplayPrefs>): void;
  setStudioPrefs(patch: Partial<StudioPreferences>): void;
  setSort(value: SortId): void;
  setSortSpec(value: CollectionSort): void;
  readPage(query: CollectionQuery, cursor?: string | null, limit?: number): Promise<CollectionPage>;
  readCounts(): Promise<SidebarCounts>;
  readTagPage(term?: string, cursor?: string | null, limit?: number): Promise<{ readonly entries: readonly TagSummaryEntry[]; readonly nextCursor: string | null }>;
  /** Sets or clears a tag's parent on the desktop (`POST /api/tag/parent`), guarded by Read-Only Mode. */
  setTagParent(tag: string, parent: string | null): Promise<{ readonly ok: boolean; readonly message?: string; readonly readOnly?: boolean }>;
  readDuplicatePage(cursor?: string | null, limit?: number): Promise<{ readonly clusters: readonly DuplicateCluster[]; readonly nextCursor: string | null }>;
  registerSequence(sequence: ViewerSequence, meta?: { readonly query?: CollectionQuery; readonly previousCursor?: string | null; readonly nextCursor?: string | null }): ViewerSequence;
  extendSequence(key: string, direction: "next" | "previous"): Promise<ViewerSequence | null>;
  savePreset(preset: SmartFolderPreset, options?: { readonly localOnly?: boolean }): Promise<SmartFolderSyncResult>;
  deletePreset(presetId: string): Promise<SmartFolderSyncResult>;
  switchProfile(profileId: string): Promise<void>;
  removeProfile(profileId: string): Promise<void>;
  confirmLibraryFingerprintChange(): Promise<void>;
  randomFolder(excludeId?: string | null): PhoenixFolder | null;
  randomImage(excludeId?: string | null): Promise<PhoenixItem | null>;
  setOrientation(value: Orientation | null): void;
  setColorFamily(value: ColorFamily | null): void;
  setSelectionMode(value: boolean): void;
  toggleSelectItem(id: string): void;
  selectAllVisible(ids?: readonly string[]): void;
  clearSelection(): void;
  batchSetRating(star: number): void;
  batchToggleFavourite(): boolean;
  batchAddTag(tag: string): void;
  /** Adds every selected item to `folderId` (items already in it are left alone). */
  batchAddToFolder(folderId: string): void;
  /** Moves the selected items to the Trash and returns their ids (for Undo). */
  batchTrash(): readonly string[];
  /** Restores the selected (trashed) items. */
  batchRestore(): boolean;
  /** Moves items to the Trash. */
  /** `false` when Read-Only Mode refused it, so nothing moved. */
  trashItems(ids: readonly string[]): boolean;
  /** Takes items out of the Trash (`updateItem(id, { trash: false })`). */
  restoreItems(ids: readonly string[]): boolean;
  /** Re-reads the Trash: the offline index, then the paired desktop. */
  loadTrash(): Promise<void>;
  /** `false` when Read-Only Mode refused it, so nothing changed (also for `editMany`). */
  updateItem(id: string, fields: ItemUpdate): boolean;
  editMany(ids:readonly string[], patch:(item:PhoenixItem)=>ItemUpdate|undefined):boolean;
  saveCopy(id:string,edit:import("./imageEdit.ts").ItemEdit,options?:import("./api.ts").CopyOptions):Promise<boolean>;
  markSeen(id: string): void;
  loadComments(itemId: string): Promise<readonly ItemComment[]>;
  loadItemExif(itemId: string): Promise<import("./protocol.ts").CameraExifInfo | null>;
  loadItemOcrText?(itemId: string): Promise<string | null>;
  addComment(itemId: string, annotation: string, anchor?: CommentAnchor): Promise<ItemComment | null>;
  updateComment(itemId: string, commentId: string, change: { readonly annotation?: string; readonly anchor?: CommentAnchor }): Promise<ItemComment | null>;
  removeComment(itemId: string, commentId: string): Promise<boolean>;
  sendAssistantPrompt(text: string): Promise<void>;
  stopAssistantReply?(): void;
  applyAssistantProposal(proposalId: string): Promise<void>;
  dismissAssistantProposal(proposalId: string): void;
  newAssistantChat(): void;
  switchAssistantThread(threadId: string): void;
  renameAssistantThread(threadId: string, title: string): void;
  deleteAssistantThread(threadId: string): boolean;
  /** Puts a just-deleted chat back (the Undo toast); `activate` also reopens it, but only while the user is still in the chat that replaced it, untouched. */
  restoreAssistantThread(thread: AssistantThread, activate?: boolean): void;
  forkAssistantThread(messageId: string): void;
  editAssistantMessage(messageId: string, newText: string): Promise<void>;
  regenerateAssistantMessage(messageId: string): Promise<void>;
  deleteAssistantMessage(messageId: string): boolean;
  revertAssistantToMessage(messageId: string): Promise<boolean>;
  undoLastChangeSet(proposalId: string): Promise<void>;
  prefetchMedia(id: string, kind?: "thumbnail" | "original", signal?: AbortSignal): Promise<unknown> | void;
  pinFolderOffline(folderId: string, progress?: (value: PinProgress) => void): Promise<void>;
  cancelPinFolder(folderId: string): void;
  unpinFolderOffline(folderId: string): Promise<void>;
  unlockFolder(folderId: string, password: string): Promise<void>;
  lockFolder(folderId: string): Promise<void>;
  loadBoards(force?: boolean): Promise<readonly Moodboard[]>;
  prepareBoardsForEdit(): Promise<LiveBoardsEditPrep>;
  saveBoard(board: Moodboard): Promise<BoardWriteResult>;
  deleteBoard(boardId: string): Promise<BoardDeleteResult>;
  addItemsToBoard(boardId: string, itemIds: readonly string[]): Promise<BoardWriteResult>;
  uploadItem(upload: PendingUpload): Promise<UploadResult>;
  /** Wipes cached media and re-queues pinned folders for download. Queued upload payloads are kept. */
  clearDiskCache(): Promise<CacheClearResult>;
  syncNow(): Promise<void>;
  flushQueue(): Promise<void>;
  discardQueued(key: number): void;
  retryQueued(key: number): Promise<void>;
  searchIndex(options?: BrowseOptions, limit?: number, current?: () => boolean): Promise<PhoenixItem[]>;
  originalLoader(id: string): ImageLoader | undefined;
  mediaSource(id: string, kind?: "original" | "thumbnail"): Promise<{url: string; bearerToken: string} | null>;
  shareMediaSource(item: Pick<PhoenixItem, "id" | "kind" | "ext">, stripLocation?: boolean): Promise<ShareSourceResolution>;
  searchOffline(options?: BrowseOptions, limit?: number): PhoenixItem[];

  readonly hasDesktop: boolean;
  readonly needsAccessCode: boolean;
  readonly pairingNotSaved: boolean;
  setColumns(value: number): void;
  setFilter(value: FilterId): void;
  cycleSort(): void;
  setSearchQuery(value: string): void;
  setSearchFolderScope(scope: { readonly folderId: string; readonly name: string } | null): void;
  selectFolder(id: string | null): void;
  /** Validates, connects to and syncs the typed server settings. */
  connect(): Promise<void>;
  rememberDesktop(): Promise<void>;
  /** Parses a pasted pairing link and opens the confirmation banner. */
  submitPairingUri(raw: string): boolean;
  /**
   * Applies a pairing ticket: replaces the server URL AND the bearer token (empty for a
   * tokenless ticket), leaves demo mode and connects.
   */
  applyPairing(ticket: PairingTicket): Promise<void>;
  /** Applies the pending pairing ticket after the user confirmed the banner. */
  confirmPairing(): Promise<void>;
  cancelPairing(): void;
  dismissLinkNotice(): void;
  useDemo(): void;
  archiveMonths(): Promise<number[]>;
  archivePage(options:BrowseOptions, offset:number, limit:number): Promise<PhoenixItem[] | null>;
  loadMore(): Promise<void>;
  /** Fetches a folder's items (live mode) in ONE request, optionally including its subfolders. */
  loadFolder(id: string, options?: { includeSubfolders?: boolean }): Promise<void>;
  /**
   * One page of a folder's own items (never the newest-4096 library window): from the server
   * when online, else a scan of the whole offline index. Items may include ones with a pending
   * trash edit; resolve them through `getItem` and drop trashed ones.
   */
  loadFolderPage(folderId: string, options: FolderPageOptions): Promise<FolderPage>;
  /** Fetches keyword matches (live mode) so search covers the whole library. */
  /** A real edit on a desktop with batch status resolves once the batch settles; `onProgress` follows it. */
  updateMatching(query:import("./batch.ts").BatchRequest,onProgress?:(status:import("./protocol.ts").ChangeSetStatus)=>void):Promise<import("./batch.ts").BatchResult>;
  batchStatus(key:string):Promise<import("./protocol.ts").ChangeSetStatus|null>;
  undoBatch(key:string,onProgress?:(status:import("./protocol.ts").ChangeSetStatus)=>void):Promise<number>;
  searchSimilar(id: string, controller: AbortController, limit?: number): Promise<PhoenixItem[] | undefined>;
  searchRemote(query: string, offset?: number, current?: () => boolean, sortSpec?: CollectionSort): Promise<readonly PhoenixItem[]>;
  setRating(id: string, star: number): void;
  toggleFavourite(id: string): void;
  updateAnnotation(id: string, text: string): void;
  addTag(id: string, tag: string): boolean;
  /** Thumbnail loader for an item, or `undefined` for demo items (painted from palettes). */
  thumbnailLoader(id: string, cache?: boolean, revision?: number): ImageLoader | undefined;
  pdfPageLoader?(id: string, page: number, cache?: boolean): ImageLoader | undefined;
  pdfInfo?(id: string): Promise<{ readonly pageCount: number } | null>;
  /** True when `id` belongs to any password-protected folder subtree. */
  isItemProtected?(id: string): boolean;
  isItemLocked?(id: string): boolean;
  /** Fetches a strictly in-memory scrub preview JPEG loader for `(id, atMs)`. Never touches disk. */
  fetchScrubPreviewFrame?(id: string, atMs: number, signal?: AbortSignal): Promise<ImageLoader | null>;
  /** Captures the current video frame as a custom video poster (`"thumbnail"`) or a new PNG item (`"newItem"`). */
  captureVideoFrame?(id: string, positionMs: number, mode: CaptureFrameMode): Promise<CaptureFrameResult>;
  /** Resets any custom thumbnail or video-cover override back to the default generated cover. */
  resetItemThumbnail?(id: string): Promise<ResetThumbnailResult>;
  getItem(id: string): PhoenixItem | undefined;
}

export interface PhoenixBackgroundState {
  readonly indexedFiles: number;
  readonly indexStatus: string;
  readonly pinProgress: PinProgress | null;
}

export interface PhoenixAssistantState {
  readonly assistantMessages: readonly AssistantMessage[];
  readonly assistantThreads: readonly AssistantThread[];
  readonly activeAssistantThreadId: string;
  readonly assistantBusy: boolean;
  readonly lastChangeSetId: string | null;
  readonly undoableProposalId: string | null;
}

type Store = PhoenixState & PhoenixActions;
export type PhoenixCoreStore = Omit<Store, keyof PhoenixBackgroundState | keyof PhoenixAssistantState>;
type Session = {
  connecting?: boolean;
  probing?: boolean;
  probeAbort?: AbortController;
  needsAccessCode?: boolean;
  history?: boolean;
  readingHistory?: boolean;
  pinRetryAfter?: number;
  resuming?: boolean;
  directoryPending?: boolean;
  directoryRetryTimer?: ReturnType<typeof setTimeout>;
  directoryRetryDelayMs?: number;
  client: PhoenixClient;
  index: OfflineLibrary;
  online: boolean;
  offset: number;
  failed?: boolean;
};
const StoreContext = createContext<Store | null>(null);
const PhoenixCoreContext = createContext<PhoenixCoreStore | null>(null);
const PhoenixBackgroundContext = createContext<PhoenixBackgroundState | null>(null);
const PhoenixAssistantContext = createContext<PhoenixAssistantState | null>(null);
const EMPTY_PLUGINS: readonly PhoenixPlugin[] = [];
const demoStats: LibraryStats = { name: "Demo library", totalItems: DEMO_ITEMS.length, folderCount: DEMO_FOLDERS.length, tagGroupCount: 4,
  tagGroups: [
    { name: "Collection", color: "#339079", tags: DEMO_FOLDERS.filter(f => f.parentId === null).map(f => f.name.toLowerCase()) },
    { name: "Creator", color: "#737ace", tags: [...new Set(DEMO_FOLDERS.filter(f => f.parentId && f.childCount).map(f => f.name))] },
    { name: "Light", color: "#c08c32", tags: ["Warm light","Cool light"] },
    { name: "Purpose", color: "#c85d32", tags: ["Portfolio","Reference"] },
  ],
};
const emptyStats: LibraryStats = { name: "", totalItems: 0, folderCount: 0, tagGroupCount: 0 };

export function PhoenixProvider({ children }: { children: ReactNode }) {
  const initial = useMemo(loadPersisted, []);
  const [settings, setSettings] = useState<ConnectionSettings>(initial.settings);
  const settingsRef = useRef(settings);
  settingsRef.current = settings;
  const [demoMode, setDemoMode] = useState(initial.settings.demoMode);
  const demoRef = useRef(demoMode);
  const [restoringSaved, setRestoringSaved] = useState(!initial.settings.demoMode && !!initial.settings.serverUrl);
  const [status, setStatus] = useState<ConnectionStatus>(demoMode ? "demo" : "connecting");
  const statusRef = useRef(status);
  statusRef.current = status;
  const t = useT();
  const [message, setMessageText] = useState<string | MessageText>("");
  const setMessage = useCallback((next: string | MessageText) =>
    setMessageText(previous => sameText(previous, next) ? previous : next), []);
  const [pairingNotSaved, setPairingNotSaved] = useState(false);
  const [items, setItems] = useState<readonly PhoenixItem[]>(demoMode ? DEMO_ITEMS : []);
  const [trashedItems, setTrashState] = useState<readonly PhoenixItem[]>(demoMode ? SAMPLE_TRASH : []);
  const trashRef = useRef(trashedItems);
  const setTrash = useCallback((value: readonly PhoenixItem[]) => { trashRef.current = value; setTrashState(value); }, []);
  const [unseenByFolder,setUnseen] = useState(new Map<string,number>());
  const [folders, setFolders] = useState<readonly PhoenixFolder[]>(demoMode ? DEMO_FOLDERS : []);
  const [stats, setStats] = useState(demoMode ? demoStats : emptyStats);
  const [studioPrefs, setStudioPrefsState] = useState<StudioPreferences>(initial.studio);
  const studioPrefsRef = useRef(studioPrefs);
  studioPrefsRef.current = studioPrefs;
  const [sortSpec, setSortSpecState] = useState<CollectionSort>(initial.sortSpec);
  const [profiles, setProfiles] = useState<DesktopProfileSummary[]>(() => loadProfiles());
  const [backupDestination, setBackupDestination] = useState<BackupDestination | null>(null);
  const [libraryFingerprintChanged, setLibraryFingerprintChanged] = useState<{ readonly previous: string; readonly current: string } | null>(null);
  const [presetRevision, bumpPresets] = useState(0);
  const sequencesRef = useRef<SequenceRegistry | null>(null);
  if (sequencesRef.current === null) sequencesRef.current = new SequenceRegistry();

  const sort = legacySortFrom(sortSpec);
  const display: DisplayPrefs = useMemo(() => ({
    displayMode: studioPrefs.displayMode,
    columns: studioPrefs.compactColumns,
    thumbnailAspect: studioPrefs.aspect,
    showFilenames: studioPrefs.showNames,
    showMetadata: studioPrefs.showMeta,
    showBadges: studioPrefs.showBadges,
    showSubfoldersStrip: studioPrefs.showSubfolderStrip,
    sort,
  }), [studioPrefs, sort]);
  const { columns, displayMode, thumbnailAspect, showFilenames, showMetadata, showBadges, showSubfoldersStrip } = display;
  const setStudioPrefs = useCallback((patch: Partial<StudioPreferences>) => setStudioPrefsState(current => ({
    ...current,
    ...patch,
    compactColumns: patch.compactColumns !== undefined ? clampCompactColumns(patch.compactColumns) : current.compactColumns,
    wideColumns: patch.wideColumns !== undefined ? clampWideColumns(patch.wideColumns) : current.wideColumns,
  })), []);
  const setSortSpec = useCallback((value: CollectionSort | ((current: CollectionSort) => CollectionSort)) =>
    setSortSpecState(current => typeof value === "function" ? value(current) : value), []);
  const setDisplay = useCallback((patch: Partial<DisplayPrefs>) => {
    if (patch.sort !== undefined) setSortSpecState(sortFromLegacy(patch.sort));
    setStudioPrefsState(current => ({
      ...current,
      ...(patch.displayMode !== undefined ? { displayMode: patch.displayMode } : {}),
      ...(patch.columns !== undefined ? { compactColumns: clampColumns(patch.columns) } : {}),
      ...(patch.thumbnailAspect !== undefined ? { aspect: patch.thumbnailAspect } : {}),
      ...(patch.showFilenames !== undefined ? { showNames: patch.showFilenames } : {}),
      ...(patch.showMetadata !== undefined ? { showMeta: patch.showMetadata } : {}),
      ...(patch.showBadges !== undefined ? { showBadges: patch.showBadges } : {}),
      ...(patch.showSubfoldersStrip !== undefined ? { showSubfolderStrip: patch.showSubfoldersStrip } : {}),
    }));
  }, []);
  const setColumns = useCallback((value: number) => setStudioPrefs({ compactColumns: value }), [setStudioPrefs]);
  const setSort = useCallback((value: SortId | ((current: SortId) => SortId)) =>
    setSortSpecState(current => {
      const next = typeof value === "function" ? value(legacySortFrom(current)) : value;
      return sortFromLegacy(next);
    }), []);
  const [filter, setFilter] = useState(initial.filter);
  const [orientation, setOrientation] = useState<Orientation | null>(null);
  const [colorFamily, setColorFamily] = useState<ColorFamily | null>(null);
  const [refine,setRefine]=useState<import("./refine.ts").Refine>({});
  const [anyTags,setAnyTags]=useState(false);
  const [editRevision,bumpEdits]=useState(0);
  const [readOnlyLatched, setReadOnlyLatched] = useState(false);
  const [directoryAwaitingReadOnly, setDirectoryAwaitingReadOnly] = useState(false);
  const readOnlyRef = useRef(false);
  const [thumbnailRevisions, setThumbnailRevisions] = useState<Readonly<Record<string, number>>>({});
  const thumbnailRevisionsRef = useRef<Readonly<Record<string, number>>>(thumbnailRevisions);
  thumbnailRevisionsRef.current = thumbnailRevisions;
  const bumpThumbnailRevision = useCallback((id: string) => {
    setThumbnailRevisions((prev) => ({ ...prev, [id]: (prev[id] ?? 0) + 1 }));
  }, []);
  const [searchQuery, setSearchQuery] = useState("");
  const [searchFolderScope, setSearchFolderScope] = useState<{ readonly folderId: string; readonly name: string } | null>(null);
  const [selectedFolderId, selectFolder] = useState<string | null>(null);
  const [selectedIds, setSelectedIds] = useState<readonly string[]>([]);
  const [selectionMode, setSelectionMode] = useState(false);
  const [inboxRevision, refreshInbox] = useState(0);
  const [pendingPairing, setPendingPairing] = useState<PairingTicket | null>(null);
  const [linkNotice, setLinkNotice] = useState<{ readonly id: number; readonly key: DeepLinkNoticeKey } | null>(null);
  const [hasMore, setHasMore] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const chatLibrary = useRef<string | null>(initial.settings.demoMode ? "sample" : initial.settings.serverUrl);
  const [assistantThreads, setThreads] = useState<AssistantThread[]>(() => loadThreads(storage, chatLibrary.current, true));
  const saveAssistantThreads = useCallback((threads: readonly AssistantThread[], activeId: string | null) => {
    try { saveThreads(storage, chatLibrary.current, threads, activeId); } catch { /* Keep this session usable if disk is full. */ }
  }, []);
  const [activeAssistantThreadId, setActiveThreadId] = useState<string>(() => assistantThreads[0]?.id ?? "thread-1");
  const [assistantMessages, setMessagesState] = useState<AssistantMessage[]>(() => [...(assistantThreads[0]?.messages ?? [])]);
  const activeThreadIdRef = useRef(activeAssistantThreadId);
  activeThreadIdRef.current = activeAssistantThreadId;
  const threadsRef = useRef(assistantThreads);
  threadsRef.current = assistantThreads;
  const messagesRef = useRef(assistantMessages);
  messagesRef.current = assistantMessages;
  const setMessages = useCallback((update: AssistantMessage[] | ((prev: AssistantMessage[]) => AssistantMessage[]), verify = false) => {
    const next = typeof update === "function" ? update(messagesRef.current) : update;
    const tid = activeThreadIdRef.current;
    const updated = threadsRef.current.map(t => {
      if (t.id !== tid) return t;
      const firstUser = next.find(m => m.role === "user")?.text;
      const title = t.title === "New Chat" && firstUser ? firstUser.slice(0, 32) : t.title;
      return { ...t, title, messages: next, updatedAt: Date.now() };
    });
    if (verify) saveThreads(storage, chatLibrary.current, updated, tid, true);
    else saveAssistantThreads(updated, tid);
    messagesRef.current = next;
    setMessagesState(next);
    threadsRef.current = updated;
    setThreads(updated);
  }, [saveAssistantThreads]);
  const [assistantBusy, setBusy] = useState(false);
  const [pendingQueue, setQueue] = useState<QueueEntry[]>([]);
  const [pinnedFolderIds, setPins] = useState<string[]>([]);
  const [pendingPinFolderIds, setPendingPins] = useState<string[]>([]);
  const [pinProgress, setProgress] = useState<PinProgress | null>(null);
  const [lastSyncedAt, setLastSyncedAt] = useState(0);
  const [commentsRevision, setCommentsRevision] = useState(0);
  const [folderLockRevision, setFolderLockRevision] = useState(0);
  const folderLockRevisionRef = useRef(0);
  const bumpFolderLocks = useCallback((update: number | ((n: number) => number)) => {
    const next = typeof update === "function" ? update(folderLockRevisionRef.current) : update;
    folderLockRevisionRef.current = next;
    setFolderLockRevision(next);
  }, []);
  // Moodboards state (scoped cleanly for offline cache, library switch, and Read-Only 423 parity).
  const [boards, setBoards] = useState<readonly Moodboard[]>([]);
  const boardsRef = useRef<readonly Moodboard[]>(boards);
  boardsRef.current = boards;
  const [boardsLoading, setBoardsLoading] = useState(false);
  const [boardsOffline, setBoardsOffline] = useState(false);
  const boardsOfflineRef = useRef(false);
  boardsOfflineRef.current = boardsOffline;
  const boardsRequestSeq = useRef(0);
  const boardSaveQueueRef = useRef<BoardSaveQueue | null>(null);
  if (!boardSaveQueueRef.current) boardSaveQueueRef.current = createBoardSaveQueue();
  const ephemeralProtectedItemsRef = useRef<Map<string, PhoenixItem>>(new Map());
  const lastAutoRefreshRef = useRef(0);
  const commentsStorage = useMemo(
    () => ({
      getItem: (key: string) => storage.getString(key) ?? null,
      setItem: (key: string, value: string) => storage.set(key, value),
    }),
    [],
  );
  const commentsCacheRef = useRef<CommentsCache | null>(null);
  if (!commentsCacheRef.current) commentsCacheRef.current = new CommentsCache(commentsStorage);
  const commentsQueueRef = useRef<CommentsSyncQueue | null>(null);
  if (!commentsQueueRef.current) commentsQueueRef.current = new CommentsSyncQueue(commentsStorage);
  const commentsInFlightRef = useRef(new Map<string, Promise<readonly ItemComment[]>>());
  const commentsFetchedRef = useRef(new Map<string, readonly ItemComment[]>());
  const exifCacheRef = useRef<ExifInfoCache | null>(null);
  if (!exifCacheRef.current) exifCacheRef.current = new ExifInfoCache();
  const ocrTextCacheRef = useRef(new Map<string, string | null>());
  const seq = useRef(0);
  const trashVersion = useRef(0);
  const chatEpoch = useRef(0);
  const assistantAbortRef = useRef<AbortController | null>(null);
  const beginAssistantSignal = useCallback(() => {
    assistantAbortRef.current?.abort();
    const controller = new AbortController();
    assistantAbortRef.current = controller;
    return controller;
  }, []);
  /** The chat the user landed in after deleting the open one, so Undo can tell whether they have moved on. */
  const deleteFallback = useRef<{ readonly id: string; readonly messages: readonly AssistantMessage[] } | null>(null);
  const [activity] = useState(assistantActivity);
  const leaveChat = useCallback(() => {
    chatEpoch.current++;
    assistantAbortRef.current?.abort();
    assistantAbortRef.current = null;
    activity.leave();
    setBusy(activity.busy(chatLibrary.current));
  }, [activity]);
  const active = useRef<Session | null>(null);
  const connecting = useRef<Session | null>(null);
  const connectAbortRef = useRef<AbortController | null>(null);
  const switchAbortRef = useRef<AbortController | null>(null);
  const lastIndex = useRef<OfflineLibrary | null>(null);
  const paired = useRef<ConnectionSettings | null>(null);
  const healthGateRef = useRef<HealthReachabilityGate | null>(null);
  if (healthGateRef.current === null) healthGateRef.current = new HealthReachabilityGate();
  const retryDeferredDirectoryRef = useRef<((s: Session) => void) | null>(null);
  const sessionConnectRefs = useMemo<SessionConnectRefs<Session>>(() => ({
    get seq() { return seq.current; },
    set seq(v) { seq.current = v; },
    get active() { return active.current; },
    set active(v) { active.current = v; },
    get connecting() { return connecting.current; },
    set connecting(v) { connecting.current = v; },
    get connectAbort() { return connectAbortRef.current; },
    set connectAbort(v) { connectAbortRef.current = v; },
    get switchAbort() { return switchAbortRef.current; },
    set switchAbort(v) { switchAbortRef.current = v; },
    get retryDeferredDirectory() { return retryDeferredDirectoryRef.current; },
    set retryDeferredDirectory(v) { retryDeferredDirectoryRef.current = v; },
  }), []);
  const clearDirectoryRetry = useCallback((s: Session | null | undefined) => {
    if (s?.directoryRetryTimer !== undefined) {
      clearTimeout(s.directoryRetryTimer);
      s.directoryRetryTimer = undefined;
    }
  }, []);
  const offlineGraceRef = useRef<OfflineGraceController<Session> | null>(null);
  if (offlineGraceRef.current === null) {
    offlineGraceRef.current = new OfflineGraceController<Session>({
      graceMs: OFFLINE_GRACE_MS,
      onCommitOffline: (s, e) => {
        if (active.current !== s || s.needsAccessCode || isFolderLockError(e)) return;
        const netErr = e instanceof NetworkError ? e : new NetworkError(String(e));
        // Never commit "offline" while `/health` is reachable — distinguish a slow/timed-out
        // heavy endpoint from an actual offline network.
        void healthGateRef.current!.reportNetworkError(
          netErr,
          () => s.client.health(HEALTH_PROBE_TIMEOUT_MS),
          {
            onOffline: (err) => {
              if (active.current !== s || s.needsAccessCode || isFolderLockError(err)) return;
              clearDirectoryRetry(s);
              s.probeAbort?.abort();
              s.probeAbort = undefined;
              s.probing = false;
              s.online = false;
              setStatus("offline");
              setMessage(describe(err));
            },
            onReachable: () => {
              if (active.current !== s || s.needsAccessCode) return;
              offlineGraceRef.current?.recordSuccess(s);
              if (s.directoryPending) retryDeferredDirectoryRef.current?.(s);
            },
          },
        );
      },
    });
  }
  const noteOnlineSuccess = useCallback((s: Session) => {
    if (active.current !== s) return;
    offlineGraceRef.current?.recordSuccess(s);
    healthGateRef.current?.markOnline();
    if (s.probing) {
      s.probing = false;
      s.probeAbort?.abort();
      s.probeAbort = undefined;
    }
  }, []);
  const refreshRef = useRef<(s: Session) => Promise<void>>(async () => {});
  const applyDirectoryRef = useRef<
    (
      session: Session,
      generation: number,
      url: string,
      restore: boolean,
      snap: { readonly stats: LibraryStats; readonly folders: PhoenixFolder[]; readonly items?: readonly PhoenixItem[] },
      options?: { readonly isReconnectPoll?: boolean },
    ) => Promise<void>
  >(async () => {});
  const scheduleDirectoryRetryRef = useRef<
    (session: Session, generation: number, url: string, restore: boolean, isReconnectPoll: boolean) => void
  >(() => {});
  const currentItems = useRef(items);
  const initialMap = useMemo(() => new Map(initial.settings.demoMode ? DEMO_ITEMS.map(i => [i.id,i] as const) : []), [initial]);
  const itemMapRef = useRef(initialMap);
  const foldersRef = useRef(folders);
  foldersRef.current = folders;
  const paging = useRef(false);
  const proposals = useRef(new Map<string, DemoChange[]>());
  const serial = useRef(Date.now());
  const switchChatLibrary = useCallback((library: string | null) => {
    const previous = chatLibrary.current;
    chatLibrary.current = library;
    leaveChat();
    if (previous === library) return;
    deleteFallback.current = null;
    const threads = loadThreads(storage, library);
    const first = threads[0]!;
    activeThreadIdRef.current = first.id;
    threadsRef.current = threads;
    messagesRef.current = [...first.messages];
    setThreads(threads);
    setActiveThreadId(first.id);
    setMessagesState(messagesRef.current);
  }, [leaveChat]);
  const publish = useCallback((value: readonly PhoenixItem[]) => {
    currentItems.current = value;
    const map = new Map<string, PhoenixItem>();
    for (const item of value) map.set(item.id, item);
    itemMapRef.current = map;
    setItems(value);
  }, []);
  const merge = useCallback((page: readonly PhoenixItem[], session: Session, base = currentItems.current) => {
    if (active.current !== session) return;
    const next = new Map(base.map(i => [i.id, i]));
    const staleThumbs: string[] = [];
    for (const item of page) {
      const prev = next.get(item.id);
      if (
        prev &&
        item.modifiedAt !== undefined &&
        (prev.modifiedAt === undefined || item.modifiedAt > prev.modifiedAt)
      ) {
        staleThumbs.push(item.id);
      }
      next.set(item.id, item);
    }
    if (staleThumbs.length > 0) {
      evictImageLoaders(staleThumbs, session.client.baseUrl);
      void deleteCachedThumbnails(session.client.baseUrl, staleThumbs);
    }
    for (const entry of session.index.queue) if (entry.type === "edit" && !entry.error) {
      const item = next.get(entry.id);
      if (item) next.set(item.id, applyItemUpdate(item, entry.update));
    }
    publish(retainNewest([...next.values()].filter(i => !i.trashed), MAX_RESULT_ITEMS));
  }, [publish]);

  const clearSelection = useCallback(() => { setSelectedIds(ids => ids.length ? [] : ids); setSelectionMode(false); }, []);
  const reset = useCallback((demo: boolean, library: string | null = null) => {
    if (!library) stopCameraBackup();
    setBackupDestination(null);
    clearDirectoryRetry(active.current);
    clearDirectoryRetry(connecting.current);
    offlineGraceRef.current?.cancel();
    healthGateRef.current?.cancel();
    if (active.current) {
      active.current.probeAbort?.abort();
      active.current.probeAbort = undefined;
      active.current.probing = false;
    }
    resetSessionConnectRefs(sessionConnectRefs);
    setRestoringSaved(false);
    setDirectoryAwaitingReadOnly(false);
    setPairingNotSaved(false);
    clearImageLoaders();
    demoRef.current = demo;
    setDemoMode(demo);
    switchChatLibrary(demo ? "sample" : library);
    publish(demo ? DEMO_ITEMS : []);
    setTrash(demo ? SAMPLE_TRASH : []);
    setUnseen(new Map());
    setFolders(demo ? DEMO_FOLDERS : []);
    setStats(demo ? demoStats : emptyStats);
    setQueue([]); setPins([]); setPendingPins([]); setProgress(null); setLastSyncedAt(0);
    proposals.current.clear();
    commentsInFlightRef.current.clear();
    commentsFetchedRef.current.clear();
    exifCacheRef.current?.invalidate();
    ocrTextCacheRef.current.clear();
    sequencesRef.current?.clear();
    setLibraryFingerprintChanged(null);
    bumpFolderLocks(0);
    ephemeralProtectedItemsRef.current.clear();
    boardSaveQueueRef.current?.reset();
    boardsRequestSeq.current++;
    boardsRef.current = [];
    boardsOfflineRef.current = false;
    setBoards([]);
    setBoardsOffline(false);
    paging.current = false; setLoadingMore(false);
    clearSelection(); selectFolder(null); setAnyTags(false);setRefine({}); setSearchQuery(""); setSearchFolderScope(null); setHasMore(false);
    setOrientation(null); setColorFamily(null);
    setStatus(demo ? "demo" : "connecting"); setMessage("");
  }, [bumpFolderLocks, clearDirectoryRetry, clearSelection, publish, sessionConnectRefs, setTrash, switchChatLibrary]);

  const failureRef = useRef<(s: Session, e: unknown, elapsedMs?: number) => void>(() => {});
  const probeRecovery = useCallback(async (s: Session, restore = false) => {
    if (s.probing || active.current !== s || s.needsAccessCode) return;
    const generation = seq.current;
    const controller = new AbortController();
    s.probing = true;
    s.probeAbort = controller;
    const isCurrent = () => active.current === s && seq.current === generation && !controller.signal.aborted;
    try {
      if (s.online) {
        const health = await retryTransientNetwork(() => s.client.health(HEALTH_PROBE_TIMEOUT_MS, controller.signal), {
          delaysMs: TRANSIENT_RETRY_DELAYS_MS,
          isCurrent,
          signal: controller.signal,
        });
        if (!isCurrent()) return;
        if (!health.ok) throw localizedError("error.server_not_ready", undefined, text => new SuzakuApiError(text));
        noteOnlineSuccess(s);
        if (s.directoryPending) retryDeferredDirectoryRef.current?.(s);
        if (s.failed || s.index.queue.some(e => !e.error) || commentsQueueRef.current!.hasPending(s.client.baseUrl)) {
          void refreshRef.current(s);
        }
        return;
      }
      // Initial restore/reconnect already ran its primary retry schedule; give one last silent
      // staged check inside the remaining grace window before committing offline.
      await abortableSleep(TRANSIENT_RETRY_DELAYS_MS[0], controller.signal);
      if (!isCurrent() || !offlineGraceRef.current?.isPending(s)) return;
      await runStagedConnect({
        loadHealth: () => s.client.health(HEALTH_PROBE_TIMEOUT_MS, controller.signal),
        loadFirstPage: () => listPage(s.client, { limit: ITEM_PAGE_SIZE, offset: 0 }).then((r) => r.items),
        loadDirectory: () => s.client.fetchDirectory(90_000, controller.signal),
        isCurrent,
        signal: controller.signal,
        onFastOnline: ({ health, items: page }) => {
          if (!isCurrent()) return;
          noteOnlineSuccess(s);
          s.online = true;
          s.offset = Math.max(s.offset, page.length);
          s.index.setFrontPage(page);
          merge(page, s);
          setHasMore(page.length >= ITEM_PAGE_SIZE);
          setStatus("connected");
          setMessage({ key: "store.server_version", params: { version: health.version } });
        },
        onDirectory: async ({ items: page, stats: nextStats, folders: nextFolders }) => {
          await applyDirectoryRef.current(s, generation, s.client.baseUrl, restore, {
            stats: nextStats,
            folders: nextFolders,
            items: page,
          });
        },
        onDirectoryDeferred: () => {
          if (!isCurrent()) return;
          s.directoryPending = true;
          scheduleDirectoryRetryRef.current(s, generation, s.client.baseUrl, restore, false);
        },
      });
    } catch (error) {
      if (!isCurrent()) return;
      if (!isTransientNetworkError(error)) {
        failureRef.current(s, error);
      }
      // Transient NetworkError: allow OfflineGraceController's deadline to commit "offline".
    } finally {
      if (s.probeAbort === controller) {
        s.probeAbort = undefined;
        s.probing = false;
      }
    }
  }, [merge, noteOnlineSuccess]);

  const failure = useCallback((s: Session, e: unknown, elapsedMs = 0, restore = false) => {
    if (active.current !== s || s.needsAccessCode || isFolderLockError(e)) return;
    if (accessDenied(e)) {
      clearDirectoryRetry(s);
      offlineGraceRef.current?.cancel();
      healthGateRef.current?.cancel();
      s.probeAbort?.abort();
      s.probeAbort = undefined;
      s.probing = false;
      // Replaying the same unauthorized edits every 15s cannot repair a pairing.
      s.online = false;
      s.needsAccessCode = true;
      stopCameraBackup();
      setBackupDestination(null);
      setStatus("error");
      setMessage(describe(e));
      return;
    }
    if (isTransientNetworkError(e)) {
      if (statusRef.current === "offline") {
        s.online = false;
        setStatus("offline");
        setMessage(describe(e));
        return;
      }
      const outcome = offlineGraceRef.current!.noteTransientFailure(s, e, elapsedMs);
      if (!outcome.committed) {
        void probeRecovery(s, restore);
      }
      return;
    }
    clearDirectoryRetry(s);
    offlineGraceRef.current?.cancel();
    healthGateRef.current?.cancel();
    s.probeAbort?.abort();
    s.probeAbort = undefined;
    s.probing = false;
    s.failed = true;
    setStatus("error");
    setMessage(describe(e));
  }, [clearDirectoryRetry, probeRecovery]);
  failureRef.current = failure;

  const resumePins = useCallback(async (s: Session) => {
    if (s.index.downloadingPins || waitingForWifi() || Date.now() < (s.pinRetryAfter ?? 0)) return;
    for (const folderId of s.index.pendingPins) {
      if (active.current !== s) return;
      try {
        await s.index.pinFolderOffline(folderId, s.client, p => { if (active.current === s) setProgress(p); }, undefined, () => active.current === s);
      } catch (error) {
        s.pinRetryAfter = Date.now() + 300_000;
        if (active.current === s) setMessage(describe(error));
        return;
      } finally {
        if (active.current === s) { setProgress(null); setPins(s.index.pinnedFolderIds); setPendingPins(s.index.pendingPins); }
      }
    }
  }, []);
  const scanTrash = useCallback(async (s: Session) => {
    const ver = trashVersion.current;
    const isFresh = () => active.current === s && trashVersion.current === ver;
    const list = await s.index.trashedItemsAsync(500, isFresh);
    if (isFresh()) setTrash(list);
    if (isFresh()) {
      const counts = await s.index.unseenCounts();
      if (isFresh()) setUnseen(counts);
    }
  }, [setTrash]);

  const recoverHistory=useCallback(async(s:Session)=>{
    if(!s.history||s.readingHistory||batchProgress(s.client.baseUrl))return;
    s.readingHistory=true;
    try{
      const changed=await reconcileHistory(s.client.baseUrl,s.client,()=>active.current===s);
      s.history=!!batchProgress(s.client.baseUrl)||changes(s.client.baseUrl).some(row=>row.phase);
      return changed && !s.history;
    } catch { /* Offline or busy. The session timer will retry. */ }
    finally{s.readingHistory=false;}
  },[]);
  // All callers share the index's replay. Publish a single window per durable
  // checkpoint even if more edits arrived while the first request was in flight.
  // Resolves to false when the desktop is in Read-Only Mode: what is queued stays queued.
  const replay = useCallback((s: Session): Promise<boolean> => s.index.flush(s.client, () => active.current === s, (changed, entering) => {
    const current = currentItems.current;
    const next = s.index.reconcileWindow(current, changed, entering);
    if (next !== current) publish(next);
    const queue = s.index.queue;
    setQueue(queue);
    const rejection = queue.find(e => e.error && e.type === "edit" && changed.has(e.id));
    if (rejection) {
      bumpEdits(n => n + 1);
      setMessage({ key: "error.could_not_save_reason", params: { reason: failureText(rejection) } });
      void scanTrash(s);
    }
  }).then(() => true, (error: unknown) => {
    if (!isReadOnlyError(error)) throw error;
    return false;
  }), [publish, scanTrash]);

  const replayComments = useCallback(async (s: Session) => {
    const queue = commentsQueueRef.current!;
    const cache = commentsCacheRef.current!;
    const serverUrl = s.client.baseUrl;
    if (!queue.hasPending(serverUrl)) return;
    const outcome = await queue.replay(serverUrl, s.client, cache, () => active.current === s)
      .catch((error: unknown) => {
        if (!isReadOnlyError(error)) throw error;
        return null;
      });
    if (!outcome) {
      if (active.current === s) setReadOnlyLatched(true);
      return;
    }
    if (outcome.touchedItems.size > 0) {
      for (const id of outcome.touchedItems) {
        commentsFetchedRef.current.delete(`${serverUrl}\u0000${id}`);
      }
      setCommentsRevision((n) => n + 1);
    }
  }, []);

  const reconcilePendingWindow = useCallback(async (s: Session) => {
    if (active.current !== s) return;
    // Changed rows whose bodies are not in memory load first, so a delete or trash shows.
    const pending = s.index.peekPendingWindowChanges();
    const rows = currentItems.current;
    await s.index.ensure(pending.fullReconcile ? rows.map(i => i.id) : rows.flatMap(i => pending.changedIds.has(i.id) ? [i.id] : []));
    if (active.current !== s) return;
    const delta = s.index.peekPendingWindowChanges();
    const reconciled = reconcileSyncWindow(
      currentItems.current,
      itemMapRef.current,
      delta,
      () => s.index.snapshot().items,
      (id) => s.index.projectedItem(id),
      (id) => s.index.knows(id),
    );
    if (reconciled) merge(reconciled.front, s, reconciled.window);
    s.index.ackPendingWindowChanges(delta.revision);
  }, [merge]);

  /** Asks the desktop whether Read-Only Mode is still on; an older desktop only shows it by refusing. */
  const checkReadOnly = useCallback(async (s: Session, writable: boolean) => {
    if (!readOnlyRef.current && writable) return;
    const { readOnlyMode } = await s.client.libraryInfo();
    if (active.current !== s) return;
    setStats(previous => previous.readOnlyMode === readOnlyMode ? previous : { ...previous, readOnlyMode });
    setReadOnlyLatched(readOnlyMode ?? !writable);
  }, []);

  const refresh = useCallback(async (s: Session) => {
    const current = () => active.current === s;
    const attemptStartedAt = Date.now();
    lastAutoRefreshRef.current = attemptStartedAt;
    try {
      void recoverHistory(s);
      await retryTransientNetwork(
        async () => {
          const writable = await replay(s);
          await checkReadOnly(s, writable);
          if (writable) await replayComments(s);
          if (!current()) return;
          setQueue(s.index.queue);
          await s.index.sync(s.client, current);
        },
        {
          delaysMs: TRANSIENT_RETRY_DELAYS_MS,
          maxElapsedMs: OFFLINE_GRACE_MS,
          isCurrent: current,
        },
      );
      if (!current()) return;
      noteOnlineSuccess(s);
      commentsFetchedRef.current.clear();
      exifCacheRef.current?.invalidate();
      ocrTextCacheRef.current.clear();
      setLastSyncedAt(s.index.lastSyncedAt);
      const nextPins = s.index.pinnedFolderIds;
      setPins(prev => (prev.length === nextPins.length && prev.every((id, i) => id === nextPins[i]) ? prev : nextPins));
      const nextPendingPins = s.index.pendingPins;
      setPendingPins(prev =>
        prev.length === nextPendingPins.length && prev.every((id, i) => id === nextPendingPins[i]) ? prev : nextPendingPins,
      );
      // Keep the Trash (and the Folders Trash count) in step with the desktop, guarded by
      // `trashVersion` so an optimistic trash/restore during the async scan is never clobbered.
      void scanTrash(s);
      // Re-read the current window too, so deletes and edits outside the first page appear,
      // skipping O(N) re-projection and full sorting when no committed changes are pending.
      await reconcilePendingWindow(s);
      // A blocked queue (401/5xx) keeps its error until a replay really succeeds.
      if (s.online && s.failed) { s.failed = false; setStatus("connected"); setMessage(""); }
    } catch (error) {
      failure(s, error, Date.now() - attemptStartedAt);
    }
    finally { if (current()) setQueue(s.index.queue); }
  }, [failure, noteOnlineSuccess, reconcilePendingWindow, replay, replayComments, scanTrash, recoverHistory, checkReadOnly]);
  refreshRef.current = refresh;

  const rememberDesktop = useCallback(async () => {
    const pairing = paired.current;
    if (!pairing || !active.current) return;
    try {
      await saveSettings(pairing);
      if (paired.current === pairing) setPairingNotSaved(false);
    } catch {
      if (paired.current === pairing) setPairingNotSaved(true);
    }
  }, []);

  const applyDirectorySnapshot = useCallback(async (
    session: Session,
    generation: number,
    url: string,
    restore: boolean,
    snap: { readonly stats: LibraryStats; readonly folders: PhoenixFolder[]; readonly items?: readonly PhoenixItem[] },
    options: { readonly isReconnectPoll?: boolean } = {},
  ) => {
    if (seq.current !== generation || active.current !== session) return;
    clearDirectoryRetry(session);
    session.directoryPending = false;
    session.directoryRetryDelayMs = undefined;
    setDirectoryAwaitingReadOnly(false);
    const settled = { serverUrl: url, bearerToken: session.client.token, demoMode: false };
    paired.current = settled;
    setRestoringSaved(false);
    session.history = !!snap.stats.batchStatusVersion;
    session.index.setSummary(snap.stats);
    session.index.setTagGroups(snap.stats.tagGroups ?? []);
    if (snap.stats.tagParents !== undefined) {
      session.index.setTagParents(snap.stats.tagParents);
    }
    const committedFolders = session.index.setFolders(snap.folders);
    setFolders(committedFolders);
    void session.index.pruneProtectedPins().then(pruned => {
      if (pruned.length > 0 && active.current === session) {
        setPins(session.index.pinnedFolderIds);
        setPendingPins(session.index.pendingPins);
      }
    });
    const lockedOnConnect = lockedFolderSubtreeIds(committedFolders);
    if (lockedOnConnect.size > 0) {
      const cleaned = currentItems.current.filter(
        item => !item.folders.some(fid => lockedOnConnect.has(fid)),
      );
      if (cleaned.length !== currentItems.current.length) publish(cleaned);
    }
    if (snap.items) {
      session.index.setFrontPage(snap.items);
      merge(snap.items, session);
    }
    setStats(snap.stats);
    const fpCheck = checkLibraryFingerprint(url, snap.stats.libraryFingerprint);
    if (fpCheck.changed && snap.stats.libraryFingerprint && fpCheck.previous) {
      stopCameraBackup();
      setBackupDestination(null);
      purgeCachedBoards(url);
      session.index.clearTagParents();
      session.index.setTagGroups([]);
      setStats((prev) => ({ ...prev, tagParents: {}, tagGroups: [], tagGroupCount: 0 }));
      boardsRef.current = [];
      setBoards([]);
      setLibraryFingerprintChanged({ previous: fpCheck.previous, current: snap.stats.libraryFingerprint });
    } else {
      setLibraryFingerprintChanged(null);
      if (snap.stats.lockGeneration && snap.stats.lockGeneration !== session.index.lockGeneration) {
        purgeCachedBoards(url);
      }
      const activateBackup = () => {
        if (seq.current !== generation || active.current !== session || session.needsAccessCode) return;
        setBackupDestination(activateCameraBackup(url, session.client.token, snap.stats.backupLibraryId));
      };
      if (options.isReconnectPoll) activateBackup();
      else {
        void saveProfile({
          serverUrl: url,
          label: storage.getString("desktop/name/" + url) || snap.stats.discoveryName || snap.stats.name || url.replace(/^https?:\/\//, ""),
          libraryName: snap.stats.name || "Suzaku Library",
          libraryFingerprint: snap.stats.libraryFingerprint ?? null,
          bearerToken: session.client.token,
          activate: true,
        }).then(() => {
          if (seq.current === generation) setProfiles(loadProfiles());
          activateBackup();
        }).catch(() => {
          if (seq.current === generation) { stopCameraBackup(); setBackupDestination(null); }
        });
      }
    }
    if (options.isReconnectPoll) {
      setHasMore(session.offset < snap.stats.totalItems);
      await session.index.noteLockGeneration(snap.stats.lockGeneration, protectedFolderSubtreeIds(committedFolders));
      if (seq.current !== generation || active.current !== session) return;
      void resumePins(session);
      if (!fpCheck.changed) {
        await refresh(session);
      }
      return;
    }
    if (!restore) await rememberDesktop();
    if (seq.current === generation && active.current === session) {
      if (!fpCheck.changed) {
        void session.index
          .noteLockGeneration(snap.stats.lockGeneration, protectedFolderSubtreeIds(committedFolders))
          .then(() => {
            if (seq.current !== generation || active.current !== session) return;
            void refresh(session);
          });
      }
      void resumePins(session);
    }
  }, [clearDirectoryRetry, merge, publish, refresh, rememberDesktop, resumePins]);
  applyDirectoryRef.current = applyDirectorySnapshot;

  const scheduleDirectoryRetry = useCallback((
    session: Session,
    generation: number,
    url: string,
    restore: boolean,
    isReconnectPoll = false,
  ) => {
    if (seq.current !== generation || active.current !== session || !session.online) return;
    if (session.directoryRetryTimer !== undefined) return;
    const delay = session.directoryRetryDelayMs ?? 3_000;
    session.directoryRetryDelayMs = Math.min(30_000, delay * 2);
    session.directoryRetryTimer = setTimeout(() => {
      session.directoryRetryTimer = undefined;
      if (seq.current !== generation || active.current !== session || !session.online || !session.directoryPending) return;
      void session.client.fetchDirectory().then(
        ({ stats: nextStats, folders: nextFolders }) => {
          void applyDirectorySnapshot(
            session,
            generation,
            url,
            restore,
            { stats: nextStats, folders: nextFolders },
            { isReconnectPoll },
          );
        },
        (error) => {
          if (seq.current !== generation || active.current !== session) return;
          if (accessDenied(error) || !isTransientNetworkError(error)) {
            failure(session, error);
            return;
          }
          // Keep online while /health is green and schedule the next silent retry.
          void healthGateRef.current!.reportNetworkError(
            error,
            () => session.client.health(HEALTH_PROBE_TIMEOUT_MS),
            {
              onOffline: (err) => {
                if (active.current !== session || session.needsAccessCode) return;
                clearDirectoryRetry(session);
                session.online = false;
                setStatus("offline");
                setMessage(describe(err));
              },
              onReachable: () => {
                if (seq.current === generation && active.current === session && session.directoryPending) {
                  scheduleDirectoryRetry(session, generation, url, restore, isReconnectPoll);
                }
              },
            },
          );
        },
      );
    }, delay);
  }, [applyDirectorySnapshot, clearDirectoryRetry, failure]);
  scheduleDirectoryRetryRef.current = scheduleDirectoryRetry;

  const connectWith = useCallback(async (next: ConnectionSettings, restore = false) => {
    const url = normalizeServerUrl(next.serverUrl);
    if (!url) { setRestoringSaved(false); setStatus("error"); setMessage({ key: "store.enter_server_address" }); return; }
    const previous = active.current;
    const token = next.bearerToken.trim();
    const pending = connecting.current?.client;
    if (pending?.baseUrl === url && pending.token === token) return;
    const reconnect = previous && previous.client.baseUrl === url && previous.client.token === token
      && paired.current?.serverUrl === url && paired.current.bearerToken === token;
    // When switching to a different desktop while an active session already exists, keep the
    // active session intact until the new target actually responds so unreachable desktops never
    // wipe out the user's current working session.
    const switching = Boolean(previous && !reconnect && !restore);
    const client = reconnect ? previous.client : new PhoenixClient(url, token, storage);
    const settled = { serverUrl: url, bearerToken: client.token, demoMode: false };
    const index = lastIndex.current?.serverUrl === url ? lastIndex.current : new OfflineLibrary(url);
    const session: Session = { client, index, offset: 0, online: false, connecting: true };
    const registerDeferredRetry = (target: Session) => {
      if (target === session && session.directoryPending) {
        scheduleDirectoryRetry(session, seq.current, url, restore, false);
      }
    };
    const handle = beginSessionConnect(sessionConnectRefs, {
      session,
      switching,
      reconnect: Boolean(reconnect),
      registerDeferredRetry,
      onPrepareReconnect: () => {
        // Leave the current window, selection and image loaders in place on Retry.
        seq.current++;
        clearDirectoryRetry(previous);
        offlineGraceRef.current?.cancel();
        healthGateRef.current?.cancel();
        connectAbortRef.current?.abort();
        if (previous) {
          previous.probeAbort?.abort();
          previous.probeAbort = undefined;
          previous.probing = false;
        }
        paging.current = false;
        setLoadingMore(false);
        setStatus("connecting");
        setMessage("");
      },
      onReset: () => reset(false, switching || restore ? url : null),
      onBeforeSwitchReset: () => {
        stopCameraBackup();
        setBackupDestination(null);
      },
      onAfterSwitchReset: () => {
        lastIndex.current = index;
        setSettings(settled);
      },
    });
    const { connectAbort, isCurrent } = handle;
    if (!switching) {
      setSettings(settled);
      lastIndex.current = index;
    }
    const attach = () => {
      active.current = session;
      setRestoringSaved(false);
      switchChatLibrary(url);
      setQueue(session.index.queue); setPins(session.index.pinnedFolderIds); setPendingPins(session.index.pendingPins);
    };
    // Only a previously confirmed pairing may browse its private cached library before auth.
    const known = restore || (paired.current?.serverUrl === url && paired.current.bearerToken === client.token);
    if (reconnect) {
      session.offset = previous.offset;
      attach();
    } else if (known && !switching) {
      paired.current = settled;
      attach();
      const snap = session.index.snapshot();
      publish(snap.items); setFolders(snap.folders); setLastSyncedAt(snap.lastSyncedAt);
      const tagGroups = session.index.tagGroups;
      const tagParents = session.index.tagParents;
      setStats({
        ...emptyStats,
        totalItems: session.index.count,
        ...session.index.summary,
        tagGroups,
        ...(Object.keys(tagParents).length > 0 ? { tagParents } : {}),
        tagGroupCount: tagGroups.length,
        folderCount: snap.folders.length,
      });
      void scanTrash(session);
    }
    const attemptStartedAt = Date.now();
    try {
      const retryOpts = {
        delaysMs: TRANSIENT_RETRY_DELAYS_MS,
        maxElapsedMs: OFFLINE_GRACE_MS,
        isCurrent,
        signal: connectAbort.signal,
      };
      await runStagedConnect({
        loadHealth: () =>
          known
            ? retryTransientNetwork(() => client.health(HEALTH_PROBE_TIMEOUT_MS, connectAbort.signal), retryOpts)
            : client.health(HEALTH_PROBE_TIMEOUT_MS, connectAbort.signal),
        loadFirstPage: () =>
          known
            ? retryTransientNetwork(() => listPage(client, { limit: ITEM_PAGE_SIZE, offset: 0 }).then((r) => r.items), retryOpts)
            : listPage(client, { limit: ITEM_PAGE_SIZE, offset: 0 }).then((r) => r.items),
        loadDirectory: () => client.fetchDirectory(90_000, connectAbort.signal),
        isCurrent,
        signal: connectAbort.signal,
        onFastOnline: ({ health, items: page }) => {
          if (!isCurrent()) return;
          if (!handle.isCommitted()) handle.commitSwitch();
          // On a fresh pairing (`!known`), wait for `onDirectory` before committing `paired.current`
          // and `rememberDesktop()` so a 500/401 on `/api/library/info` never leaves a broken pairing saved.
          if (known) paired.current = settled;
          attach();
          noteOnlineSuccess(session);
          lastAutoRefreshRef.current = Date.now();
          session.online = true;
          session.connecting = false;
          session.offset = Math.max(session.offset, page.length);
          session.index.setFrontPage(page);
          merge(page, session);
          setHasMore(page.length >= ITEM_PAGE_SIZE);
          // Guard writes conservatively until `/api/library/info` resolves when `readOnlyMode` is unknown.
          if ((session.index.summary?.readOnlyMode ?? statsRef.current.readOnlyMode) === undefined) {
            setDirectoryAwaitingReadOnly(true);
          }
          setStatus("connected");
          setMessage({ key: "store.server_version", params: { version: health.version } });
        },
        onDirectory: async ({ items: page, stats: nextStats, folders: nextFolders }) => {
          if (!handle.isCommitted()) handle.commitSwitch();
          await applyDirectorySnapshot(session, handle.activeGeneration(), url, restore, {
            stats: nextStats,
            folders: nextFolders,
            items: page,
          });
        },
        onDirectoryDeferred: () => {
          if (!isCurrent() || active.current !== session) return;
          session.directoryPending = true;
          scheduleDirectoryRetry(session, handle.activeGeneration(), url, restore, false);
        },
      });
    } catch (error) {
      if (!handle.isCommitted()) {
        if (connecting.current === session) throw error;
        return;
      }
      if (seq.current !== handle.activeGeneration()) return;
      if (known) {
        failure(session, error, Date.now() - attemptStartedAt, restore);
      } else {
        if (active.current === session) reset(false);
        setStatus("error");
        setMessage(describe(error));
      }
    } finally {
      handle.finish();
      session.connecting = false;
    }
  }, [applyDirectorySnapshot, clearDirectoryRetry, failure, merge, noteOnlineSuccess, publish, reset, scanTrash, scheduleDirectoryRetry, sessionConnectRefs, switchChatLibrary]);

  useEffect(() => {
    const generation = seq.current;
    let alive = true;
    void loadBearerToken().then(token => {
      if (!alive || seq.current !== generation) return;
      const saved = { ...initial.settings, bearerToken: token };
      if (!saved.demoMode) void connectWith(saved, true);
      else {
        stopCameraBackup();
        setRestoringSaved(false);
        setSettings(current => ({ ...current, bearerToken: token }));
      }
    }).catch(error => {
      if (alive) {
        setRestoringSaved(false);
        setMessage(describe(error));
      }
    });
    return () => {
      alive = false;
      clearDirectoryRetry(active.current);
      clearDirectoryRetry(connecting.current);
      offlineGraceRef.current?.cancel();
      healthGateRef.current?.cancel();
      connectAbortRef.current?.abort();
      switchAbortRef.current?.abort();
      assistantAbortRef.current?.abort();
      assistantAbortRef.current = null;
      active.current?.probeAbort?.abort();
      active.current = null;
      connecting.current = null;
      seq.current++;
    };
  }, [clearDirectoryRetry, connectWith, initial]);

  useEffect(() => subscribeToOpenURL(url => {
    const link = classifyDeepLink(url);
    if (link.kind === "inbox") { refreshInbox(value => value + 1); return; }
    if (link.kind === "pairing") { setPendingPairing(link.ticket); return; }
    if (link.kind === "notice") {
      setMessage({ key: link.key });
      setLinkNotice(prev => ({ id: (prev?.id ?? 0) + 1, key: link.key }));
    }
  }), []);
  useEffect(() => {
    savePreferences(filter, display);
    saveStudioPrefs(studioPrefs);
    saveCollectionSort(sortSpec);
  }, [filter, display, studioPrefs, sortSpec]);

  const activeLibraryKey = demoMode ? "sample" : settings.serverUrl;
  const smartPresets = useMemo(
    () => allSmartFolderPresets(activeLibraryKey, stats.smartFolders, undefined, folders),
    [activeLibraryKey, stats.smartFolders, presetRevision, folders],
  );
  const smartPresetsRef = useRef(smartPresets);
  smartPresetsRef.current = smartPresets;

  useEffect(() => {
    let polling = false;
    const timer = setInterval(async () => {
      const s = active.current;
      // A recovered worker can finish after the initial sync. Pull its final
      // changes once, even with an empty offline queue.
      const settled = s?.online && s.history && !polling && await recoverHistory(s);
      if (s !== active.current) return;
      if (s?.online && !polling && s.index.pendingPins.length && !waitingForWifi() && !s.resuming) {
        s.resuming = true;
        void resumePins(s).finally(() => { s.resuming = false; });
      }
      const pendingComments = s ? commentsQueueRef.current!.hasPending(s.client.baseUrl) : false;
      if (s?.online && s.directoryPending && !s.directoryRetryTimer && !polling) {
        retryDeferredDirectoryRef.current?.(s);
      }
      const duePeriodicRefresh = Boolean(s?.online && Date.now() - lastAutoRefreshRef.current >= 60_000);
      if (!s || s.connecting || s.needsAccessCode || polling || s.probing || (!settled && !duePeriodicRefresh && s.online && !s.failed && !readOnlyRef.current && !s.index.queue.some(e => !e.error) && !pendingComments)) return;
      polling = true;
      try {
        if (!s.online) {
          const generation = seq.current;
          const outcome = await runStagedConnect({
            loadHealth: () => s.client.health(HEALTH_PROBE_TIMEOUT_MS),
            loadFirstPage: () => listPage(s.client, { limit: ITEM_PAGE_SIZE, offset: 0 }).then((r) => r.items),
            loadDirectory: () => s.client.fetchDirectory(),
            isCurrent: () => active.current === s && seq.current === generation,
            onFastOnline: ({ items: page }) => {
              if (active.current !== s || seq.current !== generation) return;
              noteOnlineSuccess(s);
              // Already online: do not paper over a 401/5xx the last replay reported. refresh() clears it on success.
              if (!s.online) { s.online = true; setStatus("connected"); setMessage(""); }
              if (!s.offset) s.offset = page.length;
              s.index.setFrontPage(page);
              merge(page, s);
            },
            onDirectory: async ({ items: page, stats: nextStats, folders: nextFolders }) => {
              await applyDirectorySnapshot(
                s,
                generation,
                s.client.baseUrl,
                true,
                { stats: nextStats, folders: nextFolders, items: page },
                { isReconnectPoll: true },
              );
            },
            onDirectoryDeferred: () => {
              if (active.current !== s || seq.current !== generation) return;
              s.directoryPending = true;
              scheduleDirectoryRetry(s, generation, s.client.baseUrl, true, true);
            },
          });
          // `complete` already awaited `noteLockGeneration` + `refresh(s)` inside `applyDirectorySnapshot`.
          // On `deferred_directory`, `s.online` is already true, so still flush queued edits/comments now.
          if (outcome.kind === "deferred_directory" && active.current === s && s.online) {
            await refresh(s);
          }
          return;
        }
        if (active.current !== s) return;
        noteOnlineSuccess(s);
        await refresh(s);
      } catch (e) { failure(s, e); }
      finally { polling = false; }
    }, 15000);
    return () => clearInterval(timer);
  }, [applyDirectorySnapshot, refresh, merge, failure, noteOnlineSuccess, resumePins, recoverHistory, scheduleDirectoryRetry]);

  // Sync automatically whenever the app returns to the foreground so desktop edits appear promptly,
  // throttled so rapid app-switch/control-center bounces do not hammer the desktop.
  useEffect(() => {
    let subscription: { remove(): void } | null = null;
    try {
      subscription = Application.addOnStateChangedListener((state) => {
        if (state !== "active") return;
        const s = active.current;
        if (!s || !s.online || s.connecting || s.needsAccessCode || s.probing) return;
        if (Date.now() - lastAutoRefreshRef.current < 15_000) return;
        void refreshRef.current(s);
      });
    } catch {
      // Application lifecycle events are only available in the native runtime.
    }
    return () => {
      subscription?.remove();
    };
  }, []);

  const statsRef = useRef(stats);
  statsRef.current = stats;
  const selectedIdsRef = useRef(selectedIds);
  selectedIdsRef.current = selectedIds;
  const pendingPairingRef = useRef(pendingPairing);
  pendingPairingRef.current = pendingPairing;
  const fingerprintChangedRef = useRef(libraryFingerprintChanged);
  fingerprintChangedRef.current = libraryFingerprintChanged;
  const activeLibraryKeyRef = useRef(activeLibraryKey);
  activeLibraryKeyRef.current = activeLibraryKey;
  const browseRef = useRef<BrowseOptions>({ filter, sort, query: searchQuery, folderId: selectedFolderId, orientation, colorFamily });
  browseRef.current = { filter, sort, query: searchQuery, folderId: selectedFolderId, orientation, colorFamily };
  const getItem = useCallback((id: string) =>
    itemMapRef.current.get(id) ?? ephemeralProtectedItemsRef.current.get(id) ?? active.current?.index.projectedItem(id), []);

  const flush = useCallback(async () => {
    const s = active.current;
    if (!s?.online) return;
    try {
      if (await replay(s)) await replayComments(s);
      else if (active.current === s) {
        setReadOnlyLatched(true);
        if (s.index.queue.some(e => e.type !== "edit" || !marksSeenOnly(e.update))) {
          announceReadOnly(`${READ_ONLY_MESSAGE} Your changes wait until it is off.`);
        }
      }
      noteOnlineSuccess(s);
    }
    catch (e) { failure(s, e); }
    finally { if (active.current === s) setQueue(s.index.queue); }
  }, [failure, noteOnlineSuccess, replay, replayComments]);

  const setLocalCommentCount = useCallback((itemId: string, count: number) => {
    const existing = itemMapRef.current.get(itemId);
    if (existing && existing.commentCount !== count) {
      const updated = { ...existing, commentCount: count };
      itemMapRef.current.set(itemId, updated);
      active.current?.index.upsert([updated]);
    }
  }, []);

  const loadComments = useCallback(async (itemId: string): Promise<readonly ItemComment[]> => {
    const cache = commentsCacheRef.current!;
    const queue = commentsQueueRef.current!;
    const s = active.current;
    const serverUrl = s?.client.baseUrl ?? (!demoRef.current ? settingsRef.current.serverUrl : "");
    if (!s || demoRef.current) {
      const cached = cache.get(itemId);
      return serverUrl ? queue.applyPendingToList(serverUrl, itemId, cached) : cached;
    }
    if (!s.online) {
      return queue.applyPendingToList(serverUrl, itemId, cache.get(itemId));
    }
    if (queue.hasPendingForItem(serverUrl, itemId)) {
      try {
        await replayComments(s);
      } catch (error) {
        failure(s, error);
        return queue.applyPendingToList(serverUrl, itemId, cache.get(itemId));
      }
      if (active.current !== s || !s.online) {
        return queue.applyPendingToList(serverUrl, itemId, cache.get(itemId));
      }
    }
    const memoKey = `${serverUrl}\u0000${itemId}`;
    const memoized = commentsFetchedRef.current.get(memoKey);
    if (memoized !== undefined && !queue.hasPendingForItem(serverUrl, itemId)) {
      return memoized;
    }
    const known = getItem(itemId);
    if (known?.commentCount === 0 && !queue.hasPendingForItem(serverUrl, itemId) && cache.get(itemId).length === 0) {
      commentsFetchedRef.current.set(memoKey, EMPTY_COMMENTS);
      return EMPTY_COMMENTS;
    }
    const inFlight = commentsInFlightRef.current.get(memoKey);
    if (inFlight) return inFlight;
    const task = (async (): Promise<readonly ItemComment[]> => {
      try {
        const list = await s.client.comments(itemId);
        noteOnlineSuccess(s);
        const overlaid = queue.applyPendingToList(serverUrl, itemId, list);
        const stored = cache.set(itemId, overlaid);
        if (active.current === s) {
          commentsFetchedRef.current.set(memoKey, stored);
          setLocalCommentCount(itemId, stored.length);
        }
        return stored;
      } catch (error) {
        if (error instanceof NetworkError && active.current === s) failure(s, error);
        return queue.applyPendingToList(serverUrl, itemId, cache.get(itemId));
      } finally {
        commentsInFlightRef.current.delete(memoKey);
      }
    })();
    commentsInFlightRef.current.set(memoKey, task);
    return task;
  }, [failure, getItem, noteOnlineSuccess, replayComments, setLocalCommentCount]);

  const loadItemExif = useCallback(async (itemId: string): Promise<import("./protocol.ts").CameraExifInfo | null> => {
    const known = getItem(itemId);
    if (known?.exif) return known.exif;
    const s = active.current;
    if (!s || demoRef.current || !s.online) return null;
    if (known && known.kind !== "image") return null;
    const cache = exifCacheRef.current!;
    const memoKey = `${s.client.baseUrl}\u0000${itemId}`;
    return cache.load(memoKey, async () => {
      try {
        const info = await s.client.item(itemId);
        if (active.current !== s || demoRef.current) return null;
        noteOnlineSuccess(s);
        ocrTextCacheRef.current.set(memoKey, info?.ocrText ?? null);
        return info?.exif ?? null;
      } catch (error) {
        if (error instanceof NetworkError && active.current === s) failure(s, error);
        throw error;
      }
    });
  }, [failure, getItem, noteOnlineSuccess]);

  const loadItemOcrText = useCallback(async (itemId: string): Promise<string | null> => {
    const known = getItem(itemId);
    if (known?.ocrText) return known.ocrText;
    const s = active.current;
    if (!s || demoRef.current || !s.online) return null;
    const memoKey = `${s.client.baseUrl}\u0000${itemId}`;
    if (ocrTextCacheRef.current.has(memoKey)) return ocrTextCacheRef.current.get(memoKey) ?? null;
    try {
      const info = await s.client.item(itemId);
      if (active.current !== s || demoRef.current) return null;
      noteOnlineSuccess(s);
      const text = info?.ocrText ?? null;
      ocrTextCacheRef.current.set(memoKey, text);
      return text;
    } catch (error) {
      if (error instanceof NetworkError && active.current === s) failure(s, error);
      return null;
    }
  }, [failure, getItem, noteOnlineSuccess]);

  const addComment = useCallback(async (itemId: string, annotation: string, anchor: CommentAnchor = { kind: "item" }): Promise<ItemComment | null> => {
    const text = annotation.trim();
    if (!text) return null;
    if (readOnlyRef.current) throw new Error(READ_ONLY_MESSAGE);
    const cache = commentsCacheRef.current!;
    const queue = commentsQueueRef.current!;
    const s = active.current;
    const serverUrl = s?.client.baseUrl ?? (!demoRef.current ? settingsRef.current.serverUrl : "");
    const memoKey = `${serverUrl}\u0000${itemId}`;
    if (s?.online && !demoRef.current) {
      try {
        const written = await runReadOnlyGuardedWrite(
          {
            isReadOnly: () => readOnlyRef.current,
            latchReadOnly: () => { if (active.current === s) setReadOnlyLatched(true); },
          },
          () => s.client.addComment(itemId, text, anchor),
        );
        if (written.comment) {
          const next = cache.upsert(itemId, written.comment);
          commentsFetchedRef.current.set(memoKey, next);
          setLocalCommentCount(itemId, next.length);
          setCommentsRevision((n) => n + 1);
        }
        return written.comment;
      } catch (error) {
        if (!(error instanceof NetworkError)) throw error;
        failure(s, error);
      }
    }
    const now = Date.now();
    const localId = `local-${now}-${Math.random().toString(36).slice(2, 8)}`;
    const local = serverUrl
      ? queue.enqueueAdd(serverUrl, itemId, localId, text, anchor, now)
      : applyCommentAnchor({ id: localId, itemId, annotation: text, createdAt: now, lastModified: now }, anchor);
    const next = cache.upsert(itemId, local);
    if (serverUrl) commentsFetchedRef.current.set(memoKey, next);
    setLocalCommentCount(itemId, next.length);
    setCommentsRevision((n) => n + 1);
    return local;
  }, [failure, setLocalCommentCount]);

  const updateComment = useCallback(async (itemId: string, commentId: string, change: CommentPatch): Promise<ItemComment | null> => {
    // A comment that only waits on this phone can still change.
    if (readOnlyRef.current && !commentId.startsWith("local-")) throw new Error(READ_ONLY_MESSAGE);
    const normalized: CommentPatch = {
      ...(change.annotation !== undefined ? { annotation: change.annotation.trim() } : {}),
      ...(change.anchor !== undefined ? { anchor: change.anchor } : {}),
    };
    const cache = commentsCacheRef.current!;
    const queue = commentsQueueRef.current!;
    const s = active.current;
    const serverUrl = s?.client.baseUrl ?? (!demoRef.current ? settingsRef.current.serverUrl : "");
    const memoKey = `${serverUrl}\u0000${itemId}`;
    if (s?.online && !demoRef.current && !commentId.startsWith("local-")) {
      try {
        const written = await runReadOnlyGuardedWrite(
          {
            isReadOnly: () => readOnlyRef.current,
            latchReadOnly: () => { if (active.current === s) setReadOnlyLatched(true); },
          },
          () => s.client.updateComment(itemId, commentId, normalized),
        );
        if (written.comment) {
          const next = cache.upsert(itemId, written.comment);
          commentsFetchedRef.current.set(memoKey, next);
          setCommentsRevision((n) => n + 1);
        }
        return written.comment;
      } catch (error) {
        if (!(error instanceof NetworkError)) throw error;
        failure(s, error);
      }
    }
    const pool = serverUrl ? queue.applyPendingToList(serverUrl, itemId, cache.get(itemId)) : cache.get(itemId);
    const existing = pool.find((c) => c.id === commentId);
    if (!existing) return null;
    const now = Date.now();
    const updated = applyCommentAnchor(
      {
        id: existing.id,
        itemId: existing.itemId,
        annotation: normalized.annotation ?? existing.annotation,
        createdAt: existing.createdAt,
        lastModified: now,
      },
      normalized.anchor ?? anchorFromComment(existing),
    );
    if (serverUrl) queue.enqueueUpdate(serverUrl, itemId, commentId, normalized, now);
    const next = cache.upsert(itemId, updated);
    if (serverUrl) commentsFetchedRef.current.set(memoKey, next);
    setCommentsRevision((n) => n + 1);
    return updated;
  }, [failure]);

  const removeComment = useCallback(async (itemId: string, commentId: string): Promise<boolean> => {
    // A comment that only waits on this phone can still change.
    if (readOnlyRef.current && !commentId.startsWith("local-")) throw new Error(READ_ONLY_MESSAGE);
    const cache = commentsCacheRef.current!;
    const queue = commentsQueueRef.current!;
    const s = active.current;
    const serverUrl = s?.client.baseUrl ?? (!demoRef.current ? settingsRef.current.serverUrl : "");
    const memoKey = `${serverUrl}\u0000${itemId}`;
    if (s?.online && !demoRef.current && !commentId.startsWith("local-")) {
      try {
        await runReadOnlyGuardedWrite(
          {
            isReadOnly: () => readOnlyRef.current,
            latchReadOnly: () => { if (active.current === s) setReadOnlyLatched(true); },
          },
          () => s.client.removeComment(itemId, commentId),
        );
        const next = cache.remove(itemId, commentId);
        commentsFetchedRef.current.set(memoKey, next);
        setLocalCommentCount(itemId, next.length);
        setCommentsRevision((n) => n + 1);
        return true;
      } catch (error) {
        if (!(error instanceof NetworkError)) throw error;
        failure(s, error);
      }
    }
    if (serverUrl) queue.enqueueRemove(serverUrl, itemId, commentId);
    const next = cache.remove(itemId, commentId);
    if (serverUrl) commentsFetchedRef.current.set(memoKey, next);
    setLocalCommentCount(itemId, next.length);
    setCommentsRevision((n) => n + 1);
    return true;
  }, [failure, setLocalCommentCount]);
  const editMany = useCallback((ids:readonly string[], patch:(item:PhoenixItem)=>ItemUpdate|undefined, loaded?:ReadonlyMap<string,PhoenixItem>): boolean => {
    const s = active.current;
    if (!ids.length || (!demoRef.current && !s)) return true;
    const trash = new Map(trashRef.current.map(i=>[i.id,i]));
    const changed = new Map<string,PhoenixItem>();
    const additions: PhoenixItem[] = [], removed: PhoenixItem[] = [];
    const edits: {id:string;update:ItemUpdate}[] = [];
    const unloaded: string[] = [];
    for (const id of ids) {
      const raw = loaded?.get(id);
      const before = (raw && s ? s.index.projectQueued(raw) : undefined) ?? getItem(id) ?? trash.get(id) ?? s?.index.projectedItemIncludingTrashed(id);
      if (!before) { if (s && !loaded && !s.index.knows(id)) unloaded.push(id); continue; }
      const update = patch(before);
      if (!update) continue;
      const next = applyItemUpdate(before,update);
      edits.push({id,update:intent(before,update)});
      changed.set(id,next);
      if (next.trashed) removed.push(next);
      else if (before.trashed) additions.push(next);
    }
    // Items not in memory (SQLite holds the library) are loaded, then edited the same way.
    if (s && unloaded.length) void s.index.ensure(unloaded).then(found => {
      if (active.current !== s) return;
      if (found?.size) editMany([...found.keys()], patch, found);
      const lost = unloaded.length - (found?.size ?? 0);
      if (lost) setMessage({ key: "store.could_not_edit_items", params: { count: lost } });
    });
    if (!edits.length) return true;
    if (s && readOnlyRef.current) {
      // An item whose earlier edit still waits stays editable, so Undo can take that edit back.
      const waiting = new Set(s.index.queue.flatMap(e => e.type === "edit" && !e.error ? [e.id] : []));
      if (!edits.every(e => waiting.has(e.id))) {
        // Opening a picture marks it as seen by itself: skip that without a word.
        if (!edits.every(e => marksSeenOnly(e.update))) announceReadOnly();
        return false;
      }
    }
    if (s) {
      const protectedIds = protectedFolderSubtreeIds(foldersRef.current);
      if (protectedIds.size > 0) {
        const movedToProtected: string[] = [];
        for (const [id, next] of changed) {
          if (next.folders.some((fid) => protectedIds.has(fid))) movedToProtected.push(id);
        }
        if (movedToProtected.length > 0) {
          evictImageLoaders(movedToProtected, s.client.baseUrl);
          void deleteCachedThumbnails(s.client.baseUrl, movedToProtected);
        }
      }
      setQueue(s.index.enqueueEdits(edits));
    }
    for (const [id, next] of changed) {
      if (ephemeralProtectedItemsRef.current.has(id)) {
        if (next.trashed) ephemeralProtectedItemsRef.current.delete(id);
        else ephemeralProtectedItemsRef.current.set(id, next);
      }
    }
    bumpEdits(n=>n+1);
    publish([...additions, ...currentItems.current.map(i=>changed.get(i.id)??i).filter(i=>!i.trashed)]);
    if (removed.length || additions.length) {
      trashVersion.current++;
      setTrash([...removed,...trashRef.current.filter(i=>!changed.has(i.id))]);
    }
    if (s?.online) void flush();
    return true;
  }, [flush, getItem, publish, setTrash]);
  const edit = useCallback((id:string, fields:ItemUpdate) => editMany([id],()=>fields), [editMany]);

  const fetchMatches = useCallback(async (options: BrowseOptions) => {
    const s = active.current;
    if (!s) return;
    const cached = await s.index.searchAsync(options, 400, () => active.current === s);
    if (active.current !== s) return;
    merge(cached, s);
    if (!s.online) return;
    try {
      const page = await s.client.items({ folderId: options.folderId, includeSubfolders: options.includeSubfolders, keyword: options.query, limit: 400 });
      if (active.current !== s) return;
      noteOnlineSuccess(s);
      s.index.upsert(page); merge(page, s);
    } catch (e) { failure(s, e); }
  }, [failure, merge, noteOnlineSuccess]);
  const loadFolderPage = useCallback(async (folderId: string, options: FolderPageOptions): Promise<FolderPage> => {
    const s = active.current;
    if (!s) return folderPageFromItems(currentItems.current, foldersRef.current, folderId, options);
    const current = () => active.current === s;
    if (s.online) {
      try {
        const result = await pageFolder(s.index, s.client, folderId, options, current);
        noteOnlineSuccess(s);
        return result;
      }
      catch (e) {
        if (!(e instanceof NetworkError)) { failure(s, e); throw e; }
        failure(s, e);
      }
    }
    return pageFolder(s.index, null, folderId, options, current);
  }, [failure, noteOnlineSuccess]);
  const searchRemote = useCallback(async (keyword: string, offset = 0, current = () => true, sortSpec?: CollectionSort) => {
    const s = active.current;
    if (!s?.online || !keyword.trim()) return [];
    try {
      const mobileSearchVersion = statsRef.current.mobileSearchVersion;
      const query=desktopQuery(keyword,mobileSearchVersion);
      if (!mobileSearchVersion && !query.keyword) return [];
      const orderBy = sortSpec ? serverOrderBy(sortSpec) : "-CREATED";
      const seed = sortSpec?.key === "random" ? sortSpec.seed : undefined;
      const { items: page } = await listPage(s.client, { ...query, limit: 600, offset, orderBy, ...(seed !== undefined ? { seed } : {}) });
      if (active.current !== s || !current()) return [];
      noteOnlineSuccess(s);
      s.index.upsert(page);
      merge(page, s);
      return page.flatMap(item => getItem(item.id) ?? []);
    } catch (error) {
      if (active.current !== s || !current()) return [];
      if (accessDenied(error) || error instanceof NetworkError) failure(s, error);
      // An empty page represents the end of results. Failures must stay retryable.
      throw error;
    }
  }, [failure, merge, getItem, noteOnlineSuccess]);
  const loadFolder = useCallback((folderId: string, options: { includeSubfolders?: boolean } = {}) =>
    fetchMatches({ folderId, includeSubfolders: options.includeSubfolders === true }), [fetchMatches]);

  const applyPairing = useCallback((ticket: PairingTicket) => connectWith(pairingSettings(settingsRef.current, ticket)), [connectWith]);
  const assistantAction = useCallback(async (action: (s: Session | null, generation: number, epoch: number) => Promise<void>, write = false) => {
    if (!demoRef.current && !active.current) return;
    const finish = activity.start(chatLibrary.current, write);
    if (!finish) return;
    const generation = seq.current;
    const epoch = chatEpoch.current;
    setBusy(true);
    try { await action(active.current, generation, epoch); }
    catch (e) {
      if (generation !== seq.current || epoch !== chatEpoch.current) return;
      const text = showText(describe(e));
      const id = String(++serial.current);
      setMessages(messages => [...messages, { id, role: "assistant", text, itemIds: [], createdAt: Date.now() }]);
      if (e instanceof NetworkError && active.current) failure(active.current, e);
    }
    finally {
      finish();
      setBusy(activity.busy(chatLibrary.current));
    }
  }, [activity, failure, setMessages]);

  const markProposal = useCallback((id: string, status: Parameters<typeof withProposalStatus>[2],
    receipt?: Receipt, library = chatLibrary.current) => {
    const open = library === chatLibrary.current;
    const source = open ? threadsRef.current : loadThreads(storage, library);
    // A late reply must never overwrite a library that could not be read.
    if (!open && !source.some(t => t.messages.some(m => m.proposal?.id === id &&
      (status === "undone" ? m.applied?.changeSetId === receipt?.changeSetId : m.applying)))) return;
    const updated = withProposalStatus(source, id, status, receipt);
    const persist = () => saveThreads(storage, library, updated, open ? activeThreadIdRef.current : null, true);
    // Refuse to contact the desktop if even the pending marker cannot survive a restart.
    if (!open || status === "applying") persist();
    if (!open) return;
    const current = updated.find(thread => thread.id === activeThreadIdRef.current);
    if (current) {
      messagesRef.current = [...current.messages];
      setMessagesState(messagesRef.current);
    }
    threadsRef.current = updated;
    setThreads(updated);
    if (status === "dismissed") saveAssistantThreads(updated, activeThreadIdRef.current);
    else if (status !== "applying") {
      // Keep a confirmed result usable in memory even when the final write fails.
      try { persist(); } catch { throw localizedError("error.save_undo_history"); }
    }
  }, [saveAssistantThreads]);

  const undoProposal = useCallback(async (s: Session | null, library: string | null, id: string, receipt: Receipt) => {
    if (s) {
      await runReadOnlyGuardedWrite(
        {
          isReadOnly: () => readOnlyRef.current,
          latchReadOnly: () => { if (active.current === s) setReadOnlyLatched(true); },
        },
        async () => {
          const skipped = await s.client.undoChangeSet(receipt.changeSetId);
          if (skipped) throw localizedError("error.undo_incomplete");
        },
      );
    } else {
      const inverse = proposals.current.get(id);
      if (!inverse) throw localizedError("error.sample_undo_unavailable");
      publish(undoDemoChanges(currentItems.current, inverse));
      proposals.current.delete(id);
    }
    markProposal(id, "undone", receipt, library);
  }, [markProposal, publish]);

  const [indexedFiles,setIndexedFiles]=useState(0);
  const [indexStatus,setIndexStatus] = useState("");
  useEffect(()=>{
    const timer=setInterval(()=>{
      const index=active.current?.index;
      index?.retryIndex();
      const nextStatus = index?.indexStatus ?? "";
      const nextCount = index?.count ?? 0;
      setIndexStatus(prev => prev === nextStatus ? prev : nextStatus);
      setIndexedFiles(prev => {
        if (prev === nextCount) return prev;
        if (!nextStatus || prev === 0 || Math.abs(nextCount - prev) >= 5000) return nextCount;
        return prev;
      });
    }, 2000);
    return ()=>clearInterval(timer);
  },[]);
  const protectedFolderIds = useMemo(() => protectedFolderSubtreeIds(folders), [folders]);
  const protectedFolderIdsRef = useRef<ReadonlySet<string>>(protectedFolderIds);
  protectedFolderIdsRef.current = protectedFolderIds;
  const lockedFolderIds = useMemo(() => lockedFolderSubtreeIds(folders), [folders]);
  const lockedFolderIdsRef = useRef<ReadonlySet<string>>(lockedFolderIds);
  lockedFolderIdsRef.current = lockedFolderIds;
  // Tracks rendered/fetched items belonging to protected folders (`itemId -> protectedFolderIds`,
  // or empty set when unresolved and treated as protected fail-closed).
  const seenProtectedItemsRef = useRef<Map<string, ReadonlySet<string>>>(new Map());

  const resolveKnownItem = useCallback(
    (id: string) => itemMapRef.current.get(id) ?? ephemeralProtectedItemsRef.current.get(id) ?? active.current?.index.projectedItem(id),
    [],
  );

  const isItemInProtectedFolder = useCallback((item: Pick<PhoenixItem, "id" | "folders"> | undefined): boolean => {
    if (!item || protectedFolderIdsRef.current.size === 0) return false;
    const matched = item.folders.filter(fid => protectedFolderIdsRef.current.has(fid));
    if (matched.length > 0) {
      seenProtectedItemsRef.current.set(item.id, new Set(matched));
      return true;
    }
    // Clear any prior fail-closed unresolved placeholder once the item positively resolves as public.
    const existing = seenProtectedItemsRef.current.get(item.id);
    if (existing && existing.size === 0) seenProtectedItemsRef.current.delete(item.id);
    return false;
  }, []);

  const isItemIdProtected = useCallback((id: string): boolean => {
    if (protectedFolderIdsRef.current.size === 0) return false;
    const item = resolveKnownItem(id);
    if (item) return isItemInProtectedFolder(item);
    if (seenProtectedItemsRef.current.has(id)) return true;
    // Fail closed when the item cannot be positively resolved to an unprotected record (for
    // example, an item opened directly from an unlocked protected folder that is not stored in
    // OfflineLibrary): skip disk caching and scrub on relock.
    seenProtectedItemsRef.current.set(id, new Set());
    return true;
  }, [isItemInProtectedFolder, resolveKnownItem]);

  /** Read-only fail-closed predicate for offline board disk caching (never poisons `seenProtectedItemsRef`). */
  const isBoardItemProtectedForDisk = useCallback(
    (id: string): boolean => isBoardItemProtectedForCache(id, protectedFolderIdsRef.current, resolveKnownItem),
    [resolveKnownItem],
  );

  /** Visibility check for in-memory boards (gates strictly on currently locked folders). */
  const isItemIdLocked = useCallback(
    (id: string): boolean =>
      isBoardItemCurrentlyLocked(id, lockedFolderIdsRef.current, resolveKnownItem, seenProtectedItemsRef.current),
    [resolveKnownItem],
  );

  // Flush debounced recent-thumbnail LRU and relock any session-unlocked password-protected folders when the app backgrounds.
  useEffect(() => subscribeBackground(() => {
    flushRecentThumbnailCache();
    const s = active.current;
    if (!s || demoRef.current) return;
    const unlockedRoots = foldersRef.current.filter(f => f.isPasswordProtected && !f.isLocked);
    if (unlockedRoots.length === 0) return;
    const relocked = foldersRef.current.map(f =>
      protectedFolderIdsRef.current.has(f.id)
        ? { ...f, isLocked: true, isPasswordProtected: true, itemCount: 0, recursiveItemCount: 0, ...(f.unseenCount !== undefined ? { unseenCount: 0 } : {}), coverItemId: undefined }
        : f,
    );
    const committed = s.index.setFolders(relocked);
    setFolders(committed);
    const lockedIds = lockedFolderSubtreeIds(committed);
    const removedIds: string[] = drainRelockedTrackedItems(seenProtectedItemsRef.current, lockedIds);
    for (const [id, item] of ephemeralProtectedItemsRef.current) {
      if (item.folders.some(fid => lockedIds.has(fid))) {
        ephemeralProtectedItemsRef.current.delete(id);
        removedIds.push(id);
      }
    }
    const filtered = currentItems.current.filter(item => {
      const hit = item.folders.some(fid => lockedIds.has(fid));
      if (hit) removedIds.push(item.id);
      return !hit;
    });
    if (filtered.length !== currentItems.current.length) publish(filtered);
    if (removedIds.length > 0) void deleteCachedThumbnails(s.client.baseUrl, removedIds);
    purgeLockedItemsFromCachedBoards(activeLibraryKeyRef.current, isBoardItemProtectedForDisk);
    setBoards((prev) => stripLockedItemsFromBoards(prev, isItemIdLocked));
    exifCacheRef.current?.invalidate();
    ocrTextCacheRef.current.clear();
    sequencesRef.current?.clear();
    clearImageLoaders();
    bumpFolderLocks(n => n + 1);
    for (const folder of unlockedRoots) {
      void s.client.lockFolder(folder.id).catch(() => {});
    }
  }), [bumpFolderLocks, isBoardItemProtectedForDisk, isItemIdLocked, publish]);

  const itemThumbRevision = useCallback((id: string): number | undefined => {
    const mod = (itemMapRef.current.get(id) ?? active.current?.index.projectedItem(id))?.modifiedAt;
    const base = mod !== undefined && mod > 0 ? Math.trunc(mod) : 0;
    const manual = thumbnailRevisionsRef.current[id] ?? 0;
    const combined = base + manual;
    return combined > 0 ? combined : undefined;
  }, []);

  const sourceSession=active.current?.client;
  useEffect(() => {
    setReadOnlyLatched(false);
  }, [settings.serverUrl, settings.demoMode, status]);
  // Offline, edits queue as usual: the desktop decides once it is back.
  // While a fresh fast-online session is still awaiting `/api/library/info?mobile=1` with unknown
  // `readOnlyMode`, hold writes read-only conservatively so a read-only daemon never flashes write UI.
  const readOnlyMode = !demoMode && status !== "offline" && (stats.readOnlyMode === true || readOnlyLatched || (directoryAwaitingReadOnly && stats.readOnlyMode === undefined));
  readOnlyRef.current = readOnlyMode;

  const refreshBoardsInternal = useCallback(async () => {
    const requestId = ++boardsRequestSeq.current;
    const s = active.current;
    const key = activeLibraryKeyRef.current;
    const isDemo = demoRef.current;
    setBoardsLoading(true);
    try {
      const result = await syncLoadBoards({
        libraryKey: key,
        demoMode: isDemo,
        online: Boolean(s?.online),
        client: s?.client ?? null,
        isProtectedItemId: isBoardItemProtectedForDisk,
        demoItems: currentItems.current,
      });
      if (boardsRequestSeq.current !== requestId) {
        return { boards: boardsRef.current, fromCache: boardsOfflineRef.current };
      }
      if (!result.fromCache || isDemo) {
        boardSaveQueueRef.current?.noteServerBoards(result.boards);
      }
      // Preserve in-flight optimistic edits for any board currently flushing through the save queue.
      const mergedBoards = result.boards.map((remoteBoard) => {
        if (boardSaveQueueRef.current?.hasPending(remoteBoard.id)) {
          const local = boardsRef.current.find((entry) => entry.id === remoteBoard.id);
          if (local) return local;
        }
        return remoteBoard;
      });
      boardsRef.current = mergedBoards;
      const offline = result.fromCache && !isDemo;
      boardsOfflineRef.current = offline;
      setBoards(mergedBoards);
      setBoardsOffline(offline);
      return { ...result, boards: mergedBoards };
    } finally {
      if (boardsRequestSeq.current === requestId) setBoardsLoading(false);
    }
  }, [isBoardItemProtectedForDisk]);

  // Reload / switch cached moodboards whenever library, connection state, or folder lock topology changes.
  useEffect(() => {
    const key = activeLibraryKey;
    if (!demoMode) {
      const cached = loadCachedBoards(key);
      const safe = stripLockedItemsFromBoards(cached, isItemIdLocked);
      boardsRef.current = safe;
      const offline = status !== "connected";
      boardsOfflineRef.current = offline;
      setBoards(safe);
      setBoardsOffline(offline);
    }
    void refreshBoardsInternal();
  }, [activeLibraryKey, demoMode, status, folderLockRevision, refreshBoardsInternal, isItemIdLocked]);
  const mediaClient = useMemo<MediaClient | undefined>(() => {
    if (!sourceSession) return undefined;
    return {
      thumbnailLoader: (id, cache, revision) =>
        sourceSession.thumbnailLoader(id, cache ?? !isItemIdProtected(id), revision ?? itemThumbRevision(id)),
      originalLoader: id => sourceSession.originalLoader(id),
      isProtectedItem: isItemInProtectedFolder,
      thumbnailVersion: (id) => thumbnailRevisions[id] ?? 0,
    };
  }, [sourceSession, isItemIdProtected, isItemInProtectedFolder, itemThumbRevision, thumbnailRevisions]);
  const pinnedSubtreeIds = useMemo(
    () => pinnedFolderSubtreeIds(folders, pinnedFolderIds, pendingPinFolderIds),
    [folders, pinnedFolderIds, pendingPinFolderIds],
  );
  const pinnedSubtreeRef = useRef<ReadonlySet<string>>(pinnedSubtreeIds);
  pinnedSubtreeRef.current = pinnedSubtreeIds;
  useEffect(()=>{ setPluginSession({client:demoMode?null:sourceSession??null,capabilities:demoMode?undefined:stats.pluginCapabilities}); },[stats,demoMode,sourceSession]);
  useEffect(() => {
    setMediaDiskHints({
      isOnline: () => Boolean(active.current?.online),
      mayExistOnDisk: (path: string) => {
        const pinned = pinnedSubtreeRef.current;
        if (pinned.size === 0) return false;
        const marker = "/thumbnail/item-";
        const idx = path.lastIndexOf(marker);
        if (idx < 0) return true;
        let id: string;
        try { id = decodeURIComponent(path.slice(idx + marker.length)); } catch { return true; }
        const item = itemMapRef.current.get(id);
        if (!item) return true;
        for (const fid of item.folders) {
          if (pinned.has(fid)) return true;
        }
        return false;
      },
    });
    return () => setMediaDiskHints(null);
  }, []);
  useEffect(()=>{ recoverTransfers(); },[]);
  useEffect(()=>wifiOnly(storage.getString("cache/wifi")==="yes"),[]);
  const sessionGeneration = seq.current;
  const isCurrentSession = useCallback(() => seq.current === sessionGeneration, [sessionGeneration]);
  const actions = useMemo(() => {
    const api: Omit<PhoenixActions, "hasDesktop" | "needsAccessCode" | "pairingNotSaved"> &
      Pick<PhoenixState, "pinnedBytes" | "setAnyTags" | "refreshImageEdit" | "setRefine"> = {
      pinnedBytes: id => active.current?.index.pinnedBytes(id) ?? 0,
      setRefine,
      setAnyTags,
      rememberDesktop,
      setColumns, setDisplay, setStudioPrefs, setFilter, setSort, setSortSpec, cycleSort: () => setSort(nextSort),
      readPage: async (query, cursor = null, limit = ITEM_PAGE_SIZE): Promise<CollectionPage> => {
        const offset = cursor ? Math.max(0, Number(cursor) || 0) : 0;
        const s = active.current;
        const presets = smartPresetsRef.current;
        const liveStats = statsRef.current;
        if (!s || demoRef.current) {
          const key = collectionQueryKey("sample", query);
          const compiled = compileCollectionQuery(query, foldersRef.current, presets, Date.now(), liveStats.tagParents);
          if (!compiled.supported) {
            return { key, items: [], previousCursor: null, nextCursor: null, total: 0, source: "demo", loading: false, error: compiled.unsupportedReason };
          }
          if (compiled.empty) {
            return { key, items: [], previousCursor: null, nextCursor: null, total: 0, source: "demo", loading: false, error: null };
          }
          const pool = compiled.trash ? trashRef.current : currentItems.current;
          const matched = pool.filter(compiled.matches).sort(compiled.compare);
          const slice = matched.slice(offset, offset + limit);
          return {
            key,
            items: slice,
            previousCursor: offset > 0 ? String(Math.max(0, offset - limit)) : null,
            nextCursor: offset + limit < matched.length ? String(offset + limit) : null,
            total: matched.length,
            source: "demo",
            loading: false,
            error: null,
          };
        }
        const current = () => active.current === s;
        const tagParents = liveStats.tagParents ?? s.index.tagParents;
        const compiled = compileCollectionQuery(query, foldersRef.current, presets, Date.now(), tagParents);
        if (!compiled.supported) {
          return { key: collectionQueryKey(s.client.baseUrl, query), items: [], previousCursor: null, nextCursor: null, total: 0, source: "index", loading: false, error: compiled.unsupportedReason };
        }
        if (compiled.empty) {
          return { key: collectionQueryKey(s.client.baseUrl, query), items: [], previousCursor: null, nextCursor: null, total: 0, source: "index", loading: false, error: null };
        }
        // Password-protected folders never persist items into offline SQLite. When locked, return
        // empty; when unlocked, always read live from the daemon without writing to SQLite.
        const protectedFolderQuery =
          query.base.kind === "folder" &&
          (isFolderPasswordProtectedInTree(foldersRef.current, query.base.folderId) ||
            (query.base.recursive &&
              [...folderSubtreeIds(foldersRef.current, query.base.folderId)].some((fid) =>
                protectedFolderIdsRef.current.has(fid),
              )));
        if (query.base.kind === "folder" && blockingLockedFolder(foldersRef.current, query.base.folderId) !== null) {
          return { key: collectionQueryKey(s.client.baseUrl, query), items: [], previousCursor: null, nextCursor: null, total: 0, source: "live", loading: false, error: null };
        }
        if (protectedFolderQuery) {
          if (!s.online) {
            return { key: collectionQueryKey(s.client.baseUrl, query), items: [], previousCursor: null, nextCursor: null, total: 0, source: "live", loading: false, error: null };
          }
          const folderBase = query.base as { readonly kind: "folder"; readonly folderId: string; readonly recursive: boolean };
          const wire =
            compiled.toItemListQuery(offset, limit, liveStats.mobileSearchVersion ?? 0) ?? {
              folderId: folderBase.folderId,
              includeSubfolders: folderBase.recursive,
              limit: Math.max(limit, ITEM_PAGE_SIZE),
              offset,
            };
          const attemptStartedAt = Date.now();
          const startLockRev = folderLockRevisionRef.current;
          try {
            const { items: rows, hasMore } = await retryTransientNetwork(
              () => listPage(s.client, wire),
              {
                delaysMs: TRANSIENT_RETRY_DELAYS_MS,
                maxElapsedMs: OFFLINE_GRACE_MS,
                isCurrent: current,
              },
            );
            if (
              !current() ||
              folderLockRevisionRef.current !== startLockRev ||
              blockingLockedFolder(foldersRef.current, folderBase.folderId) !== null
            ) {
              return { key: collectionQueryKey(s.client.baseUrl, query), items: [], previousCursor: null, nextCursor: null, total: null, source: "live", loading: false, error: null };
            }
            noteOnlineSuccess(s);
            const edits = new Map<string, ItemUpdate[]>();
            for (const entry of s.index.queue) if (entry.type === "edit" && !entry.error) {
              edits.set(entry.id, [...(edits.get(entry.id) ?? []), entry.update]);
            }
            const overlaid = rows
              .map((item) => edits.get(item.id)?.reduce(applyItemUpdate, item) ?? item)
              .filter((item) => !item.folders.some((fid) => lockedFolderIdsRef.current.has(fid)))
              .map((projected) => {
                if (isItemInProtectedFolder(projected)) {
                  ephemeralProtectedItemsRef.current.set(projected.id, projected);
                }
                return projected;
              })
              .filter((item) => (compiled.localOnlyReason ? compiled.matches(item) : compiled.trash ? item.trashed : !item.trashed));
            const unfiltered =
              !query.kinds?.length &&
              !query.extensions?.length &&
              !query.tagFilter &&
              !query.rating &&
              !query.shape &&
              !query.colorFamily &&
              !query.unseenOnly &&
              !query.favoritesOnly &&
              query.dateFromMs == null &&
              query.dateToMs == null &&
              !query.searchText?.trim();
            const targetFolder = foldersRef.current.find((f) => f.id === folderBase.folderId);
            const liveTotal =
              unfiltered && targetFolder
                ? folderBase.recursive
                  ? targetFolder.recursiveItemCount
                  : targetFolder.itemCount
                : null;
            return {
              key: collectionQueryKey(s.client.baseUrl, query),
              items: overlaid,
              previousCursor: offset > 0 ? String(Math.max(0, offset - limit)) : null,
              nextCursor: hasMore ? String(offset + rows.length) : null,
              total: liveTotal,
              source: "live",
              loading: false,
              error: null,
            };
          } catch (error) {
            if (error instanceof NetworkError) failure(s, error, Date.now() - attemptStartedAt);
            return { key: collectionQueryKey(s.client.baseUrl, query), items: [], previousCursor: null, nextCursor: null, total: null, source: "live", loading: false, error: null };
          }
        }
        // When initial sync is complete and SQLite is healthy, serve directly from SQLite index with pending edits overlaid.
        if ((s.index.initialSyncComplete && !s.index.indexRebuilding) || !s.online || compiled.localOnlyReason !== null) {
          return s.index.readCollectionPage(query, offset, limit, current, presets, offset > 0);
        }
        // During initial sync or index rebuild, serve exact supported queries from verified server and overlay pending edits.
        const wire = compiled.toItemListQuery(offset, limit, liveStats.mobileSearchVersion ?? 0);
        if (wire) {
          const attemptStartedAt = Date.now();
          try {
            const { items: rows, hasMore } = await retryTransientNetwork(
              () => listPage(s.client, wire),
              {
                delaysMs: TRANSIENT_RETRY_DELAYS_MS,
                maxElapsedMs: OFFLINE_GRACE_MS,
                isCurrent: current,
              },
            );
            if (!current()) {
              return { key: collectionQueryKey(s.client.baseUrl, query), items: [], previousCursor: null, nextCursor: null, total: null, source: "live", loading: false, error: null };
            }
            noteOnlineSuccess(s);
            s.index.upsert(rows);
            const edits = new Map<string, ItemUpdate[]>();
            for (const entry of s.index.queue) if (entry.type === "edit" && !entry.error) {
              edits.set(entry.id, [...(edits.get(entry.id) ?? []), entry.update]);
            }
            const overlaid = rows
              .map((item) => edits.get(item.id)?.reduce(applyItemUpdate, item) ?? item)
              .filter((item) => compiled.trash ? item.trashed : !item.trashed);
            const unfiltered =
              !query.kinds?.length &&
              !query.extensions?.length &&
              !query.tagFilter &&
              !query.rating &&
              !query.shape &&
              !query.colorFamily &&
              !query.unseenOnly &&
              !query.favoritesOnly &&
              query.dateFromMs == null &&
              query.dateToMs == null &&
              !query.searchText?.trim();
            let liveTotal: number | null = null;
            const base = query.base;
            if (unfiltered && base.kind === "all" && liveStats.totalItems > 0) {
              liveTotal = liveStats.totalItems;
            } else if (unfiltered && base.kind === "folder") {
              const folder = foldersRef.current.find((f) => f.id === base.folderId);
              if (folder) liveTotal = base.recursive ? folder.recursiveItemCount : folder.itemCount;
            }
            return {
              key: collectionQueryKey(s.client.baseUrl, query),
              items: overlaid,
              previousCursor: offset > 0 ? String(Math.max(0, offset - limit)) : null,
              nextCursor: hasMore ? String(offset + rows.length) : null,
              total: liveTotal,
              source: "live",
              loading: false,
              error: null,
            };
          } catch (error) {
            if (error instanceof NetworkError) failure(s, error, Date.now() - attemptStartedAt);
            // Fall back to cached index with visible partial scope on failure.
          }
        }
        return s.index.readCollectionPage(query, offset, limit, current, presets, offset > 0, tagParents);
      },
      readCounts: async (): Promise<SidebarCounts> => {
        const s = active.current;
        const liveStats = statsRef.current;
        if (!s || demoRef.current) {
          return sidebarCountsFromItems(currentItems.current, trashRef.current, liveStats.tagGroups ?? [], liveStats.tagParents);
        }
        const local = await s.index.readCounts(liveStats.tagGroups ?? s.index.tagGroups, liveStats.tagParents ?? s.index.tagParents);
        return reconcileSidebarCounts(local, liveStats, !s.index.initialSyncComplete || s.index.indexRebuilding);
      },
      readTagPage: async (term = "", cursor = null, limit = 200) => {
        const offset = cursor ? Math.max(0, Number(cursor) || 0) : 0;
        const s = active.current;
        const liveStats = statsRef.current;
        if (!s || demoRef.current) {
          const all = tagSummariesFromItems(currentItems.current, liveStats.tagGroups ?? [], term, liveStats.tagParents);
          const page = all.slice(offset, offset + limit);
          return { entries: page, nextCursor: offset + page.length < all.length ? String(offset + page.length) : null };
        }
        return s.index.readTagPage(
          term,
          offset,
          limit,
          liveStats.tagGroups ?? s.index.tagGroups,
          liveStats.tagParents ?? s.index.tagParents,
        );
      },
      setTagParent: async (tag, parent) => {
        const s = active.current;
        if (!s || demoRef.current) {
          return { ok: false, message: tr("tagsui.reparent_requires_desktop") };
        }
        if (!s.online) {
          return { ok: false, message: tr("tagsui.reparent_offline") };
        }
        if (readOnlyRef.current) {
          return { ok: false, readOnly: true, message: READ_ONLY_MESSAGE };
        }
        try {
          await runReadOnlyGuardedWrite(
            {
              isReadOnly: () => readOnlyRef.current,
              latchReadOnly: () => { if (active.current === s) setReadOnlyLatched(true); },
            },
            () => s.client.setTagParent(tag, parent),
          );
          if (active.current !== s) return { ok: false };
          const nextParents = withUpdatedTagParent(
            statsRef.current.tagParents ?? s.index.tagParents,
            tag,
            parent,
          );
          s.index.setTagParents(nextParents);
          setStats((prev) => ({ ...prev, tagParents: nextParents }));
          bumpEdits((n) => n + 1);
          return { ok: true };
        } catch (error) {
          if (isReadOnlyError(error)) {
            if (active.current === s) setReadOnlyLatched(true);
            return { ok: false, readOnly: true, message: READ_ONLY_MESSAGE };
          }
          if (error instanceof NetworkError) failure(s, error);
          return { ok: false, message: error instanceof Error ? error.message : tr("tagsui.reparent_failed") };
        }
      },
      readDuplicatePage: async (cursor = null, limit = 50) => {
        const offset = cursor ? Math.max(0, Number(cursor) || 0) : 0;
        const s = active.current;
        if (!s || demoRef.current) {
          const all = duplicateClustersFromItems(currentItems.current);
          const page = all.slice(offset, offset + limit);
          return { clusters: page, nextCursor: offset + page.length < all.length ? String(offset + page.length) : null };
        }
        return s.index.readDuplicatePage(offset, limit);
      },
      registerSequence: (sequence, meta) => sequencesRef.current!.register(sequence, meta),
      extendSequence: (key, direction) =>
        sequencesRef.current!.extend(key, direction, (q, cursor) => api.readPage(q, cursor, ITEM_PAGE_SIZE)),
      savePreset: async (preset, options) => {
        const s = active.current;
        const previousPreset = smartPresetsRef.current.find((p) => p.id === preset.id);
        const result = latchIfReadOnlyResult(
          await syncSaveSmartFolder({
            preset,
            libraryKey: activeLibraryKeyRef.current,
            folders: foldersRef.current,
            demoMode: demoRef.current,
            online: Boolean(s?.online),
            client: s?.client ?? null,
            localOnly: options?.localOnly,
            previousPreset,
            currentServerList: statsRef.current.smartFolders,
            onServerList: (list) => {
              if (active.current !== s) return;
              const nextStats = { ...statsRef.current, smartFolders: list };
              s?.index.setSummary(nextStats);
              setStats(nextStats);
            },
            onNetworkError: (error) => {
              if (s) failure(s, error);
            },
          }),
          () => { if (active.current === s) setReadOnlyLatched(true); },
        );
        bumpPresets((n) => n + 1);
        return result;
      },
      deletePreset: async (presetId) => {
        const s = active.current;
        const result = latchIfReadOnlyResult(
          await syncDeleteSmartFolder({
            presetId,
            libraryKey: activeLibraryKeyRef.current,
            demoMode: demoRef.current,
            online: Boolean(s?.online),
            client: s?.client ?? null,
            currentServerList: statsRef.current.smartFolders,
            onServerList: (list) => {
              if (active.current !== s) return;
              const nextStats = { ...statsRef.current, smartFolders: list };
              s?.index.setSummary(nextStats);
              setStats(nextStats);
            },
            onNetworkError: (error) => {
              if (s) failure(s, error);
            },
          }),
          () => { if (active.current === s) setReadOnlyLatched(true); },
        );
        bumpPresets((n) => n + 1);
        return result;
      },
      switchProfile: async (profileId) => {
        const list = loadProfiles();
        const target = list.find((p) => p.id === profileId);
        if (!target) throw localizedError("error.profile_not_found");
        const token = await loadProfileToken(profileId);
        await connectWith({ serverUrl: target.serverUrl, bearerToken: token, demoMode: false });
        setProfiles(loadProfiles());
      },
      removeProfile: async (profileId) => {
        await forgetDesktopProfile({
          profileId,
          activeServerUrl: active.current?.client.baseUrl ?? null,
          pairedServerUrl: paired.current?.serverUrl ?? null,
          currentSettingsServerUrl: settingsRef.current.serverUrl,
          loadProfiles,
          removeStoredProfile,
          loadProfileToken,
          onForgetBackup: forgetCameraBackup,
          onClearActiveBackup: () => setBackupDestination(null),
          onPurgeBoards: purgeCachedBoards,
          onPurgeTagMetadata: purgePersistedTagMetadata,
          onProfilesUpdated: setProfiles,
          onDisconnectActive: (fallbackUrl, demo) => {
            paired.current = null;
            reset(demo, fallbackUrl);
          },
          onApplySettings: setSettings,
          saveSettings,
          connectFallback: (fallbackSettings) => connectWith(fallbackSettings, true),
          onError: (error) => setMessage(describe(error)),
        });
      },
      confirmLibraryFingerprintChange: async () => {
        const s = active.current;
        const change = fingerprintChangedRef.current;
        const liveStats = statsRef.current;
        if (!s || !change) return;
        await saveProfile({
          serverUrl: s.client.baseUrl,
          label: storage.getString("desktop/name/" + s.client.baseUrl) || liveStats.discoveryName || liveStats.name || s.client.baseUrl.replace(/^https?:\/\//, ""),
          libraryName: liveStats.name || "Suzaku Library",
          libraryFingerprint: change.current,
          bearerToken: s.client.token,
          activate: true,
        });
        if (active.current !== s || s.needsAccessCode) return;
        setBackupDestination(activateCameraBackup(s.client.baseUrl, s.client.token, liveStats.backupLibraryId));
        setProfiles(loadProfiles());
        setLibraryFingerprintChanged(null);
        void refresh(s);
      },
      randomFolder: (excludeId) => pickRandomFolder(foldersRef.current, excludeId),
      randomImage: async (excludeId) => {
        const s = active.current;
        if (!s || demoRef.current) return pickRandomImage(currentItems.current, excludeId);
        const local = await s.index.randomImage(excludeId);
        if (local) return local;
        if (s.online) {
          try {
            const seed = (Date.now() ^ Math.floor(Math.random() * 0xffffffff)) >>> 0;
            const page = await s.client.items({ kind: "image", orderBy: "RANDOM", seed, limit: 12, offset: 0 });
            if (active.current === s && page.length > 0) {
              s.index.upsert(page);
              return page.find((item) => item.id !== excludeId) ?? page[0] ?? null;
            }
          } catch { /* fall through */ }
        }
        return pickRandomImage(currentItems.current, excludeId);
      },
      setOrientation, setColorFamily, setSearchQuery, setSearchFolderScope, selectFolder, clearSelection, getItem,
      setSelectionMode: value => { if (value) setSelectionMode(true); else clearSelection(); },
      toggleSelectItem: id => {
        setSelectionMode(true);
        setSelectedIds(ids => ids.includes(id) ? ids.filter(i => i !== id) : [...ids, id]);
      },
      selectAllVisible: ids => {
        setSelectionMode(true);
        const target = ids ?? browseItems(currentItems.current, browseRef.current).map(i => i.id);
        setSelectedIds([...new Set(target)]);
      },
      connect: () => connectWith(settingsRef.current), applyPairing,
      submitPairingUri: raw => {
        const ticket = parsePairingUri(raw);
        if (!ticket) { setMessage({ key: "store.enter_pair_link" }); return false; }
        setPendingPairing(ticket); return true;
      },
      confirmPairing: async () => {
        const ticket = pendingPairingRef.current;
        if (!ticket) return;
        await applyPairing(ticket);
        if (pendingPairingRef.current === ticket) setPendingPairing(null);
      },
      cancelPairing: () => setPendingPairing(null),
      dismissLinkNotice: () => setLinkNotice(null),
      useDemo: () => {
        paired.current = null;
        reset(true);
        const next = { serverUrl: "", bearerToken: "", demoMode: true };
        setSettings(next);
        void saveSettings(next).catch(e => setMessage(describe(e)));
      },
      archiveMonths: async () => active.current?.index.archiveMonths() ?? [],
      archivePage: async (options,offset,limit) => {
        const s=active.current;
        return s ? s.index.indexedPage(options,limit,offset,()=>active.current===s) : null;
      },
      loadMore: async () => {
        const s = active.current;
        if (!s?.online || paging.current) return;
        paging.current = true; setLoadingMore(true);
        try {
          const { items: page, hasMore } = await listPage(s.client, { offset: s.offset, limit: ITEM_PAGE_SIZE });
          if (active.current !== s) return;
          noteOnlineSuccess(s);
          s.offset += page.length; s.index.upsert(page); merge(page, s);
          setHasMore(hasMore && currentItems.current.length < MAX_RESULT_ITEMS);
        } catch (e) { failure(s, e); }
        finally { if (active.current === s) { paging.current = false; setLoadingMore(false); } }
      },
      searchRemote, loadFolder, loadFolderPage,
      async searchSimilar(id, controller, limit) {
        const s = active.current;
        if (!s?.online || !statsRef.current.similarVersion) return;
        const page = await s.client.similar(id, controller, limit);
        if (active.current !== s || controller.signal.aborted) return;
        s.index.upsert(page);
        merge(page, s);
        return page.flatMap(item => getItem(item.id) ?? []);
      },
      updateMatching:async (query,onProgress)=>{
        const s=active.current;
        const liveStats=statsRef.current;
        if (!s?.online || (liveStats.mobileSearchVersion??0)<2 || s.client !== sourceSession) throw localizedError("error.reconnect_current_desktop");
        if (s.index.queue.some(e=>e.type==="edit")) throw localizedError("error.sync_edits_first");
        const write=!!query.action && !query.preview;
        if (write && readOnlyRef.current) throw new Error(READ_ONLY_MESSAGE);
        let applied=false;
        try{
          const result = write
            ? await runReadOnlyGuardedWrite(
                {
                  isReadOnly: () => readOnlyRef.current,
                  latchReadOnly: () => { if (active.current === s) setReadOnlyLatched(true); },
                },
                () => s.client.updateMatching(query),
              )
            : await s.client.updateMatching(query);
          applied=write;
          if(!write || !result.changeSetId || !result.status) return result;
          // The desktop applies the edit in a worker: follow it until it settles.
          const first={changeSetId:result.changeSetId,status:result.status,action:"",total:result.total??0,done:result.done??0,
            changed:result.changed??0,skipped:0,error:null,createdAt:0,updatedAt:0};
          const last=await s.client.awaitChangeSet(result.changeSetId,onProgress,{alive:()=>active.current===s},first);
          return {...result,status:last.status,total:last.total,done:last.done,changed:last.changed,error:last.error};
        } finally {
          if(write && statsRef.current.batchStatusVersion)s.history=true;
          if(applied && active.current===s) { clearSelection(); void refresh(s); }
        }
      },
      batchStatus:async key=>{
        const s=active.current;
        if(!s?.online || s.client!==sourceSession)throw localizedError("error.reconnect_same_desktop");
        s.history=true;
        return s.client.changeSetStatus(key);
      },
      undoBatch:async (key,onProgress)=>{
        const s=active.current;
        if(!s?.online || s.client!==sourceSession)throw localizedError("error.reconnect_same_desktop");
        if (readOnlyRef.current) throw localizedError("error.read_only_mode_on");
        try{
          return await runReadOnlyGuardedWrite(
            {
              isReadOnly: () => readOnlyRef.current,
              latchReadOnly: () => { if (active.current === s) setReadOnlyLatched(true); },
            },
            () => s.client.undoChangeSet(key,onProgress,{alive:()=>active.current===s}),
          );
        } finally {
          if(statsRef.current.batchStatusVersion)s.history=true;
          if(active.current===s)void refresh(s);
        }
      },
      searchOffline: (options = {}, limit = MAX_RESULT_ITEMS) => {
        const s = active.current;
        const tagParents = options.tagParents ?? statsRef.current.tagParents ?? s?.index.tagParents;
        const withHierarchy = tagParents ? { ...options, tagParents } : options;
        if (s) return s.index.search(withHierarchy, limit);
        const scope = withHierarchy.folderId && withHierarchy.includeSubfolders ?
          itemsInFolder(currentItems.current, foldersRef.current, withHierarchy.folderId, true) : currentItems.current;
        return browseItems(scope, { ...withHierarchy, folderId: withHierarchy.includeSubfolders ? null : withHierarchy.folderId }).slice(0, limit);
      },
      searchIndex: async (options = {}, limit = MAX_RESULT_ITEMS, current = () => true) => {
        const s = active.current;
        const tagParents = options.tagParents ?? statsRef.current.tagParents ?? s?.index.tagParents;
        const withHierarchy = tagParents ? { ...options, tagParents } : options;
        return s ? s.index.searchAsync(withHierarchy, limit, () => active.current === s && current()) : api.searchOffline(withHierarchy, limit);
      },
      updateItem: edit,
      // Desktop crop and rotation update the sparse edit table independently of
      // the metadata cursor. Revalidate just the settled viewer item on demand.
      refreshImageEdit:async id=>{
        const s=active.current;
        if(!s?.online || !statsRef.current.imageEditVersion)return;
        const pending=()=>s.index.queue.some(e=>e.type==="edit" && e.id===id);
        const before=s.index.getItem(id);
        if(!before || before.kind!=="image" || pending())return;
        try{
          const fresh=await s.client.item(id);
          if(active.current!==s || fresh?.id!==id || fresh.trashed || pending())return;
          const current=s.index.getItem(id);
          if(!current || current.modifiedAt!==before.modifiedAt ||
             !sameImageEdit(current.imageEdit, before.imageEdit))return;
          const modifiedAdvanced =
            fresh.modifiedAt !== undefined &&
            (current.modifiedAt === undefined || fresh.modifiedAt > current.modifiedAt);
          const contentChanged = current.blake3 !== fresh.blake3;
          if(!modifiedAdvanced && sameImageEdit(current.imageEdit, fresh.imageEdit) && !contentChanged)return;
          const next={
            ...current,
            ...(modifiedAdvanced ? { modifiedAt: fresh.modifiedAt } : {}),
            imageEdit:fresh.imageEdit,
            blake3:fresh.blake3,
          };
          if (modifiedAdvanced || contentChanged) {
            evictImageLoaders([id], s.client.baseUrl);
            await deleteCachedThumbnails(s.client.baseUrl, [id]);
          }
          s.index.upsert([next]);merge([next],s);
        } catch { /* An offline viewer keeps its last verified edit. */ }
      },
      saveCopy:async(id,imageEdit,options)=>{
        const s=active.current;
        if(!s?.online) throw localizedError("error.reconnect_to_save_copy");
        const {item,duplicate}=await runReadOnlyGuardedWrite(
          {
            isReadOnly: () => readOnlyRef.current,
            latchReadOnly: () => { if (active.current === s) setReadOnlyLatched(true); },
          },
          () => s.client.saveCopy(id,imageEdit,options),
        );
        if(active.current===s){setReadOnlyLatched(false);s.index.upsert([item]);merge([item],s);}
        return duplicate;
      },
      markSeen: id => { if (getItem(id)?.seen === false) edit(id, { seen: true }); },
      setRating: (id, star) => {
        const item = getItem(id);
        if (item) edit(id, { star: item.star === star ? 0 : withStar(item, star).star });
      },
      toggleFavourite: id => { const item = getItem(id); if (item) edit(id, { favourite: !item.favourite }); },
      addTag: (id, tag) => {
        const item = getItem(id);
        if (!item) return false;
        const updated = withTag(item, tag);
        return updated !== item && edit(id, { tags: updated.tags });
      },
      updateAnnotation: (id, annotation) => edit(id, { annotation }),
      editMany,
      batchSetRating: star => {
        const fields={star:Math.min(5,Math.max(0,Math.round(star)))};
        editMany(selectedIdsRef.current,()=>fields);
      },
      batchToggleFavourite: () => {
        const ids = selectedIdsRef.current;
        if (!ids.length) return false;
        let anyUnfavourited = false;
        let anyKnown = false;
        for (const id of ids) {
          const item = getItem(id);
          if (!item) continue;
          anyKnown = true;
          if (!item.favourite) {
            anyUnfavourited = true;
            break;
          }
        }
        if (!anyKnown) return false;
        const target = anyUnfavourited;
        return editMany(ids, (i) => (i.favourite === target ? undefined : { favourite: target }));
      },
      batchAddTag: tag => editMany(selectedIdsRef.current,i=>{
        const next=withTag(i,tag);
        return next===i?undefined:{tags:next.tags};
      }),
      batchAddToFolder: id => editMany(selectedIdsRef.current,i=>i.folders.includes(id)?undefined:{folders:[...i.folders,id]}),
      batchTrash: () => {
        const ids = selectedIdsRef.current;
        if (!api.trashItems(ids)) return [];
        clearSelection();
        return ids;
      },
      batchRestore: () => {
        if (!api.restoreItems(selectedIdsRef.current)) return false;
        clearSelection();
        return true;
      },
      trashItems: ids => { const update={trash:true}; return editMany(ids,()=>update); },
      restoreItems: ids => { const update={trash:false}; return editMany(ids,()=>update); },
      loadTrash: async () => {
        const s = active.current;
        if (!s) return;
        const current = () => active.current === s;
        await scanTrash(s);
        if (!current() || !s.online) return;
        // The sync delta carries trashed rows: catch up, reconcile the item window, then re-read trash.
        try { await s.index.sync(s.client, current); noteOnlineSuccess(s); }
        catch (e) { failure(s, e); return; }
        if (!current()) return;
        setLastSyncedAt(s.index.lastSyncedAt);
        await reconcilePendingWindow(s);
        await scanTrash(s);
      },
      syncNow: async () => {
        const session = active.current;
        if (!session?.online) return;
        session.pinRetryAfter = 0;
        void resumePins(session);
        await refresh(session);
      },
      flushQueue: flush,
      retryQueued: async key => {
        const s = active.current;
        if (!s) return;
        await s.index.retry(key);
        if (active.current !== s) return;
        setQueue(s.index.queue);
        await flush();
      },
      discardQueued: key => {
        const s = active.current;
        if (!s) return;
        s.index.discard(key); setQueue(s.index.queue);
        void s.index.searchAsync({}, Math.max(ITEM_PAGE_SIZE, currentItems.current.length), () => active.current === s).then(items => { if (active.current === s) publish(items); });
        void scanTrash(s);
      },
      uploadItem: async upload => {
        const s = active.current;
        if (!s || s.client.baseUrl !== sourceSession?.baseUrl || s.client.token !== sourceSession.token) {
          if(upload.transferPath)await rollbackTransfer(upload.transferPath);
          return { status: "failed", error: tr(s ? "error.desktop_changed" : "error.pair_to_import") };
        }
        if (readOnlyRef.current) {
          announceReadOnly();
          if (upload.transferPath) await rollbackTransfer(upload.transferPath);
          return { status: "failed", error: READ_ONLY_MESSAGE };
        }
        let key: number;
        try { key = await s.index.enqueueUpload(upload); }
        catch (error) {
          if (upload.transferPath) await rollbackTransfer(upload.transferPath);
          return { status: "failed", error: showText(describe(error)) };
        }
        setQueue(s.index.queue);
        await flush();
        if (active.current !== s) return { status: "queued" };
        const outcome = s.index.uploadStatus(key);
        return outcome.status === "queued" ? { ...outcome, reason: s.online ? "server" : "offline" } : outcome;
      },
      clearDiskCache: async () => {
        const s = active.current;
        // The native clear keeps `uploads/`, so queued payloads (any server) survive it.
        // The offline library lives in SQLite, which the clear keeps.
        if (!await clearCache()) return { ok: false, message: tr("store.could_not_clear_cache") };
        resetRecentThumbnailCache();
        purgeAllCachedBoards();
        const pinned = s ? s.index.pinnedFolderIds.length : 0;
        if (!s || pinned === 0) return { ok: true, message: tr("store.cache_cleared") };
        s.index.requeuePins();
        if (active.current === s) setPendingPins(s.index.pendingPins);
        if (s.online) { void resumePins(s); return { ok: true, message: tr("store.cache_cleared_downloading", { count: pinned }) }; }
        return { ok: true, message: tr("store.cache_cleared_later", { count: pinned }) };
      },
      thumbnailLoader: (id, cache, revision) =>
        active.current?.client.thumbnailLoader(id, cache ?? !isItemIdProtected(id), revision ?? itemThumbRevision(id)),
      originalLoader: id => active.current?.client.originalLoader(id),
      pdfPageLoader: (id, page, cache) => active.current?.client.pdfPageLoader(id, page, cache ?? !isItemIdProtected(id)),
      pdfInfo: async (id) => active.current ? active.current.client.pdfInfo(id) : null,
      isItemProtected: (id) => isItemIdProtected(id),
      isItemLocked: (id) => isItemIdLocked(id),
      fetchScrubPreviewFrame: async (id, atMs, signal) => {
        const s = active.current;
        if (!s || demoRef.current || !s.online) return null;
        try {
          const bytes = await s.client.scrubPreviewBytes(id, atMs, signal);
          if (signal?.aborted || active.current !== s || !bytes.byteLength) return null;
          return createMemoryImageLoader(bytes) ?? null;
        } catch {
          return null;
        }
      },
      captureVideoFrame: async (id, positionMs, mode) => {
        const s = active.current;
        if (!s || demoRef.current) {
          throw localizedError("error.pair_to_capture");
        }
        if (!s.online) {
          throw localizedError("error.connect_to_capture");
        }
        const result = await runReadOnlyGuardedWrite(
          {
            isReadOnly: () => readOnlyRef.current,
            latchReadOnly: () => { if (active.current === s) setReadOnlyLatched(true); },
          },
          () => s.client.captureVideoFrame(id, positionMs, mode),
        );
        if (active.current !== s) return result;
        setReadOnlyLatched(false);
        if (result.mode === "thumbnail") {
          evictThumbnailLoader(s.client.baseUrl, s.client.token, id);
          await deleteCachedThumbnails(s.client.baseUrl, [id]);
          bumpThumbnailRevision(id);
        }
        await refresh(s).catch(() => {});
        return result;
      },
      resetItemThumbnail: async (id) => {
        const s = active.current;
        if (!s || demoRef.current) {
          throw localizedError("error.pair_to_reset_thumbnail");
        }
        if (!s.online) {
          throw localizedError("error.connect_to_reset_thumbnail");
        }
        const result = await runReadOnlyGuardedWrite(
          {
            isReadOnly: () => readOnlyRef.current,
            latchReadOnly: () => { if (active.current === s) setReadOnlyLatched(true); },
          },
          () => s.client.resetThumbnail(id),
        );
        if (active.current !== s) return result;
        setReadOnlyLatched(false);
        await invalidateResetThumbnail(s.client.baseUrl, s.client.token, id, {
          bumpRevision: () => bumpThumbnailRevision(id),
          refresh: () => refresh(s).catch(() => {}),
        });
        return result;
      },
      prefetchMedia: (id, kind = "original", signal) => {
        const client = active.current?.client;
        if (!client) return;
        if (kind === "thumbnail") {
          // Warm encoded bytes + disk cache directly for unprotected items; calling
          // loader.loadImage() decodes at full natural resolution and misses NitroUI's view cache.
          const pending = prefetchThumbnailBytes(client, id, isItemIdProtected(id), undefined, itemThumbRevision(id), signal);
          if (signal) return pending;
          void pending?.catch(() => {});
          return;
        }
        const loader = client.originalLoader(id);
        if (loader && typeof loader.loadImage === "function") {
          void Promise.resolve(loader.loadImage()).catch(() => {});
        }
      },
      mediaSource: async (id, kind = "original") => {
        const clip = SAMPLE_MOVIES.get(id);
        if (demoRef.current && kind === "original" && clip !== undefined) {
          const url = await demoVideo(clip);
          return url && demoRef.current ? { url, bearerToken: "" } : null;
        }
        const s = active.current;
        if (!s) return null;
        const uri = await getCacheFileUri(mediaPath(s.client.baseUrl, id, kind));
        if (active.current !== s) return null;
        return uri
          ? { url: uri, bearerToken: "" }
          : {
              url: kind === "original" ? s.client.originalUrl(id) : s.client.thumbnailUrl(id, itemThumbRevision(id)),
              bearerToken: s.client.token,
            };
      },
      shareMediaSource: async (item, stripLocation) => {
        const s = active.current;
        const effectiveStrip = stripLocation ?? studioPrefsRef.current.stripLocationOnShare;
        return resolveShareMediaSource({
          item,
          stripLocation: effectiveStrip,
          demoMode: demoRef.current,
          online: Boolean(s?.online),
          serverSupportsRemoveLocation: Boolean(statsRef.current.removeLocation),
          baseUrl: s?.client.baseUrl ?? null,
          bearerToken: s?.client.token ?? "",
          readDefaultSource: () => api.mediaSource(item.id, "original"),
          probeRemoveLocation: s ? (id) => s.client.probeOriginalRemoveLocation(id) : undefined,
        });
      },
      pinFolderOffline: async (folderId, callback) => {
        const s = active.current;
        if (!s) throw localizedError("error.pair_to_download_folder");
        try {
          await s.index.pinFolderOffline(folderId, s.client, progress => {
            if (active.current === s) { setProgress(progress); callback?.(progress); }
          }, undefined, () => active.current === s);
        } finally { if (active.current === s) { setPins(s.index.pinnedFolderIds); setPendingPins(s.index.pendingPins); setProgress(null); } }
      },
      cancelPinFolder: id => {
        active.current?.index.cancelPinFolder(id);
      },
      unpinFolderOffline: async id => {
        const s = active.current;
        if (!s) return;
        await s.index.unpinFolderOffline(id);
        if (active.current === s) { setPins(s.index.pinnedFolderIds); setPendingPins(s.index.pendingPins); setProgress(prev => prev?.folderId === id ? null : prev); }
      },
      unlockFolder: async (folderId, password) => {
        const s = active.current;
        if (!s) throw localizedError("error.pair_to_unlock_folder");
        await s.client.unlockFolder(folderId, password);
        const refreshed = await s.client.fetchDirectory().catch(async () => ({
          stats: null as LibraryStats | null,
          folders: await s.client.folders(),
        }));
        if (active.current !== s) return;
        const committed = s.index.setFolders(refreshed.folders);
        setFolders(committed);
        if (refreshed.stats) {
          s.index.setSummary(refreshed.stats);
          s.index.setTagGroups(refreshed.stats.tagGroups ?? []);
          if (refreshed.stats.tagParents !== undefined) {
            s.index.setTagParents(refreshed.stats.tagParents);
          }
          setStats(refreshed.stats);
        }
        bumpFolderLocks(n => n + 1);
      },
      lockFolder: async folderId => {
        const s = active.current;
        if (!s) throw localizedError("error.pair_to_lock_folder");
        const purgeLocalLocked = (committed: readonly PhoenixFolder[], stripTags: boolean) => {
          const lockedIds = lockedFolderSubtreeIds(committed);
          const removedIds: string[] = drainRelockedTrackedItems(seenProtectedItemsRef.current, lockedIds);
          for (const [id, item] of ephemeralProtectedItemsRef.current) {
            if (item.folders.some(fid => lockedIds.has(fid))) {
              ephemeralProtectedItemsRef.current.delete(id);
              removedIds.push(id);
            }
          }
          const filtered = currentItems.current.filter(item => {
            const hit = item.folders.some(fid => lockedIds.has(fid));
            if (hit) removedIds.push(item.id);
            return !hit;
          });
          if (filtered.length !== currentItems.current.length) publish(filtered);
          if (removedIds.length > 0) void deleteCachedThumbnails(s.client.baseUrl, removedIds);
          purgeCachedBoards(activeLibraryKeyRef.current);
          setBoards((prev) => stripLockedItemsFromBoards(prev, (id) => isBoardItemCurrentlyLocked(id, lockedIds, resolveKnownItem, seenProtectedItemsRef.current)));
          if (stripTags) {
            s.index.clearTagParents();
            s.index.setTagGroups([]);
            setStats((prev) => ({ ...prev, tagParents: {}, tagGroups: [], tagGroupCount: 0 }));
          }
          exifCacheRef.current?.invalidate();
          ocrTextCacheRef.current.clear();
          sequencesRef.current?.clear();
          clearImageLoaders();
          bumpFolderLocks(n => n + 1);
        };
        // Purge locked items and vault-only tag names locally BEFORE awaiting network lock/refresh
        // so flaky networks never leave protected items or vault tag names visible or cached locally.
        const lockingSubtree = folderSubtreeIds(foldersRef.current, folderId);
        const locallyLocked = foldersRef.current.map(f =>
          lockingSubtree.has(f.id)
            ? { ...f, isLocked: true, isPasswordProtected: true, itemCount: 0, recursiveItemCount: 0, ...(f.unseenCount !== undefined ? { unseenCount: 0 } : {}), coverItemId: undefined }
            : f,
        );
        const localCommitted = s.index.setFolders(locallyLocked);
        setFolders(localCommitted);
        purgeLocalLocked(localCommitted, true);

        await s.client.lockFolder(folderId);
        const refreshed = await s.client.fetchDirectory().catch(async () => ({
          stats: null as LibraryStats | null,
          folders: await s.client.folders(),
        }));
        if (active.current !== s) return;
        const committed = s.index.setFolders(refreshed.folders);
        setFolders(committed);
        if (refreshed.stats) {
          s.index.setSummary(refreshed.stats);
          s.index.setTagGroups(refreshed.stats.tagGroups ?? []);
          s.index.setTagParents(refreshed.stats.tagParents ?? {});
          setStats(refreshed.stats);
        }
        purgeLocalLocked(committed, !refreshed.stats);
      },
      loadBoards: async () => (await refreshBoardsInternal()).boards,
      prepareBoardsForEdit: async () =>
        prepareLiveBoardsForEdit({
          demoMode: demoRef.current,
          readOnlyMode: readOnlyRef.current,
          currentBoards: boardsRef.current,
          refreshLive: refreshBoardsInternal,
        }),
      saveBoard: async (board) => {
        const s = active.current;
        const key = activeLibraryKeyRef.current;
        const isDemo = demoRef.current;
        const isStillCurrent = () => (isDemo ? demoRef.current : active.current === s && activeLibraryKeyRef.current === key);
        const canOptimistic = Boolean(board.id && (isDemo || (s?.online && !readOnlyRef.current)));
        const fallbackBoard = board.id ? boardsRef.current.find((entry) => entry.id === board.id) : undefined;
        // Apply board edits optimistically in local state immediately so rapid edits layer cleanly
        // without waiting on the previous HTTP round-trip.
        if (canOptimistic && isStillCurrent()) {
          setBoards((prev) => {
            const idx = prev.findIndex((entry) => entry.id === board.id);
            const next = idx >= 0 ? prev.map((entry, i) => (i === idx ? board : entry)) : [...prev, board];
            boardsRef.current = next;
            return next;
          });
        }
        return boardSaveQueueRef.current!.enqueue(
          board,
          async (latestBoard, expectedUpdatedAtMs) =>
            latchIfReadOnlyResult(
              await syncSaveBoard({
                board: latestBoard,
                libraryKey: key,
                demoMode: isDemo,
                online: Boolean(s?.online),
                readOnlyMode: readOnlyRef.current,
                client: s?.client ?? null,
                expectedUpdatedAtMs,
                isProtectedItemId: isBoardItemProtectedForDisk,
              }),
              () => {
                if (isStillCurrent()) setReadOnlyLatched(true);
              },
            ),
          {
            refreshServerBoard: async (boardId) => {
              if (!s?.online || isDemo) return undefined;
              const remote = await s.client.boards();
              boardSaveQueueRef.current?.noteServerBoards(remote);
              return remote.find((entry) => entry.id === boardId);
            },
            onConflictMerged: (merged) => {
              if (!isStillCurrent()) return;
              setBoards((prev) => {
                const idx = prev.findIndex((entry) => entry.id === merged.id);
                const next = idx >= 0 ? prev.map((entry, i) => (i === idx ? merged : entry)) : [...prev, merged];
                boardsRef.current = next;
                return next;
              });
            },
            onSettled: (result, sentBoard, hasNewerLocalEdit) => {
              if (!isStillCurrent()) return;
              if (result.ok && result.board) {
                const saved = result.board;
                if (!hasNewerLocalEdit) {
                  setBoards((prev) => {
                    const idx = prev.findIndex((entry) => entry.id === saved.id);
                    const next = idx >= 0 ? prev.map((entry, i) => (i === idx ? saved : entry)) : [...prev, saved];
                    boardsRef.current = next;
                    return next;
                  });
                }
                if (result.synced) setReadOnlyLatched(false);
              } else if (!result.ok && !result.conflict && !hasNewerLocalEdit && canOptimistic) {
                // Roll back to the last server-confirmed board (not an unsaved intermediate edit)
                // when an unpermitted write (423 Read-Only / 403 Locked / offline) fails.
                const rollbackTarget =
                  (sentBoard.id ? boardSaveQueueRef.current?.lastConfirmedBoard(sentBoard.id) : undefined) ??
                  fallbackBoard;
                if (rollbackTarget) {
                  setBoards((prev) => {
                    const idx = prev.findIndex((entry) => entry.id === rollbackTarget.id);
                    if (idx < 0) return prev;
                    const next = prev.map((entry, i) => (i === idx ? rollbackTarget : entry));
                    boardsRef.current = next;
                    return next;
                  });
                }
              }
            },
          },
        );
      },
      deleteBoard: async (boardId) => {
        const s = active.current;
        const key = activeLibraryKeyRef.current;
        const isDemo = demoRef.current;
        const isStillCurrent = () => (isDemo ? demoRef.current : active.current === s && activeLibraryKeyRef.current === key);
        // Drop any queued edits and await any in-flight save for this board before deleting so a
        // racing save can never recreate the deleted board on the daemon.
        await boardSaveQueueRef.current!.cancelAndDrain(boardId);
        if (!isStillCurrent()) {
          return { ok: false, synced: false };
        }
        const result = latchIfReadOnlyResult(
          await syncDeleteBoard({
            boardId,
            libraryKey: key,
            demoMode: isDemo,
            online: Boolean(s?.online),
            readOnlyMode: readOnlyRef.current,
            client: s?.client ?? null,
          }),
          () => {
            if (isStillCurrent()) setReadOnlyLatched(true);
          },
        );
        if (result.ok && isStillCurrent()) {
          setBoards((prev) => {
            const next = prev.filter((entry) => entry.id !== boardId);
            boardsRef.current = next;
            return next;
          });
          if (result.synced) setReadOnlyLatched(false);
        }
        return result;
      },
      addItemsToBoard: async (boardId, itemIds) => {
        const prep = await api.prepareBoardsForEdit();
        if (!prep.ok) {
          return {
            ok: false,
            synced: false,
            readOnly: prep.readOnly,
            offline: prep.offline,
            message: prep.message,
          };
        }
        const target = prep.boards.find((entry) => entry.id === boardId);
        if (!target) {
          return { ok: false, synced: false, message: "Moodboard not found." };
        }
        const resolvedItems = itemIds
          .map((id) => resolveKnownItem(id) ?? null)
          .filter((item): item is PhoenixItem => item !== null && !item.trashed);
        if (resolvedItems.length === 0) {
          return { ok: false, synced: false, message: "No items available to add." };
        }
        const updated = addLibraryItemsToBoard(target, resolvedItems);
        return api.saveBoard(updated);
      },
      newAssistantChat: () => {
        leaveChat();
        for (const message of messagesRef.current) {
          if (message.proposal?.status !== "proposed" || outstanding(message)) continue;
          proposals.current.delete(message.proposal.id);
          markProposal(message.proposal.id, "dismissed");
        }
        // A later checkpoint can still need any applied sample inverse.
        const retained = new Set<string>();
        for (const thread of threadsRef.current) for (const m of thread.messages) {
          if (m.proposal && (m.proposal.status === "proposed" || outstanding(m))) retained.add(m.proposal.id);
        }
        for (const id of proposals.current.keys()) if (!retained.has(id)) proposals.current.delete(id);
        const newId = `thread-${Date.now()}-${++serial.current}`;
        const fresh: AssistantThread = { id: newId, title: "New Chat", messages: [], updatedAt: Date.now() };
        activeThreadIdRef.current = newId;
        setActiveThreadId(newId);
        const next = [fresh, ...threadsRef.current.filter(t => t.messages.length > 0)];
        threadsRef.current = next;
        setThreads(next);
        saveAssistantThreads(next, activeThreadIdRef.current);
        messagesRef.current = [];
        setMessagesState([]);
      },
      switchAssistantThread: threadId => {
        const target = threadsRef.current.find(t => t.id === threadId);
        if (!target) return;
        leaveChat();
        activeThreadIdRef.current = target.id;
        setActiveThreadId(target.id);
        messagesRef.current = [...target.messages];
        setMessagesState(messagesRef.current);
      },
      renameAssistantThread: (threadId, title) => {
        const clean = title.trim();
        if (!clean) return;
        const next = threadsRef.current.map(t => t.id === threadId ? { ...t, title: clean } : t);
        threadsRef.current = next;
        setThreads(next);
        saveAssistantThreads(next, activeThreadIdRef.current);
      },
      deleteAssistantThread: threadId => {
        const thread = threadsRef.current.find(t => t.id === threadId);
        if (!thread || thread.messages.some(outstanding)) return false;
        // Deleting another chat must not cancel the reply that is streaming into this one.
        if (activeThreadIdRef.current === threadId) {
          leaveChat();
        }
        deleteFallback.current = null;
        const remaining = threadsRef.current.filter(t => t.id !== threadId);
        const next = remaining.length > 0 ? remaining : [{ id: `thread-${Date.now()}`, title: "New Chat", messages: [], updatedAt: Date.now() }];
        threadsRef.current = next;
        setThreads(next);
        saveAssistantThreads(next, activeThreadIdRef.current);
        if (activeThreadIdRef.current === threadId) {
          const fallback = sortThreads(next)[0]!;
          deleteFallback.current = { id: fallback.id, messages: fallback.messages };
          activeThreadIdRef.current = fallback.id;
          setActiveThreadId(fallback.id);
          messagesRef.current = [...fallback.messages];
          setMessagesState([...fallback.messages]);
        }
        return true;
      },
      restoreAssistantThread: (thread, wantActive = false) => {
        if (threadsRef.current.some(t => t.id === thread.id)) return;
        // Undo only reopens the chat while the user is still in the one that took its place,
        // untouched and not mid-reply; otherwise it just comes back in the list.
        const fallback = deleteFallback.current;
        deleteFallback.current = null;
        const activate = wantActive && fallback !== null && !activity.busy(chatLibrary.current)
          && activeThreadIdRef.current === fallback.id
          && threadsRef.current.find(t => t.id === fallback.id)?.messages === fallback.messages;
        // Opening it replaces the blank chat that deleting the last chat left behind.
        const base = activate ? threadsRef.current.filter(t => t.messages.length > 0) : threadsRef.current;
        const next = insertThread(base, thread);
        threadsRef.current = next;
        setThreads(next);
        // Pin the chat that will be open after this, so the 50-chat cap never drops it.
        saveAssistantThreads(next, activate ? thread.id : activeThreadIdRef.current);
        if (!activate) return;
        leaveChat();
        activeThreadIdRef.current = thread.id;
        setActiveThreadId(thread.id);
        messagesRef.current = [...thread.messages];
        setMessagesState([...thread.messages]);
      },
      forkAssistantThread: messageId => {
        const msgs = messagesRef.current;
        const idx = msgs.findIndex(m => m.id === messageId);
        if (idx < 0) return;
        const slice = msgs.slice(0, idx + 1);
        const current = threadsRef.current.find(t => t.id === activeThreadIdRef.current);
        const newId = `thread-${Date.now()}-${++serial.current}`;
        const forked: AssistantThread = {
          id: newId,
          title: tr("store.fork_title", { title: current?.title ?? tr("store.chat") }).slice(0, 36),
          messages: slice,
          updatedAt: Date.now(),
        };
        leaveChat();
        activeThreadIdRef.current = newId;
        setActiveThreadId(newId);
        const next = [forked, ...threadsRef.current];
        threadsRef.current = next;
        setThreads(next);
        saveAssistantThreads(next, activeThreadIdRef.current);
        messagesRef.current = [...slice];
        setMessagesState(messagesRef.current);
      },
      editAssistantMessage: (messageId, newText) => assistantAction(async (s, generation, epoch) => {
        const text = newText.trim();
        if (!text) return;
        const base = changeHistory(messagesRef.current, messageId, "edit");
        if (!base) return;
        const id = String(++serial.current);
        setMessages([...base, { id: id + "-user", role: "user", text, itemIds: [], createdAt: Date.now() }]);
        let reply: AssistantReply;
        if (s) {
          const controller = beginAssistantSignal();
          try {
            reply = await s.client.assistantChat(text, selectedIdsRef.current, controller.signal);
          } finally {
            if (assistantAbortRef.current === controller) assistantAbortRef.current = null;
          }
          if (active.current !== s || chatEpoch.current !== epoch) return;
          if (reply.items?.length) { s.index.upsert(reply.items); merge(reply.items, s); }
        } else {
          const result = demoAssistant(text, currentItems.current, selectedIdsRef.current, id);
          reply = result.reply; proposals.current.set(id, result.changes);
        }
        if (seq.current === generation && chatEpoch.current === epoch) {
          setMessages(messages => [...messages, { id, role: "assistant", ...reply, createdAt: Date.now() }]);
        }
      }),
      regenerateAssistantMessage: messageId => assistantAction(async (s, generation, epoch) => {
        const base = changeHistory(messagesRef.current, messageId, "retry");
        if (!base) return;
        const userPrompt = base.findLast(m => m.role === "user")?.text;
        if (!userPrompt) return;
        setMessages(base);
        const id = String(++serial.current);
        let reply: AssistantReply;
        if (s) {
          const controller = beginAssistantSignal();
          try {
            reply = await s.client.assistantChat(userPrompt, selectedIdsRef.current, controller.signal);
          } finally {
            if (assistantAbortRef.current === controller) assistantAbortRef.current = null;
          }
          if (active.current !== s || chatEpoch.current !== epoch) return;
          if (reply.items?.length) { s.index.upsert(reply.items); merge(reply.items, s); }
        } else {
          const result = demoAssistant(userPrompt, currentItems.current, selectedIdsRef.current, id);
          reply = result.reply; proposals.current.set(id, result.changes);
        }
        if (seq.current === generation && chatEpoch.current === epoch) {
          setMessages(messages => [...messages, { id, role: "assistant", ...reply, createdAt: Date.now() }]);
        }
      }),
      deleteAssistantMessage: messageId => {
        const next = changeHistory(messagesRef.current, messageId, "delete");
        if (!next) return false;
        setMessages(next);
        return true;
      },
      revertAssistantToMessage: async messageId => {
        let committed = false;
        await assistantAction(async (s, generation, epoch) => {
          const library = chatLibrary.current;
          const current = () => seq.current === generation && chatEpoch.current === epoch;
          let attempted = false;
          try {
            const complete = await revertAfter(messagesRef.current, messageId, current, async (id, receipt) => {
              attempted = true;
              await undoProposal(s, library, id, receipt);
            });
            if (!complete || !current()) return;
            const next = changeHistory(messagesRef.current, messageId, "revert");
            if (!next) return;
            setMessages(next, true);
            committed = true;
          } finally {
            if (attempted && s && active.current === s) await refresh(s);
          }
        }, true);
        return committed;
      },
      dismissAssistantProposal: id => {
        if (!messagesRef.current.some(m => m.proposal?.id === id && m.proposal.status === "proposed" && !outstanding(m))) return;
        proposals.current.delete(id);
        markProposal(id, "dismissed");
      },
      sendAssistantPrompt: text => assistantAction(async (s, generation, epoch) => {
        text = text.trim();
        if (!text) return;
        const id = String(++serial.current);
        setMessages(messages => [...messages, { id: id + "-user", role: "user", text, itemIds: [], createdAt: Date.now() }]);
        let reply: AssistantReply;
        if (s) {
          const controller = beginAssistantSignal();
          try {
            reply = await s.client.assistantChat(text, selectedIdsRef.current, controller.signal);
          } finally {
            if (assistantAbortRef.current === controller) assistantAbortRef.current = null;
          }
          if (active.current !== s || chatEpoch.current !== epoch) return;
          if (reply.items?.length) { s.index.upsert(reply.items); merge(reply.items, s); }
        }
        else {
          const result = demoAssistant(text, currentItems.current, selectedIdsRef.current, id);
          reply = result.reply; proposals.current.set(id, result.changes);
        }
        if (seq.current === generation && chatEpoch.current === epoch) {
          setMessages(messages => [...messages, { id, role: "assistant", ...reply, createdAt: Date.now() }]);
        }
      }),
      applyAssistantProposal: id => assistantAction(async s => {
        if (!messagesRef.current.some(m => m.proposal?.id === id && m.proposal.status === "proposed" && !outstanding(m))) return;
        const library = chatLibrary.current;
        const previous = latestApplied(threadsRef.current)?.applied?.order ?? 0;
        const order = Math.max(previous, serial.current) + 1;
        serial.current = order;
        let changeId = id;
        if (s) {
          if (readOnlyRef.current) throw new Error(READ_ONLY_MESSAGE);
          markProposal(id, "applying");
          try {
            changeId = await s.client.applyChangeSet(id);
          } catch (error) {
            // A network failure may have lost a successful reply. Leave that marker intact.
            if (accessDenied(error)) markProposal(id, "proposed", undefined, library);
            else if (isReadOnlyError(error)) {
              markProposal(id, "proposed", undefined, library);
              if (active.current === s) setReadOnlyLatched(true);
              throw new Error(READ_ONLY_MESSAGE);
            }
            else if (error instanceof SuzakuApiError && (error.status === 404 || error.status === 409)) {
              markProposal(id, "rejected", undefined, library);
              if (error.status === 409 && active.current === s) await refresh(s);
            }
            throw error;
          }
        } else {
          const changes = proposals.current.get(id);
          if (!changes) { markProposal(id, "dismissed"); return; }
          const result = applyDemoChanges(currentItems.current, changes);
          proposals.current.set(id, result.applied);
          publish(result.items);
        }
        markProposal(id, "applied", { changeSetId: changeId, order }, library);
        if (s && active.current === s) await refresh(s);
      }, true),
      undoLastChangeSet: id => assistantAction(async s => {
        const last = latestApplied(threadsRef.current);
        if (!last?.applied || last.proposal?.id !== id ||
          !messagesRef.current.some(m => m.proposal?.id === id && m.applied?.changeSetId === last.applied?.changeSetId)) return;
        try { await undoProposal(s, chatLibrary.current, id, last.applied); }
        finally { if (s && active.current === s) await refresh(s); }
      }, true),
      stopAssistantReply: () => {
        leaveChat();
      },
      loadComments,
      loadItemExif,
      loadItemOcrText,
      addComment,
      updateComment,
      removeComment,
    };
    return api;
  }, [
    addComment,
    applyPairing,
    assistantAction,
    activity,
    beginAssistantSignal,
    leaveChat,
    loadComments,
    loadItemExif,
    loadItemOcrText,
    undoProposal,
    updateComment,
    clearSelection,
    connectWith,
    edit,
    editMany,
    failure,
    flush,
    getItem,
    loadFolder,
    loadFolderPage,
    markProposal,
    merge,
    noteOnlineSuccess,
    publish,
    reconcilePendingWindow,
    refresh,
    rememberDesktop,
    removeComment,
    reset,
    resumePins,
    saveAssistantThreads,
    scanTrash,
    isItemIdProtected,
    itemThumbRevision,
    searchRemote,
    setColumns,
    setDisplay,
    setMessages,
    setSort,
    setSortSpec,
    setStudioPrefs,
    sourceSession,
  ]);

  const indexReady = !indexStatus;
  const hasDesktop = !demoMode && (!!active.current || restoringSaved);
  const needsAccessCode = !!active.current?.needsAccessCode;
  const latest = useMemo(() => latestApplied(assistantThreads), [assistantThreads]);
  const lastChangeSetId = latest?.applied?.changeSetId ?? null;
  const undoableProposalId = latest?.proposal?.id ?? null;

  const backgroundState = useMemo<PhoenixBackgroundState>(
    () => ({ indexedFiles, indexStatus, pinProgress }),
    [indexedFiles, indexStatus, pinProgress],
  );
  const assistantState = useMemo<PhoenixAssistantState>(
    () => ({
      assistantMessages,
      assistantThreads,
      activeAssistantThreadId,
      assistantBusy,
      lastChangeSetId,
      undoableProposalId,
    }),
    [assistantMessages, assistantThreads, activeAssistantThreadId, assistantBusy, lastChangeSetId, undoableProposalId],
  );
  const coreStore = useMemo<PhoenixCoreStore>(
    () => ({
      ...actions,
      isCurrentSession,
      ...settings,
      demoMode,
      indexReady,
      connectionStatus: status,
      connectionMessage: showText(message, t),
      connectionMessageKey: typeof message === "string" ? null : message.key,
      folders,
      items,
      trashedItems,
      plugins: EMPTY_PLUGINS,
      libraryStats: stats,
      readOnlyMode,
      boards,
      boardsLoading,
      boardsOffline,
      unseenByFolder,
      columns,
      displayMode,
      thumbnailAspect,
      showFilenames,
      showMetadata,
      showExtension: studioPrefs.showExtension,
      showBadges,
      includeSubfolders: studioPrefs.includeSubfolders,
      showSubfoldersStrip,
      compactColumns: studioPrefs.compactColumns,
      wideColumns: studioPrefs.wideColumns,
      scheme: studioPrefs.scheme,
      wideSidebarCollapsed: studioPrefs.wideSidebarCollapsed,
      studioPrefs,
      sortSpec,
      profiles,
      smartPresets,
      backupDestination,
      libraryFingerprintChanged,
      filter,
      sort,
      orientation,
      colorFamily,
      searchQuery,
      searchFolderScope,
      refine,
      selectedFolderId,
      pendingPairing,
      linkNotice,
      inboxRevision,
      selectedIds,
      selectionMode,
      hasMore,
      loadingMore,
      pinnedFolderIds,
      pendingPinFolderIds,
      pendingQueue,
      lastSyncedAt,
      hasDesktop,
      needsAccessCode,
      pairingNotSaved,
      anyTags,
      editRevision,
      commentsRevision,
      folderLockRevision,
    }),
    [
      actions,
      isCurrentSession,
      settings,
      demoMode,
      indexReady,
      status,
      message,
      t,
      folders,
      items,
      trashedItems,
      stats,
      readOnlyMode,
      boards,
      boardsLoading,
      boardsOffline,
      unseenByFolder,
      columns,
      displayMode,
      thumbnailAspect,
      showFilenames,
      showMetadata,
      showBadges,
      showSubfoldersStrip,
      studioPrefs,
      sortSpec,
      profiles,
      smartPresets,
      backupDestination,
      libraryFingerprintChanged,
      filter,
      sort,
      orientation,
      colorFamily,
      searchQuery,
      searchFolderScope,
      refine,
      selectedFolderId,
      pendingPairing,
      linkNotice,
      inboxRevision,
      selectedIds,
      selectionMode,
      hasMore,
      loadingMore,
      pinnedFolderIds,
      pendingPinFolderIds,
      pendingQueue,
      lastSyncedAt,
      hasDesktop,
      needsAccessCode,
      pairingNotSaved,
      anyTags,
      editRevision,
      commentsRevision,
      folderLockRevision,
    ],
  );
  const store = useMemo<Store>(
    () => ({ ...coreStore, ...backgroundState, ...assistantState }),
    [coreStore, backgroundState, assistantState],
  );

  return (
    <PhoenixCoreContext value={coreStore}>
      <PhoenixBackgroundContext value={backgroundState}>
        <PhoenixAssistantContext value={assistantState}>
          <StoreContext value={store}>
            <MediaContext value={demoMode ? "sample" : mediaClient}>
              {children}
            </MediaContext>
          </StoreContext>
        </PhoenixAssistantContext>
      </PhoenixBackgroundContext>
    </PhoenixCoreContext>
  );
}

// A visible tile needs a new source only when the library changes. Keep index
// progress, sync notices, selection and Assistant updates out of its subscription.
export interface MediaClient extends Pick<PhoenixClient, "thumbnailLoader" | "originalLoader"> {
  readonly isProtectedItem?: (item: Pick<PhoenixItem, "id" | "folders">) => boolean;
  readonly thumbnailVersion?: (id: string) => number;
}
const MediaContext = createContext<MediaClient | "sample" | undefined>(undefined);
export const useMediaClient = () => useContext(MediaContext);

export function usePhoenixCore(): PhoenixCoreStore {
  const value = useContext(PhoenixCoreContext);
  if (!value) throw new Error("usePhoenixCore must be used inside SuzakuProvider");
  return value;
}

export function usePhoenixBackground(): PhoenixBackgroundState {
  const value = useContext(PhoenixBackgroundContext);
  if (!value) throw new Error("usePhoenixBackground must be used inside SuzakuProvider");
  return value;
}

export function usePhoenixAssistant(): PhoenixAssistantState {
  const value = useContext(PhoenixAssistantContext);
  if (!value) throw new Error("usePhoenixAssistant must be used inside SuzakuProvider");
  return value;
}

export function usePhoenix(): Store {
  const value = useContext(StoreContext);
  if (!value) throw new Error("useSuzaku must be used inside SuzakuProvider");
  return value;
}
export const useSuzaku = usePhoenix;
export const SuzakuProvider = PhoenixProvider;
