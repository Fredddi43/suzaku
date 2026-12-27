import { Android, iOS, type HybridObject } from 'nitro-core'
import type { View } from "nitro-ui-renderer/hybrids"

export * from '#nitro/SuzakuNative'

/**
 * Native services for the Suzaku companion app: secure storage, the on-disk offline cache,
 * media playback/share/save, and the phone import pickers.
 *
 * Storage and media work is asynchronous. View configuration and UI presentations run on
 * the main thread. Errors reject the promise with a readable message.
 *
 * Cache paths (`relPath`) are relative paths inside the app's cache directory
 * (`Library/Caches/SuzakuCache/` on iOS, `cacheDir/SuzakuCache/` on Android). Empty, absolute
 * and `..` paths are rejected. A local `file://` URL passed to the media methods must be a
 * `getCacheFileUri` result (a file inside that cache directory).
 */
@iOS({ language: 'swift', implementation: { className: 'HybridSuzakuNative' } })
@Android({ language: 'kotlin', implementation: { className: 'HybridSuzakuNative' } })
export declare class SuzakuNative extends HybridObject {
  public constructor()

  // ---- Secure storage (iOS Keychain, Android Keystore-encrypted preferences) ----

  /** Returns the stored value, or `""` when the key is not set. */
  getSecret(key: string): Promise<string>
  /** Stores (or replaces) the value. Resolves `true` on success. */
  setSecret(key: string, value: string): Promise<boolean>
  /** Removes the value. Resolves `true` also when the key was not set. */
  deleteSecret(key: string): Promise<boolean>

  // ---- Offline cache (thumbnails and pinned originals) ----

  /** Writes base64-encoded bytes to the cache, creating parent folders. */
  writeCacheFile(relPath: string, base64Data: string): Promise<boolean>
  /** Returns the file as base64, or `""` when it is not cached. Use for small files only. */
  readCacheFile(relPath: string): Promise<string>
  /** Keep encoded images binary across the bridge. An empty buffer means a cache miss. */
  readCacheBytes(relPath: string): Promise<ArrayBuffer>
  // Read synchronously before dispatching IO. A callback also avoids exporting
  // the renderer's ArrayBuffer C++ type twice in the Swift bridge.
  writeCacheBytes(relPath: string, source: () => ArrayBuffer): Promise<boolean>
  hasCacheFile(relPath: string): Promise<boolean>
  /** Resolves `true` also when the file did not exist. */
  deleteCacheFile(relPath: string): Promise<boolean>
  /**
   * Streams `url` straight to the cache file natively (never through JavaScript). Sends
   * `Authorization: Bearer <bearerToken>` when the token is not empty. Resolves the number of
   * bytes written; rejects on a non-2xx status or network error and leaves no partial file.
   */
  downloadToCache(url: string, bearerToken: string, relPath: string): Promise<number>
  /** Returns the `file://` URI of a cached file, or `""` when it is not cached. */
  getCacheFileUri(relPath: string): Promise<string>
  /** A timestamp in milliseconds formatted with the system clock preference. */
  clockTime(milliseconds: number): string
  /** Launch timing and current memory footprint. */
  diagnostics(): Promise<string>
  /** Total bytes used by the cache directory. */
  getCacheSizeBytes(): Promise<number>
  /** Deletes everything in the cache directory. */
  clearCache(): Promise<boolean>

  // ---- Media: player, share sheet, save to Photos ----

  /**
   * Presents the native full-screen player (iOS AVPlayerViewController with AirPlay and
   * Picture in Picture; Android full-screen Media3 player with a playback speed menu). `url` may be remote (streamed with the
   * bearer header, HTTP Range supported) or a `file://` URI from the cache. `title` is shown in
   * the player; when it ends in a video file extension (`clip.mp4`), that extension also tells
   * iOS the container of an extensionless cached file. Resolves `true` once presented.
   */
  presentVideoPlayer(url: string, bearerToken: string, title: string): Promise<boolean>
  /**
   * Presents the system share sheet for one file. A remote `url` is downloaded first (with the
   * bearer header) into a temporary file named `filename`; a `file://` URI is shared directly.
   * iOS resolves `true` when the user completed a share action, `false` when they dismissed
   * it. Android cannot tell and resolves `true` once the chooser is shown.
   */
  presentShareSheet(url: string, bearerToken: string, filename: string): Promise<boolean>
  /**
   * Downloads (if remote) and saves the photo or video to the device photo library. Asks for
   * add-only Photos permission. Rejects when permission is denied.
   */
  saveMediaToPhotos(
    url: string,
    bearerToken: string,
    filename: string,
    isVideo: boolean
  ): Promise<boolean>

  // ---- Phone import pickers (upload from the phone to the desktop library) ----

  /**
   * Presents the system photo/video picker (one item). Resolves a JSON string
   * `{"filename","mimeType","sizeBytes","transferPath","base64Data":""}`, or `""` when cancelled.
   * Both platforms stage files up to 8 GiB for native streaming.
   */
  pickPhotoOrVideo(): Promise<string>
  /** Same as `pickPhotoOrVideo`, using the Files document picker (images, videos, PDFs, any item). */
  pickDocumentFile(): Promise<string>

  // ---- QR code pairing scanner ----

  /**
   * Presents the native full-screen camera QR code scanner. Resolves the scanned QR payload
   * string, or `""` when cancelled. Rejects when camera permission is denied or no camera is
   * available on this device.
   */
  scanQrCode(): Promise<string>

  // ---- System UI (fullscreen darkroom viewer) ----

  /** Hides or restores the OS status bar and home indicator / navigation bar. */
  setSystemBarsHidden(hidden: boolean): Promise<boolean>
  /** Forces light status-bar ink over always-dark screens (Viewer) even in Light Mode. */
  setStatusBarLight(light: boolean): Promise<boolean>

  // ---- Interaction, accessibility & clipboard ----

  /** Triggers a tactile haptic (`"selection" | "light" | "medium" | "success" | "warning" | "error"`). */
  haptic(style: string): Promise<boolean>
  /** Copies plain text to the system clipboard. */
  copyText(text: string): Promise<boolean>
  /** Dismisses the active software keyboard across the window. */
  dismissKeyboard(): Promise<boolean>
  /** Returns true when the OS Reduce Motion accessibility preference is enabled. */
  isReduceMotionEnabled(): Promise<boolean>
  catalog(server: string, statements: string, rebuild: boolean): Promise<string>
  /** `onReturn` runs after the Return key hides the keyboard (single-line fields). */
  configureInput(view: View, placeholder: string, secure: boolean, address: boolean, onReturn?: () => void): void
  observeMotion(callback?: (enabled: boolean) => void): void
  /** Calls back when the app resigns active (background, app switcher, Control Centre). */
  observeBackground(callback?: () => void): void
  /**
   * Reports the native video player to plugins. `callback` gets JSON text
   * `{"type":"state"|"tick"|"closed","state":"playing"|"paused"|"buffering"|"ended","positionMs","rate","durationMs","wall"}`
   * (`wall` is epoch milliseconds when the position was read). A `state` event follows every
   * play, pause, buffering, seek, rate change and end; a `tick` arrives about once a second
   * while playing; `closed` arrives once when the player goes away. Pass nothing to stop.
   */
  observePlayer(callback?: (event: string) => void): void
  /**
   * Sets the plugin strip the native player draws over the video: JSON text
   * `{"heat":[0..1,…],"status":"…","chips":[{"id","label","on"}]}`. `heat` is a heatmap with a live
   * position marker (tapping or dragging it seeks); each chip is a button that calls `action(id)`.
   * The model is kept until replaced or cleared with `""`, and shows on the current or the next
   * player (the app clears it when the player closes).
   */
  setPlayerHud(model: string, action?: (id: string) => void): void
  reviewInbox(destination: string): Promise<string>
  choose(options: string): Promise<string>
  configureMenu(view: View, options: string, action?: (name: string) => void): void
  configureMedia(view: View, favorite: boolean, action?: (name: string) => void): void
  transferThumbnail(view: View, path: string, percent: number): void
  previewThumbnail(view: View, relPath: string): void
  setLoop(view: View, url: string, bearerToken: string): void
  scanDesktops(): Promise<string>
  uploadFile(url:string, bearerToken:string, path:string, progress:(sent:number)=>void): Promise<string>
  rollbackTransfer(path: string): Promise<boolean>
  recoverTransfers(paths: string): Promise<boolean>
  waitingForWifi(): boolean
  setWifiOnly(enabled:boolean): void
  configurePaste(view: View, onLink?: (text: string) => void): void
  supportsMenus(): boolean
  /** True when `setSymbol` draws system symbols (iOS SF Symbols). Android keeps the app's own vector icons. */
  supportsSymbols(): boolean
  /** Returns JSON `{"id":"...","name":"..."}` with the persistent install device ID and readable device name. */
  deviceIdentity(): string
  setSymbol(view: View, name: string, points: number, red: number, green: number, blue: number, alpha: number): void
  configureButton(view: View, label: string, selected: boolean, disabled: boolean): void
  /** VoiceOver ignores the view's siblings while it is shown (an overlay sheet over the screen). */
  setModal(view: View, modal: boolean): void
  setPinchHandler(view: View, onPinch?: (scale: number, ended: boolean, x: number, y: number) => void): void
  observeTextScale(onChange?: (scale: number) => void): void
  demoVideo(index: number): Promise<string>
  sharedFiles(): Promise<string>
  readSharedFile(name: string): Promise<string>
  removeSharedFile(name: string): Promise<boolean>

  // ---- Inline video player & platform gesture/accessibility bridge ----

  /**
   * Mounts the inline video player into `view` for `session`. `options` is JSON v1
   * `{"startMs","autoplay","muted","loop","rate"}`. Resolves `true` once the player, observers
   * and host layer/surface are installed. Events are delivered to `event` as JSON v1 strings.
   */
  mountInlineVideo(
    view: View,
    session: string,
    url: string,
    bearerToken: string,
    title: string,
    options: string,
    event: (json: string) => void
  ): Promise<boolean>
  /**
   * Sends a JSON command (`play|pause|seek|rate|volume|mute|loop|pip|fullscreen|progress|abLoop`) to the active
   * inline video `session`. Resolves `false` when the session is stale or command rejected.
   */
  controlInlineVideo(session: string, command: string): Promise<boolean>
  /** Unmounts the inline video player for `session`. Returns `false` if `session` is not active. */
  unmountInlineVideo(session: string): Promise<boolean>
  /**
   * Registers a single-pointer tap callback on `view` reporting unscaled logical top-left
   * coordinates `(x, y)`. Pass nothing to clear.
   */
  setPointTap(view: View, tap?: (x: number, y: number) => void): void
  /**
   * Registers an edge-drag recognizer on `view` (`edge`: `"left"` or `"right"`, band `width` in
   * logical units) reporting `(phase, dx, velocityX)`. Pass nothing to clear.
   */
  setEdgeDrag(
    view: View,
    edge: string,
    width: number,
    change?: (phase: string, dx: number, velocityX: number) => void
  ): void
  /**
   * Registers a timeline touch and accessibility adjustable input on `view`, reporting
   * `(phase, fraction)` with clamped `0..1` fraction. Pass nothing to clear.
   */
  setTimelineInput(view: View, change?: (phase: string, fraction: number) => void): void
  /**
   * Registers a focused Back / Escape handler scoped to `view`. Pass nothing to clear.
   */
  setBackHandler(view: View, onBack?: () => void): void
  /**
   * Returns the most recent single-pointer touch-down point on `view` as `"x,y"` in logical
   * coordinates, or `""` when unavailable. Synchronous, non-consuming read for single-plane gestures.
   */
  lastTouchPoint(view: View): string
  /**
   * Registers a focused hardware keyboard command handler scoped to `view` (delivering key strings
   * such as `","` and `"."` when no text field is editing). Pass nothing to clear.
   */
  setKeyCommandHandler(view: View, onKey?: (key: string) => void): void
  /** Returns current screen brightness (`0..1`), or `-1` if unavailable. */
  getScreenBrightness(): Promise<number>
  /** Sets screen brightness (`0..1`), or restores system/pre-override brightness when `< 0`. */
  setScreenBrightness(value: number): Promise<boolean>
  /** Returns current media output volume (`0..1`), or `-1` if unavailable. */
  getMediaVolume(): Promise<number>
  /** Sets system media volume (`0..1`), falling back to active inline player volume if needed. */
  setMediaVolume(value: number): Promise<boolean>
  /**
   * Observes platform accessibility flags as JSON
   * `{"screenReader":bool,"reduceTransparency":bool,"reduceMotion":bool}`. Pass nothing to stop.
   */
  observeAccess(callback?: (json: string) => void): void

  // ---- Background camera-roll backup & charging gate ----

  /**
   * Checks or requests photo-library read access. Returns
   * `"authorized" | "limited" | "denied" | "not_determined"`.
   */
  cameraBackupPermission(request: boolean): Promise<string>
  /**
   * Enumerates device photo/video albums as JSON array
   * `[{"id","title","count"}]`.
   */
  cameraBackupAlbums(): Promise<string>
  /**
   * Lists candidate camera-roll assets in the selected albums as JSON array
   * `[{"id","albumId","filename","mimeType","sizeBytes","modifiedAtMs","isVideo"}]`.
   */
  cameraBackupAssets(albumIdsJson: string, sinceMs: number, limit: number): Promise<string>
  /**
   * Streams the asset from disk and returns its 64-char lowercase hex BLAKE3 digest,
   * or `""` when the asset is unavailable.
   */
  hashCameraAsset(assetId: string): Promise<string>
  /**
   * Stages the asset into `uploads/<uuid>.transfer` directly from disk while computing BLAKE3.
   * Returns JSON `{"filename","mimeType","sizeBytes","transferPath","blake3","base64Data":""}`,
   * or `""` when unavailable.
   */
  stageCameraAsset(assetId: string): Promise<string>
  /**
   * Configures native background watchers and schedulers (`WorkManager` on Android,
   * `PHPhotoLibraryChangeObserver` + `BGProcessingTaskRequest` on iOS).
   */
  configureCameraBackup(configJson: string): Promise<boolean>
  /**
   * Observes native photo-library change events and background backup status updates.
   * Pass nothing to stop.
   */
  observeCameraBackup(callback?: (eventJson: string) => void): void
  /** True when charging-only is active and the device is not currently plugged into power. */
  waitingForCharging(): boolean
  /** Updates the charging-only transfer gate for background camera backup. */
  setChargingOnly(enabled: boolean): void
}
