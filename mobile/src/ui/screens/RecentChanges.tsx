import { useEffect, useRef, useState } from "react";
import { View } from "nitro-ui-renderer";
import { useLocale, useT } from "../../i18n/index.ts";
import { batchProgress, changes, changeScope, matchingLabel, undoChange, watchChanges } from "../batch.ts";
import { usePhoenix } from "../store.tsx";
import { Label, ProgressBar, Tap, useTheme, useToast, useUndoToast } from "../kit.tsx";
import { formatCount } from "../protocol.ts";
import { Group } from "./ToolSheet.tsx";

export function BatchNotice() {
  const store = usePhoenix(),
    live = useRef(store);
  live.current = store;
  const undo = useUndoToast(100),
    status = useToast();
  const [showUndo, setUndo] = useState(false);
  useEffect(
    () =>
      watchChanges(({ server, message, change, historyOnly }) => {
        if (historyOnly) return;
        if (server !== live.current.serverUrl || live.current.demoMode) return;
        setUndo(!!change);
        if (change)
          undo.show(message, () => {
            if (live.current.serverUrl === server) void undoChange(live.current, change);
          });
        else status.show(message);
      }),
    [undo.show, status.show],
  );
  return showUndo ? undo.toast : status.toast;
}

function readActivity(server: string) {
  const entries = changes(server);
  const progress = batchProgress(server);
  return { server, entries, progress };
}

// Read the progress and Undo eligibility from the same event. A change can
// settle while this screen is visible, without a new store or route object.
export function useBatchActivity(server: string) {
  const t = useT();
  const [snapshot, setSnapshot] = useState(() => readActivity(server));
  useEffect(() => {
    const stop = watchChanges(event => {
      if (event.server === server) setSnapshot(readActivity(server));
    });
    setSnapshot(readActivity(server));
    return stop;
  }, [server]);
  const activity = snapshot.server === server ? snapshot : readActivity(server);
  const { entries, progress } = activity;
  const summary = progress ?? (entries.some(row => row.phase) ? t("batch.checking_progress") :
    entries.some(row => row.partial) ? t("batch.undo_available") : "");
  return { ...activity, summary };
}

export function RecentChanges({ activity }: { activity: ReturnType<typeof readActivity> }) {
  const store = usePhoenix(),
    { palette: p } = useTheme();
  const t = useT();
  const { locale } = useLocale();
  const { entries, progress } = activity;
  if (store.demoMode || !entries.length) return null;
  return (
    <View layout={{ paddingHorizontal: 16 }}>
      <Group title={t("batch.recent_changes")}>
        {entries.map((change) => (
          <View
            key={change.id}
            layout={{ flexDirection: "row", alignItems: "center", paddingVertical: 12, gap: 10 }}
          >
            <View layout={{ flex: 1 }}>
              <Label role="body" weight={500} color={change.partial ? p.warn : p.text}>
                {(change.phase === "checking"
                  ? t("batch.checking") + " · "
                  : change.phase === "undoing"
                    ? t("batch.undoing") + " · "
                    : change.phase
                      ? t("batch.applying") + " · "
                      : change.partial
                        ? t("batch.interrupted") + " · "
                        : "") +
                  matchingLabel(change.label) +
                  " · " +
                  (change.phase && change.total
                    ? t("batch.changed_of_files", {
                        changed: formatCount(change.changed),
                        count: formatCount(change.total),
                      })
                    : t("count.files", { count: formatCount(change.changed) }))}
              </Label>
              {change.phase && change.total ? (
                <View layout={{ marginTop: 9, marginBottom: 5 }}>
                  <ProgressBar value={change.changed / change.total} />
                </View>
              ) : null}
              <Label role="meta" marginTop={3} color={p.text2}>
                {changeScope(change) +
                  " · " +
                  new Date(change.at).toLocaleDateString(locale, {
                    month: "short",
                    day: "numeric",
                    year: "numeric",
                  })}
              </Label>
            </View>
            {!progress && !change.phase ? (
              <Tap
                label={t("batch.undo_change")}
                onTap={() => void undoChange(store, change)}
                layout={{ height: 44, justifyContent: "center" }}
              >
                <Label role="body" weight={600} color={p.accent}>
                  {t("common.undo")}
                </Label>
              </Tap>
            ) : null}
          </View>
        ))}
      </Group>
      <Label role="meta" color={p.text2} marginTop={8}>
        {t("batch.undo_window", { count: 30 })}
      </Label>
    </View>
  );
}
