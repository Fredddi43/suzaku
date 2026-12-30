import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { filmstripLayout, playbackCluster, timelineLayout, viewerStageGeometry } from "../src/ui/screens/viewerLayout.ts";
import { panelMetrics } from "../src/ui/chrome/geometry.ts";
import { VideoSession, initialVideo, videoEvent, timecode, nextAbLoop, shouldHideVideoThumb, isAwaitingAbLoopEnd, formatAbLoopText, formatAbLoopCompactText, formatAbLoopLabel, EMPTY_AB_LOOP, HIDE_AFTER, MIN_AB_SPAN_MS, OFFLINE, STALLED, UNSUPPORTED } from "../src/ui/videoSession.ts";
import { videoPreferences, saveVideoPreferences } from "../src/ui/videoPrefs.ts";
import { nativePlayer } from "../src/ui/viewer/nativePlayerAdapter.ts";

const prefs = {autoplay:true, startMs:0, muted:true, rate:1, loop:false};
const source = {url:"file:///sample",bearerToken:""};
const flush = () => new Promise(resolve => setImmediate(resolve));
function rig(options = prefs) {
  const commands=[], frames=[], visibility=[], mounts=[], closes=[];
  const session = new VideoSession(options,v=>visibility.push(v),e=>frames.push(e));
  let receive, seq=0;
  const bridge={
    async mount(id,src,opts,cb){mounts.push({id,src,opts});receive=cb;return true;},
    async control(id,c){commands.push(c);return true;},
    async unmount(id){closes.push(id);return true;},
  };
  const start=()=>session.start(bridge,async()=>source);
  function emit(changes={}) {
    receive({...session.read().event,seq:++seq,type:"state",state:"playing",durationMs:60000,seekable:true,positionMs:12000,...changes});
  }
  return {session,bridge,start,commands,emit,frames,visibility,mounts,closes};
}

test("initial prefs validate values and never serialize a media position or credentials",()=>{
  let json="{}";
  const kv={getString:()=>json,set:(_,s)=>{json=s;}};
  assert.deepEqual(videoPreferences({},kv),{videoAutoplay:true,videoMuted:true,videoLoop:true,videoRate:1,scheme:"system",filmstripOpen:undefined,viewerSwipeRtl:false,stripLocationOnShare:false});
  json='{"videoRate":12,"videoAutoplay":"no","startMs":10,"extra":true}';
  saveVideoPreferences({videoMuted:false,videoLoop:false},{},kv);
  assert.equal(videoPreferences({},kv).videoRate,1);
  assert.equal(videoPreferences({},kv).videoMuted,false);
  assert.equal(videoPreferences({},kv).videoLoop,false);
  assert.doesNotMatch(json,/startMs|extra/);
  let patch;
  saveVideoPreferences({videoRate:1.75},{setStudioPrefs:p=>patch=p},kv);
  assert.deepEqual(patch,{videoRate:1.75});
  assert.deepEqual([0,65000,3605000,-1].map(timecode),["0:00","1:05","1:00:05","–:––"]);
});

test("adapter needs all three methods, strips local credentials and preserves typed commands",async()=>{
  assert.equal(nativePlayer({},"x",{}),undefined);
  const log=[];
  const bridge=nativePlayer({},"clip",{
    mountInlineVideo:async(...args)=>{log.push(args);return true;},
    controlInlineVideo:async(...args)=>{log.push(args);return true;},
    unmountInlineVideo:async()=>true,
  });
  await bridge.mount("v",{...source,bearerToken:"unused"},prefs,()=>{});
  assert.deepEqual(log[0].slice(1,6),["v",source.url,"","clip",prefs]);
  await bridge.control("v",{op:"fullscreen",value:true});
  assert.deepEqual(log[1],["v",{op:"fullscreen",value:true}]);
});

test("generation, sequence, first frame and terminal failure",()=>{
  const initial=initialVideo("focus",prefs);
  const first=videoEvent(initial,{...initial.event,type:"firstFrame",seq:2});
  assert.equal(first.firstFrame,true);
  for(const change of [{seq:1},{seq:2},{seq:3,session:"other"},{seq:3,v:2}])
    assert.equal(videoEvent(first,{...first.event,...change}),first);
  const failed=videoEvent(first,{...first.event,type:"error",code:"decode",seq:3});
  assert.equal(failed.error,UNSUPPORTED);
  assert.equal(videoEvent(failed,{...failed.event,seq:4,type:"state",state:"ended"}),failed);
});

test("overtaken native mount releases before replacement, drops stale events, idempotent cleanup", async()=>{
  const r=rig(), order=[];
  let release, emit;
  const pending=r.session.start({...r.bridge,
    mount:(_,src,opts,listener)=>new Promise(resolve=>{release=resolve;emit=listener;order.push("old");}),
    unmount:async()=>{order.push("close");return true;},
  },async()=>source);
  await flush();
  const old=r.session.read().event;
  const next=r.session.start({...r.bridge,mount:async()=>{order.push("new");return true;}},async()=>source);
  emit({...old,type:"firstFrame",seq:1});
  release(true);
  await Promise.all([pending,next]);
  assert.deepEqual(order,["old","close","new"]);
  assert.equal(r.frames.length,0);
  assert.notEqual(r.session.read().event.session,old.session);
  await r.session.close(); await r.session.close();
  assert.equal(r.closes.length,1);
});

test("delayed media source cannot mount after close and a missing original never opens a modal",async()=>{
  const r=rig();
  let release;
  const wait=r.session.start(r.bridge,()=>new Promise(resolve=>release=resolve));
  await r.session.close();release(source);await wait;
  assert.equal(r.mounts.length,0);
  await r.session.start(r.bridge,async()=>null);
  assert.equal(r.session.read().error,OFFLINE);
  await r.session.start(undefined,async()=>source);
  assert.equal(r.session.read().legacy,true);
  await r.session.close();
});

test("one pause for overlapping holds, explicit pause persists and background requires explicit resume",async()=>{
  const r=rig(),s=r.session;
  await r.start();r.emit();
  s.hold("drag",true);s.hold("sheet",true);s.hold("drag",false);
  r.emit({state:"paused"});
  s.hold("sheet",false);
  await flush();
  assert.deepEqual(r.commands.map(c=>c.op),["pause","play"]);
  r.emit();s.toggle();s.hold("drag",true);s.hold("drag",false);
  await flush();
  assert.deepEqual(r.commands.map(c=>c.op),["pause","play","pause"]);
  s.toggle();s.hold("sheet",true);s.background();s.hold("sheet",false);
  await flush();
  assert.equal(s.read().intent,false);
  assert.equal(r.commands.at(-1).op,"pause");
  await s.close();
});

test("scrubbing freezes observer progress, coalesces previews, and only final matching seek restores intent",async t=>{
  t.mock.timers.enable({apis:["Date","setTimeout"],now:500});
  const r=rig(),s=r.session;
  await r.start(); r.emit();
  s.scrub("begin",.1); t.mock.timers.tick(1);
  for(let n=2;n<8;n++) s.scrub("change",n/10);
  t.mock.timers.tick(98);await flush();
  assert.deepEqual(r.commands.map(c=>c.op),["pause","seek"]);
  r.emit({type:"progress",positionMs:4000});
  assert.equal(s.read().target,42000);
  t.mock.timers.tick(2);await flush();
  assert.equal(r.commands.at(-1).ms,42000);
  s.scrub("end",.8);await flush();
  const final=r.commands.at(-1);
  assert.deepEqual(final,{op:"seek",ms:48000,exact:true,requestId:3});
  r.emit({type:"seeked",requestId:2,state:"paused"});await flush();
  assert.equal(s.read().target,48000);
  assert.equal(r.commands.at(-1),final);
  r.emit({type:"seeked",requestId:3,state:"paused",positionMs:48000});await flush();
  assert.equal(s.read().target,undefined);
  assert.equal(r.commands.at(-1).op,"play");
  await s.close();
});

test("cancel returns to original time, repeated skips accumulate and clamp, unknown duration is disabled",async()=>{
  const r=rig(),s=r.session;
  await r.start();r.emit({durationMs:0});
  assert.equal(s.skip(10000),false);
  r.emit();
  s.scrub("begin",.9);s.scrub("cancel",0);await flush();
  assert.equal(r.commands.at(-1).ms,12000);
  s.skip(10000);s.skip(10000);assert.equal(s.read().target,32000);
  s.skip(-80000);assert.equal(s.read().target,0);
  s.skip(91000);assert.equal(s.read().target,60000);
  await s.close();
});

test("2.8 second timeout ignores clock ticks, respects screen reader and restores after buffering",async t=>{
  t.mock.timers.enable({apis:["setTimeout"]});
  const r=rig(),s=r.session;
  await r.start();r.emit();
  t.mock.timers.tick(2700);r.emit({type:"progress"});
  assert.equal(r.visibility.at(-1),true);
  t.mock.timers.tick(100);assert.equal(r.visibility.at(-1),false);
  r.emit({state:"buffering"});t.mock.timers.tick(3000);
  assert.equal(r.visibility.at(-1),true);
  r.emit();s.screenReader(true);t.mock.timers.tick(3000);
  assert.equal(r.visibility.at(-1),true);
  s.screenReader(false);s.hold("menu",true);t.mock.timers.tick(3000);
  assert.equal(r.visibility.at(-1),true);
  await s.close();
});

test("retry keeps last position and preferences after stream error",async()=>{
  const r=rig();
  await r.start();r.emit({type:"error",state:"failed",code:"stream",rate:1.5,muted:false});
  assert.equal(r.session.read().error,STALLED);
  await r.start();
  assert.deepEqual(r.mounts[1].opts,{...prefs,startMs:12000,rate:1.5,muted:false});
  await r.session.close();
});

test("background ignores a late playing notification, PiP preserves explicit playback",async()=>{
  const r=rig(),s=r.session;
  await r.start();r.emit();s.background();r.emit();
  assert.equal(s.read().intent,false);
  assert.equal(r.frames.at(-1).state,"paused");
  await flush();
  s.toggle();r.emit({presentation:"pip"});s.background();
  assert.equal(s.read().intent,true);
  await s.close();
});

test("an extension throwing at mount cannot stop a first frame",async()=>{
  const r=rig();
  await r.session.start(r.bridge,async()=>source,()=>{throw new Error("unavailable");});
  r.emit({type:"firstFrame"});
  assert.equal(r.session.read().firstFrame,true);
  assert.equal(r.session.read().error,undefined);
  await r.session.close();
});

test("enabling loop while video is ended restores play intent, sends play when active, and respects holds", async () => {
  const r = rig({ ...prefs, loop: false });
  await r.start();
  r.emit({ state: "ended", loop: false, positionMs: 5000, durationMs: 5000 });
  assert.equal(r.session.read().intent, false);
  r.session.command({ op: "loop", value: true });
  await flush();
  assert.equal(r.session.read().intent, true);
  assert.deepEqual(r.commands.slice(-2), [{ op: "loop", value: true }, { op: "play" }]);

  // While held (e.g. backgrounded/blur), enabling loop does NOT send play until the hold clears.
  const held = rig({ ...prefs, loop: false });
  await held.start();
  held.emit({ state: "ended", loop: false, positionMs: 5000, durationMs: 5000 });
  held.session.hold("blur", true);
  held.commands.length = 0;
  held.session.command({ op: "loop", value: true });
  await flush();
  assert.equal(held.session.read().intent, true);
  assert.deepEqual(held.commands, [{ op: "loop", value: true }]);
  held.session.hold("blur", false);
  await flush();
  assert.deepEqual(held.commands.at(-1), { op: "play" });

  await r.session.close();
  await held.session.close();
});

test("pinChrome toggles auto-hide timer without forcing hidden chrome back visible", async () => {
  const r = rig();
  await r.start();
  r.emit({ state: "playing" });
  r.visibility.length = 0;
  r.session.pinChrome(true);
  r.session.pinChrome(false);
  assert.deepEqual(r.visibility, []);
  await r.session.close();
});

test("short landscape phones stay compact so Viewer treats Info as a modal sheet, not wideDocked", () => {
  const landscapePhone = panelMetrics({ width: 932, height: 430, insets: { top: 0, right: 59, bottom: 21, left: 59 } }, false, true);
  assert.equal(landscapePhone.wide, false);
  assert.equal(landscapePhone.inspector, 0);
  const viewerSrc = readFileSync(new URL("../src/ui/screens/ViewerScreen.tsx", import.meta.url), "utf8");
  assert.match(viewerSrc, /const wideDocked = sheet\?\.routeKey === route\.key && sheet\.kind === "info" && frame\.metrics\.windowClass === "wide";/);
});

test("scrubbing state tracks live drag and slow remote seeks recover instead of failing playback", async (t) => {
  t.mock.timers.enable({ apis: ["Date", "setTimeout"], now: 1000 });
  const r = rig();
  const s = r.session;
  await r.start();
  r.emit();
  assert.equal(s.read().scrubbing, false);

  s.scrub("begin", 0.25);
  assert.equal(s.read().scrubbing, true);
  assert.equal(s.read().target, 15000);

  s.scrub("change", 0.5);
  assert.equal(s.read().scrubbing, true);
  assert.equal(s.read().target, 30000);

  s.scrub("end", 0.5);
  assert.equal(s.read().scrubbing, false);
  assert.equal(s.read().target, 30000);
  await flush();

  // If a slow LAN/Tailscale seek exceeds 8s without a seeked event, recover gracefully without tearing down the player.
  t.mock.timers.tick(8000);
  await flush();
  assert.equal(s.read().error, undefined);
  assert.equal(s.read().awaiting, undefined);
  assert.equal(s.read().target, undefined);
  assert.equal(s.read().scrubbing, false);
  assert.equal(r.closes.length, 0);
  assert.equal(r.commands.at(-1).op, "play");
  await s.close();
});

test("playback cluster measures 240pt, short and ended clips have one target", () => {
  const cluster = playbackCluster(true, 10_000, false);
  assert.equal(cluster.showSkips, true);
  assert.equal(cluster.play, 88);
  assert.equal(cluster.skip, 56);
  assert.equal(cluster.offset - (cluster.play + cluster.skip) / 2, 20);
  assert.equal(cluster.offset * 2 + cluster.skip, 240);
  assert.equal(playbackCluster(true, 9_999, false).showSkips, false);
  assert.equal(playbackCluster(false, 60_000, false).showSkips, false);
  assert.equal(playbackCluster(true, 60_000, true).showSkips, false);
});

test("scrub bubble stays within the pill without changing the seek target", () => {
  for (const width of [288, 350, 562, 620]) {
    for (const duration of [0, 6000, 600_000, 3_600_000, 36_000_000]) {
      for (const size of [13, 16, 21]) {
        const start = timelineLayout(width, duration, size, 0);
        let previous = -1;
        for (const position of [0, 0.15, 0.5, 0.85, 1]) {
          const layout = timelineLayout(width, duration, size, position);
          assert.equal(layout.trackWidth, start.trackWidth);
          assert.ok(layout.trackWidth >= 48);
          assert.ok(layout.toggleWidth >= 44);
          assert.equal(layout.elapsedWidth + layout.toggleWidth + layout.trackWidth + 2 * layout.pad, width);
          assert.ok(layout.bubbleLeft >= 0 && layout.bubbleLeft + layout.bubbleWidth <= width);
          assert.ok(layout.bubbleLeft >= previous);
          previous = layout.bubbleLeft;
        }
      }
    }
  }
});

test("viewer title bar uses dark Liquid Glass, video utilities keep Fullscreen alongside PiP, and iOS integrates system UI", () => {
  const viewerSrc = readFileSync(new URL("../src/ui/screens/ViewerScreen.tsx", import.meta.url), "utf8");
  const topBarSrc = readFileSync(new URL("../src/ui/chrome/TopBar.tsx", import.meta.url), "utf8");
  const transportSrc = readFileSync(new URL("../src/ui/screens/VideoTransport.tsx", import.meta.url), "utf8");
  const swiftPlayer = readFileSync(new URL("../Modules/SuzakuNative/ios/InlineVideoPlayer.swift", import.meta.url), "utf8");
  const swiftSystemUi = readFileSync(new URL("../Modules/SuzakuNative/ios/SystemUIController.swift", import.meta.url), "utf8");
  const swiftGestures = readFileSync(new URL("../Modules/SuzakuNative/ios/WorkspaceGestures.swift", import.meta.url), "utf8");

  // No muddy opaque top gradient slab; latched stableTopInset prevents vertical jump on status bar hide.
  assert.doesNotMatch(viewerSrc, /rgba\(0,0,0,0\.75\)/);
  assert.match(viewerSrc, /stableTopInset/);
  assert.match(viewerSrc, /VideoCenterOverlay/);
  assert.doesNotMatch(viewerSrc, /if \(liveOwner\.current\) return;/, "pinch-to-zoom works on videos too");

  // Horizontal TopBar wraps darkroom title in a Liquid Glass pill instead of bare transparent text.
  assert.match(topBarSrc, /chrome\.tone === "dark" && \(chrome\.subtitle \|\| \(showTitle && chrome\.title !== undefined\)\)/);

  // Redesigned VideoTransport uses vector skip/play/pause icons, passes explicit reactive props to Timeline (so React Compiler never skips scrubber updates), isolates VideoUtilityBar from 10 Hz ticks, and never hides Fullscreen when PiP is available.
  assert.match(transportSrc, /iconControl\("skip-back"/);
  assert.match(transportSrc, /iconControl\("skip-forward"/);
  assert.match(transportSrc, /fullscreen \? "fullscreen-exit" : "fullscreen"/);
  assert.doesNotMatch(transportSrc, /event\.canPip\?"pip":"fullscreen"/);
  assert.match(transportSrc, /seekable=\{canSeek\}\s+elapsed=\{scrubFraction\}\s+buffered=\{bufferedFraction\}/);
  assert.match(transportSrc, /abStart=\{abStartFraction\}\s+abEnd=\{abEndFraction\}/);

  // VideoCenterOverlay subscribes only to discrete primitives so 10 Hz progress ticks never re-render it.
  const centerOverlayBody = transportSrc.slice(
    transportSrc.indexOf("export function VideoCenterOverlay"),
    transportSrc.indexOf("const VideoUtilityBar"),
  );
  assert.doesNotMatch(centerOverlayBody, /useSyncExternalStore\(session\.subscribe,\s*session\.read\)/);
  assert.match(centerOverlayBody, /session\.read\(\)\.event\.state/);

  // Native iOS player uses stall-safe play() with defaultRate, prevents display sleep, unifies fullscreen with zero modal handoff, gates 10 Hz periodic progress ticks, and enforces A-B repeat natively via AVPlayer boundary observation.
  assert.doesNotMatch(swiftPlayer, /playImmediately\(atRate:/);
  assert.doesNotMatch(swiftPlayer, /presentBorrowedFullscreen|dismissBorrowedFullscreen/);
  assert.match(swiftPlayer, /defaultRate = Float\(s\.desiredRate\)/);
  assert.match(swiftPlayer, /preventsDisplaySleepDuringVideoPlayback = true/);
  assert.match(swiftPlayer, /CMTime\(seconds: 0\.1, preferredTimescale: 600\)/);
  assert.match(swiftPlayer, /case "progress":/);
  assert.match(swiftPlayer, /case "abLoop":/);
  assert.match(swiftPlayer, /addBoundaryTimeObserver\(/);
  assert.match(swiftPlayer, /syncPeriodicTimeObserver\(s\)/);
  const swiftMediaPresenter = readFileSync(new URL("../Modules/SuzakuNative/ios/MediaPresenter.swift", import.meta.url), "utf8");
  assert.doesNotMatch(swiftMediaPresenter, /presentBorrowedFullscreen|dismissBorrowedFullscreen/);
  assert.match(swiftSystemUi, /preferredScreenEdgesDeferringSystemGestures/);
  assert.match(swiftSystemUi, /InlineVideoPlayer\.shared\.hasActiveSession/);
  assert.match(swiftGestures, /TimelineInputSurface: UIView, UIGestureRecognizerDelegate/);
  assert.match(swiftGestures, /otherGestureRecognizer is UIPanGestureRecognizer/);
  assert.match(swiftGestures, /if let existing = activeTouch[\s\S]*?onPhase\?\("cancel"/, "multitouch during active scrub cancels cleanly");
  assert.match(transportSrc, /const canSeek = event\.seekable && event\.durationMs > 0 && !error;/, "canSeek derived from subscribed state");
  assert.match(transportSrc, /timelineInput\(ref\.current,/);
  assert.match(transportSrc, /if \(session\.scrubbing\) session\.scrub\("cancel", 0\)/);
  const dock = transportSrc.slice(transportSrc.indexOf("const VideoUtilityBar"));
  assert.doesNotMatch(dock, /session\.(skip|toggle)\(|"skip-forward"|"skip-back"/);
  assert.match(dock, /\(fullscreen \|\| !hideUtilities\) && !showRating/);
  assert.match(dock, /position: "absolute", left: bubbleLeft, bottom: 52/);
  assert.match(viewerSrc, /centerX=\{mediaCenterX\}/);
  assert.match(viewerSrc, /bottomDockLeft = chromeCenterX - bottomDockW \/ 2/);
  assert.match(viewerSrc, /owner && chromeVisible && !modal/);
  assert.match(viewerSrc, /accessoriesVisible = chromeVisible && !modal/);
  assert.match(viewerSrc, /hideThumb=\{isVideo && videoThumbHidden\}/);
  const more = viewerSrc.slice(viewerSrc.indexOf('id: "more"'), viewerSrc.indexOf("const enterVideoFullscreen"));
  assert.match(more, /viewerui\.save_video_to_photos/);
  assert.doesNotMatch(more, /viewer\.pip|picture_in_picture|video\.loop|Picture in Picture|Rate video|Loop video/);
  assert.match(viewerSrc, /id: "rate"[\s\S]*?onPress: toggleRating/);
  assert.match(dock, /<HScroll[\s\S]*?label=\{t\("video\.loop"\)\} selected=\{loop\}[\s\S]*?abLoopLabel\(abLoop\)[\s\S]*?canPip \? iconControl\("pip"[\s\S]*?fullscreen \? "fullscreen-exit" : "fullscreen"[\s\S]*?<\/HScroll>/);
  const iconsSrc = readFileSync(new URL("../src/ui/icons.tsx", import.meta.url), "utf8");
  assert.match(iconsSrc, /"fullscreen-exit":\s*"arrow\.down\.right\.and\.arrow\.up\.left"/);
  assert.match(viewerSrc, /viewerui\.find_similar[\s\S]*guardInspector/);
  assert.match(transportSrc, /label=\{t\("video\.retry_playback"\)\}/, "stalled video keeps Retry recovery control");
  for (const src of [topBarSrc, viewerSrc]) assert.match(src, /<ViewerTitle/);

  // Geometry verification across folded portrait, both landscape rails, and wide docked Info.
  const portrait = viewerStageGeometry({ windowWidth: 466, contentX: 0, contentW: 382, safeLeft: 0, safeRight: 84, inspectorWidth: 0, hasMeasuredInspector: false });
  assert.equal(portrait.mediaWidth, 466);
  assert.equal(portrait.mediaCenterX, 233);
  assert.equal(portrait.chromeWidth, 382);
  assert.equal(portrait.chromeCenterX, 191);

  const landscapeLeft = viewerStageGeometry({ windowWidth: 678, contentX: 84, contentW: 594, safeLeft: 84, safeRight: 0, inspectorWidth: 0, hasMeasuredInspector: false });
  assert.equal(landscapeLeft.mediaWidth, 678);
  assert.equal(landscapeLeft.mediaCenterX, 339);
  assert.equal(landscapeLeft.chromeLeft, 84);
  assert.equal(landscapeLeft.chromeCenterX, 381);

  const landscapeRight = viewerStageGeometry({ windowWidth: 678, contentX: 0, contentW: 594, safeLeft: 0, safeRight: 84, inspectorWidth: 0, hasMeasuredInspector: false });
  assert.equal(landscapeRight.mediaCenterX, 339);
  assert.equal(landscapeRight.chromeCenterX, 297);

  const wideDocked = viewerStageGeometry({ windowWidth: 951, contentX: 0, contentW: 867, safeLeft: 0, safeRight: 84, inspectorWidth: 320, hasMeasuredInspector: true });
  assert.equal(wideDocked.mediaWidth, 546);
  assert.equal(wideDocked.mediaCenterX, 273);
  assert.equal(wideDocked.chromeWidth, 546);
  assert.equal(wideDocked.chromeCenterX, 273);

  // Filmstrip prefers odd visible slots when overflowing so the active thumbnail sits dead-center
  // at 0.5 with an exact integer stride offset, and tight-fits smaller strips centered at 0.5.
  for (let capacity = 3; capacity <= 12; capacity++) {
    const layout = filmstripLayout(capacity * 52 + 19, 30, 52);
    const expectedVisible = capacity % 2 === 0 ? capacity - 1 : capacity;
    assert.equal(layout.visibleCount, expectedVisible);
    assert.equal(layout.width, expectedVisible * 52);
    assert.equal(layout.anchorAlignment, 0.5);
    const shift = (layout.width - 52) * layout.anchorAlignment;
    assert.ok(Math.abs(shift / 52 - Math.round(shift / 52)) < 1e-9, `capacity=${capacity} shift=${shift} must be exact stride multiple`);
  }
  const six = filmstripLayout(350, 20, 52);
  assert.equal(six.visibleCount, 5);
  assert.equal(six.width, 260);
  assert.equal(six.anchorAlignment, 0.5);
  const exactSix = filmstripLayout(350, 6, 52);
  assert.equal(exactSix.visibleCount, 6);
  assert.equal(exactSix.width, 312);
  assert.equal(exactSix.anchorAlignment, 0.5);
});

test("Android manifest, MainActivity, and InlineVideoPlayer wire Picture-in-Picture parity", () => {
  const manifest = readFileSync(new URL("../android/app/src/main/AndroidManifest.xml", import.meta.url), "utf8");
  const mainActivity = readFileSync(new URL("../android/app/src/main/java/jp/lipphardt/phoenix/MainActivity.kt", import.meta.url), "utf8");
  const androidPlayer = readFileSync(new URL("../Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/InlineVideoPlayer.kt", import.meta.url), "utf8");

  assert.match(manifest, /android:supportsPictureInPicture="true"/);
  assert.match(manifest, /android:configChanges="[^"]*screenSize[^"]*"/);
  assert.match(manifest, /android:configChanges="[^"]*smallestScreenSize[^"]*"/);
  assert.match(manifest, /android:configChanges="[^"]*screenLayout[^"]*"/);
  assert.match(manifest, /android:configChanges="[^"]*orientation[^"]*"/);
  assert.match(mainActivity, /override fun onUserLeaveHint\(\)[\s\S]*?VideoPictureInPicture\.onUserLeaveHint\(this\)/);
  assert.match(mainActivity, /override fun onPictureInPictureModeChanged\([\s\S]*?VideoPictureInPicture\.onPictureInPictureModeChanged\(this,\s*isInPictureInPictureMode\)/);
  assert.doesNotMatch(androidPlayer, /\.put\("canPip",\s*false\)/);
  assert.match(androidPlayer, /\.put\("canPip",\s*canPip\(s\)\)/);
  assert.match(androidPlayer, /"pip"\s*->[\s\S]*?enterPictureInPicture\(s\)/);
});

test("video utility controls move to a separate rail capsule above viewer actions in rail mode", () => {
  const viewerSrc = readFileSync(new URL("../src/ui/screens/ViewerScreen.tsx", import.meta.url), "utf8");
  const transportSrc = readFileSync(new URL("../src/ui/screens/VideoTransport.tsx", import.meta.url), "utf8");
  const railSrc = readFileSync(new URL("../src/ui/chrome/Rail.tsx", import.meta.url), "utf8");
  const glassSrc = readFileSync(new URL("../src/ui/chrome/ChromeGlass.tsx", import.meta.url), "utf8");

  // ViewerScreen builds separate secondaryActions for mute, loop, speed, devices, supported PiP, and fullscreen,
  // hides them when video playback is unavailable, pins chrome while rail menus are open, and suppresses
  // VideoTransport's bottom utility pill in rail mode.
  assert.match(viewerSrc, /const secondaryActions: ChromeAction\[\] = !owner \|\| videoUnavailable \? \[\] :/);
  assert.match(viewerSrc, /id: "mute"[\s\S]*?prominent: true/);
  assert.match(viewerSrc, /id: "speed"[\s\S]*?text: speedText/);
  assert.match(viewerSrc, /id: "loop"[\s\S]*?active: looping[\s\S]*?toggleVideoLoop/);
  assert.match(viewerSrc, /id: "ab-loop"[\s\S]*?abLoopText\(abLoop\)[\s\S]*?cycleVideoAbLoop/);
  assert.match(viewerSrc, /canPip \? \[\{\s*id: "pip"/);
  assert.doesNotMatch(viewerSrc, /id: "pip"[\s\S]*?optional: true/);
  assert.match(viewerSrc, /id: "fullscreen"[\s\S]*?onPress: enterVideoFullscreen/);
  assert.match(viewerSrc, /secondaryActions,/);
  assert.match(viewerSrc, /onMenuOpenChange: setChromeMenuOpen/);
  assert.match(viewerSrc, /pinChrome\(inspector > 0 \|\| chromeMenuOpen \|\| showRating\)/);
  assert.match(viewerSrc, /<VideoTransport[\s\S]*?hideUtilities=\{isRailMode && !videoFullscreen\}/);

  // VideoTransport keeps the horizontal utility bar when not in rail mode OR when in fullscreen mode.
  assert.match(transportSrc, /hideUtilities = false/);
  assert.match(transportSrc, /const showUtilities = \(fullscreen \|\| !hideUtilities\) && !showRating;/);

  // Rail renders secondaryTop in its own GlassSurface above the primary action capsule and shifts primary below it,
  // preserving container height and entrance/exit animations across Photo <-> Video transitions.
  assert.match(railSrc, /const secondaryItems = plan\.secondaryTop;/);
  assert.match(railSrc, /const secondaryOffsetY = hasBack \? RAIL_DROPLET \+ RAIL_GAP_CLUSTER : 0;/);
  assert.match(railSrc, /secondaryItems\.length > 0 \? secondaryHeight \+ RAIL_GAP_CLUSTER : 0/);
  assert.match(railSrc, /const retainedSecondarySpan = renderedSecondary\.length > 0/);
  assert.match(railSrc, /animateOnMount=\{railMountedRef\.current\}/);
  assert.match(railSrc, /key="secondary-more"/);
  assert.match(railSrc, /label: t\("chrome\.video_controls"\)/);
  assert.match(railSrc, /text=\{action\.text\}/);

  // ChromeButton renders compact text glyphs at a fixed point size bounded to the 44pt button (independent of Dynamic Type).
  assert.match(glassSrc, /text !== undefined \? \([\s\S]*?fontSize=\{compactGlyphFontSize\(text\)\}[\s\S]*?maxWidth: size - 4/);
});

test("nextAbLoop state machine handles forward marks, reversed marks, minimum span clamping, and short clips", () => {
  // Off -> A -> A-B -> Off
  const a = nextAbLoop(EMPTY_AB_LOOP, 5000, 60000);
  assert.deepEqual(a, { startMs: 5000, endMs: null });
  const ab = nextAbLoop(a, 12000, 60000);
  assert.deepEqual(ab, { startMs: 5000, endMs: 12000 });
  assert.deepEqual(nextAbLoop(ab, 9000, 60000), EMPTY_AB_LOOP);

  // Reversed B < A swaps cleanly
  assert.deepEqual(nextAbLoop({ startMs: 12000, endMs: null }, 4000, 60000), { startMs: 4000, endMs: 12000 });

  // Same timestamp enforces MIN_AB_SPAN_MS forward
  assert.deepEqual(nextAbLoop({ startMs: 5000, endMs: null }, 5000, 60000), {
    startMs: 5000,
    endMs: 5000 + MIN_AB_SPAN_MS,
  });

  // Near end of clip pulls startMs backward so [A, B] still spans MIN_AB_SPAN_MS within duration
  assert.deepEqual(nextAbLoop({ startMs: 59950, endMs: null }, 60000, 60000), {
    startMs: 60000 - MIN_AB_SPAN_MS,
    endMs: 60000,
  });

  // Clip shorter than MIN_AB_SPAN_MS stays off
  assert.deepEqual(nextAbLoop(EMPTY_AB_LOOP, 100, 200), EMPTY_AB_LOOP);
});

test("VideoSession A-B repeat cycles, sends native abLoop commands, survives scrubbing, and preserves range across retries", async () => {
  const r = rig();
  const s = r.session;
  await r.start();
  r.emit({ state: "playing", positionMs: 5000, durationMs: 60000, seekable: true });

  // Tap 1: mark A (no native abLoop command yet)
  s.cycleAbLoop();
  await flush();
  assert.deepEqual(s.read().abLoop, { startMs: 5000, endMs: null });
  assert.equal(r.commands.some((c) => c.op === "abLoop"), false);

  // Advance and tap 2: mark B -> sends native abLoop command
  r.emit({ type: "progress", positionMs: 14000 });
  s.cycleAbLoop();
  await flush();
  assert.deepEqual(s.read().abLoop, { startMs: 5000, endMs: 14000 });
  assert.deepEqual(r.commands.at(-1), { op: "abLoop", startMs: 5000, endMs: 14000 });

  // Manual scrubbing past B keeps A-B active in session state
  s.scrub("begin", 0.5);
  s.scrub("end", 0.5);
  await flush();
  assert.deepEqual(s.read().abLoop, { startMs: 5000, endMs: 14000 });
  r.emit({ type: "seeked", requestId: r.commands.find((c) => c.op === "seek").requestId, state: "paused", positionMs: 30000 });
  await flush();
  assert.deepEqual(s.read().abLoop, { startMs: 5000, endMs: 14000 });

  // Tap 3: clears A-B repeat and notifies native
  s.cycleAbLoop();
  await flush();
  assert.deepEqual(s.read().abLoop, EMPTY_AB_LOOP);
  assert.deepEqual(r.commands.at(-1), { op: "abLoop", startMs: null, endMs: null });

  // Retrying the same session after an error or mid-playback stall preserves active A-B and re-applies it on mount
  r.emit({ type: "progress", positionMs: 2000 });
  s.cycleAbLoop();
  r.emit({ type: "progress", positionMs: 8000 });
  s.cycleAbLoop();
  await flush();
  assert.deepEqual(s.read().abLoop, { startMs: 2000, endMs: 8000 });

  r.emit({ type: "error", state: "failed", code: "stream", positionMs: 6000 });
  assert.equal(s.read().error, STALLED);
  assert.deepEqual(s.read().abLoop, { startMs: 2000, endMs: 8000 });
  r.commands.length = 0;
  await r.start();
  await flush();
  assert.deepEqual(s.read().abLoop, { startMs: 2000, endMs: 8000 });
  assert.deepEqual(r.commands.at(-1), { op: "abLoop", startMs: 2000, endMs: 8000 });

  // Retrying while awaiting point B (abA set, abB null) preserves point A without sending premature native abLoop
  s.clearAbLoop();
  r.emit({ state: "playing", positionMs: 12000, durationMs: 60000, seekable: true });
  s.cycleAbLoop();
  assert.deepEqual(s.read().abLoop, { startMs: 12000, endMs: null });
  r.commands.length = 0;
  await r.start();
  await flush();
  assert.deepEqual(s.read().abLoop, { startMs: 12000, endMs: null });
  assert.equal(r.commands.some((c) => c.op === "abLoop"), false);

  // Switching to a new video constructs a fresh VideoSession with EMPTY_AB_LOOP
  const fresh = rig();
  await fresh.start();
  assert.deepEqual(fresh.session.read().abLoop, EMPTY_AB_LOOP);
  await fresh.session.close();
  await s.close();
});

test("VideoSession suppresses auto-hide while awaiting point B and resumes normal auto-hide once B is set or A is cancelled", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const r = rig();
  const s = r.session;
  await r.start();
  r.emit({ state: "playing", positionMs: 12000, durationMs: 60000, seekable: true });

  // Mark point A: chrome must NOT auto-hide even well past HIDE_AFTER (2.8s).
  s.cycleAbLoop();
  assert.equal(isAwaitingAbLoopEnd(s.read().abLoop), true);
  t.mock.timers.tick(HIDE_AFTER * 4);
  assert.equal(r.visibility.at(-1), true);

  // Progress & state updates while awaiting B also never schedule auto-hide.
  r.emit({ type: "progress", positionMs: 18000 });
  r.emit({ type: "state", state: "playing", positionMs: 20000 });
  t.mock.timers.tick(HIDE_AFTER * 2);
  assert.equal(r.visibility.at(-1), true);

  // Setting point B resumes normal 2.8s auto-hide.
  r.emit({ type: "progress", positionMs: 24000 });
  s.cycleAbLoop();
  assert.equal(isAwaitingAbLoopEnd(s.read().abLoop), false);
  assert.deepEqual(s.read().abLoop, { startMs: 12000, endMs: 24000 });
  t.mock.timers.tick(HIDE_AFTER - 100);
  assert.equal(r.visibility.at(-1), true);
  t.mock.timers.tick(100);
  assert.equal(r.visibility.at(-1), false);

  // Cancelling point A via clearAbLoop() clears A without setting B, sends no native abLoop command, and resumes auto-hide.
  s.clearAbLoop();
  await flush();
  r.commands.length = 0;
  s.interact(true);
  r.emit({ type: "progress", positionMs: 15000 });
  s.cycleAbLoop();
  assert.deepEqual(s.read().abLoop, { startMs: 15000, endMs: null });
  t.mock.timers.tick(HIDE_AFTER * 3);
  assert.equal(r.visibility.at(-1), true);

  s.clearAbLoop();
  await flush();
  assert.deepEqual(s.read().abLoop, EMPTY_AB_LOOP);
  assert.equal(r.commands.some((c) => c.op === "abLoop"), false);
  t.mock.timers.tick(HIDE_AFTER - 100);
  assert.equal(r.visibility.at(-1), true);
  t.mock.timers.tick(100);
  assert.equal(r.visibility.at(-1), false);
  await s.close();
});

test("A-B repeat timecode formatting, labels, and transport/rail cancel-point-A wiring", () => {
  assert.equal(isAwaitingAbLoopEnd(EMPTY_AB_LOOP), false);
  assert.equal(isAwaitingAbLoopEnd({ startMs: 12000, endMs: null }), true);
  assert.equal(isAwaitingAbLoopEnd({ startMs: 12000, endMs: 24000 }), false);

  // Full transport timecode formatting
  assert.equal(formatAbLoopText(EMPTY_AB_LOOP), "A-B");
  assert.equal(formatAbLoopText({ startMs: 12000, endMs: null }), "A 0:12 → B?");
  assert.equal(formatAbLoopText({ startMs: 12000, endMs: 24000 }), "A 0:12 – B 0:24");
  assert.equal(formatAbLoopText({ startMs: 3_605_000, endMs: 3_665_000 }), "A 1:00:05 – B 1:01:05");

  // Compact rail button text
  assert.equal(formatAbLoopCompactText(EMPTY_AB_LOOP), "A-B");
  assert.equal(formatAbLoopCompactText({ startMs: 12000, endMs: null }), "B?");
  assert.equal(formatAbLoopCompactText({ startMs: 12000, endMs: 24000 }), "A–B");

  // Accessibility labels describe exact timestamps and next action
  assert.equal(formatAbLoopLabel(EMPTY_AB_LOOP), "Set A-B repeat start");
  assert.equal(formatAbLoopLabel({ startMs: 12000, endMs: null }), "Point A set at 0:12. Tap to set point B");
  assert.equal(formatAbLoopLabel({ startMs: 12000, endMs: 24000 }), "A-B repeat 0:12 to 0:24. Tap to clear");

  // UI wiring: VideoTransport displays timecodes + one-tap Cancel point A in both utility bar and rail-mode pill;
  // ViewerScreen Duo rail also offers one-tap Cancel point A while awaiting B.
  const transportSrc = readFileSync(new URL("../src/ui/screens/VideoTransport.tsx", import.meta.url), "utf8");
  const viewerSrc = readFileSync(new URL("../src/ui/screens/ViewerScreen.tsx", import.meta.url), "utf8");
  assert.match(transportSrc, /export function cancelVideoAbLoop\(session: VideoSession\)/);
  assert.match(transportSrc, /abLoopDisplayText\(abLoop\)/);
  assert.match(transportSrc, /label=\{t\("video\.cancel_point_a"\)\}[\s\S]*?cancelVideoAbLoop\(session\)/);
  assert.match(transportSrc, /showRailAbStatus/);
  assert.match(viewerSrc, /id: "ab-loop-cancel"[\s\S]*?label: t\("video\.cancel_point_a"\)[\s\S]*?cancelVideoAbLoop\(owner\.session\)/);
});

test("VideoSession pauses native 10 Hz progress ticks when chrome hides unless plugins or audio need them", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const r = rig();
  const s = r.session;
  await r.start();
  r.emit({ state: "playing" });
  await flush();
  assert.equal(r.commands.some((c) => c.op === "progress"), false);

  // Auto-hide after 2.8s disables native progress ticks
  t.mock.timers.tick(2800);
  await flush();
  assert.deepEqual(r.commands.at(-1), { op: "progress", value: false });

  // Revealing chrome re-enables native progress ticks
  s.setChromeHidden(false);
  await flush();
  assert.deepEqual(r.commands.at(-1), { op: "progress", value: true });

  // Active plugin keeps progress ticks enabled even when chrome is hidden
  s.setPluginProgressNeeded(true);
  s.setChromeHidden(true);
  await flush();
  assert.deepEqual(r.commands.at(-1), { op: "progress", value: true });

  // When plugin stops while chrome is still hidden, progress ticks pause
  s.setPluginProgressNeeded(false);
  await flush();
  assert.deepEqual(r.commands.at(-1), { op: "progress", value: false });

  // Unified fullscreen command does not force hidden chrome back visible
  r.visibility.length = 0;
  s.setFullscreen(true);
  await flush();
  assert.deepEqual(r.visibility, []);
  assert.deepEqual(r.commands.at(-1), { op: "fullscreen", value: true });

  await s.close();
});

test("shouldHideVideoThumb prevents 1-frame flash across session switches, retries, and playback errors", async () => {
  assert.equal(
    shouldHideVideoThumb({ isVideo: true, firstFrame: true, unavailable: false, sessionId: "s1", hiddenSession: "s1" }),
    true,
  );
  // Switching to a new video or retry immediately changes sessionId -> poster stays visible synchronously
  assert.equal(
    shouldHideVideoThumb({ isVideo: true, firstFrame: true, unavailable: false, sessionId: "s2", hiddenSession: "s1" }),
    false,
  );
  // Playback error / legacy fallback keeps poster behind error card
  assert.equal(
    shouldHideVideoThumb({ isVideo: true, firstFrame: true, unavailable: true, sessionId: "s1", hiddenSession: "s1" }),
    false,
  );
  // Before firstFrame or empty session -> poster stays visible
  assert.equal(
    shouldHideVideoThumb({ isVideo: true, firstFrame: false, unavailable: false, sessionId: "s1", hiddenSession: "s1" }),
    false,
  );
  assert.equal(
    shouldHideVideoThumb({ isVideo: true, firstFrame: true, unavailable: false, sessionId: "", hiddenSession: "" }),
    false,
  );
  // Non-video items never hide thumb
  assert.equal(
    shouldHideVideoThumb({ isVideo: false, firstFrame: true, unavailable: false, sessionId: "s1", hiddenSession: "s1" }),
    false,
  );

  // VideoSession.canAbLoop gates affordance on MIN_AB_SPAN_MS
  const r = rig();
  await r.start();
  r.emit({ seekable: true, durationMs: MIN_AB_SPAN_MS - 1 });
  assert.equal(r.session.canSeek(), true);
  assert.equal(r.session.canAbLoop(), false);
  r.emit({ seekable: true, durationMs: MIN_AB_SPAN_MS });
  assert.equal(r.session.canAbLoop(), true);
  await r.session.close();
});

test("round-1 hardening: Back/Escape fullscreen wiring, error/PiP exit, iOS A-B interruption & past-B resume, and clamped A-B band", () => {
  const viewerSrc = readFileSync(new URL("../src/ui/screens/ViewerScreen.tsx", import.meta.url), "utf8");
  const transportSrc = readFileSync(new URL("../src/ui/screens/VideoTransport.tsx", import.meta.url), "utf8");
  const swiftPlayer = readFileSync(new URL("../Modules/SuzakuNative/ios/InlineVideoPlayer.swift", import.meta.url), "utf8");

  // #1: Platform Back / Escape intercepts while in unified fullscreen via hasHistory: videoFullscreen
  assert.match(viewerSrc, /hasHistory:\s*videoFullscreen/);
  // #2: Session-keyed poster hiding derived synchronously via shouldHideVideoThumb
  assert.match(viewerSrc, /hiddenThumbSession/);
  assert.match(viewerSrc, /shouldHideVideoThumb\(/);
  // #3: Auto-exit unified fullscreen on video error/unavailable
  assert.match(viewerSrc, /\(item\?\.kind !== "video" \|\| videoUnavailable\) && videoFullscreenRef\.current/);
  // #5: Reconcile PiP -> inline dismissal back to ViewerScreen fullscreen state
  assert.match(viewerSrc, /prev\.session === videoSessionId && prev\.presentation === "pip" && videoPresentation === "inline"/);
  // #4: iOS resets A-B restart state on interruption, route change, and failure, and enforces past-B on resume
  assert.match(swiftPlayer, /interruptionNotification[\s\S]*?s\.isAbLoopRestarting = false[\s\S]*?s\.abLoopGeneration &\+= 1/);
  assert.match(swiftPlayer, /routeChangeNotification[\s\S]*?s\.isAbLoopRestarting = false[\s\S]*?s\.abLoopGeneration &\+= 1/);
  assert.match(swiftPlayer, /private func markFailed[\s\S]*?s\.isAbLoopRestarting = false[\s\S]*?s\.abLoopGeneration &\+= 1/);
  assert.match(swiftPlayer, /case "abLoop":[\s\S]*?if s\.userWantsPlay && positionMs\(for: s\.player\) >= effectiveAbEndMs/);
  assert.match(swiftPlayer, /timeControlStatus == \.playing[\s\S]*?if let abEnd = s\.abEndMs, s\.abStartMs != nil/);
  // #5 iOS: PiP start failure only reverts presentation if presentation == "pip"
  const pipFail = swiftPlayer.slice(swiftPlayer.indexOf("failedToStartPictureInPictureWithError"));
  assert.match(pipFail, /if s\.presentation == "pip"/);
  // #7 & #8: Clamped abBandLeft/abBandWidth and MIN_AB_SPAN_MS affordance gate
  assert.match(transportSrc, /Math\.min\(width - 2,\s*Math\.round\(abStart \* width\)\)/);
  assert.match(transportSrc, /const canAbLoop = canSeek && event\.durationMs >= MIN_AB_SPAN_MS;/);
  assert.match(transportSrc, /if \(!session\.canAbLoop\(\)\) return session\.read\(\)\.abLoop;/);
});
