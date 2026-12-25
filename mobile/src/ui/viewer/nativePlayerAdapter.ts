import type { ViewRef } from "nitro-ui-renderer";
import * as nativeBridge from "../nativeBridge.ts";
import type { AccessibilitySnapshot, GesturePhase, InlineVideoOptions, InlineVideoEvent, InlineVideoCommand } from "../studioContracts.ts";
import type { PlayerBridge } from "../videoSession.ts";

type Registration = (() => void) | boolean | void;
interface OptionalPlayer {
  mountInlineVideo?(view: ViewRef, session: string, url: string, bearerToken: string, title: string, options: InlineVideoOptions, event: (e: InlineVideoEvent) => void): Promise<boolean>;
  controlInlineVideo?(session: string, command: InlineVideoCommand): Promise<boolean>;
  unmountInlineVideo?(session: string): Promise<boolean>;
  setPointTap?(view: ViewRef, tap?: (x:number,y:number) => void): Registration;
  setTimelineInput?(view: ViewRef, change?: (phase:GesturePhase, fraction:number) => void): Registration;
  subscribeAccess?(listener: (snapshot: AccessibilitySnapshot) => void): () => void;
  observeAccess?(listener: (snapshot: AccessibilitySnapshot) => void): Registration;
  inlineVideoAvailable?(): boolean;
}
const api = nativeBridge as unknown as OptionalPlayer;
export function nativePlayer(view: ViewRef, title: string, bridge = api): PlayerBridge | undefined {
  const {mountInlineVideo,controlInlineVideo,unmountInlineVideo} = bridge;
  if (!mountInlineVideo || !controlInlineVideo || !unmountInlineVideo || bridge.inlineVideoAvailable?.() === false) return;
  return {
    mount: (session,source,options,receive) => mountInlineVideo(view,session,source.url,
      /^https?:/i.test(source.url) ? source.bearerToken : "",title,options,receive),
    control:controlInlineVideo, unmount:unmountInlineVideo,
  };
}
export const pointTapsAvailable = () => !!api.setPointTap && api.inlineVideoAvailable?.() !== false;
export function pointTap(view: ViewRef, listener: (x:number,y:number) => void) {
  const off = api.setPointTap?.(view,listener);
  return typeof off === "function" ? off : () => api.setPointTap?.(view);
}
export function timelineInput(view: ViewRef, change: (phase:GesturePhase, fraction:number) => void) {
  const off = api.setTimelineInput?.(view,change);
  return typeof off === "function" ? off : () => api.setTimelineInput?.(view);
}
export function observeReader(listener: (snapshot: AccessibilitySnapshot) => void) {
  const off = (api.subscribeAccess ?? api.observeAccess)?.(listener);
  return typeof off === "function" ? off : undefined;
}
