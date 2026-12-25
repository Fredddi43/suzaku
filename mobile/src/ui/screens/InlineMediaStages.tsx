import { useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { Image, View } from "nitro-ui-renderer";
import { useT } from "../../i18n/index.ts";
import { rgba } from "../../theme.ts";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { SvgIcon } from "../icons.tsx";
import { Label, NumericLabel, Tap, css, darkroomPalette, useTheme } from "../kit.tsx";
import { audioWaveformBars, clampPdfPage } from "../logic.ts";
import { triggerHaptic } from "../nativeBridge.ts";
import { protectedFolderSubtreeIds } from "../offline.ts";
import { formatBytes, type PhoenixItem } from "../protocol.ts";
import { usePhoenixCore } from "../store.tsx";
import type { VideoOwner } from "./InlineVideoStage.tsx";

const noSub = () => () => undefined;

export function InlineAudioStage({
  item,
  owner,
  width,
  height,
}: {
  readonly item: PhoenixItem;
  readonly owner?: VideoOwner;
  readonly width: number;
  readonly height: number;
}) {
  const t = useT();
  const { palette } = useTheme();
  const snap = useSyncExternalStore(owner?.session.subscribe ?? noSub, () => owner?.session.read());
  const currentMs = snap ? (snap.target ?? snap.event.positionMs) : 0;
  const durationMs = snap?.event.durationMs || item.durationMs || 0;
  const progress = durationMs > 0 ? Math.min(1, Math.max(0, currentMs / durationMs)) : 0;
  const bars = useMemo(() => audioWaveformBars(item.id, item.size, 36), [item.id, item.size]);
  const litBars = Math.round(progress * bars.length);
  const cardW = Math.min(Math.max(240, width - 40), 420);
  const extBadge = item.ext ? item.ext.toUpperCase().slice(0, 6) : t("viewerui.audio_badge");

  return (
    <View
      isUserInteractionEnabled={false}
      layout={{ position: "absolute", left: 0, top: 0, width, height, justifyContent: "center", alignItems: "center" }}
      style={{ background: "#09090C" }}
    >
      <View
        layout={{ width: cardW, paddingHorizontal: 20, paddingVertical: 24, alignItems: "center", gap: 16, borderWidth: 1 }}
        style={{
          cornerRadius: 24,
          cornerCurve: "continuous",
          background: "rgba(24, 24, 30, 0.92)",
          borderColor: "rgba(255, 255, 255, 0.12)",
        }}
      >
        <View layout={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
          <View layout={{ paddingHorizontal: 10, paddingVertical: 4 }} style={{ cornerRadius: 8, background: "rgba(255, 255, 255, 0.12)" }}>
            <Label role="meta" weight={600} oneLine color={palette.onScrim}>{extBadge}</Label>
          </View>
          <Label role="meta" oneLine color={rgba(255, 255, 255, 0.72)}>{formatBytes(item.size)}</Label>
        </View>
        <View layout={{ width: cardW - 40, height: 76, flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: 3 }}>
          {bars.map((amp, idx) => (
            <View
              key={idx}
              layout={{ flex: 1, height: Math.max(8, Math.round(amp * 68)) }}
              style={{ cornerRadius: 2, background: idx < litBars ? css(darkroomPalette.accent) : "rgba(255, 255, 255, 0.22)" }}
            />
          ))}
        </View>
      </View>
    </View>
  );
}

export function InlinePdfStage({
  item,
  width,
  height,
  chromeVisible,
  bottomOffset,
}: {
  readonly item: PhoenixItem;
  readonly width: number;
  readonly height: number;
  readonly chromeVisible: boolean;
  readonly bottomOffset: number;
}) {
  const t = useT();
  const { palette } = useTheme();
  const { demoMode, pdfInfo, pdfPageLoader, folders } = usePhoenixCore();
  const [pageCount, setPageCount] = useState<number>(1);
  const [page, setPage] = useState<number>(1);
  const [pageReady, setPageReady] = useState<boolean>(false);
  const [pageError, setPageError] = useState<boolean>(false);
  const [infoError, setInfoError] = useState<boolean>(false);
  const [infoRetryCount, setInfoRetryCount] = useState<number>(0);
  const [pageRetryCount, setPageRetryCount] = useState<number>(0);

  useEffect(() => {
    let active = true;
    setInfoError(false);
    if (!demoMode && pdfInfo) {
      void pdfInfo(item.id)
        .then((info) => {
          if (!active) return;
          if (info && info.pageCount >= 1) {
            setPageCount(info.pageCount);
            setInfoError(false);
          } else {
            setInfoError(true);
          }
        })
        .catch(() => {
          if (active) setInfoError(true);
        });
    }
    return () => { active = false; };
  }, [item.id, demoMode, pdfInfo, infoRetryCount]);

  useEffect(() => {
    setPage(1);
    setPageCount(1);
    setPageReady(false);
    setPageError(false);
    setInfoError(false);
  }, [item.id]);

  const currentPage = clampPdfPage(page, pageCount);
  const allowDiskCache = useMemo(() => {
    if (demoMode || item.folders.length === 0) return true;
    const protectedIds = protectedFolderSubtreeIds(folders);
    return !item.folders.some(fid => protectedIds.has(fid));
  }, [demoMode, item.folders, folders]);
  const loader = useMemo(
    () => (!demoMode && pdfPageLoader ? pdfPageLoader(item.id, currentPage, allowDiskCache) : undefined),
    [demoMode, pdfPageLoader, item.id, currentPage, allowDiskCache],
  );

  useEffect(() => {
    let active = true;
    setPageError(false);
    if (!loader) { setPageReady(false); return; }
    if (typeof loader.loadImage === "function") {
      void Promise.resolve(loader.loadImage())
        .then(() => { if (active) { setPageReady(true); setPageError(false); } })
        .catch(() => { if (active) { setPageReady(false); setPageError(true); } });
    } else {
      setPageReady(true);
      setPageError(false);
    }
    return () => { active = false; };
  }, [loader, pageRetryCount]);

  const stepPage = (delta: number) => {
    const next = clampPdfPage(currentPage + delta, pageCount);
    if (next !== currentPage) {
      void triggerHaptic("selection");
      setPageError(false);
      setPage(next);
    }
  };

  const retryInfo = () => {
    void triggerHaptic("selection");
    setInfoError(false);
    setInfoRetryCount((n) => n + 1);
  };

  const retryLoad = () => {
    void triggerHaptic("selection");
    if (pageError) {
      setPageError(false);
      setPageRetryCount((n) => n + 1);
    }
    if (infoError) {
      setInfoError(false);
      setInfoRetryCount((n) => n + 1);
    }
  };

  return (
    <View layout={{ position: "absolute", left: 0, top: 0, width, height }}>
      {loader && pageReady ? (
        <View layout={{ flex: 1 }} style={{ background: "#000000" }}>
          <Image
            image={loader}
            recyclingKey={`${item.id}:pdf:${currentPage}`}
            decodeSize="view"
            resizeMode="contain"
            layout={{ position: "absolute", left: 0, top: 0, right: 0, bottom: 0 }}
          />
        </View>
      ) : null}
      {(pageError || infoError) && !pageReady ? (
        <View layout={{ position: "absolute", left: 0, right: 0, top: 0, bottom: 0, justifyContent: "center", alignItems: "center", paddingHorizontal: 24, gap: 12 }}>
          <Label role="body" weight={500} color={palette.onScrim}>
            {pageError ? t("viewerui.could_not_render_page", { page: currentPage }) : t("viewerui.could_not_load_pdf_info")}
          </Label>
          <Tap label={t("viewerui.retry_loading_pdf")} onTap={retryLoad}>
            <GlassSurface dark radius={18} tint={rgba(255, 255, 255, 0.14)} layout={{ height: 36, paddingHorizontal: 16, justifyContent: "center", alignItems: "center" }}>
              <Label role="meta" weight={600} color={palette.onScrim}>{t("common.retry")}</Label>
            </GlassSurface>
          </Tap>
        </View>
      ) : null}
      {chromeVisible && pageCount > 1 ? (
        <View layout={{ position: "absolute", left: 0, right: 0, bottom: bottomOffset, alignItems: "center" }}>
          <GlassSurface dark radius={20} tint={rgba(12, 12, 16, 0.72)} layout={{ height: 40, paddingHorizontal: 10, flexDirection: "row", alignItems: "center", gap: 8 }}>
            <Tap label={t("viewer.previous_page")} disabled={currentPage <= 1} onTap={() => stepPage(-1)} layout={{ width: 36, height: 36, justifyContent: "center", alignItems: "center" }} style={{ opacity: currentPage <= 1 ? 0.35 : 1 }}>
              <SvgIcon name="chevron-left" size={18} color={palette.onScrim} />
            </Tap>
            <NumericLabel color={palette.onScrim}>{t("viewerui.page_of_total", { page: currentPage, total: pageCount })}</NumericLabel>
            <Tap label={t("viewer.next_page")} disabled={currentPage >= pageCount} onTap={() => stepPage(1)} layout={{ width: 36, height: 36, justifyContent: "center", alignItems: "center" }} style={{ opacity: currentPage >= pageCount ? 0.35 : 1 }}>
              <SvgIcon name="chevron-right" size={18} color={palette.onScrim} />
            </Tap>
          </GlassSurface>
        </View>
      ) : null}
      {chromeVisible && infoError && pageReady && pageCount <= 1 ? (
        <View layout={{ position: "absolute", left: 0, right: 0, bottom: bottomOffset, alignItems: "center" }}>
          <Tap label={t("viewerui.retry_loading_page_count")} onTap={retryInfo}>
            <GlassSurface dark radius={18} tint={rgba(12, 12, 16, 0.72)} layout={{ height: 36, paddingHorizontal: 14, justifyContent: "center", alignItems: "center" }}>
              <Label role="meta" weight={600} oneLine color={palette.onScrim}>
                {t("viewerui.could_not_load_page_count") + " · " + t("common.retry")}
              </Label>
            </GlassSurface>
          </Tap>
        </View>
      ) : null}
    </View>
  );
}

export function AnimatedControlsPill({
  ext,
  paused,
  onTogglePause,
  onRestart,
}: {
  readonly ext: string;
  readonly paused: boolean;
  readonly onTogglePause: () => void;
  readonly onRestart: () => void;
}) {
  const t = useT();
  const { palette } = useTheme();
  const badge = (ext || "GIF").toUpperCase().slice(0, 5);
  return (
    <GlassSurface dark radius={20} tint={rgba(12, 12, 16, 0.68)} layout={{ height: 40, paddingHorizontal: 12, flexDirection: "row", alignItems: "center", gap: 8 }}>
      <Tap label={t(paused ? "viewerui.play_animation" : "viewerui.pause_animation")} onTap={() => { void triggerHaptic("selection"); onTogglePause(); }} layout={{ width: 36, height: 36, justifyContent: "center", alignItems: "center" }}>
        <SvgIcon name={paused ? "play" : "pause"} size={18} color={palette.onScrim} />
      </Tap>
      <Tap label={t("viewerui.restart_animation")} onTap={() => { void triggerHaptic("selection"); onRestart(); }} layout={{ width: 36, height: 36, justifyContent: "center", alignItems: "center" }}>
        <SvgIcon name="restore" size={17} color={palette.onScrim} />
      </Tap>
      <Label role="meta" weight={600} oneLine color={rgba(255, 255, 255, 0.8)}>{paused ? badge + " · " + t("viewerui.animation_paused") : badge}</Label>
    </GlassSurface>
  );
}
