// Injectable fake SuzakuNative module for inline video player and platform gesture/accessibility
// tests (used by Track C bridge tests, Track D viewer/player tests, and integration suites).

/**
 * Creates a deterministic fake native module implementing the Track C bridge surface.
 * Pass `fake.module` to `setNativeModuleForTests(fake.module)`.
 */
export function createFakeInlineNative(config = {}) {
  const opts = {
    autoReady: config.autoReady ?? false,
    durationMs: config.durationMs ?? 30_000,
    seekable: config.seekable ?? true,
    canPip: config.canPip ?? false,
    mountDelayMs: config.mountDelayMs ?? 0,
    legacyOnly: config.legacyOnly ?? false,
    initialAccess: {
      screenReader: config.initialAccess?.screenReader ?? false,
      reduceTransparency: config.initialAccess?.reduceTransparency ?? false,
      reduceMotion: config.initialAccess?.reduceMotion ?? false,
    },
  };

  let mountGen = 0;
  let active = null;
  let pendingSession = null;

  const state = {
    mounts: [],
    commands: [],
    unmounts: [],
    legacyPresentations: [],
    haptics: [],
    pointTaps: new Map(),
    lastTouchPoints: new Map(),
    edgeDrags: new Map(),
    timelines: new Map(),
    backHandlers: new Map(),
    keyCommandHandlers: new Map(),
    brightness: config.initialBrightness ?? 0.5,
    savedBrightness: null,
    volume: config.initialVolume ?? 0.7,
    accessCallback: null,
    access: { ...opts.initialAccess },
    get activeSession() {
      return active;
    },
  };

  function buildEvent(s, type, extras = {}) {
    s.seq += 1;
    return {
      v: 1,
      session: s.session,
      seq: s.seq,
      type,
      state: extras.state ?? s.playbackState,
      positionMs: s.positionMs,
      durationMs: s.durationMs,
      bufferedToMs: s.bufferedToMs,
      seekable: s.seekable,
      rate: s.rate,
      muted: s.muted,
      loop: s.loop,
      wall: extras.wall ?? Date.now(),
      canPip: s.canPip,
      presentation: s.presentation,
      ...(extras.requestId !== undefined ? { requestId: extras.requestId } : {}),
      ...(extras.code !== undefined ? { code: extras.code } : {}),
    };
  }

  function emitTo(s, type, extras = {}) {
    if (!s || s.closed) return null;
    const payload = buildEvent(s, type, extras);
    if (type === "closed") s.closed = true;
    s.callback(JSON.stringify(payload));
    return payload;
  }

  function closeActive() {
    if (!active) return;
    const prev = active;
    active = null;
    emitTo(prev, "closed", { state: "paused" });
  }

  const baseModule = {
    async presentVideoPlayer(url, bearerToken, title) {
      state.legacyPresentations.push({ url, bearerToken, title });
      return true;
    },
    async setSystemBarsHidden() {
      return true;
    },
    async setStatusBarLight() {
      return true;
    },
    async haptic(style) {
      state.haptics.push(style);
      return true;
    },
    async copyText() {
      return true;
    },
    async dismissKeyboard() {
      return true;
    },
    async isReduceMotionEnabled() {
      return state.access.reduceMotion;
    },
    observeMotion() {},
    observeBackground() {},
    observeTextScale() {},
    supportsMenus() {
      return false;
    },
    supportsSymbols() {
      return false;
    },
  };

  const inlineMethods = {
    async mountInlineVideo(view, session, url, bearerToken, title, optionsJson, eventCallback) {
      if (!view) throw new Error("Missing host view for inline video.");
      if (!session) throw new Error("Inline video session identifier must not be empty.");
      const parsedOptions = optionsJson ? JSON.parse(optionsJson) : {};
      const startMs = parsedOptions.startMs ?? 0;
      const autoplay = parsedOptions.autoplay ?? true;
      const muted = parsedOptions.muted ?? false;
      const loop = parsedOptions.loop ?? false;
      const rate = parsedOptions.rate ?? 1;
      if (!Number.isFinite(startMs) || startMs < 0) throw new Error("Invalid inline video startMs.");
      if (!Number.isFinite(rate) || rate < 0.25 || rate > 2.0) throw new Error("Invalid inline video playback rate.");

      mountGen += 1;
      const myGen = mountGen;
      pendingSession = session;
      closeActive();

      if (opts.mountDelayMs > 0) {
        await new Promise((resolve) => setTimeout(resolve, opts.mountDelayMs));
      }
      if (myGen !== mountGen) {
        return false;
      }
      pendingSession = null;

      const s = {
        view,
        session,
        url,
        bearerToken,
        title,
        options: { startMs, autoplay, muted, loop, rate },
        callback: eventCallback,
        seq: 0,
        playbackState: "loading",
        positionMs: startMs,
        durationMs: opts.durationMs,
        bufferedToMs: opts.durationMs > 0 ? Math.min(opts.durationMs, startMs + 5_000) : 0,
        seekable: opts.seekable && opts.durationMs > 0,
        rate,
        muted,
        loop,
        canPip: opts.canPip,
        presentation: "inline",
        progressEnabled: true,
        abStartMs: null,
        abEndMs: null,
        closed: false,
      };
      active = s;
      state.mounts.push({ view, session, url, bearerToken, title, options: s.options });
      emitTo(s, "state");

      if (opts.autoReady) {
        s.playbackState = autoplay ? "playing" : "paused";
        emitTo(s, "ready");
        emitTo(s, "firstFrame");
      }
      return true;
    },

    async controlInlineVideo(session, commandJson) {
      if (!active || active.session !== session || active.closed) {
        state.commands.push({ session, command: commandJson, accepted: false });
        return false;
      }
      let cmd;
      try {
        cmd = JSON.parse(commandJson);
      } catch {
        state.commands.push({ session, command: commandJson, accepted: false });
        return false;
      }

      const s = active;
      let accepted = false;
      switch (cmd?.op) {
        case "play":
          if (s.playbackState !== "failed") {
            if (s.playbackState === "ended") s.positionMs = 0;
            s.playbackState = "playing";
            emitTo(s, "state");
            accepted = true;
          }
          break;
        case "pause":
          s.playbackState = "paused";
          emitTo(s, "state");
          accepted = true;
          break;
        case "seek":
          if (
            s.playbackState !== "failed" &&
            s.seekable &&
            typeof cmd.ms === "number" &&
            Number.isFinite(cmd.ms) &&
            cmd.ms >= 0 &&
            Number.isSafeInteger(cmd.requestId)
          ) {
            s.positionMs = s.durationMs > 0 ? Math.min(Math.round(cmd.ms), s.durationMs) : Math.round(cmd.ms);
            if (s.playbackState === "ended") s.playbackState = "paused";
            emitTo(s, "seeked", { requestId: cmd.requestId });
            accepted = true;
          }
          break;
        case "rate":
          if (typeof cmd.value === "number" && Number.isFinite(cmd.value) && cmd.value >= 0.25 && cmd.value <= 2.0) {
            s.rate = cmd.value;
            emitTo(s, "state");
            accepted = true;
          }
          break;
        case "volume":
          if (typeof cmd.value === "number" && Number.isFinite(cmd.value) && cmd.value >= 0 && cmd.value <= 1) {
            s.volume = cmd.value;
            if (cmd.value > 0 && s.muted) s.muted = false;
            emitTo(s, "state");
            accepted = true;
          }
          break;
        case "mute":
          if (typeof cmd.value === "boolean") {
            s.muted = cmd.value;
            emitTo(s, "state");
            accepted = true;
          }
          break;
        case "loop":
          if (typeof cmd.value === "boolean") {
            s.loop = cmd.value;
            emitTo(s, "state");
            accepted = true;
          }
          break;
        case "pip":
          if (typeof cmd.value === "boolean") {
            if (cmd.value) {
              if (s.canPip) {
                s.presentation = "pip";
                emitTo(s, "presentation");
                accepted = true;
              }
            } else {
              if (s.presentation === "pip") {
                s.presentation = "inline";
                emitTo(s, "presentation");
              }
              accepted = true;
            }
          }
          break;
        case "fullscreen":
          if (typeof cmd.value === "boolean") {
            if (cmd.value && s.presentation === "pip") {
              accepted = false;
              break;
            }
            const next = cmd.value ? "fullscreen" : "inline";
            if (s.presentation !== next) {
              s.presentation = next;
              emitTo(s, "presentation");
            }
            accepted = true;
          }
          break;
        case "progress":
          if (typeof cmd.value === "boolean") {
            const wasEnabled = s.progressEnabled;
            s.progressEnabled = cmd.value;
            if (!wasEnabled && cmd.value && s.playbackState !== "loading") {
              emitTo(s, "progress");
            }
            accepted = true;
          }
          break;
        case "abLoop":
          if (cmd.startMs === null && cmd.endMs === null) {
            s.abStartMs = null;
            s.abEndMs = null;
            accepted = true;
          } else if (
            typeof cmd.startMs === "number" &&
            Number.isFinite(cmd.startMs) &&
            cmd.startMs >= 0 &&
            typeof cmd.endMs === "number" &&
            Number.isFinite(cmd.endMs) &&
            cmd.endMs > cmd.startMs
          ) {
            s.abStartMs = Math.round(cmd.startMs);
            s.abEndMs = Math.round(cmd.endMs);
            accepted = true;
          }
          break;
      }
      state.commands.push({ session, command: cmd, accepted });
      return accepted;
    },

    async unmountInlineVideo(session) {
      if (active && active.session === session) {
        mountGen += 1;
        pendingSession = null;
        closeActive();
        state.unmounts.push({ session, accepted: true });
        return true;
      }
      if (pendingSession === session) {
        mountGen += 1;
        pendingSession = null;
        state.unmounts.push({ session, accepted: true });
        return true;
      }
      state.unmounts.push({ session, accepted: false });
      return false;
    },

    setPointTap(view, tap) {
      if (!tap) state.pointTaps.delete(view);
      else state.pointTaps.set(view, tap);
    },

    setEdgeDrag(view, edge, width, change) {
      if (!change) state.edgeDrags.delete(view);
      else state.edgeDrags.set(view, { edge, width, change });
    },

    setTimelineInput(view, change) {
      if (!change) state.timelines.delete(view);
      else state.timelines.set(view, change);
    },

    setBackHandler(view, onBack) {
      if (!onBack) state.backHandlers.delete(view);
      else state.backHandlers.set(view, onBack);
    },

    setKeyCommandHandler(view, onKey) {
      if (!onKey) state.keyCommandHandlers.delete(view);
      else state.keyCommandHandlers.set(view, onKey);
    },

    lastTouchPoint(view) {
      const pt = state.lastTouchPoints.get(view);
      return pt ? `${pt.x},${pt.y}` : "";
    },

    async getScreenBrightness() {
      return state.brightness;
    },

    async setScreenBrightness(value) {
      if (value < 0) {
        if (state.savedBrightness !== null) {
          state.brightness = state.savedBrightness;
          state.savedBrightness = null;
        }
        return true;
      }
      if (!Number.isFinite(value)) return false;
      if (state.savedBrightness === null) state.savedBrightness = state.brightness;
      state.brightness = Math.max(0, Math.min(1, value));
      return true;
    },

    async getMediaVolume() {
      return state.volume;
    },

    async setMediaVolume(value) {
      if (!Number.isFinite(value)) return false;
      state.volume = Math.max(0, Math.min(1, value));
      return true;
    },

    observeAccess(callback) {
      state.accessCallback = callback ?? null;
      if (callback) {
        callback(JSON.stringify(state.access));
      }
    },
  };

  const module = opts.legacyOnly ? { ...baseModule } : { ...baseModule, ...inlineMethods };

  return {
    module,
    state,
    emitReady(overrides = {}) {
      if (!active) return null;
      if (overrides.durationMs !== undefined) active.durationMs = overrides.durationMs;
      if (overrides.seekable !== undefined) active.seekable = overrides.seekable;
      active.playbackState = overrides.state ?? (active.options.autoplay ? "playing" : "paused");
      return emitTo(active, "ready");
    },
    emitFirstFrame() {
      return emitTo(active, "firstFrame");
    },
    emitProgress(positionMs, bufferedToMs) {
      if (!active) return null;
      active.positionMs = positionMs;
      if (bufferedToMs !== undefined) active.bufferedToMs = bufferedToMs;
      return emitTo(active, "progress");
    },
    emitState(playbackState, overrides = {}) {
      if (!active) return null;
      active.playbackState = playbackState;
      if (overrides.positionMs !== undefined) active.positionMs = overrides.positionMs;
      if (overrides.bufferedToMs !== undefined) active.bufferedToMs = overrides.bufferedToMs;
      if (overrides.durationMs !== undefined) active.durationMs = overrides.durationMs;
      if (overrides.seekable !== undefined) active.seekable = overrides.seekable;
      return emitTo(active, "state");
    },
    emitPresentation(presentation) {
      if (!active) return null;
      active.presentation = presentation;
      return emitTo(active, "presentation");
    },
    emitError(code = "playback_error") {
      if (!active) return null;
      active.playbackState = "failed";
      return emitTo(active, "error", { code });
    },
    emitRaw(rawString) {
      active?.callback(rawString);
    },
    setCanPip(canPip) {
      opts.canPip = canPip;
      if (active) {
        active.canPip = canPip;
        emitTo(active, "state");
      }
    },
    setDurationMs(durationMs) {
      opts.durationMs = durationMs;
      if (active) {
        active.durationMs = durationMs;
        active.seekable = opts.seekable && durationMs > 0;
      }
    },
    setSeekable(seekable) {
      opts.seekable = seekable;
      if (active) active.seekable = seekable;
    },
    simulatePointTap(view, x, y) {
      state.lastTouchPoints.set(view, { x, y });
      state.pointTaps.get(view)?.(x, y);
    },
    simulateTouchStart(view, x, y) {
      state.lastTouchPoints.set(view, { x, y });
    },
    simulateEdgeDrag(view, phase, dx, velocityX) {
      state.edgeDrags.get(view)?.change(phase, dx, velocityX);
    },
    simulateTimeline(view, phase, fraction) {
      state.timelines.get(view)?.(phase, fraction);
    },
    simulateBack(view) {
      state.backHandlers.get(view)?.();
    },
    simulateKeyCommand(view, key) {
      state.keyCommandHandlers.get(view)?.(key);
    },
    setAccess(next) {
      state.access = { ...state.access, ...next };
      state.accessCallback?.(JSON.stringify(state.access));
    },
  };
}
