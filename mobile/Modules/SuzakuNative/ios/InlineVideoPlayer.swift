internal import AVFoundation
internal import AVKit
internal import CoreMedia
internal import Dispatch
internal import Foundation
internal import MediaPlayer
internal import NitroModules
internal import QuartzCore
internal import UIKit

/// Options payload v1 passed from TypeScript to `mountInlineVideo`.
private struct InlineVideoOptionsPayload: Decodable, Sendable {
  let startMs: Double?
  let autoplay: Bool?
  let muted: Bool?
  let loop: Bool?
  let rate: Double?
}

/// Typed value wrapper for JSON commands (`rate` carries a number; `mute`/`loop`/`pip`/`fullscreen`/`progress` carry a bool).
private enum InlineCommandValue: Decodable, Sendable {
  case bool(Bool)
  case number(Double)

  init(from decoder: any Decoder) throws {
    let container = try decoder.singleValueContainer()
    if let b = try? container.decode(Bool.self) {
      self = .bool(b)
    } else if let n = try? container.decode(Double.self) {
      self = .number(n)
    } else {
      throw DecodingError.typeMismatch(
        InlineCommandValue.self,
        DecodingError.Context(codingPath: decoder.codingPath, debugDescription: "Expected bool or number value")
      )
    }
  }
}

private struct InlineVideoCommandPayload: Decodable, Sendable {
  let op: String
  let ms: Double?
  let exact: Bool?
  let requestId: Int?
  let value: InlineCommandValue?
  let startMs: Double?
  let endMs: Double?
}

/// Non-interactive host view whose backing layer is `AVPlayerLayer` so transforms,
/// corner radii, and parent slide clipping apply cleanly without escaping bounds.
@MainActor
private final class InlinePlayerSurfaceView: UIView {
  override class var layerClass: AnyClass { AVPlayerLayer.self }

  var playerLayer: AVPlayerLayer {
    // `layerClass` guarantees `layer` is an `AVPlayerLayer`.
    layer as! AVPlayerLayer
  }

  override init(frame: CGRect) {
    super.init(frame: frame)
    isUserInteractionEnabled = false
    isAccessibilityElement = false
    backgroundColor = .black
    isOpaque = true
    clipsToBounds = true
    autoresizingMask = [.flexibleWidth, .flexibleHeight]
    playerLayer.videoGravity = .resizeAspect
  }

  override func layoutSubviews() {
    super.layoutSubviews()
    if let superview, frame != superview.bounds {
      CATransaction.begin()
      CATransaction.setDisableActions(true)
      frame = superview.bounds
      CATransaction.commit()
    }
  }

  @available(*, unavailable)
  required init?(coder: NSCoder) { fatalError() }
}

/// Coordinates the single active inline video player session on iOS.
/// Serializes mount/replace with a monotonic generation counter and guarantees exact teardown.
@MainActor
final class InlineVideoPlayer: NSObject, AVPictureInPictureControllerDelegate {
  static let shared = InlineVideoPlayer()

  private final class ActiveSession: NSObject {
    let generation: UInt64
    let sessionId: String
    let title: String
    let eventCallback: any Callback<String, Void>
    weak var hostView: UIView?
    let surfaceView: InlinePlayerSurfaceView
    let player: AVPlayer
    let item: AVPlayerItem
    let source: VideoSource

    var seq: Int = 0
    var desiredRate: Double
    var isMuted: Bool
    var isLooping: Bool
    var userWantsPlay: Bool
    var pendingInitialStartMs: Double

    var hasEmittedReady = false
    var hasEmittedFirstFrame = false
    var hasEmittedClosed = false
    var hasFailed = false
    var hasEnded = false
    var isLoopRestarting = false
    var loopRestartGeneration: UInt64 = 0
    var isAbLoopRestarting = false
    var abLoopGeneration: UInt64 = 0
    var abStartMs: Double?
    var abEndMs: Double?
    var progressEnabled = true
    var resumeFullscreenAfterPip = false
    var lastErrorCode: String?
    var presentation: String = "inline"
    var activeSeekRequestId: Int?
    var audioSessionActive = false
    var lastCanPip = false

    var observations: [NSKeyValueObservation] = []
    var notificationTokens: [NSObjectProtocol] = []
    var periodicTimeToken: Any?
    var abBoundaryTimeToken: Any?
    var pipController: AVPictureInPictureController?
    var pipPossibleObservation: NSKeyValueObservation?

    init(
      generation: UInt64,
      sessionId: String,
      title: String,
      eventCallback: any Callback<String, Void>,
      hostView: UIView,
      surfaceView: InlinePlayerSurfaceView,
      player: AVPlayer,
      item: AVPlayerItem,
      source: VideoSource,
      desiredRate: Double,
      isMuted: Bool,
      isLooping: Bool,
      userWantsPlay: Bool,
      pendingInitialStartMs: Double
    ) {
      self.generation = generation
      self.sessionId = sessionId
      self.title = title
      self.eventCallback = eventCallback
      self.hostView = hostView
      self.surfaceView = surfaceView
      self.player = player
      self.item = item
      self.source = source
      self.desiredRate = desiredRate
      self.isMuted = isMuted
      self.isLooping = isLooping
      self.userWantsPlay = userWantsPlay
      self.pendingInitialStartMs = pendingInitialStartMs
      super.init()
    }
  }

  private var mountGeneration: UInt64 = 0
  private var pendingSessionId: String?
  private var active: ActiveSession?

  /// True while an inline video session is mounted (used by SystemUIController to defer bottom edge gestures).
  var hasActiveSession: Bool {
    active != nil
  }

  /// Duration in milliseconds of the currently active inline video session (0 when unknown).
  var activeDurationMs: Double {
    guard let s = active else { return 0 }
    return durationMs(for: s.item)
  }

  /// Current playback progress fraction (`0...1`) of the active inline video session, or `nil` when idle/unknown.
  var activeProgressFraction: Double? {
    guard let s = active else { return nil }
    let dur = durationMs(for: s.item)
    guard dur > 0 else { return nil }
    let seconds = CMTimeGetSeconds(s.player.currentTime())
    guard seconds.isFinite else { return nil }
    return min(1.0, max(0.0, (seconds * 1000.0) / dur))
  }

  /// Adjusts the active inline AVPlayer output volume (`0...1`) as fallback when system slider is unavailable.
  func setActivePlayerVolume(_ value: Double) -> Bool {
    guard let s = active, !s.hasEmittedClosed, value.isFinite else { return false }
    let clamped = min(1.0, max(0.0, value))
    s.player.volume = Float(clamped)
    if clamped > 0 && s.isMuted {
      s.isMuted = false
      s.player.isMuted = false
      if s.userWantsPlay {
        activateAudioSession(s)
      }
    }
    updateNowPlaying(s)
    emit(s, type: "state")
    return true
  }

  // ---- Mount / Control / Unmount ----

  func mount(
    hostView: UIView?,
    session: String,
    url: String,
    bearerToken: String,
    title: String,
    optionsJson: String,
    event: any Callback<String, Void>
  ) async throws -> Bool {
    guard let hostView else {
      throw RuntimeError("Missing host view for inline video.")
    }
    guard !session.isEmpty else {
      throw RuntimeError("Inline video session identifier must not be empty.")
    }
    let parsed = try parseOptions(optionsJson)

    // Serialize mount/replace on the main actor before any async work.
    mountGeneration &+= 1
    let generation = mountGeneration
    pendingSessionId = session

    // Close any prior session immediately so old audio stops before async preparation.
    if let previous = active {
      active = nil
      teardown(previous, emitClosed: true, releaseAudio: false)
    }

    weak var weakHost: UIView? = hostView
    let source: VideoSource
    do {
      source = try await Task.detached(priority: .userInitiated) {
        try VideoSource.prepare(urlString: url, title: title)
      }.value
    } catch {
      if generation == mountGeneration && pendingSessionId == session {
        pendingSessionId = nil
      }
      throw SuzakuErrors.message(error)
    }

    // If overtaken by a newer mount or an unmount while preparing, discard and clean up.
    guard generation == mountGeneration else {
      source.cleanup()
      return false
    }
    pendingSessionId = nil

    guard let currentHost = weakHost else {
      source.cleanup()
      throw RuntimeError("Inline video host view was released before mount completed.")
    }

    let item = source.makePlayerItem(bearerToken: bearerToken, title: title)
    item.preferredForwardBufferDuration = 5.0
    item.canUseNetworkResourcesForLiveStreamingWhilePaused = true
    let player = AVPlayer(playerItem: item)
    player.actionAtItemEnd = .none
    player.automaticallyWaitsToMinimizeStalling = true
    player.preventsDisplaySleepDuringVideoPlayback = true
    player.allowsExternalPlayback = true
    player.defaultRate = Float(parsed.rate)
    player.isMuted = parsed.muted

    // Remove any lingering inline surface from the host before installing the new one.
    for case let oldSurface as InlinePlayerSurfaceView in currentHost.subviews {
      oldSurface.playerLayer.player = nil
      oldSurface.removeFromSuperview()
    }

    currentHost.clipsToBounds = true
    let surface = InlinePlayerSurfaceView(frame: currentHost.bounds)
    surface.playerLayer.player = player
    currentHost.insertSubview(surface, at: 0)

    let s = ActiveSession(
      generation: generation,
      sessionId: session,
      title: title,
      eventCallback: event,
      hostView: currentHost,
      surfaceView: surface,
      player: player,
      item: item,
      source: source,
      desiredRate: parsed.rate,
      isMuted: parsed.muted,
      isLooping: parsed.loop,
      userWantsPlay: parsed.autoplay,
      pendingInitialStartMs: parsed.startMs
    )
    active = s
    SystemUIController.refreshEdgeDeferral()

    installObservers(for: s)
    installPictureInPicture(for: s)
    emit(s, type: "state")

    if parsed.autoplay && parsed.startMs <= 0 {
      startPlayback(s)
    }
    return true
  }

  func control(session: String, commandJson: String) async -> Bool {
    guard let s = active, s.sessionId == session, !s.hasEmittedClosed else {
      return false
    }
    guard let data = commandJson.data(using: .utf8),
          let cmd = try? JSONDecoder().decode(InlineVideoCommandPayload.self, from: data)
    else {
      return false
    }

    switch cmd.op {
    case "play":
      guard !s.hasFailed else { return false }
      s.userWantsPlay = true
      s.isLoopRestarting = false
      s.loopRestartGeneration &+= 1
      s.isAbLoopRestarting = false
      s.abLoopGeneration &+= 1
      if let abStart = s.abStartMs, let abEnd = s.abEndMs,
         (s.hasEnded || positionMs(for: s.player) >= effectiveAbEndMs(s, endMs: abEnd)) {
        s.hasEnded = false
        let target = CMTime(seconds: abStart / 1000.0, preferredTimescale: 600)
        s.item.cancelPendingSeeks()
        s.player.pause()
        s.player.seek(to: target, toleranceBefore: .zero, toleranceAfter: .zero) { [weak self, weak s] finished in
          Task { @MainActor in
            guard let self, let s, self.active === s, !s.hasEmittedClosed, finished, s.userWantsPlay else { return }
            self.startPlayback(s)
            self.emit(s, type: "state")
          }
        }
      } else if s.hasEnded {
        s.hasEnded = false
        let target = CMTime.zero
        s.item.cancelPendingSeeks()
        s.player.pause()
        s.player.seek(to: target, toleranceBefore: .zero, toleranceAfter: .zero) { [weak self, weak s] finished in
          Task { @MainActor in
            guard let self, let s, self.active === s, !s.hasEmittedClosed, finished, s.userWantsPlay else { return }
            self.startPlayback(s)
            self.emit(s, type: "state")
          }
        }
      } else {
        startPlayback(s)
        emit(s, type: "state")
      }
      return true

    case "pause":
      s.userWantsPlay = false
      s.isLoopRestarting = false
      s.loopRestartGeneration &+= 1
      s.isAbLoopRestarting = false
      s.abLoopGeneration &+= 1
      s.player.pause()
      updateNowPlaying(s)
      emit(s, type: "state")
      return true

    case "seek":
      guard !s.hasFailed,
            let rawMs = cmd.ms, rawMs.isFinite, rawMs >= 0,
            let requestId = cmd.requestId
      else {
        return false
      }
      guard isSeekable(s.item) else {
        return false
      }
      let dur = durationMs(for: s.item)
      let clampedMs = dur > 0 ? min(rawMs, dur) : rawMs
      let target = CMTime(seconds: clampedMs / 1000.0, preferredTimescale: 600)
      let exact = cmd.exact ?? true
      let tolerance = exact ? CMTime.zero : CMTime(seconds: 0.15, preferredTimescale: 600)

      s.hasEnded = false
      s.isLoopRestarting = false
      s.loopRestartGeneration &+= 1
      s.isAbLoopRestarting = false
      s.abLoopGeneration &+= 1
      s.activeSeekRequestId = requestId
      s.item.cancelPendingSeeks()
      s.player.seek(to: target, toleranceBefore: tolerance, toleranceAfter: tolerance) { [weak self, weak s] finished in
        Task { @MainActor in
          guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
          guard s.activeSeekRequestId == requestId else { return }
          guard finished || exact else { return }
          self.updateNowPlaying(s)
          self.emit(s, type: "seeked", requestId: requestId)
        }
      }
      return true

    case "rate":
      guard case .number(let rate) = cmd.value, rate.isFinite, rate >= 0.25, rate <= 2.0 else {
        return false
      }
      s.desiredRate = rate
      s.player.defaultRate = Float(rate)
      if s.userWantsPlay && s.player.timeControlStatus == .playing {
        s.player.rate = Float(rate)
      }
      updateNowPlaying(s)
      emit(s, type: "state")
      return true

    case "volume":
      guard case .number(let vol) = cmd.value, vol.isFinite, vol >= 0.0, vol <= 1.0 else {
        return false
      }
      return setActivePlayerVolume(vol)

    case "mute":
      guard case .bool(let muted) = cmd.value else { return false }
      s.isMuted = muted
      s.player.isMuted = muted
      if !muted && s.userWantsPlay {
        activateAudioSession(s)
      }
      updateNowPlaying(s)
      emit(s, type: "state")
      return true

    case "loop":
      guard case .bool(let loop) = cmd.value else { return false }
      s.isLooping = loop
      if !loop {
        s.isLoopRestarting = false
        s.loopRestartGeneration &+= 1
      }
      emit(s, type: "state")
      return true

    case "pip":
      guard case .bool(let enable) = cmd.value else { return false }
      guard let pip = s.pipController else { return !enable }
      if enable {
        guard pip.isPictureInPicturePossible else { return false }
        if !pip.isPictureInPictureActive {
          pip.startPictureInPicture()
        }
        return true
      } else {
        s.resumeFullscreenAfterPip = false
        if pip.isPictureInPictureActive {
          pip.stopPictureInPicture()
        }
        return true
      }

    case "fullscreen":
      guard case .bool(let enable) = cmd.value else { return false }
      // Unified inline fullscreen: keeps the same AVPlayerLayer with zero modal handoff.
      if enable {
        if s.presentation == "pip" { return false }
        if s.presentation != "fullscreen" {
          s.presentation = "fullscreen"
          emit(s, type: "presentation")
        }
      } else {
        s.resumeFullscreenAfterPip = false
        if s.presentation == "fullscreen" {
          s.presentation = "inline"
          emit(s, type: "presentation")
        }
      }
      return true

    case "progress":
      guard case .bool(let enabled) = cmd.value else { return false }
      let wasEnabled = s.progressEnabled
      s.progressEnabled = enabled
      syncPeriodicTimeObserver(s)
      if !wasEnabled && enabled && s.hasEmittedReady {
        emit(s, type: "progress")
      }
      return true

    case "abLoop":
      if cmd.startMs == nil && cmd.endMs == nil {
        clearAbLoop(s)
        return true
      }
      guard let rawStart = cmd.startMs, let rawEnd = cmd.endMs,
            rawStart.isFinite, rawEnd.isFinite, rawStart >= 0, rawEnd > rawStart
      else {
        return false
      }
      let dur = durationMs(for: s.item)
      let clampedEnd = dur > 0 ? min(rawEnd, dur) : rawEnd
      let clampedStart = min(rawStart, clampedEnd)
      guard clampedEnd > clampedStart else { return false }
      s.abStartMs = clampedStart
      s.abEndMs = clampedEnd
      installAbBoundaryObserver(s)
      if s.userWantsPlay && positionMs(for: s.player) >= effectiveAbEndMs(s, endMs: clampedEnd) {
        triggerAbLoopSeek(s, emitState: s.progressEnabled)
      }
      return true

    default:
      return false
    }
  }

  func unmount(session: String) async -> Bool {
    if let current = active, current.sessionId == session {
      mountGeneration &+= 1
      pendingSessionId = nil
      active = nil
      teardown(current, emitClosed: true, releaseAudio: true)
      return true
    }
    if pendingSessionId == session {
      mountGeneration &+= 1
      pendingSessionId = nil
      return true
    }
    return false
  }

  // ---- Observers & Playback Helpers ----

  private func parseOptions(_ json: String) throws -> (startMs: Double, autoplay: Bool, muted: Bool, loop: Bool, rate: Double) {
    let payload: InlineVideoOptionsPayload
    if json.isEmpty {
      payload = InlineVideoOptionsPayload(startMs: nil, autoplay: nil, muted: nil, loop: nil, rate: nil)
    } else {
      guard let data = json.data(using: .utf8) else {
        throw RuntimeError("Invalid inline video options encoding.")
      }
      do {
        payload = try JSONDecoder().decode(InlineVideoOptionsPayload.self, from: data)
      } catch {
        throw RuntimeError("Invalid inline video options JSON.")
      }
    }
    let startMs = payload.startMs ?? 0
    guard startMs.isFinite && startMs >= 0 else {
      throw RuntimeError("Invalid inline video startMs.")
    }
    let rate = payload.rate ?? 1.0
    guard rate.isFinite && rate >= 0.25 && rate <= 2.0 else {
      throw RuntimeError("Invalid inline video playback rate.")
    }
    return (
      startMs: startMs,
      autoplay: payload.autoplay ?? true,
      muted: payload.muted ?? false,
      loop: payload.loop ?? false,
      rate: rate
    )
  }

  private func activateAudioSession(_ s: ActiveSession) {
    guard !s.isMuted else { return }
    let audio = AVAudioSession.sharedInstance()
    do {
      try audio.setCategory(.playback, mode: .moviePlayback)
      try audio.setActive(true)
      s.audioSessionActive = true
    } catch {
      // Do not fail video playback if audio session activation is transiently refused.
    }
  }

  private func startPlayback(_ s: ActiveSession) {
    guard !s.hasFailed else { return }
    activateAudioSession(s)
    s.player.isMuted = s.isMuted
    s.player.defaultRate = Float(s.desiredRate)
    s.player.play()
    updateNowPlaying(s)
  }

  private func effectiveAbEndMs(_ s: ActiveSession, endMs: Double) -> Double {
    let dur = durationMs(for: s.item)
    return dur > 0 ? min(endMs, dur) : endMs
  }

  private func clearAbLoop(_ s: ActiveSession) {
    s.abStartMs = nil
    s.abEndMs = nil
    s.isAbLoopRestarting = false
    s.abLoopGeneration &+= 1
    if let token = s.abBoundaryTimeToken {
      s.player.removeTimeObserver(token)
      s.abBoundaryTimeToken = nil
    }
  }

  private func installAbBoundaryObserver(_ s: ActiveSession) {
    if let token = s.abBoundaryTimeToken {
      s.player.removeTimeObserver(token)
      s.abBoundaryTimeToken = nil
    }
    guard let endMs = s.abEndMs else { return }
    let boundary = CMTime(seconds: effectiveAbEndMs(s, endMs: endMs) / 1000.0, preferredTimescale: 600)
    s.abBoundaryTimeToken = s.player.addBoundaryTimeObserver(
      forTimes: [NSValue(time: boundary)],
      queue: .main
    ) { [weak self, weak s] in
      MainActor.assumeIsolated {
        guard let self, let s, self.active === s, !s.hasEmittedClosed, !s.hasFailed else { return }
        guard s.userWantsPlay, s.player.timeControlStatus == .playing else { return }
        guard s.abStartMs != nil, s.abEndMs != nil else { return }
        self.triggerAbLoopSeek(s, emitState: s.progressEnabled)
      }
    }
  }

  private func triggerAbLoopSeek(_ s: ActiveSession, emitState: Bool) {
    guard let startMs = s.abStartMs, !s.isAbLoopRestarting else { return }
    s.hasEnded = false
    s.isAbLoopRestarting = true
    s.abLoopGeneration &+= 1
    let gen = s.abLoopGeneration
    let target = CMTime(seconds: startMs / 1000.0, preferredTimescale: 600)
    s.item.cancelPendingSeeks()
    s.player.seek(to: target, toleranceBefore: .zero, toleranceAfter: .zero) { [weak self, weak s] finished in
      Task { @MainActor in
        guard let self, let s, self.active === s, !s.hasEmittedClosed, !s.hasFailed else { return }
        guard s.abLoopGeneration == gen else { return }
        s.isAbLoopRestarting = false
        if finished && s.userWantsPlay && s.abStartMs != nil && s.player.timeControlStatus != .playing {
          self.startPlayback(s)
        }
        if emitState {
          self.emit(s, type: "state")
        }
      }
    }
  }

  /// Installs or removes the 10 Hz periodic time observer based on `s.progressEnabled`.
  /// When chrome is hidden and no plugin needs ticks, removing the observer avoids 10 Hz main-thread
  /// wakeups and JS bridge traffic while native A-B boundary observation keeps running uninterrupted.
  private func syncPeriodicTimeObserver(_ s: ActiveSession) {
    if !s.progressEnabled {
      if let token = s.periodicTimeToken {
        s.player.removeTimeObserver(token)
        s.periodicTimeToken = nil
      }
      return
    }
    guard s.periodicTimeToken == nil else { return }
    s.periodicTimeToken = s.player.addPeriodicTimeObserver(
      forInterval: CMTime(seconds: 0.1, preferredTimescale: 600),
      queue: .main
    ) { [weak self, weak s] _ in
      MainActor.assumeIsolated {
        guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
        guard s.progressEnabled else { return }
        guard s.player.timeControlStatus == .playing else { return }
        let visible = s.surfaceView.window != nil || s.presentation == "pip"
        guard visible else { return }
        if let endMs = s.abEndMs, s.abStartMs != nil, !s.isAbLoopRestarting,
           self.positionMs(for: s.player) >= self.effectiveAbEndMs(s, endMs: endMs) {
          self.triggerAbLoopSeek(s, emitState: true)
          return
        }
        self.emit(s, type: "progress")
      }
    }
  }

  private func updateNowPlaying(_ s: ActiveSession) {
    guard !s.isMuted else {
      if MPNowPlayingInfoCenter.default().nowPlayingInfo != nil {
        MPNowPlayingInfoCenter.default().nowPlayingInfo = nil
      }
      return
    }
    let durSec = durationMs(for: s.item) / 1000.0
    let posSec = positionMs(for: s.player) / 1000.0
    var info: [String: Any] = [
      MPMediaItemPropertyTitle: s.title.isEmpty ? L10n.text("Suzaku Video") : s.title,
      MPNowPlayingInfoPropertyElapsedPlaybackTime: posSec,
      MPNowPlayingInfoPropertyPlaybackRate: s.player.timeControlStatus == .playing ? s.desiredRate : 0.0,
    ]
    if durSec > 0 {
      info[MPMediaItemPropertyPlaybackDuration] = durSec
    }
    MPNowPlayingInfoCenter.default().nowPlayingInfo = info
  }

  private func installObservers(for s: ActiveSession) {
    s.observations = [
      s.item.observe(\.status, options: [.initial, .new]) { [weak self, weak s] _, _ in
        Task { @MainActor in
          guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
          self.handleItemStatusChange(s)
        }
      },
      s.surfaceView.playerLayer.observe(\.isReadyForDisplay, options: [.initial, .new]) { [weak self, weak s] _, _ in
        Task { @MainActor in
          guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
          if s.surfaceView.playerLayer.isReadyForDisplay && !s.hasEmittedFirstFrame {
            s.hasEmittedFirstFrame = true
            self.emit(s, type: "firstFrame")
          }
        }
      },
      s.player.observe(\.timeControlStatus, options: [.new]) { [weak self, weak s] _, _ in
        Task { @MainActor in
          guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
          if s.isLoopRestarting || s.isAbLoopRestarting { return }
          if s.player.timeControlStatus == .playing {
            if let abEnd = s.abEndMs, s.abStartMs != nil,
               self.positionMs(for: s.player) >= self.effectiveAbEndMs(s, endMs: abEnd) {
              self.triggerAbLoopSeek(s, emitState: s.progressEnabled)
              return
            }
            let expected = Float(s.desiredRate)
            if abs(s.player.rate - expected) > 0.01 {
              s.player.rate = expected
            }
          }
          self.updateNowPlaying(s)
          self.emit(s, type: "state")
        }
      },
      s.item.observe(\.loadedTimeRanges, options: [.new]) { [weak self, weak s] _, _ in
        Task { @MainActor in
          guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
          if s.progressEnabled && s.hasEmittedReady && s.player.timeControlStatus != .playing {
            self.emit(s, type: "progress")
          }
        }
      },
      s.item.observe(\.duration, options: [.new]) { [weak self, weak s] _, _ in
        Task { @MainActor in
          guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
          if s.hasEmittedReady {
            self.emit(s, type: "state")
          }
        }
      },
      s.item.observe(\.seekableTimeRanges, options: [.new]) { [weak self, weak s] _, _ in
        Task { @MainActor in
          guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
          if s.hasEmittedReady {
            self.emit(s, type: "state")
          }
        }
      },
    ]

    let center = NotificationCenter.default
    s.notificationTokens = [
      center.addObserver(forName: AVPlayerItem.didPlayToEndTimeNotification, object: s.item, queue: .main) { [weak self, weak s] _ in
        MainActor.assumeIsolated {
          guard let self, let s, self.active === s, !s.hasEmittedClosed, !s.hasFailed else { return }
          if s.abStartMs != nil && s.abEndMs != nil && s.userWantsPlay {
            self.triggerAbLoopSeek(s, emitState: s.progressEnabled)
          } else if s.isLooping && s.userWantsPlay {
            s.hasEnded = false
            s.isLoopRestarting = true
            s.loopRestartGeneration &+= 1
            let restartGen = s.loopRestartGeneration
            s.item.cancelPendingSeeks()
            s.player.pause()
            s.player.seek(to: .zero, toleranceBefore: .zero, toleranceAfter: .zero) { [weak self, weak s] finished in
              Task { @MainActor in
                guard let self, let s, self.active === s, !s.hasEmittedClosed, !s.hasFailed else { return }
                guard s.loopRestartGeneration == restartGen else { return }
                s.isLoopRestarting = false
                if finished && s.isLooping && s.userWantsPlay {
                  self.startPlayback(s)
                }
                self.emit(s, type: "state")
              }
            }
          } else {
            s.hasEnded = true
            s.isLoopRestarting = false
            s.loopRestartGeneration &+= 1
            s.userWantsPlay = false
            s.player.pause()
            self.emit(s, type: "state")
          }
        }
      },
      center.addObserver(forName: AVPlayerItem.failedToPlayToEndTimeNotification, object: s.item, queue: .main) { [weak self, weak s] note in
        let error = note.userInfo?[AVPlayerItemFailedToPlayToEndTimeErrorKey] as? NSError
        MainActor.assumeIsolated {
          guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
          self.markFailed(s, error: error)
        }
      },
      center.addObserver(forName: AVAudioSession.interruptionNotification, object: AVAudioSession.sharedInstance(), queue: .main) { [weak self, weak s] note in
        let rawType = (note.userInfo?[AVAudioSessionInterruptionTypeKey] as? NSNumber)?.uintValue
        MainActor.assumeIsolated {
          guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
          if let rawType, AVAudioSession.InterruptionType(rawValue: rawType) == .began {
            s.userWantsPlay = false
            s.isLoopRestarting = false
            s.loopRestartGeneration &+= 1
            s.isAbLoopRestarting = false
            s.abLoopGeneration &+= 1
            s.player.pause()
            self.emit(s, type: "state")
          }
        }
      },
      center.addObserver(forName: AVAudioSession.routeChangeNotification, object: AVAudioSession.sharedInstance(), queue: .main) { [weak self, weak s] note in
        let rawReason = (note.userInfo?[AVAudioSessionRouteChangeReasonKey] as? NSNumber)?.uintValue
        MainActor.assumeIsolated {
          guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
          if let rawReason, AVAudioSession.RouteChangeReason(rawValue: rawReason) == .oldDeviceUnavailable {
            s.userWantsPlay = false
            s.isLoopRestarting = false
            s.loopRestartGeneration &+= 1
            s.isAbLoopRestarting = false
            s.abLoopGeneration &+= 1
            s.player.pause()
            self.emit(s, type: "state")
          }
        }
      },
    ]

    syncPeriodicTimeObserver(s)
  }

  private func installPictureInPicture(for s: ActiveSession) {
    guard AVPictureInPictureController.isPictureInPictureSupported(),
          let pip = AVPictureInPictureController(playerLayer: s.surfaceView.playerLayer)
    else {
      s.lastCanPip = false
      return
    }
    pip.delegate = self
    s.pipController = pip
    s.lastCanPip = pip.isPictureInPicturePossible
    s.pipPossibleObservation = pip.observe(\.isPictureInPicturePossible, options: [.new]) { [weak self, weak s] _, _ in
      Task { @MainActor in
        guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
        let possible = s.pipController?.isPictureInPicturePossible == true
        if s.lastCanPip != possible {
          s.lastCanPip = possible
          self.emit(s, type: "state")
        }
      }
    }
  }

  private func handleItemStatusChange(_ s: ActiveSession) {
    switch s.item.status {
    case .readyToPlay:
      guard !s.hasEmittedReady else { return }
      s.hasEmittedReady = true
      if s.pendingInitialStartMs > 0 {
        let dur = durationMs(for: s.item)
        let targetMs = dur > 0 ? min(s.pendingInitialStartMs, dur) : s.pendingInitialStartMs
        s.pendingInitialStartMs = 0
        let target = CMTime(seconds: targetMs / 1000.0, preferredTimescale: 600)
        s.player.seek(to: target, toleranceBefore: .zero, toleranceAfter: .zero) { [weak self, weak s] _ in
          Task { @MainActor in
            guard let self, let s, self.active === s, !s.hasEmittedClosed else { return }
            self.emit(s, type: "ready")
            if s.userWantsPlay {
              self.startPlayback(s)
            }
          }
        }
      } else {
        emit(s, type: "ready")
        if s.userWantsPlay && s.player.timeControlStatus != .playing {
          startPlayback(s)
        }
      }
    case .failed:
      markFailed(s, error: s.item.error as NSError?)
    case .unknown:
      break
    @unknown default:
      break
    }
  }

  private func markFailed(_ s: ActiveSession, error: NSError?) {
    s.hasFailed = true
    s.hasEnded = false
    s.isLoopRestarting = false
    s.loopRestartGeneration &+= 1
    s.isAbLoopRestarting = false
    s.abLoopGeneration &+= 1
    s.userWantsPlay = false
    s.player.pause()
    let code = sanitizeErrorCode(error)
    s.lastErrorCode = code
    emit(s, type: "error", code: code)
  }

  private func sanitizeErrorCode(_ error: NSError?) -> String {
    guard let error else { return "playback_error" }
    if error.domain == NSURLErrorDomain {
      switch error.code {
      case NSURLErrorNotConnectedToInternet, NSURLErrorNetworkConnectionLost, NSURLErrorTimedOut,
           NSURLErrorCannotFindHost, NSURLErrorCannotConnectToHost:
        return "network_error"
      case NSURLErrorFileDoesNotExist, NSURLErrorNoPermissionsToReadFile:
        return "source_unavailable"
      default:
        return "network_error"
      }
    }
    if error.domain == AVFoundationErrorDomain {
      switch error.code {
      case AVError.fileFormatNotRecognized.rawValue,
           AVError.decodeFailed.rawValue,
           AVError.formatUnsupported.rawValue,
           AVError.contentIsNotAuthorized.rawValue,
           AVError.mediaServicesWereReset.rawValue:
        return "decode_error"
      case AVError.fileFailedToParse.rawValue,
           AVError.noDataCaptured.rawValue,
           AVError.serverIncorrectlyConfigured.rawValue:
        return "source_unavailable"
      default:
        return "playback_error"
      }
    }
    return "playback_error"
  }

  private func teardown(_ s: ActiveSession, emitClosed: Bool, releaseAudio: Bool) {
    guard !s.hasEmittedClosed else { return }
    s.hasEmittedClosed = true

    if let pip = s.pipController {
      pip.delegate = nil
      if pip.isPictureInPictureActive {
        pip.stopPictureInPicture()
      }
    }
    s.pipPossibleObservation?.invalidate()
    s.pipPossibleObservation = nil
    s.pipController = nil

    for obs in s.observations { obs.invalidate() }
    s.observations = []

    for token in s.notificationTokens { NotificationCenter.default.removeObserver(token) }
    s.notificationTokens = []

    if let token = s.periodicTimeToken {
      s.player.removeTimeObserver(token)
      s.periodicTimeToken = nil
    }
    if let token = s.abBoundaryTimeToken {
      s.player.removeTimeObserver(token)
      s.abBoundaryTimeToken = nil
    }

    s.item.cancelPendingSeeks()
    s.item.asset.cancelLoading()
    s.player.pause()

    if emitClosed {
      emit(s, type: "closed", forcedState: "paused")
    }

    s.surfaceView.playerLayer.player = nil
    s.player.replaceCurrentItem(with: nil)
    s.surfaceView.removeFromSuperview()

    if releaseAudio && s.audioSessionActive {
      s.audioSessionActive = false
      try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }

    if active == nil {
      MPNowPlayingInfoCenter.default().nowPlayingInfo = nil
      SystemUIController.refreshEdgeDeferral()
    }

    s.source.cleanup()
  }

  // ---- Event Serialization ----

  private func durationMs(for item: AVPlayerItem) -> Double {
    let sec = item.duration.seconds
    guard sec.isFinite && sec > 0 else { return 0 }
    return (sec * 1000.0).rounded()
  }

  private func positionMs(for player: AVPlayer) -> Double {
    let sec = player.currentTime().seconds
    guard sec.isFinite && sec >= 0 else { return 0 }
    return (sec * 1000.0).rounded()
  }

  private func bufferedToMs(for item: AVPlayerItem, currentMs: Double, durationMs: Double) -> Double {
    let currentSec = currentMs / 1000.0
    var bestEnd: Double = 0
    for value in item.loadedTimeRanges {
      let range = value.timeRangeValue
      let start = range.start.seconds
      let dur = range.duration.seconds
      guard start.isFinite && dur.isFinite && dur >= 0 else { continue }
      let end = start + dur
      if start <= currentSec + 0.25 && end >= currentSec {
        bestEnd = max(bestEnd, end)
      }
    }
    let ms = (bestEnd * 1000.0).rounded()
    return durationMs > 0 ? min(ms, durationMs) : ms
  }

  private func isSeekable(_ item: AVPlayerItem) -> Bool {
    let dur = durationMs(for: item)
    guard dur > 0 else { return false }
    return item.seekableTimeRanges.contains { value in
      let r = value.timeRangeValue
      return r.duration.seconds.isFinite && r.duration.seconds > 0
    }
  }

  private func playbackState(for s: ActiveSession) -> String {
    if s.hasFailed { return "failed" }
    if s.isLoopRestarting || s.isAbLoopRestarting { return "playing" }
    if s.hasEnded { return "ended" }
    if !s.hasEmittedReady { return "loading" }
    switch s.player.timeControlStatus {
    case .playing:
      return "playing"
    case .waitingToPlayAtSpecifiedRate:
      return s.userWantsPlay ? "buffering" : "paused"
    case .paused:
      return "paused"
    @unknown default:
      return "paused"
    }
  }

  private func emit(
    _ s: ActiveSession,
    type: String,
    forcedState: String? = nil,
    requestId: Int? = nil,
    code: String? = nil
  ) {
    s.seq += 1
    let pos = positionMs(for: s.player)
    let dur = durationMs(for: s.item)
    let buffered = bufferedToMs(for: s.item, currentMs: pos, durationMs: dur)
    let state = forcedState ?? playbackState(for: s)
    let wall = Int((Date().timeIntervalSince1970 * 1000.0).rounded())

    var body: [String: Any] = [
      "v": 1,
      "session": s.sessionId,
      "seq": s.seq,
      "type": type,
      "state": state,
      "positionMs": Int(pos),
      "durationMs": Int(dur),
      "bufferedToMs": Int(buffered),
      "seekable": isSeekable(s.item),
      "rate": s.desiredRate,
      "muted": s.isMuted,
      "loop": s.isLooping,
      "wall": wall,
      "canPip": s.lastCanPip,
      "presentation": s.presentation,
    ]
    if let requestId {
      body["requestId"] = requestId
    }
    if let code {
      body["code"] = code
    }
    guard let data = try? JSONSerialization.data(withJSONObject: body),
          let text = String(data: data, encoding: .utf8)
    else {
      return
    }
    s.eventCallback(text)
  }

  // ---- AVPictureInPictureControllerDelegate ----

  nonisolated func pictureInPictureControllerDidStartPictureInPicture(
    _ pictureInPictureController: AVPictureInPictureController
  ) {
    Task { @MainActor in
      guard let s = self.active, s.pipController === pictureInPictureController, !s.hasEmittedClosed else { return }
      s.resumeFullscreenAfterPip = s.presentation == "fullscreen"
      s.presentation = "pip"
      self.emit(s, type: "presentation")
    }
  }

  nonisolated func pictureInPictureControllerDidStopPictureInPicture(
    _ pictureInPictureController: AVPictureInPictureController
  ) {
    Task { @MainActor in
      guard let s = self.active, s.pipController === pictureInPictureController, !s.hasEmittedClosed else { return }
      if s.presentation == "pip" {
        s.presentation = s.resumeFullscreenAfterPip ? "fullscreen" : "inline"
        s.resumeFullscreenAfterPip = false
        self.emit(s, type: "presentation")
      }
    }
  }

  nonisolated func pictureInPictureController(
    _ pictureInPictureController: AVPictureInPictureController,
    failedToStartPictureInPictureWithError error: any Error
  ) {
    Task { @MainActor in
      guard let s = self.active, s.pipController === pictureInPictureController, !s.hasEmittedClosed else { return }
      let resumeFullscreen = s.resumeFullscreenAfterPip
      s.resumeFullscreenAfterPip = false
      if s.presentation == "pip" {
        s.presentation = resumeFullscreen ? "fullscreen" : "inline"
        self.emit(s, type: "presentation")
      }
    }
  }

  nonisolated func pictureInPictureController(
    _ pictureInPictureController: AVPictureInPictureController,
    restoreUserInterfaceForPictureInPictureStopWithCompletionHandler completionHandler: @escaping (Bool) -> Void
  ) {
    completionHandler(true)
  }
}
