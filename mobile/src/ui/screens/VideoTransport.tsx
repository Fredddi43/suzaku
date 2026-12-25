import { memo, useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { Image, View, type ViewRef } from "nitro-ui-renderer";
import type { ImageLoader } from "nitro-ui-renderer/hybrids";
import { tr, useT } from "../../i18n/index.ts";
import { rgba } from "../../theme.ts";
import { useTextSize } from "../accessibility.ts";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { HScroll, Label, NumericLabel, Tap, css, darkroomPalette, withAlpha } from "../kit.tsx";
import { SvgIcon, type IconName } from "../icons.tsx";
import { choose, setSymbol, supportsMenus, supportsSymbols, triggerHaptic } from "../nativeBridge.ts";
import { usePhoenix } from "../store.tsx";
import {
  MIN_AB_SPAN_MS,
  OFFLINE,
  formatAbLoopCompactText,
  formatAbLoopLabel,
  formatAbLoopText,
  isAwaitingAbLoopEnd,
  timecode,
  type AbLoopRange,
  type VideoSession,
} from "../videoSession.ts";
import {
  ScrubPreviewController,
  quantizeScrubPreviewMs,
  scrubBubbleLayout,
  type ScrubPreviewState,
} from "../videoPowerTools.ts";
import { saveVideoPreferences, VIDEO_RATES, type StudioStore } from "../videoPrefs.ts";
import { timelineInput } from "../viewer/nativePlayerAdapter.ts";
import type { PlayerHud } from "../../plugins/registry.ts";
import { Menu } from "./ToolSheet.tsx";
import { playbackCluster, timelineLayout } from "./viewerLayout.ts";
import type { VideoOwner } from "./InlineVideoStage.tsx";

const white = rgba(255, 255, 255);
const secondary = rgba(255, 255, 255, 0.8);
const controlTint = rgba(12, 12, 16, 0.42);
const bubbleTint = rgba(12, 12, 16, 0.72);
const centerTint = rgba(12, 12, 16, 0.28);
const busyTint = rgba(12, 12, 16, 0.48);
const abAccentCss = css(darkroomPalette.accent);
const abSpanCss = css(withAlpha(darkroomPalette.accent, 0.52));
const centered = { justifyContent: "center", alignItems: "center" } as const;
const speedChoices = VIDEO_RATES.map((n) => n + "×");

export function toggleVideoLoop(session: VideoSession, store: StudioStore) {
  const loop = !session.read().event.loop;
  void triggerHaptic("selection");
  session.command({ op: "loop", value: loop });
  saveVideoPreferences({ videoLoop: loop }, store);
}

export function toggleVideoMute(session: VideoSession, store: StudioStore) {
  const muted = !session.read().event.muted;
  session.command({ op: "mute", value: muted });
  saveVideoPreferences({ videoMuted: muted }, store);
}

export function setVideoRate(session: VideoSession, store: StudioStore, rate: (typeof VIDEO_RATES)[number], haptic = true) {
  if (haptic) void triggerHaptic("selection");
  session.command({ op: "rate", value: rate });
  saveVideoPreferences({ videoRate: rate }, store);
}

export function cycleVideoAbLoop(session: VideoSession) {
  if (!session.canAbLoop()) return session.read().abLoop;
  void triggerHaptic("selection");
  return session.cycleAbLoop();
}

export function cancelVideoAbLoop(session: VideoSession) {
  void triggerHaptic("selection");
  session.clearAbLoop();
}

export function stepVideoFrame(session: VideoSession, direction: -1 | 1, fps?: number | null) {
  if (!session.canSeek()) return false;
  void triggerHaptic("selection");
  return session.stepFrame(direction, fps);
}

/** Compact A-B text for narrow 44pt rail buttons (`"A-B"`, `"B?"`, `"A–B"`). */
export function abLoopText(abLoop: AbLoopRange): string {
  return formatAbLoopCompactText(abLoop);
}

/** Explicit A-B timecode display for horizontal transport controls (`"A 0:12 → B?"`, `"A 0:12 – B 0:24"`). */
export function abLoopDisplayText(abLoop: AbLoopRange): string {
  return formatAbLoopText(abLoop);
}

export function abLoopLabel(abLoop: AbLoopRange): string {
  return formatAbLoopLabel(abLoop);
}

export async function pickVideoRate(session: VideoSession, store: StudioStore) {
  const id = session.read().event.session;
  session.hold("menu", true);
  try {
    const picked = await choose(tr("video.playback_speed"), speedChoices);
    const rate = VIDEO_RATES.find((n) => n + "×" === picked);
    if (rate !== undefined && session.read().event.session === id) {
      setVideoRate(session, store, rate);
    }
  } finally {
    if (session.read().event.session === id) session.hold("menu", false);
  }
}

export async function openVideoDevices(owner: VideoOwner) {
  const { session, plugins } = owner;
  const hud = plugins.read();
  if (!hud) return;
  const id = session.read().event.session;
  session.hold("menu", true);
  try {
    const choices = hud.chips.map((chip) => (chip.on ? "✓ " : "") + chip.label);
    const result = await choose(tr("video.devices"), choices, "", hud.status);
    const chip = hud.chips[choices.indexOf(result)];
    if (chip && plugins.read() === hud) plugins.action(chip.id);
  } finally {
    if (session.read().event.session === id) session.hold("menu", false);
  }
}

const Heatmap = memo(function Heatmap({ heat }: { heat: readonly number[] }) {
  return (
    <View isUserInteractionEnabled={false}
      layout={{ position: "absolute", left: 0, right: 0, top: 10, height: 3, flexDirection: "row", overflow: "hidden" }}
      style={{ cornerRadius: 1.5 }}>
      {heat.map((value, i) => (
        <View key={i} layout={{ flex: 1 }} style={{ background: "rgba(255,133,100," + 0.85 * value + ")" }} />
      ))}
    </View>
  );
});

function Timeline({ session, width, heat, scrubbing, seekable, elapsed, buffered, abStart, abEnd }: {
  session: VideoSession;
  width: number;
  heat?: readonly number[];
  scrubbing: boolean;
  seekable: boolean;
  elapsed: number;
  buffered: number;
  abStart?: number | null;
  abEnd?: number | null;
}) {
  const ref = useRef<ViewRef>(null);
  const trackHeight = scrubbing ? 11 : 7;
  const trackTop = (44 - trackHeight) / 2;
  const tickHeight = trackHeight + 8;
  const tickTop = (44 - tickHeight) / 2;
  const played = Math.round(elapsed * width);
  const loaded = Math.max(0, Math.round(buffered * width) - played);
  const hasA = seekable && abStart !== null && abStart !== undefined;
  const hasB = hasA && abEnd !== null && abEnd !== undefined;
  const aLeft = hasA ? Math.max(0, Math.min(width - 2, Math.round(abStart * width) - 1)) : 0;
  const bLeft = hasB ? Math.max(0, Math.min(width - 2, Math.round(abEnd * width) - 1)) : 0;
  const abBandLeft = hasB ? Math.max(0, Math.min(width - 2, Math.round(abStart * width))) : 0;
  const abBandWidth = hasB ? Math.max(2, Math.min(width - abBandLeft, Math.round(abEnd * width) - abBandLeft)) : 0;

  useLayoutEffect(() => {
    if (!ref.current || !seekable) return;
    const off = timelineInput(ref.current, (phase, f) => {
      session.scrub(phase, f);
      if (phase === "end") void triggerHaptic("light");
    });
    return () => {
      off();
      if (session.scrubbing) session.scrub("cancel", 0);
    };
  }, [session, seekable]);

  return (
    <View ref={ref} layout={{ width, height: 44, justifyContent: "center" }}>
      {heat?.length ? <Heatmap heat={heat} /> : null}
      <View isUserInteractionEnabled={false}
        layout={{ width, height: trackHeight, flexDirection: "row", overflow: "hidden" }}
        style={{ cornerRadius: trackHeight / 2 }}>
        <View layout={{ width: played }} style={{ background: "#FFFFFF" }} />
        <View layout={{ width: loaded }} style={{ background: "rgba(255,255,255,0.42)" }} />
        <View layout={{ flex: 1 }} style={{ background: "rgba(255,255,255,0.22)" }} />
      </View>
      {hasB ? (
        <View isUserInteractionEnabled={false}
          layout={{ position: "absolute", left: abBandLeft, top: trackTop, width: abBandWidth, height: trackHeight }}
          style={{ cornerRadius: trackHeight / 2, background: abSpanCss }} />
      ) : null}
      {hasA ? (
        <View isUserInteractionEnabled={false}
          layout={{ position: "absolute", left: aLeft, top: tickTop, width: 2, height: tickHeight }}
          style={{ cornerRadius: 1, background: abAccentCss }} />
      ) : null}
      {hasB ? (
        <View isUserInteractionEnabled={false}
          layout={{ position: "absolute", left: bLeft, top: tickTop, width: 2, height: tickHeight }}
          style={{ cornerRadius: 1, background: abAccentCss }} />
      ) : null}
    </View>
  );
}

function ReplayGlyph({ size }: { size: number }) {
  const ref = useRef<ViewRef>(null);
  useLayoutEffect(() => {
    if (ref.current) setSymbol(ref.current, "arrow.counterclockwise", Math.round(size * 0.84), white);
  }, [size]);
  return supportsSymbols()
    ? <View ref={ref} layout={{ width: size, height: size }} />
    : <SvgIcon name="rotate" color={white} size={size} />;
}

/** Separate absolute targets leave the gaps open to native stage gestures.
 * Subscribes only to discrete state primitives so 10 Hz progress ticks never re-render this overlay. */
export function VideoCenterOverlay({ owner, chromeVisible, centerX, stageHeight, onRetry }: {
  owner: VideoOwner;
  chromeVisible: boolean;
  centerX: number;
  stageHeight: number;
  onRetry?: () => void;
}) {
  const t = useT();
  const { session } = owner;
  const state = useSyncExternalStore(session.subscribe, () => session.read().event.state);
  const seekable = useSyncExternalStore(session.subscribe, () => session.read().event.seekable);
  const durationMs = useSyncExternalStore(session.subscribe, () => session.read().event.durationMs);
  const sessionId = useSyncExternalStore(session.subscribe, () => session.read().event.session);
  const legacy = useSyncExternalStore(session.subscribe, () => session.read().legacy);
  const error = useSyncExternalStore(session.subscribe, () => session.read().error);
  const intent = useSyncExternalStore(session.subscribe, () => session.read().intent);
  const firstFrame = useSyncExternalStore(session.subscribe, () => session.read().firstFrame);
  const scrubbing = useSyncExternalStore(session.subscribe, () => session.read().scrubbing);
  const [showBusy, setShowBusy] = useState(false);
  const [showStalledRetry, setShowStalledRetry] = useState(false);
  const busy = !error && !legacy && ((!firstFrame && intent) || state === "buffering");
  useEffect(() => {
    setShowBusy(false);
    setShowStalledRetry(false);
    if (!busy) return;
    const busyTimer = setTimeout(() => setShowBusy(true), 300);
    // Offer Retry promptly for mid-playback stalls and after 3.5s on a slow initial load.
    const retryTimer = setTimeout(() => setShowStalledRetry(true), firstFrame ? 900 : 3500);
    return () => {
      clearTimeout(busyTimer);
      clearTimeout(retryTimer);
    };
  }, [busy, firstFrame, sessionId]);

  if (!chromeVisible || legacy || error || scrubbing) return null;
  const centerY = stageHeight / 2;

  const replay = state === "ended";
  const playing = intent && !replay;
  const { play, skip, offset, showSkips } = playbackCluster(seekable, durationMs, replay);
  const iconControl = (name: IconName | "replay", label: string, x: number, size: number, glyph: number, action: () => void) => (
    <Tap label={label} onTap={action} haptic="light"
      layout={{ position: "absolute", left: x - size / 2, top: centerY - size / 2, width: size, height: size }}>
      <GlassSurface dark interactive radius={size / 2} tint={centerTint}
        layout={{ width: size, height: size, ...centered }}>
        <View isUserInteractionEnabled={false} layout={{ position: "relative", left: name === "play" ? 2 : 0 }}>
          {name === "replay" ? <ReplayGlyph size={glyph} /> : <SvgIcon name={name} color={white} size={glyph} />}
        </View>
      </GlassSurface>
    </Tap>
  );
  return (
    <>
      {showSkips ? iconControl("skip-back", t("video.back_10_seconds"), centerX - offset, skip, 26, () => session.skip(-10_000)) : null}
      {iconControl(replay ? "replay" : playing ? "pause" : "play",
        t(replay ? "video.replay" : playing ? "viewer.pause_video" : "viewer.play_video"),
        centerX, play, playing ? 32 : 36, () => session.toggle())}
      {showSkips ? iconControl("skip-forward", t("video.forward_10_seconds"), centerX + offset, skip, 26, () => session.skip(10_000)) : null}
      {busy && showBusy ? (
        <View
          isUserInteractionEnabled={Boolean(showStalledRetry && onRetry)}
          layout={{ position: "absolute", left: centerX - 116, top: centerY + play / 2 + 14, width: 232, ...centered }}
        >
          <GlassSurface dark radius={20} tint={busyTint}
            layout={{ minHeight: 36, paddingHorizontal: 14, flexDirection: "row", gap: 10, ...centered }}>
            <Label role="meta" weight={600} oneLine color={white}>
              {t(firstFrame ? "video.buffering" : "video.loading")}
            </Label>
            {showStalledRetry && onRetry ? (
              <Tap label={t("video.retry_playback")} onTap={onRetry} haptic="light"
                layout={{ minHeight: 36, paddingHorizontal: 6, ...centered }}>
                <Label role="meta" weight={600} oneLine color={darkroomPalette.accent}>{t("common.retry")}</Label>
              </Tap>
            ) : null}
          </GlassSurface>
        </View>
      ) : null}
    </>
  );
}

/** Memoized utility bar isolated from 10 Hz timeline ticks so LiquidGlassView never recomposites per tick. */
const VideoUtilityBar = memo(function VideoUtilityBar({
  owner,
  store,
  width,
  fontSize,
  scrubbing,
  sessionId,
  muted,
  loop,
  rate,
  canSeek,
  canPip,
  canAbLoop,
  abStartMs,
  abEndMs,
  fps,
  canCaptureFrame,
  onCaptureFrame,
  hud,
  fullscreen,
  allowFullscreen,
  onToggleFullscreen,
}: {
  owner: VideoOwner;
  store: StudioStore;
  width: number;
  fontSize: number;
  scrubbing: boolean;
  sessionId: string;
  muted: boolean;
  loop: boolean;
  rate: number;
  canSeek: boolean;
  canPip: boolean;
  canAbLoop: boolean;
  abStartMs: number | null;
  abEndMs: number | null;
  fps?: number;
  canCaptureFrame: boolean;
  onCaptureFrame?: () => void;
  hud?: PlayerHud;
  fullscreen: boolean;
  allowFullscreen: boolean;
  onToggleFullscreen?: () => void;
}) {
  const t = useT();
  const { session } = owner;
  const menu = async (action: () => Promise<void>) => {
    session.hold("menu", true);
    try {
      await action();
    } finally {
      if (session.read().event.session === sessionId) session.hold("menu", false);
    }
  };
  const applyRate = (label: string) => {
    const nextRate = VIDEO_RATES.find((n) => n + "×" === label);
    if (nextRate === undefined || sessionId !== session.read().event.session) return;
    setVideoRate(session, store, nextRate);
  };
  const toggleMute = () => toggleVideoMute(session, store);
  const button = { width: 44, height: 44, ...centered };
  const iconControl = (name: IconName, label: string, action: () => void) => (
    <Tap label={label} onTap={action} haptic="selection" layout={button}>
      <SvgIcon name={name} color={white} size={20} />
    </Tap>
  );
  const abLoop: AbLoopRange = { startMs: abStartMs, endMs: abEndMs };
  const abActive = abStartMs !== null;
  const abAwaitingEnd = isAwaitingAbLoopEnd(abLoop);
  const abText = abLoopDisplayText(abLoop);
  const abLayout = {
    ...button,
    width: Math.max(46, Math.ceil(abText.length * fontSize * 0.62) + 18),
    paddingHorizontal: 8,
  };
  const frameStepLayout = { ...button, width: Math.max(42, Math.ceil(fontSize * 3.0)) };
  const showFrameControls = allowFullscreen;
  const showCaptureButton = allowFullscreen && onCaptureFrame !== undefined;
  const speedText = rate + "×";
  const speedButton = (
    <Label role="meta" weight={600} oneLine color={rate !== 1 ? darkroomPalette.accent : white}>
      {speedText}
    </Label>
  );
  const speedLayout = { ...button, width: Math.max(48, fontSize * 3.5) };
  const iconButtons = 2 + (abAwaitingEnd ? 1 : 0) + (showCaptureButton ? 1 : 0) + (hud ? 1 : 0) + (canPip ? 1 : 0) + (allowFullscreen ? 1 : 0);
  const frameStepWidth = showFrameControls ? frameStepLayout.width * 2 : 0;
  const utilityWidth = Math.min(width, speedLayout.width + abLayout.width + frameStepWidth + iconButtons * button.width + 4);
  const handleFullscreen = () => {
    if (onToggleFullscreen) onToggleFullscreen();
    else session.setFullscreen(!fullscreen);
  };

  return (
    <View isUserInteractionEnabled={!scrubbing} layout={{ height: 44 }}>
      <GlassSurface dark radius={22} tint={controlTint} opacity={scrubbing ? 0 : 1}
        layout={{ height: 44, width: utilityWidth }}>
        <HScroll paddingHorizontal={2}>
          {iconControl(muted ? "muted" : "volume", t(muted ? "viewer.unmute" : "viewer.mute"), toggleMute)}
          <Tap layout={button} label={t("video.loop")} selected={loop} onTap={() => toggleVideoLoop(session, store)}>
            <SvgIcon name="loop" size={20} color={loop ? darkroomPalette.accent : white} />
          </Tap>
          <Tap layout={abLayout} label={abLoopLabel(abLoop)} selected={abActive} disabled={!canAbLoop}
            style={{ opacity: canAbLoop ? 1 : 0.4 }}
            onTap={() => { cycleVideoAbLoop(session); }}>
            <Label role="meta" weight={600} oneLine color={abActive ? darkroomPalette.accent : white}>
              {abText}
            </Label>
          </Tap>
          {abAwaitingEnd ? (
            <Tap layout={button} label={t("video.cancel_point_a")}
              onTap={() => { cancelVideoAbLoop(session); }}>
              <SvgIcon name="xmark" size={18} color={white} />
            </Tap>
          ) : null}
          {showFrameControls ? (
            <>
              <Tap layout={frameStepLayout} label={t("video.step_back_frame")} disabled={!canSeek}
                style={{ opacity: canSeek ? 1 : 0.4 }}
                onTap={() => { stepVideoFrame(session, -1, fps); }}>
                <Label role="meta" weight={600} oneLine color={white}>{t("video.step_back_frame_short")}</Label>
              </Tap>
              <Tap layout={frameStepLayout} label={t("video.step_forward_frame")} disabled={!canSeek}
                style={{ opacity: canSeek ? 1 : 0.4 }}
                onTap={() => { stepVideoFrame(session, 1, fps); }}>
                <Label role="meta" weight={600} oneLine color={white}>{t("video.step_forward_frame_short")}</Label>
              </Tap>
            </>
          ) : null}
          {showCaptureButton ? (
            <Tap layout={button}
              label={t(canCaptureFrame ? "video.capture_frame" : "video.capture_frame_unavailable")}
              disabled={!canCaptureFrame}
              haptic="selection"
              style={{ opacity: canCaptureFrame ? 1 : 0.4 }}
              onTap={() => { onCaptureFrame(); }}>
              <SvgIcon name="camera" color={white} size={20} />
            </Tap>
          ) : null}
          {supportsMenus() ? (
            <Menu title={t("video.playback_speed")} label={t("video.playback_speed_value", { speed: speedText })}
              choices={speedChoices} selected={speedText} onPick={applyRate} layout={speedLayout}>
              {speedButton}
            </Menu>
          ) : (
            <Tap label={t("video.playback_speed_value", { speed: speedText })} selected={rate !== 1} layout={speedLayout}
              onTap={() => void menu(async () => applyRate(await choose(t("video.playback_speed"), speedChoices)))}>
              {speedButton}
            </Tap>
          )}
          {hud ? iconControl("sliders", t("video.devices") + ". " + hud.status, () => void openVideoDevices(owner)) : null}
          {canPip ? iconControl("pip", t("video.picture_in_picture"), () => session.command({ op: "pip", value: true })) : null}
          {allowFullscreen
            ? iconControl(fullscreen ? "fullscreen-exit" : "fullscreen", t(fullscreen ? "video.exit_fullscreen" : "viewer.fullscreen"), handleFullscreen)
            : null}
        </HScroll>
      </GlassSurface>
    </View>
  );
});

/** Memoized A-B status & cancel pill shown above the timeline in Duo rail mode, isolated from 10 Hz ticks. */
const RailAbStatusPill = memo(function RailAbStatusPill({
  session,
  width,
  scrubbing,
  canAbLoop,
  abStartMs,
  abEndMs,
}: {
  session: VideoSession;
  width: number;
  scrubbing: boolean;
  canAbLoop: boolean;
  abStartMs: number;
  abEndMs: number | null;
}) {
  const t = useT();
  const abLoop: AbLoopRange = { startMs: abStartMs, endMs: abEndMs };
  const abAwaitingEnd = isAwaitingAbLoopEnd(abLoop);
  const abDisplay = abLoopDisplayText(abLoop);
  return (
    <View isUserInteractionEnabled={!scrubbing} layout={{ height: 44 }}>
      <GlassSurface dark radius={22} tint={controlTint} opacity={scrubbing ? 0 : 1}
        layout={{ height: 44, maxWidth: width, flexDirection: "row", alignItems: "center", paddingLeft: 12, paddingRight: abAwaitingEnd ? 4 : 12, gap: 4 }}>
        <Tap label={abLoopLabel(abLoop)} selected disabled={!canAbLoop}
          layout={{ height: 44, justifyContent: "center", alignItems: "center", paddingHorizontal: 4 }}
          onTap={() => { cycleVideoAbLoop(session); }}>
          <Label role="meta" weight={600} oneLine color={darkroomPalette.accent}>
            {abDisplay}
          </Label>
        </Tap>
        {abAwaitingEnd ? (
          <Tap label={t("video.cancel_point_a")}
            layout={{ width: 44, height: 44, ...centered }}
            onTap={() => { cancelVideoAbLoop(session); }}>
            <SvgIcon name="xmark" size={18} color={white} />
          </Tap>
        ) : null}
      </GlassSurface>
    </View>
  );
});

export function VideoTransport({
  owner,
  itemId,
  mediaAspect,
  fps,
  width,
  showRating,
  hideUtilities = false,
  fullscreen = false,
  allowFullscreen = true,
  onToggleFullscreen,
  onCaptureFrame,
  onPlay,
  onInfo,
  onRetry,
  onShare,
  onNext,
}: {
  owner: VideoOwner;
  itemId?: string;
  mediaAspect?: number;
  fps?: number;
  width: number;
  showRating: boolean;
  /** When true (Duo side-rail mode outside fullscreen), utilities live in the rail above viewer actions. */
  hideUtilities?: boolean;
  /** Unified inline fullscreen mode: shows Exit Fullscreen button and keeps utilities visible. */
  fullscreen?: boolean;
  allowFullscreen?: boolean;
  onToggleFullscreen?: () => void;
  onCaptureFrame?: () => void;
  onPlay: () => void;
  onRetry: () => void;
  onInfo: () => void;
  onShare: () => void;
  onNext?: () => void;
}) {
  const t = useT();
  const { session, plugins } = owner;
  const { event, legacy, error, target, scrubbing, abLoop } = useSyncExternalStore(session.subscribe, session.read);
  const hud = useSyncExternalStore(plugins.subscribe, plugins.read);
  const fullStore = usePhoenix();
  const store = fullStore as StudioStore;
  const [showRemaining, setShowRemaining] = useState(true);
  const fontSize = useTextSize(13, true);
  const online = !fullStore.demoMode && fullStore.connectionStatus === "connected";
  const isProtected = Boolean(itemId && fullStore.isItemProtected?.(itemId));
  const canCaptureFrame = allowFullscreen && online && !fullStore.readOnlyMode && !legacy && !error;

  const fetchPreviewRef = useRef(fullStore.fetchScrubPreviewFrame);
  fetchPreviewRef.current = fullStore.fetchScrubPreviewFrame;
  const [previewState, setPreviewState] = useState<ScrubPreviewState<ImageLoader>>({
    itemId: null,
    bucketMs: null,
    frame: null,
    loading: false,
  });
  const previewControllerRef = useRef<ScrubPreviewController<ImageLoader> | null>(null);
  if (previewControllerRef.current === null) {
    previewControllerRef.current = new ScrubPreviewController<ImageLoader>({
      fetchFrame: ({ itemId: reqId, bucketMs, signal }) => {
        const fetcher = fetchPreviewRef.current;
        if (!fetcher) return Promise.resolve(null);
        return fetcher(reqId, bucketMs, signal);
      },
      onChange: setPreviewState,
    });
  }
  useEffect(() => {
    const controller = previewControllerRef.current;
    return () => controller?.clear();
  }, [itemId, fullStore.serverUrl, fullStore.folderLockRevision, isProtected]);

  const canSeek = event.seekable && event.durationMs > 0 && !error;
  const currentMs = target ?? event.positionMs;
  const scrubBucketMs = scrubbing && canSeek && allowFullscreen && itemId
    ? quantizeScrubPreviewMs(currentMs, event.durationMs)
    : null;

  useEffect(() => {
    const controller = previewControllerRef.current;
    if (!controller) return;
    if (scrubBucketMs === null || !itemId) {
      controller.end();
      return;
    }
    controller.request({
      itemId,
      positionMs: scrubBucketMs,
      durationMs: event.durationMs,
      isProtected,
      online,
    });
  }, [scrubBucketMs, itemId, event.durationMs, isProtected, online]);

  if (legacy || error) {
    const recovery = (label: string, action: () => void) => (
      <Tap label={label} onTap={action} layout={{ height: 44, paddingHorizontal: 10, ...centered }}>
        <Label role="body" weight={600} oneLine color={white}>{label}</Label>
      </Tap>
    );
    return (
      <GlassSurface dark radius={22} layout={{ maxWidth: width, paddingHorizontal: 10, ...centered }}>
        {legacy ? recovery(t("video.open_native_player"), onPlay) : (
          <>
            <Label role="body" weight={600} color={secondary} marginTop={12}>{t(error!)}</Label>
            <View layout={{ flexDirection: "row", flexWrap: "wrap", justifyContent: "center" }}>
              {recovery(t("common.retry"), onRetry)}
              {recovery(t("viewer.info"), onInfo)}
              {error !== OFFLINE ? recovery(t("viewer.share"), onShare) : null}
              {onNext ? recovery(t("video.next_item"), onNext) : null}
            </View>
          </>
        )}
      </GlassSurface>
    );
  }

  const canAbLoop = canSeek && event.durationMs >= MIN_AB_SPAN_MS;
  const remainingMs = Math.max(0, event.durationMs - currentMs);
  const elapsedText = timecode(currentMs);
  const rightText = !canSeek ? "–:––" : showRemaining ? "−" + timecode(remainingMs) : timecode(event.durationMs);
  const fraction = (ms: number) => Math.min(1, Math.max(0, ms / (event.durationMs || Infinity)));
  const scrubFraction = canSeek ? fraction(currentMs) : 0;
  const bufferedFraction = canSeek ? fraction(event.bufferedToMs) : 0;
  const abStartFraction = canSeek && abLoop.startMs !== null ? fraction(abLoop.startMs) : null;
  const abEndFraction = canSeek && abLoop.endMs !== null ? fraction(abLoop.endMs) : null;
  const { pad, elapsedWidth, toggleWidth, trackWidth, bubbleWidth: textBubbleWidth } =
    timelineLayout(width, event.durationMs, fontSize, scrubFraction);
  const previewLoader = previewState.itemId === itemId ? previewState.frame : null;
  const hasPreviewImage = Boolean(previewLoader && allowFullscreen && online);
  const { bubbleWidth, bubbleLeft, imageWidth, imageHeight } = scrubBubbleLayout({
    containerWidth: width,
    anchorX: pad + elapsedWidth + scrubFraction * trackWidth,
    hasImage: hasPreviewImage,
    textOnlyWidth: textBubbleWidth,
    mediaAspect,
  });

  const showUtilities = (fullscreen || !hideUtilities) && !showRating;
  const showRailAbStatus = !showUtilities && !showRating && abLoop.startMs !== null;

  return (
    <View layout={{ width, maxWidth: 620, gap: 8, alignItems: "flex-end" }}>
      {showUtilities ? (
        <VideoUtilityBar
          owner={owner}
          store={store}
          width={width}
          fontSize={fontSize}
          scrubbing={scrubbing}
          sessionId={event.session}
          muted={event.muted}
          loop={event.loop}
          rate={event.rate}
          canSeek={canSeek}
          canPip={event.canPip}
          canAbLoop={canAbLoop}
          abStartMs={abLoop.startMs}
          abEndMs={abLoop.endMs}
          fps={fps}
          canCaptureFrame={canCaptureFrame}
          onCaptureFrame={onCaptureFrame}
          hud={hud}
          fullscreen={fullscreen}
          allowFullscreen={allowFullscreen}
          onToggleFullscreen={onToggleFullscreen}
        />
      ) : showRailAbStatus && abLoop.startMs !== null ? (
        <RailAbStatusPill
          session={session}
          width={width}
          scrubbing={scrubbing}
          canAbLoop={canAbLoop}
          abStartMs={abLoop.startMs}
          abEndMs={abLoop.endMs}
        />
      ) : null}
      <View layout={{ width, height: 44 }}>
        <GlassSurface dark radius={22} tint={controlTint}
          layout={{ width, height: 44, paddingHorizontal: pad, flexDirection: "row", alignItems: "center" }}>
          <View layout={{ width: elapsedWidth, alignItems: "flex-start" }}>
            <NumericLabel color={white}>{elapsedText}</NumericLabel>
          </View>
          <Timeline session={session} width={trackWidth} heat={hud?.heat} scrubbing={scrubbing}
            seekable={canSeek} elapsed={scrubFraction} buffered={bufferedFraction}
            abStart={abStartFraction} abEnd={abEndFraction} />
          <Tap label={t(showRemaining ? "video.remaining_time" : "video.total_duration", { time: rightText })}
            onTap={() => { session.interact(); setShowRemaining((v) => !v); }}
            layout={{ width: toggleWidth, height: 44, justifyContent: "center", alignItems: "flex-end" }}>
            <NumericLabel color={secondary}>{rightText}</NumericLabel>
          </Tap>
        </GlassSurface>
        {scrubbing && canSeek ? (
          <View isUserInteractionEnabled={false}
            layout={{ position: "absolute", left: bubbleLeft, bottom: 52, width: bubbleWidth }}>
            {hasPreviewImage && previewLoader ? (
              <GlassSurface dark radius={14} tint={bubbleTint}
                layout={{ padding: 6, gap: 6, alignItems: "center" }}>
                <View layout={{ width: imageWidth, height: imageHeight, overflow: "hidden" }}
                  style={{ cornerRadius: 8, cornerCurve: "continuous", background: "#000000" }}>
                  <Image
                    image={previewLoader}
                    recyclingKey={`${itemId ?? ""}:scrub:${previewState.bucketMs ?? 0}`}
                    resizeMode="cover"
                    layout={{ position: "absolute", left: 0, top: 0, right: 0, bottom: 0 }}
                  />
                </View>
                <NumericLabel color={white}>{elapsedText}</NumericLabel>
              </GlassSurface>
            ) : (
              <GlassSurface dark radius={16} tint={bubbleTint} layout={{ height: 32, ...centered }}>
                <NumericLabel color={white}>{elapsedText}</NumericLabel>
              </GlassSurface>
            )}
          </View>
        ) : null}
      </View>
    </View>
  );
}
