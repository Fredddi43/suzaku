import { useMemo, type ComponentType } from "react";
import { ScrollView, ScrollViewContent } from "nitro-ui-renderer";
import { useT } from "../../i18n/index.ts";
import { useChromePrefs, useFrameInfo } from "../chrome/ChromeContext.tsx";
import { Label, Tap, useTheme } from "../kit.tsx";
import type { PhoenixItem } from "../protocol.ts";
import { BoardsBody } from "../screens/BoardsScreen.tsx";
import { DuplicatesBody } from "../screens/DuplicatesScreen.tsx";
import { SmartFoldersBody } from "../screens/SmartFoldersScreen.tsx";
import { TagsBrowserBody } from "../screens/TagsBrowser.tsx";
import { usePhoenixCore } from "../store.tsx";
import type { CollectionQuery, WorkspaceIntent } from "../studioContracts.ts";

type Utility = "tags" | "duplicates" | "smartFolders" | "boards";
type Body = ComponentType<{
  initialDraftQuery?: CollectionQuery;
  initialBoardId?: string;
  boardNavSeq?: number;
  onActiveBoardChange?: (boardId: string | null) => void;
  onNavigate: (intent: WorkspaceIntent) => void;
  onClose: () => void;
}>;

const BODIES: Record<Utility, Body> = {
  tags: TagsBrowserBody,
  duplicates: DuplicatesBody,
  smartFolders: SmartFoldersBody,
  boards: BoardsBody,
};

export function utilityBody(name: Utility): Body {
  return BODIES[name];
}

/** The legacy index only exposes hashes on loaded records. Keep this scope explicit. */
export function LoadedDuplicates() {
  const { items } = usePhoenixCore();
  const frame = useFrameInfo();
  const { palette } = useTheme();
  const t = useT();
  const { dispatch } = useChromePrefs();
  const groups = useMemo(() => {
    const index = new Map<string, PhoenixItem[]>();
    for (const item of items) {
      if (item.trashed || !item.blake3 || !/^[a-f0-9]{64}$/i.test(item.blake3)) continue;
      const key = item.blake3.toLowerCase();
      const group = index.get(key) ?? [];
      group.push(item);
      index.set(key, group);
    }
    return [...index.values()].filter((group) => group.length > 1);
  }, [items]);
  return (
    <ScrollView layout={{ flex: 1, marginTop: frame.scrollTop }}>
      <ScrollViewContent layout={{ paddingHorizontal: 16, paddingBottom: frame.scrollBottom }}>
        <Label role="meta" color={palette.text2}>
          {groups.length ? t("chrome.exact_matches_loaded") : t("chrome.no_exact_matches_loaded")}
        </Label>
        {groups.slice(0, 50).map((group) => (
          <Tap
            key={group[0]!.id}
            label={group[0]!.name + ", " + t("chrome.copies", { count: group.length })}
            layout={{ height: 52, justifyContent: "center" }}
            onTap={() => dispatch({ kind: "openViewer", sequence: { ids: group.map((item) => item.id), index: 0 } })}
          >
            <Label role="body" color={palette.text} oneLine>
              {group.length + " × " + group[0]!.name}
            </Label>
          </Tap>
        ))}
      </ScrollViewContent>
    </ScrollView>
  );
}
