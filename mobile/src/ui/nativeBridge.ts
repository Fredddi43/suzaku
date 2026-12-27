// Rolldown resolves the literal package when it is present in the app workspace.
// Node and JS-only builds can import this file without initializing Nitro.
import { tr } from "../i18n/core.ts";
import { localizedError } from "./errorText.ts";
import type {
  AccessibilitySnapshot,
  GesturePhase,
  InlineVideoCommand,
  InlineVideoEvent,
  InlineVideoEventType,
  InlineVideoOptions,
  InlineVideoPlaybackState,
  InlineVideoPresentation,
} from "./studioContracts.ts";

export type {
  AccessibilitySnapshot,
  GesturePhase,
  InlineVideoCommand,
  InlineVideoEvent,
  InlineVideoEventType,
  InlineVideoOptions,
  InlineVideoPlaybackState,
  InlineVideoPresentation,
};
export type InlineOptions = InlineVideoOptions;
export type InlineCommand = InlineVideoCommand;
export type InlineEvent = InlineVideoEvent;

export interface PickedFile {
  filename: string;
  mimeType: string;
  sizeBytes: number;
  base64Data: string;
  transferPath?: string;
}

interface NativeModule {
  catalog(server: string, statements: string, rebuild: boolean): Promise<string>;
  demoVideo(index: number): Promise<string>;
  sharedFiles(): Promise<string>;
  readSharedFile(name: string): Promise<string>;
  removeSharedFile(name: string): Promise<boolean>;
  configureInput(view: import("nitro-ui-renderer").TextInputRef, placeholder: string, secure: boolean, address: boolean, onReturn?: () => void): void;
  observeMotion(callback?: (enabled: boolean) => void): void
  observePlayer?(callback?: (event: string) => void): void
  setPlayerHud?(model: string, action?: (id: string) => void): void
  reviewInbox(destination: string): Promise<string>
  choose(options: string): Promise<string>
  configureMenu(view: import("nitro-ui-renderer").ViewRef, options: string, action?: (name: string) => void): void
  configureMedia(view: import("nitro-ui-renderer").ViewRef, favorite: boolean, action?: (name: string) => void): void
  transferThumbnail(view: import("nitro-ui-renderer").ViewRef, path: string, percent: number): void
  previewThumbnail(view: import("nitro-ui-renderer").ViewRef, relPath: string): void
  setLoop(view: import("nitro-ui-renderer").ViewRef, url: string, bearerToken: string): void
  scanDesktops(): Promise<string>
  uploadFile(url:string, bearerToken:string, path:string, progress:(sent:number)=>void): Promise<string>
  rollbackTransfer(path: string): Promise<boolean>
  recoverTransfers(paths: string): Promise<boolean>
  waitingForWifi(): boolean
  setWifiOnly(enabled:boolean): void
  waitingForCharging?(): boolean
  setChargingOnly?(enabled: boolean): void
  cameraBackupPermission?(request: boolean): Promise<string>
  cameraBackupAlbums?(): Promise<string>
  cameraBackupAssets?(albumIdsJson: string, sinceMs: number, limit: number): Promise<string>
  hashCameraAsset?(assetId: string): Promise<string>
  stageCameraAsset?(assetId: string): Promise<string>
  configureCameraBackup?(configJson: string): Promise<boolean>
  observeCameraBackup?(callback?: (eventJson: string) => void): void
  configurePaste(view: import("nitro-ui-renderer").ViewRef, onLink?: (text: string) => void): void
  supportsMenus(): boolean
  supportsSymbols?(): boolean
  deviceIdentity?(): string
  setSymbol(view: import("nitro-ui-renderer").ViewRef, name: string, points: number, red: number, green: number, blue: number, alpha: number): void
  configureButton(view: import("nitro-ui-renderer").ViewRef, label: string, selected: boolean, disabled: boolean): void;
  setModal?(view: import("nitro-ui-renderer").ViewRef, modal: boolean): void;
  setPinchHandler(view: import("nitro-ui-renderer").ViewRef, handler?: (scale: number, ended: boolean, x: number, y: number) => void): void;
  observeTextScale(onChange?: (scale: number) => void): void;
  getSecret(key: string): Promise<string>;
  setSecret(key: string, value: string): Promise<boolean>;
  deleteSecret(key: string): Promise<boolean>;
  writeCacheFile(relPath: string, base64Data: string): Promise<boolean>;
  readCacheFile(relPath: string): Promise<string>;
  readCacheBytes(relPath: string): Promise<ArrayBuffer>;
  writeCacheBytes(relPath: string, source: () => ArrayBuffer): Promise<boolean>;
  hasCacheFile(relPath: string): Promise<boolean>;
  deleteCacheFile(relPath: string): Promise<boolean>;
  downloadToCache(url: string, bearerToken: string, relPath: string): Promise<number>;
  getCacheFileUri(relPath: string): Promise<string>;
  clockTime(milliseconds: number): string
  diagnostics(): Promise<string>
  getCacheSizeBytes(): Promise<number>;
  clearCache(): Promise<boolean>;
  presentVideoPlayer(url: string, bearerToken: string, title: string): Promise<boolean>;
  presentShareSheet(url: string, bearerToken: string, filename: string): Promise<boolean>;
  saveMediaToPhotos(url: string, bearerToken: string, filename: string, isVideo: boolean): Promise<boolean>;
  pickPhotoOrVideo(): Promise<string>;
  pickDocumentFile(): Promise<string>;
  scanQrCode(): Promise<string>;
  setSystemBarsHidden(hidden: boolean): Promise<boolean>;
  setStatusBarLight(light: boolean): Promise<boolean>;
  haptic(style: string): Promise<boolean>;
  copyText(text: string): Promise<boolean>;
  dismissKeyboard(): Promise<boolean>;
  observeBackground?(callback?: () => void): void;
  isReduceMotionEnabled(): Promise<boolean>;
  mountInlineVideo?(
    view: import("nitro-ui-renderer").ViewRef,
    session: string,
    url: string,
    bearerToken: string,
    title: string,
    options: string,
    event: (json: string) => void,
  ): Promise<boolean>;
  controlInlineVideo?(session: string, command: string): Promise<boolean>;
  unmountInlineVideo?(session: string): Promise<boolean>;
  setPointTap?(view: import("nitro-ui-renderer").ViewRef, tap?: (x: number, y: number) => void): void;
  setEdgeDrag?(
    view: import("nitro-ui-renderer").ViewRef,
    edge: string,
    width: number,
    change?: (phase: string, dx: number, velocityX: number) => void,
  ): void;
  setTimelineInput?(
    view: import("nitro-ui-renderer").ViewRef,
    change?: (phase: string, fraction: number) => void,
  ): void;
  setBackHandler?(view: import("nitro-ui-renderer").ViewRef, onBack?: () => void): void;
  lastTouchPoint?(view: import("nitro-ui-renderer").ViewRef): string;
  setKeyCommandHandler?(view: import("nitro-ui-renderer").ViewRef, onKey?: (key: string) => void): void;
  getScreenBrightness?(): Promise<number>;
  setScreenBrightness?(value: number): Promise<boolean>;
  getMediaVolume?(): Promise<number>;
  setMediaVolume?(value: number): Promise<boolean>;
  observeAccess?(callback?: (json: string) => void): void;
}

declare function require(name: string): { SuzakuNative: new () => NativeModule };
let instance: NativeModule | null | undefined;
function native(): NativeModule | null {
  if (instance === undefined) {
    try { instance = new (require("app-suzakunative").SuzakuNative)(); }
    catch { instance = null; }
  }
  return instance;
}

/** Test seam: replaces (or, with `undefined`, resets) the native module. */
export function setNativeModuleForTests(module: unknown) {
  instance = module === undefined ? undefined : (module as NativeModule | null);
  resetInlineBridgeStateForTests();
}
/** True when the Nitro module loaded, so a `false` from a write means native storage failed. */
export const nativeAvailable = () => native() !== null;
/** True when the native module can run catalog (SQLite) transactions. */
export const catalogAvailable = () => typeof native()?.catalog === "function";

async function optional<T>(fallback: T, action: (module: NativeModule) => Promise<T>): Promise<T> {
  const module = native();
  if (!module) return fallback;
  try { return await action(module); } catch { return fallback; }
}

export const getSecret = (key: string) => optional("", n => n.getSecret(key));
export const setSecret = (key: string, value: string) => optional(false, n => n.setSecret(key, value));
let nativeLanguage = "";
/**
 * Hands the app language to native menus, dialogs and notifications (`L10n` in SuzakuNative), which
 * keep it for later launches and the Share extension. The reserved key never reaches the Keychain.
 */
export function setNativeLanguage(locale: string): void {
  if (nativeLanguage === locale) return;
  nativeLanguage = locale;
  void setSecret("suzaku.ui.language", locale);
}
export const deleteSecret = (key: string) => optional(false, n => n.deleteSecret(key));
export const writeCacheFile = (path: string, data: string) => optional(false, n => n.writeCacheFile(path, data));
export const readCacheFile = (path: string) => optional("", n => n.readCacheFile(path));
export const readCacheBytes = (path: string) => optional(null, n => n.readCacheBytes(path));
export const writeCacheBytes = (path: string, data: ArrayBuffer) => optional(false, n => n.writeCacheBytes(path, () => data));
export const hasCacheFile = (path: string) => optional(false, n => n.hasCacheFile(path));
export const deleteCacheFile = (path: string) => optional(false, n => n.deleteCacheFile(path));
export const downloadToCache = (url: string, token: string, path: string) => optional(-1, n => n.downloadToCache(url, token, path));
export const getCacheFileUri = (path: string) => optional("", n => n.getCacheFileUri(path));
export const clockTime = (ms:number) => native()?.clockTime?.(ms) ??
  new Date(ms).toLocaleTimeString(undefined,{hour:"numeric",minute:"2-digit"});
export const diagnostics = () => optional("", n => n.diagnostics());
export const getCacheSizeBytes = () => optional(0, n => n.getCacheSizeBytes());
export const clearCache = () => optional(false, n => n.clearCache());
export const presentVideoPlayer = (url: string, token: string, title: string) => optional(false, n => n.presentVideoPlayer(url, token, title));
export const presentShareSheet = (url: string, token: string, name: string) => optional(false, n => n.presentShareSheet(url, token, name));
export const saveMediaToPhotos = (url: string, token: string, name: string, video: boolean) =>
  optional(false, n => n.saveMediaToPhotos(url, token, name, video));

export function parsePickedFile(raw: string): PickedFile | null {
  try {
    const file = JSON.parse(raw);
    if (typeof file?.filename !== "string" || !file.filename || typeof file.mimeType !== "string" ||
        !Number.isSafeInteger(file.sizeBytes) || file.sizeBytes < 0 || typeof file.base64Data !== "string") return null;
    if (file.transferPath!==undefined && !validTransfer(file.transferPath)) return null;
    return { filename: file.filename, mimeType: file.mimeType, sizeBytes: file.sizeBytes, base64Data: file.base64Data,
      ...(file.transferPath?{transferPath:file.transferPath}:{}) };
  } catch { return null; }
}
/**
 * Opens a native picker. `null` means "nothing picked": the user cancelled (`""`) or there is
 * no native module (Node, JS-only builds). Native failures (8 GiB limit, permission denied,
 * not a photo or video) are NOT cancels, so they propagate for the UI to show.
 */
async function pick(action: (module: NativeModule) => Promise<string>): Promise<PickedFile | null> {
  const module = native();
  if (!module) return null;
  const raw = await action(module);
  if (raw === "") return null;
  const file = parsePickedFile(raw);
  if (!file) throw localizedError("error.read_selected_file");
  return file;
}
export const demoVideo = (index: number) => optional("", n => n.demoVideo(index));
export const readSharedFile = (name: string) => pick(n => n.readSharedFile(name));
export const removeSharedFile = (name: string) => optional(false, n => n.removeSharedFile(name));
export async function reviewInbox(destination:string):Promise<string[]> {
  const names:unknown=JSON.parse(await optional("[]",n=>n.reviewInbox(destination)));
  return Array.isArray(names)?names.filter((n): n is string=>typeof n==="string"):[];
}
export async function sharedFiles(): Promise<string[]> {
  const names: unknown = JSON.parse(await optional("[]", n => n.sharedFiles()));
  return Array.isArray(names) ? names.filter((name): name is string => typeof name === "string") : [];
}
export const pickPhotoOrVideo = () => pick(n => n.pickPhotoOrVideo());
export const pickDocumentFile = () => pick(n => n.pickDocumentFile());
/**
 * Opens the native camera QR code scanner. Returns `null` when the user cancels (`""`) or when
 * no native module is present (Node / JS-only builds). Native failures (camera permission denied,
 * no camera available) reject so the UI can show the message.
 */
export async function scanQrCode(): Promise<string | null> {
  const module = native();
  if (!module) return null;
  if (typeof module.scanQrCode !== "function") {
    throw localizedError("error.update_for_qr_scanner");
  }
  const raw = (await module.scanQrCode()).trim();
  return raw === "" ? null : raw;
}
export const setSystemBarsHidden = (hidden: boolean) => optional(false, n => n.setSystemBarsHidden(hidden));
export const setStatusBarLight = (light: boolean) => optional(false, n => n.setStatusBarLight(light));
export async function getScreenBrightness(): Promise<number | null> {
  const module = native();
  if (!module || typeof module.getScreenBrightness !== "function") return null;
  try {
    const val = await module.getScreenBrightness();
    return typeof val === "number" && Number.isFinite(val) && val >= 0 && val <= 1 ? val : null;
  } catch {
    return null;
  }
}
export async function setScreenBrightness(value: number): Promise<boolean> {
  const module = native();
  if (!module || typeof module.setScreenBrightness !== "function" || !Number.isFinite(value)) return false;
  try {
    return Boolean(await module.setScreenBrightness(Math.max(0, Math.min(1, value))));
  } catch {
    return false;
  }
}
export async function restoreScreenBrightness(): Promise<boolean> {
  const module = native();
  if (!module || typeof module.setScreenBrightness !== "function") return false;
  try {
    return Boolean(await module.setScreenBrightness(-1));
  } catch {
    return false;
  }
}
export async function getMediaVolume(): Promise<number | null> {
  const module = native();
  if (!module || typeof module.getMediaVolume !== "function") return null;
  try {
    const val = await module.getMediaVolume();
    return typeof val === "number" && Number.isFinite(val) && val >= 0 && val <= 1 ? val : null;
  } catch {
    return null;
  }
}
export async function setMediaVolume(value: number): Promise<boolean> {
  const module = native();
  if (!module || typeof module.setMediaVolume !== "function" || !Number.isFinite(value)) return false;
  try {
    return Boolean(await module.setMediaVolume(Math.max(0, Math.min(1, value))));
  } catch {
    return false;
  }
}
export type HapticStyle = "selection" | "light" | "medium" | "success" | "warning" | "error";
export const triggerHaptic = (style: HapticStyle = "light") => optional(false, n => n.haptic(style));
export const copyText = (text: string) => optional(false, n => n.copyText(text));
export const dismissKeyboard = () => optional(false, n => n.dismissKeyboard());
export const isReduceMotionEnabled = () => optional(false, n => n.isReduceMotionEnabled());

export function configureInput(view: import("nitro-ui-renderer").TextInputRef | null, placeholder = "", secure = false, address = false, onReturn?: () => void) {
  if (view) native()?.configureInput(view, placeholder, secure, address, onReturn);
}

export function setModal(view: import("nitro-ui-renderer").ViewRef | null, modal: boolean) {
  if (view) native()?.setModal?.(view, modal);
}

export function configureButton(view: import("nitro-ui-renderer").ViewRef | null, label: string, selected = false, disabled = false) {
  if (view) native()?.configureButton(view, label, selected, disabled);
}

export function setPinchHandler(view: import("nitro-ui-renderer").ViewRef, handler?: (scale: number, ended: boolean, x: number, y: number) => void) {
  native()?.setPinchHandler(view, handler);
}

export function observeTextScale(onChange?: (scale: number) => void) {
  native()?.observeTextScale(onChange);
}

export async function catalog(server: string, statements: import("./catalog.ts").Statement[], rebuild = false): Promise<string[] | null> {
  const module = native();
  if (!module?.catalog) return null;
  const raw = await module.catalog(server, JSON.stringify(statements), rebuild);
  return raw ? JSON.parse(raw) : null;
}

// The native module keeps one background callback, so the chrome and the plugins share it here.
let chromeBackground: (() => void) | undefined;
const backgroundListeners = new Set<() => void>();
function syncBackground() {
  const active = chromeBackground !== undefined || backgroundListeners.size > 0;
  native()?.observeBackground?.(active ? () => { chromeBackground?.(); for (const listener of [...backgroundListeners]) listener(); } : undefined);
}
export const watchBackground = (callback?:()=>void) => { chromeBackground = callback; syncBackground(); };
/** Calls `listener` when the app resigns active (background, app switcher, Control Centre). Returns the unsubscribe. */
export function subscribeBackground(listener: () => void): () => void {
  backgroundListeners.add(listener);
  syncBackground();
  return () => { backgroundListeners.delete(listener); syncBackground(); };
}

export interface NativePlayerEvent { type: "state" | "tick" | "closed"; state: "playing" | "paused" | "buffering" | "ended"; positionMs: number; rate: number; durationMs: number; wall: number }
/** Subscribes to the native video player. One subscriber at a time; pass nothing to stop. */
export function observePlayer(listener?: (event: NativePlayerEvent) => void): void {
  native()?.observePlayer?.(listener ? (text: string) => {
    try {
      const raw = JSON.parse(text) as Partial<NativePlayerEvent>;
      if (raw && (raw.type === "state" || raw.type === "tick" || raw.type === "closed")) listener({
        type: raw.type, state: raw.state ?? "paused", positionMs: Number(raw.positionMs) || 0,
        rate: Number(raw.rate) > 0 ? Number(raw.rate) : 1, durationMs: Number(raw.durationMs) || 0, wall: Number(raw.wall) || Date.now(),
      });
    } catch { /* ignore a malformed event */ }
  } : undefined);
}
/** Draws (or with "" removes) the plugin strip over the native video player. */
export const setPlayerHud = (model: string, action?: (id: string) => void) => native()?.setPlayerHud?.(model, action);
export const watchMotion = (callback:(enabled:boolean)=>void) => native()?.observeMotion(callback);
export const mediaActions = (view:import("nitro-ui-renderer").ViewRef, handler?:(name:string)=>void, favorite=false) => native()?.configureMedia(view,favorite,handler);
export const previewThumbnail = (view:Host,path:string) => native()?.previewThumbnail(view,path);
export const previewLoop = (view:import("nitro-ui-renderer").ViewRef,url="",token="") => native()?.setLoop(view,url,token);
type Host = import("nitro-ui-renderer").ViewRef;
export const configurePaste=(view:Host,handler?:(link:string)=>void)=>native()?.configurePaste(view,handler);
export function setSymbol(view: Host, name: string, points: number, color: import("../theme.ts").RGBA) {
  native()?.setSymbol(view, name, points, color.r, color.g, color.b, color.a);
}

export const supportsMenus=()=>native()?.supportsMenus?.() ?? false;
/** System symbols (iOS SF Symbols) draw the icons; false on Android, which keeps the vector set. */
export const supportsSymbols=()=>{const module=native();return module?.supportsSymbols?module.supportsSymbols():supportsMenus();};
export function getDeviceIdentity(): { readonly id?: string; readonly name?: string; readonly resolved?: boolean } | null {
  const raw = native()?.deviceIdentity?.();
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as { id?: unknown; name?: unknown; resolved?: unknown } | null;
    if (!parsed || typeof parsed !== "object") return null;
    const id = typeof parsed.id === "string" ? parsed.id : undefined;
    const name = typeof parsed.name === "string" ? parsed.name : undefined;
    const resolved = typeof parsed.resolved === "boolean" ? parsed.resolved : undefined;
    return id || name ? { id, name, ...(resolved !== undefined ? { resolved } : {}) } : null;
  } catch {
    return null;
  }
}

export function validTransfer(path:unknown):path is string {
  return typeof path==="string" && /^uploads\/[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}\.transfer$/i.test(path);
}
type ProgressListener=(value:number,path:string)=>void;
const listeners=new Set<ProgressListener>();
let uploading={value:-1,path:""};
function notifyProgress(value:number,path:string){
  uploading={value,path};
  for(const fn of listeners)fn(value,path);
}
export function transferProgress(fn:ProgressListener){
  listeners.add(fn);
  fn(uploading.value,uploading.path);
  return ()=>{listeners.delete(fn);};
}
export const transferThumbnail=(view:Host,path:string,percent:number)=>native()?.transferThumbnail(view,path,percent);
export const waitingForWifi=()=>native()?.waitingForWifi?.() ?? false;
export const rollbackTransfer=(path:string)=>validTransfer(path) && optional(false,n=>n.rollbackTransfer(path));
export const recoverTransfers=(paths:string[])=>optional(false,n=>n.recoverTransfers(JSON.stringify(paths)));
export const wifiOnly=(enabled:boolean)=>native()?.setWifiOnly(enabled);
export async function uploadFile(url:string, token:string, path:string){
  const module=native();
  if(!module || !validTransfer(path))throw new Error("Upload unavailable");
  try{return JSON.parse(await module.uploadFile(url,token,path,n=>notifyProgress(n,path)));}
  finally{notifyProgress(-1,"");}
}
export async function scanDesktops():Promise<{name:string;url:string}[]> {
  const reply=await optional("[]",n=>n.scanDesktops());
  if(reply==="denied") throw localizedError("error.allow_local_network");
  const data:unknown=JSON.parse(reply);
  return Array.isArray(data)?data.filter(x=>typeof x?.name==="string"&&typeof x?.url==="string"&&/^http:\/\/(?:[a-z0-9-]+\.local|\d{1,3}(?:\.\d{1,3}){3}|\[[0-9a-f:]+\]):\d+$/i.test(x.url)):[];
}

/** Native choice sheet. Only explicit button presses can return an action name. */
export async function choose(title:string, choices:readonly string[], destructive="", message="", cancel=tr("common.cancel")) {
  const answer = await native()?.choose(JSON.stringify({title,choices,destructive,message,cancel})).catch(()=>"");
  return answer && choices.includes(answer) ? answer : "";
}


export function configureMenu(view:Host, options:string, action?:(label:string)=>void) {
  native()?.configureMenu(view,options,action);
}

// ---------------------------------------------------------------------------
// Inline video player & platform gesture / accessibility bridge
// ---------------------------------------------------------------------------

const VALID_VIDEO_EVENT_TYPES = new Set<InlineVideoEventType>([
  "ready",
  "firstFrame",
  "state",
  "progress",
  "seeked",
  "presentation",
  "error",
  "closed",
]);

const VALID_VIDEO_STATES = new Set<InlineVideoPlaybackState>([
  "loading",
  "playing",
  "paused",
  "buffering",
  "ended",
  "failed",
]);

const VALID_VIDEO_PRESENTATIONS = new Set<InlineVideoPresentation>([
  "inline",
  "fullscreen",
  "pip",
]);

const VALID_GESTURE_PHASES = new Set<GesturePhase>([
  "begin",
  "change",
  "end",
  "cancel",
]);

function isGesturePhase(value: unknown): value is GesturePhase {
  return typeof value === "string" && VALID_GESTURE_PHASES.has(value as GesturePhase);
}

/** True when the loaded native binary exposes the inline video player methods. */
export function inlineVideoAvailable(): boolean {
  const module = native();
  return (
    module !== null &&
    typeof module.mountInlineVideo === "function" &&
    typeof module.controlInlineVideo === "function" &&
    typeof module.unmountInlineVideo === "function"
  );
}

/** Validates and normalizes `InlineVideoOptions` v1. Returns `null` for out-of-range inputs. */
export function normalizeInlineVideoOptions(
  options?: Partial<InlineVideoOptions>,
): InlineVideoOptions | null {
  const startMs = options?.startMs ?? 0;
  const autoplay = options?.autoplay ?? true;
  const muted = options?.muted ?? false;
  const loop = options?.loop ?? false;
  const rate = options?.rate ?? 1;
  if (
    typeof startMs !== "number" ||
    !Number.isFinite(startMs) ||
    startMs < 0 ||
    typeof autoplay !== "boolean" ||
    typeof muted !== "boolean" ||
    typeof loop !== "boolean" ||
    typeof rate !== "number" ||
    !Number.isFinite(rate) ||
    rate < 0.25 ||
    rate > 2.0
  ) {
    return null;
  }
  return { startMs: Math.round(startMs), autoplay, muted, loop, rate };
}

/** Validates an `InlineVideoCommand` before serialization across the native bridge. */
export function validateInlineVideoCommand(command: InlineVideoCommand): InlineVideoCommand | null {
  if (!command || typeof command !== "object") return null;
  switch (command.op) {
    case "play":
    case "pause":
      return { op: command.op };
    case "seek":
      if (
        typeof command.ms !== "number" ||
        !Number.isFinite(command.ms) ||
        command.ms < 0 ||
        typeof command.exact !== "boolean" ||
        typeof command.requestId !== "number" ||
        !Number.isSafeInteger(command.requestId)
      ) {
        return null;
      }
      return { op: "seek", ms: Math.round(command.ms), exact: command.exact, requestId: command.requestId };
    case "rate":
      if (
        typeof command.value !== "number" ||
        !Number.isFinite(command.value) ||
        command.value < 0.25 ||
        command.value > 2.0
      ) {
        return null;
      }
      return { op: "rate", value: command.value };
    case "volume":
      if (
        typeof command.value !== "number" ||
        !Number.isFinite(command.value) ||
        command.value < 0 ||
        command.value > 1
      ) {
        return null;
      }
      return { op: "volume", value: command.value };
    case "mute":
    case "loop":
    case "pip":
    case "fullscreen":
    case "progress":
      if (typeof command.value !== "boolean") return null;
      return { op: command.op, value: command.value };
    case "abLoop": {
      if (command.startMs === null && command.endMs === null) {
        return { op: "abLoop", startMs: null, endMs: null };
      }
      if (
        typeof command.startMs !== "number" ||
        !Number.isFinite(command.startMs) ||
        command.startMs < 0 ||
        typeof command.endMs !== "number" ||
        !Number.isFinite(command.endMs) ||
        command.endMs <= command.startMs
      ) {
        return null;
      }
      const startMs = Math.round(command.startMs);
      const endMs = Math.round(command.endMs);
      if (endMs <= startMs) return null;
      return { op: "abLoop", startMs, endMs };
    }
    default:
      return null;
  }
}

/** Parses and validates a raw JSON v1 event emitted by the native inline video player. */
export function parseInlineVideoEvent(raw: string): InlineVideoEvent | null {
  try {
    const data = JSON.parse(raw) as Record<string, unknown>;
    if (!data || typeof data !== "object") return null;
    if (data.v !== 1) return null;
    if (typeof data.session !== "string" || data.session.length === 0) return null;
    if (typeof data.seq !== "number" || !Number.isSafeInteger(data.seq) || data.seq < 1) return null;
    if (typeof data.type !== "string" || !VALID_VIDEO_EVENT_TYPES.has(data.type as InlineVideoEventType)) return null;
    if (typeof data.state !== "string" || !VALID_VIDEO_STATES.has(data.state as InlineVideoPlaybackState)) return null;
    if (typeof data.positionMs !== "number" || !Number.isFinite(data.positionMs) || data.positionMs < 0) return null;
    if (typeof data.durationMs !== "number" || !Number.isFinite(data.durationMs) || data.durationMs < 0) return null;
    if (typeof data.bufferedToMs !== "number" || !Number.isFinite(data.bufferedToMs) || data.bufferedToMs < 0) return null;
    if (typeof data.seekable !== "boolean") return null;
    if (typeof data.rate !== "number" || !Number.isFinite(data.rate) || data.rate <= 0) return null;
    if (typeof data.muted !== "boolean" || typeof data.loop !== "boolean") return null;
    if (typeof data.wall !== "number" || !Number.isFinite(data.wall) || data.wall < 0) return null;
    if (typeof data.canPip !== "boolean") return null;
    if (
      typeof data.presentation !== "string" ||
      !VALID_VIDEO_PRESENTATIONS.has(data.presentation as InlineVideoPresentation)
    ) {
      return null;
    }
    if (data.requestId !== undefined && (typeof data.requestId !== "number" || !Number.isSafeInteger(data.requestId))) {
      return null;
    }
    if (data.code !== undefined && typeof data.code !== "string") return null;
    return {
      v: 1,
      session: data.session,
      seq: data.seq,
      type: data.type as InlineVideoEventType,
      state: data.state as InlineVideoPlaybackState,
      positionMs: data.positionMs,
      durationMs: data.durationMs,
      bufferedToMs: data.bufferedToMs,
      seekable: data.seekable,
      rate: data.rate,
      muted: data.muted,
      loop: data.loop,
      wall: data.wall,
      canPip: data.canPip,
      presentation: data.presentation as InlineVideoPresentation,
      ...(data.requestId !== undefined ? { requestId: data.requestId } : {}),
      ...(data.code !== undefined ? { code: data.code } : {}),
    };
  } catch {
    return null;
  }
}

/** Parses and validates a raw JSON snapshot emitted by `observeAccess`. */
export function parseAccessibilitySnapshot(raw: string): AccessibilitySnapshot | null {
  try {
    const data = JSON.parse(raw) as Record<string, unknown>;
    if (
      !data ||
      typeof data !== "object" ||
      typeof data.screenReader !== "boolean" ||
      typeof data.reduceTransparency !== "boolean" ||
      typeof data.reduceMotion !== "boolean"
    ) {
      return null;
    }
    return {
      screenReader: data.screenReader,
      reduceTransparency: data.reduceTransparency,
      reduceMotion: data.reduceMotion,
    };
  } catch {
    return null;
  }
}

let activeInlineSessionId: string | null = null;
const accessListeners = new Set<(snapshot: AccessibilitySnapshot) => void>();
let lastAccessSnapshot: AccessibilitySnapshot | null = null;
let accessBoundNative: NativeModule | null = null;

function resetInlineBridgeStateForTests() {
  activeInlineSessionId = null;
  accessListeners.clear();
  lastAccessSnapshot = null;
  accessBoundNative = null;
}

/**
 * Mounts the native inline video player into `view` for `session`.
 * Returns `false` gracefully when the native binary does not support inline video.
 * Drops malformed, wrong-session, non-increasing-seq, and post-closed events.
 */
export async function mountInlineVideo(
  view: Host | null,
  session: string,
  url: string,
  bearerToken: string,
  title: string,
  options: Partial<InlineVideoOptions>,
  onEvent: (event: InlineVideoEvent) => void,
): Promise<boolean> {
  const module = native();
  if (!module || typeof module.mountInlineVideo !== "function") return false;
  if (!view) throw new Error("Missing host view for inline video.");
  if (!session || !url) return false;
  const normalized = normalizeInlineVideoOptions(options);
  if (!normalized) return false;

  activeInlineSessionId = session;
  let lastSeq = 0;
  let closed = false;

  const forward = (raw: string) => {
    if (closed) return;
    const parsed = parseInlineVideoEvent(raw);
    if (!parsed) return;
    if (parsed.session !== session) return;
    if (parsed.seq <= lastSeq) return;
    if (activeInlineSessionId !== session && parsed.type !== "closed") return;
    lastSeq = parsed.seq;
    if (parsed.type === "closed") {
      closed = true;
      if (activeInlineSessionId === session) activeInlineSessionId = null;
    }
    onEvent(parsed);
  };

  const mounted = await module.mountInlineVideo(
    view,
    session,
    url,
    bearerToken,
    title,
    JSON.stringify(normalized),
    forward,
  );
  if (!mounted && activeInlineSessionId === session) {
    activeInlineSessionId = null;
  }
  return Boolean(mounted);
}

/** Sends a validated typed command to the active inline video `session`. */
export async function controlInlineVideo(
  session: string,
  command: InlineVideoCommand,
): Promise<boolean> {
  const module = native();
  if (!module || typeof module.controlInlineVideo !== "function") return false;
  if (!session) return false;
  const validated = validateInlineVideoCommand(command);
  if (!validated) return false;
  try {
    return Boolean(await module.controlInlineVideo(session, JSON.stringify(validated)));
  } catch {
    return false;
  }
}

/** Unmounts the inline video player for `session`. Safe to call repeatedly. */
export async function unmountInlineVideo(session: string): Promise<boolean> {
  const module = native();
  if (!module || typeof module.unmountInlineVideo !== "function") return false;
  if (!session) return false;
  if (activeInlineSessionId === session) activeInlineSessionId = null;
  try {
    return Boolean(await module.unmountInlineVideo(session));
  } catch {
    return false;
  }
}

/**
 * Registers a single-pointer tap listener on `view` reporting unscaled logical `(x, y)`
 * coordinates. Returns an unsubscribe function.
 */
export function setPointTap(
  view: Host | null,
  tap?: (x: number, y: number) => void,
): () => void {
  const module = native();
  if (!view || !module || typeof module.setPointTap !== "function") return () => {};
  if (!tap) {
    module.setPointTap(view, undefined);
    return () => {};
  }
  let active = true;
  module.setPointTap(view, (x: number, y: number) => {
    if (!active || !Number.isFinite(x) || !Number.isFinite(y)) return;
    tap(x, y);
  });
  return () => {
    if (!active) return;
    active = false;
    native()?.setPointTap?.(view, undefined);
  };
}

/**
 * Registers a leading/trailing edge drag recognizer on `view` (`width` in logical units).
 * Returns an unsubscribe function.
 */
export function setEdgeDrag(
  view: Host | null,
  edge: "left" | "right",
  width: number,
  change?: (phase: GesturePhase, dx: number, velocityX: number) => void,
): () => void {
  const module = native();
  if (!view || !module || typeof module.setEdgeDrag !== "function") return () => {};
  if ((edge !== "left" && edge !== "right") || !Number.isFinite(width) || width <= 0) {
    return () => {};
  }
  if (!change) {
    module.setEdgeDrag(view, edge, width, undefined);
    return () => {};
  }
  let active = true;
  module.setEdgeDrag(view, edge, width, (phase: string, dx: number, velocityX: number) => {
    if (!active || !isGesturePhase(phase) || !Number.isFinite(dx) || !Number.isFinite(velocityX)) return;
    change(phase, dx, velocityX);
  });
  return () => {
    if (!active) return;
    active = false;
    native()?.setEdgeDrag?.(view, edge, width, undefined);
  };
}

/**
 * Registers a timeline scrub touch + accessibility surface on `view`, reporting clamped `0..1`
 * fractions. Returns an unsubscribe function.
 */
export function setTimelineInput(
  view: Host | null,
  change?: (phase: GesturePhase, fraction: number) => void,
): () => void {
  const module = native();
  if (!view || !module || typeof module.setTimelineInput !== "function") return () => {};
  if (!change) {
    module.setTimelineInput(view, undefined);
    return () => {};
  }
  let active = true;
  module.setTimelineInput(view, (phase: string, fraction: number) => {
    if (!active || !isGesturePhase(phase) || !Number.isFinite(fraction)) return;
    change(phase, Math.min(1, Math.max(0, fraction)));
  });
  return () => {
    if (!active) return;
    active = false;
    native()?.setTimelineInput?.(view, undefined);
  };
}

/**
 * Registers a focused Back / Escape handler scoped to `view`. Returns an unsubscribe function.
 */
export function setBackHandler(view: Host | null, onBack?: () => void): () => void {
  const module = native();
  if (!view || !module || typeof module.setBackHandler !== "function") return () => {};
  if (!onBack) {
    module.setBackHandler(view, undefined);
    return () => {};
  }
  let active = true;
  module.setBackHandler(view, () => {
    if (!active) return;
    onBack();
  });
  return () => {
    if (!active) return;
    active = false;
    native()?.setBackHandler?.(view, undefined);
  };
}

/**
 * Synchronously reads the most recent single-pointer touch-down point on `view` in logical
 * coordinates, or `null` when unavailable (e.g. Node tests or older native binaries).
 */
export function lastTouchPoint(view: Host | null): { readonly x: number; readonly y: number } | null {
  const module = native();
  if (!view || !module || typeof module.lastTouchPoint !== "function") return null;
  try {
    const raw = module.lastTouchPoint(view);
    if (typeof raw !== "string" || !raw) return null;
    const comma = raw.indexOf(",");
    if (comma <= 0) return null;
    const x = Number(raw.slice(0, comma));
    const y = Number(raw.slice(comma + 1));
    return Number.isFinite(x) && Number.isFinite(y) ? { x, y } : null;
  } catch {
    return null;
  }
}

/**
 * Registers a focused hardware keyboard command handler scoped to `view` (e.g. `,` and `.` for
 * video frame stepping on iPad/Android keyboards). Safe no-op when absent on older binaries.
 */
export function setKeyCommandHandler(view: Host | null, onKey?: (key: string) => void): () => void {
  const module = native();
  if (!view || !module || typeof module.setKeyCommandHandler !== "function") return () => {};
  if (!onKey) {
    module.setKeyCommandHandler(view, undefined);
    return () => {};
  }
  let active = true;
  module.setKeyCommandHandler(view, (key: string) => {
    if (!active || typeof key !== "string" || !key) return;
    onKey(key);
  });
  return () => {
    if (!active) return;
    active = false;
    native()?.setKeyCommandHandler?.(view, undefined);
  };
}

function syncAccessObserver() {
  const module = native();
  if (accessListeners.size === 0) {
    if (accessBoundNative && typeof accessBoundNative.observeAccess === "function") {
      accessBoundNative.observeAccess(undefined);
    }
    accessBoundNative = null;
    return;
  }
  if (!module || typeof module.observeAccess !== "function") return;
  if (accessBoundNative === module) return;
  accessBoundNative = module;
  module.observeAccess((raw: string) => {
    const parsed = parseAccessibilitySnapshot(raw);
    if (!parsed) return;
    lastAccessSnapshot = parsed;
    for (const listener of [...accessListeners]) listener(parsed);
  });
}

/**
 * Observes platform accessibility flags (`screenReader`, `reduceTransparency`, `reduceMotion`).
 * Supports multiple concurrent JS subscribers over the single native channel and returns an
 * unsubscribe function. Falls back to default false flags when the native method is absent.
 */
export function observeAccess(
  callback?: (snapshot: AccessibilitySnapshot) => void,
): () => void {
  if (!callback) {
    accessListeners.clear();
    syncAccessObserver();
    return () => {};
  }
  accessListeners.add(callback);
  const module = native();
  if (!module || typeof module.observeAccess !== "function") {
    callback(
      lastAccessSnapshot ?? {
        screenReader: false,
        reduceTransparency: false,
        reduceMotion: false,
      },
    );
  } else if (accessBoundNative === module && lastAccessSnapshot) {
    callback(lastAccessSnapshot);
  } else {
    syncAccessObserver();
  }
  return () => {
    accessListeners.delete(callback);
    syncAccessObserver();
  };
}

// ---- Background camera-roll backup & charging gate ----

export type CameraBackupPermissionStatus = "authorized" | "limited" | "denied" | "not_determined";

export interface CameraBackupAlbum {
  readonly id: string;
  readonly title: string;
  readonly count: number;
}

export interface CameraBackupAsset {
  readonly id: string;
  readonly albumId: string;
  readonly filename: string;
  readonly mimeType: string;
  readonly sizeBytes: number;
  readonly modifiedAtMs: number;
  readonly isVideo: boolean;
}

export interface StagedCameraAsset {
  readonly filename: string;
  readonly mimeType: string;
  readonly sizeBytes: number;
  readonly transferPath: string;
  readonly blake3: string;
  readonly base64Data: "";
}

export interface NativeCameraBackupConfig {
  readonly enabled: boolean;
  readonly albumIds: readonly string[];
  readonly wifiOnly: boolean;
  readonly chargingOnly: boolean;
  readonly serverUrl: string;
  readonly folderId: string | null;
  readonly tags: readonly string[];
}

export const waitingForCharging = (): boolean => {
  try {
    return native()?.waitingForCharging?.() ?? false;
  } catch {
    return false;
  }
};

export const setChargingOnly = (enabled: boolean): void => {
  try {
    native()?.setChargingOnly?.(enabled);
  } catch {
    // Ignore when native module is absent.
  }
};

export async function cameraBackupPermission(request: boolean): Promise<CameraBackupPermissionStatus> {
  const raw = await optional("not_determined", (n) =>
    typeof n.cameraBackupPermission === "function" ? n.cameraBackupPermission(request) : Promise.resolve("not_determined"),
  );
  if (raw === "authorized" || raw === "limited" || raw === "denied" || raw === "not_determined") return raw;
  return "not_determined";
}

export async function cameraBackupAlbums(): Promise<CameraBackupAlbum[]> {
  const raw = await optional("[]", (n) =>
    typeof n.cameraBackupAlbums === "function" ? n.cameraBackupAlbums() : Promise.resolve("[]"),
  );
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.flatMap((entry) => {
      if (!entry || typeof entry !== "object") return [];
      const r = entry as Record<string, unknown>;
      if (typeof r.id !== "string" || !r.id || typeof r.title !== "string") return [];
      const count = typeof r.count === "number" && Number.isFinite(r.count) ? Math.max(0, Math.floor(r.count)) : 0;
      return [{ id: r.id, title: r.title, count }];
    });
  } catch {
    return [];
  }
}

export async function cameraBackupAssets(
  albumIds: readonly string[],
  sinceMs = 0,
  limit = 500,
): Promise<CameraBackupAsset[]> {
  if (!albumIds.length) return [];
  const raw = await optional("[]", (n) =>
    typeof n.cameraBackupAssets === "function"
      ? n.cameraBackupAssets(JSON.stringify(albumIds), sinceMs, limit)
      : Promise.resolve("[]"),
  );
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.flatMap((entry) => {
      if (!entry || typeof entry !== "object") return [];
      const r = entry as Record<string, unknown>;
      if (typeof r.id !== "string" || !r.id || typeof r.filename !== "string" || !r.filename) return [];
      return [{
        id: r.id,
        albumId: typeof r.albumId === "string" ? r.albumId : "",
        filename: r.filename,
        mimeType: typeof r.mimeType === "string" && r.mimeType ? r.mimeType : "application/octet-stream",
        sizeBytes: typeof r.sizeBytes === "number" && Number.isFinite(r.sizeBytes) ? Math.max(0, r.sizeBytes) : 0,
        modifiedAtMs: typeof r.modifiedAtMs === "number" && Number.isFinite(r.modifiedAtMs) ? r.modifiedAtMs : 0,
        isVideo: Boolean(r.isVideo),
      }];
    });
  } catch {
    return [];
  }
}

export async function hashCameraAsset(assetId: string): Promise<string | null> {
  const raw = await optional("", (n) =>
    typeof n.hashCameraAsset === "function" ? n.hashCameraAsset(assetId) : Promise.resolve(""),
  );
  const trimmed = raw.trim().toLowerCase();
  return /^[0-9a-f]{64}$/.test(trimmed) ? trimmed : null;
}

export async function stageCameraAsset(assetId: string): Promise<StagedCameraAsset | null> {
  const raw = await optional("", (n) =>
    typeof n.stageCameraAsset === "function" ? n.stageCameraAsset(assetId) : Promise.resolve(""),
  );
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    if (
      typeof parsed.filename !== "string" ||
      !parsed.filename ||
      typeof parsed.mimeType !== "string" ||
      typeof parsed.sizeBytes !== "number" ||
      !Number.isSafeInteger(parsed.sizeBytes) ||
      parsed.sizeBytes <= 0 ||
      typeof parsed.transferPath !== "string" ||
      !validTransfer(parsed.transferPath)
    ) {
      return null;
    }
    const blake3 = typeof parsed.blake3 === "string" ? parsed.blake3.trim().toLowerCase() : "";
    return {
      filename: parsed.filename,
      mimeType: parsed.mimeType,
      sizeBytes: parsed.sizeBytes,
      transferPath: parsed.transferPath,
      blake3: /^[0-9a-f]{64}$/.test(blake3) ? blake3 : "",
      base64Data: "",
    };
  } catch {
    return null;
  }
}

export async function configureCameraBackup(config: NativeCameraBackupConfig): Promise<boolean> {
  return optional(false, (n) =>
    typeof n.configureCameraBackup === "function"
      ? n.configureCameraBackup(JSON.stringify(config))
      : Promise.resolve(false),
  );
}

export function observeCameraBackup(callback?: (event: { readonly type: string; readonly queued?: number; readonly skipped?: number }) => void): () => void {
  const module = native();
  if (!module || typeof module.observeCameraBackup !== "function") return () => {};
  if (!callback) {
    module.observeCameraBackup(undefined);
    return () => {};
  }
  let active = true;
  module.observeCameraBackup((raw: string) => {
    if (!active) return;
    try {
      const parsed = JSON.parse(raw) as { type?: unknown; queued?: unknown; skipped?: unknown };
      if (typeof parsed.type === "string") {
        callback({
          type: parsed.type,
          ...(typeof parsed.queued === "number" ? { queued: parsed.queued } : {}),
          ...(typeof parsed.skipped === "number" ? { skipped: parsed.skipped } : {}),
        });
      }
    } catch {
      // Ignore malformed native event.
    }
  });
  return () => {
    if (!active) return;
    active = false;
    native()?.observeCameraBackup?.(undefined);
  };
}
