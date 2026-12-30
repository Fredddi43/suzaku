// Frozen cross-track contract types for Suzaku Mobile Studio workspace.
// Type-only module with primitive and domain-type imports so Tracks A, B, C and D
// can develop and typecheck independently with zero circular dependencies.

import type { ColorFamily, DisplayMode, TagFilter, ThumbnailAspect } from "./logic.ts";
import type { MediaKind, PhoenixFolder, PhoenixItem } from "./protocol.ts";

// ---------------------------------------------------------------------------
// Visual & Preference Contracts (A <-> B, D)
// ---------------------------------------------------------------------------

export type ThemeChoice = "system" | "dark" | "light";

export type ShapeFilter = "portrait" | "landscape" | "square" | "panoramic";

export type RatingFilter =
  | { readonly mode: "any" }
  | { readonly mode: "min"; readonly stars: 1 | 2 | 3 | 4 | 5 }
  | { readonly mode: "exact"; readonly stars: 0 | 1 | 2 | 3 | 4 | 5 };

export type SearchField =
  | "name"
  | "tags"
  | "notes"
  | "url"
  | "extension"
  | "folderName"
  | "folderDescription"
  | "ocrText";

export type SortKey = "manual" | "created" | "modified" | "name" | "size" | "rating" | "random";
export type SortDirection = "asc" | "desc";

export interface CollectionSort {
  readonly key: SortKey;
  readonly direction: SortDirection;
  readonly seed?: number;
}

export interface StudioPreferences {
  readonly scheme: ThemeChoice;
  readonly displayMode: DisplayMode;
  readonly compactColumns: number; // 2..5
  readonly wideColumns: number; // 3..8
  readonly aspect: ThumbnailAspect;
  readonly showNames: boolean;
  readonly showMeta: boolean;
  readonly showExtension: boolean;
  readonly showBadges: boolean;
  readonly includeSubfolders: boolean;
  readonly showSubfolderStrip: boolean;
  readonly filmstripOpen: boolean | undefined;
  readonly videoAutoplay: boolean;
  readonly videoMuted: boolean;
  readonly videoLoop: boolean;
  readonly videoRate: number;
  readonly viewerSwipeRtl: boolean;
  readonly stripLocationOnShare: boolean;
  readonly wideSidebarCollapsed: boolean;
}

export interface PaneMetrics {
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
  readonly safeTop: number;
  readonly safeBottom: number;
  readonly safeLeft: number;
  readonly safeRight: number;
  readonly windowClass: "compact" | "wide";
  readonly railEdge: "left" | "right" | null;
  readonly sidebarDocked: boolean;
  readonly inspectorWidth: number;
}

// ---------------------------------------------------------------------------
// Unified Query & Collection Contracts (B -> A, D)
// ---------------------------------------------------------------------------

export type CollectionBase =
  | { readonly kind: "all" }
  | { readonly kind: "recent" }
  | { readonly kind: "unsorted" }
  | { readonly kind: "favorites" }
  | { readonly kind: "untagged" }
  | { readonly kind: "trash" }
  | { readonly kind: "folder"; readonly folderId: string; readonly recursive: boolean }
  | { readonly kind: "smart"; readonly presetId: string }
  | { readonly kind: "search"; readonly query: string; readonly folderId?: string; readonly recursive?: boolean };

export interface CollectionQuery {
  readonly base: CollectionBase;
  readonly searchText?: string;
  readonly searchFields?: readonly SearchField[];
  readonly tagFilter?: TagFilter;
  readonly colorFamily?: ColorFamily | null;
  readonly shape?: ShapeFilter | null;
  readonly rating?: RatingFilter;
  readonly kinds?: readonly MediaKind[];
  readonly extensions?: readonly string[];
  readonly unseenOnly?: boolean;
  readonly favoritesOnly?: boolean;
  readonly dateFromMs?: number;
  readonly dateToMs?: number;
  readonly sort: CollectionSort;
}

export type CollectionSource = "demo" | "live" | "index" | "partial";

export interface CollectionPage {
  readonly key: string;
  readonly items: readonly PhoenixItem[];
  readonly previousCursor: string | null;
  readonly nextCursor: string | null;
  readonly total: number | null;
  readonly source: CollectionSource;
  readonly loading: boolean;
  readonly error: string | null;
}

export interface SidebarCounts {
  readonly all: number | null;
  readonly recent: number | null;
  readonly unsorted: number | null;
  readonly favorites: number | null;
  readonly tags: number | null;
  readonly untagged: number | null;
  readonly duplicates: number | null;
  readonly trash: number | null;
}

export interface TagSummaryEntry {
  readonly name: string;
  readonly group: string | null;
  readonly color: string | null;
  readonly count: number;
  readonly parent?: string | null;
  readonly hasChildren?: boolean;
}

export interface DuplicateCluster {
  readonly digest: string;
  readonly count: number;
  readonly items: readonly PhoenixItem[];
}

export interface SmartFolderPreset {
  readonly id: string;
  readonly name: string;
  readonly origin: "builtin" | "desktop" | "local";
  readonly query: CollectionQuery;
  readonly supported: boolean;
  readonly unsupportedReason?: string;
  /** False when desktop holds a predicate mobile can evaluate read-only but cannot serialize back losslessly (e.g. `tag_untagged`). */
  readonly editable?: boolean;
}

export interface DesktopProfileSummary {
  readonly id: string;
  readonly label: string;
  readonly serverUrl: string;
  readonly libraryName: string;
  readonly libraryFingerprint: string | null;
  readonly active: boolean;
}

// ---------------------------------------------------------------------------
// Workspace Navigation & Intent Contracts (A <-> B, D)
// ---------------------------------------------------------------------------

export type UtilityDestination =
  | "tags"
  | "duplicates"
  | "smartFolders"
  | "boards"
  | "assistant"
  | "settings"
  | "libraryHub"
  | "search";

export interface ViewerSequence {
  readonly ids: readonly string[];
  readonly index: number;
  readonly sessionKey?: string;
  readonly windowStart?: number;
  readonly total?: number;
  readonly title?: string;
  readonly returnFolderId?: string;
}

export type WorkspaceIntent =
  | { readonly kind: "openCollection"; readonly query: CollectionQuery; readonly title?: string }
  | {
      readonly kind: "openUtility";
      readonly destination: UtilityDestination;
      readonly initialQuery?: string;
      readonly initialFolderScope?: { readonly folderId: string; readonly name: string } | null;
      readonly initialBoardId?: string;
    }
  | { readonly kind: "openFolder"; readonly folderId: string; readonly name?: string; readonly replace?: boolean }
  | { readonly kind: "randomFolder" }
  | { readonly kind: "randomImage" }
  | { readonly kind: "jump" }
  | { readonly kind: "import" }
  | { readonly kind: "showInfo"; readonly itemId: string }
  | { readonly kind: "openViewer"; readonly sequence: ViewerSequence }
  | { readonly kind: "back" };

export interface SidebarFolderItem {
  readonly folder: PhoenixFolder;
  readonly pinned: boolean;
  readonly offlineStatus?: "none" | "queued" | "downloading" | "ready" | "waitingWifi" | "error";
  readonly offlineProgress?: number;
}

// ---------------------------------------------------------------------------
// Native Inline Video & Platform Gesture Contracts (C -> A, D)
// ---------------------------------------------------------------------------

export interface InlineVideoOptions {
  readonly startMs: number;
  readonly autoplay: boolean;
  readonly muted: boolean;
  readonly loop: boolean;
  readonly rate: number;
}

export type InlineVideoCommand =
  | { readonly op: "play" }
  | { readonly op: "pause" }
  | { readonly op: "seek"; readonly ms: number; readonly exact: boolean; readonly requestId: number }
  | { readonly op: "rate"; readonly value: number }
  | { readonly op: "volume"; readonly value: number }
  | { readonly op: "mute"; readonly value: boolean }
  | { readonly op: "loop"; readonly value: boolean }
  | { readonly op: "pip"; readonly value: boolean }
  | { readonly op: "fullscreen"; readonly value: boolean }
  | { readonly op: "progress"; readonly value: boolean }
  | { readonly op: "abLoop"; readonly startMs: number | null; readonly endMs: number | null };

export type InlineVideoEventType =
  | "ready"
  | "firstFrame"
  | "state"
  | "progress"
  | "seeked"
  | "presentation"
  | "error"
  | "closed";

export type InlineVideoPlaybackState =
  | "loading"
  | "playing"
  | "paused"
  | "buffering"
  | "ended"
  | "failed";

export type InlineVideoPresentation = "inline" | "fullscreen" | "pip";

export interface InlineVideoEvent {
  readonly v: 1;
  readonly session: string;
  readonly seq: number;
  readonly type: InlineVideoEventType;
  readonly state: InlineVideoPlaybackState;
  readonly positionMs: number;
  readonly durationMs: number;
  readonly bufferedToMs: number;
  readonly seekable: boolean;
  readonly rate: number;
  readonly muted: boolean;
  readonly loop: boolean;
  readonly wall: number;
  readonly canPip: boolean;
  readonly presentation: InlineVideoPresentation;
  readonly requestId?: number;
  readonly code?: string;
}

export type GesturePhase = "begin" | "change" | "end" | "cancel";

export interface AccessibilitySnapshot {
  readonly screenReader: boolean;
  readonly reduceTransparency: boolean;
  readonly reduceMotion: boolean;
}

// ---------------------------------------------------------------------------
// Shared Inspector & Utility Body Props (D <-> A)
// ---------------------------------------------------------------------------

export interface InspectorBodyProps {
  readonly itemId: string;
  readonly width: number;
  readonly docked?: boolean;
  readonly onClose: () => void;
  /** Called only on explicit user dismissal (e.g. tapping the Close button), not navigation away. */
  readonly onDismiss?: () => void;
  readonly onNavigate?: (intent: WorkspaceIntent) => void;
}
