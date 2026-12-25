// One root stack, no system header and no system tab bar. Every screen declares its chrome to
// AppFrame (src/ui/chrome), which draws the Duo rail, the top bar or the docked sidebar.

export type ViewerParams = import("./studioContracts.ts").ViewerSequence & {
  /** Item ids in the order the viewer pages through them. */
  readonly ids: readonly string[];
  readonly index: number;
  readonly previousSet?: { folderId:string; name:string };
  readonly nextSet?: { folderId:string; name:string };
};

/** What the Wall (All Files) opens pre-filtered to. */
export type WallPreset = "all" | "videos" | "favourites" | "tags" | "trash";

// React Navigation needs `type` aliases (an interface has no index signature).
export type RootRoutes = {
  Home: undefined;
  Wall: { readonly preset?: WallPreset } | undefined;
  FolderDetail: { readonly folderId: string; readonly name: string };
  Search: undefined;
  Assistant: undefined;
  Viewer: ViewerParams;
  Compare: { readonly ids: readonly string[]; readonly leftIndex?: number; readonly rightIndex?: number };
  Editor: {itemId:string};
  Refine: undefined;
  Jump: {saved:import("./search.ts").Saved[]};
  RateFiles: {tool:"rate"};
  FileActions: {tool:"actions"};
  Selection: {tool:"actions"|"rate"|"tag"|"folder"};
  Info: { readonly itemId: string };
  DisplayOptions: undefined;
  TagFilter: undefined;
  LibraryHub: undefined;
  Pair: undefined;
};

/** Screens that open the viewer / info sheet all share the root stack. */
export type BrowseRoutes = Pick<RootRoutes, "Viewer" | "Info">;
