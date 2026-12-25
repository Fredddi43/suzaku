import { useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { View, type ViewRef } from "nitro-ui-renderer";
import { inlinePlugins, itemRef } from "../../plugins/index.ts";
import { isAudioItem } from "../logic.ts";
import { usePhoenix } from "../store.tsx";
import type { PhoenixItem } from "../protocol.ts";
import { subscribeBackground } from "../nativeBridge.ts";
import { nativePlayer, observeReader } from "../viewer/nativePlayerAdapter.ts";
import { VideoSession } from "../videoSession.ts";
import { videoPreferences, type StudioStore } from "../videoPrefs.ts";
import { isReduceMotion, runTiming } from "../motion.tsx";

export function videoOwner(store: StudioStore, chrome: (visible:boolean) => void, initialChromeVisible = true) {
  const p = videoPreferences(store);
  const plugins = inlinePlugins();
  const session = new VideoSession({startMs:0, autoplay:p.videoAutoplay, muted:p.videoMuted, loop:p.videoLoop, rate:p.videoRate},
    chrome, e => plugins.event(e), initialChromeVisible);
  return {session,plugins};
}
export type VideoOwner = ReturnType<typeof videoOwner>;

export function InlineVideoStage({owner, item, focused, modal, attempt, fullscreen = false}: {
  owner: VideoOwner; item: PhoenixItem; focused: boolean; modal: boolean; attempt: number; fullscreen?: boolean;
}) {
  const {session,plugins} = owner;
  const store = usePhoenix();
  const host = useRef<ViewRef>(null);
  const [view,setView] = useState<ViewRef>();
  const fullscreenRef = useRef(fullscreen);
  fullscreenRef.current = fullscreen;
  const isAudio = isAudioItem(item);
  const frame = useSyncExternalStore(session.subscribe, () => session.read().firstFrame);
  useLayoutEffect(() => {
    if (host.current) {
      host.current.opacity = session.read().firstFrame ? 1 : 0;
      setView(host.current);
    }
  }, [session]);
  useLayoutEffect(() => {
    if (!view) return;
    if (!frame) { view.opacity = 0; return; }
    if (isReduceMotion()) { view.opacity = 1; return; }
    const animation = runTiming(view,140,() => { view.opacity = 1; });
    return () => { try { animation?.stopAnimation(true); } catch { /* detached view */ } };
  },[frame,view]);
  useLayoutEffect(() => { session.setAlwaysEmitProgress(isAudio); }, [session, isAudio]);
  useLayoutEffect(() => { session.hold("sheet",modal); },[session,modal]);
  useLayoutEffect(() => {
    if (!focused) session.hold("blur",true);
    return () => { session.hold("blur",true); void session.close(); plugins.end(); };
  },[focused,session,plugins]);
  useEffect(() => {
    if (!focused || !view) return;
    session.hold("blur",false);
    const off = subscribeBackground(() => { plugins.background(); session.background(); });
    const reader = observeReader(access => session.screenReader(access.screenReader));
    const offPluginActive = plugins.observeActive(active => session.setPluginProgressNeeded(active));
    void session.start(nativePlayer(view,item.name), async () => {
      const source = await store.mediaSource(item.id,"original");
      if (source && /^https?:/i.test(source.url) && !store.demoMode && store.connectionStatus !== "connected") return null;
      return source;
    }, source => {
      if (fullscreenRef.current) session.setFullscreen(true);
      plugins.start(itemRef(item),source.url.startsWith("file:"));
      const latest = session.read().event;
      if (latest.seq >= 0) plugins.event(latest);
    });
    return () => { off(); offPluginActive(); reader?.(); plugins.end(); void session.close(); };
  }, [session,plugins,view,focused,attempt,item.id]);
  // Opacity is owned imperatively via `view.opacity` so re-renders never clobber the active video layer.
  return <View ref={host} isUserInteractionEnabled={false}
    layout={{position:"absolute",top:0,left:0,bottom:0,right:0}}/>;
}
