internal import AVFoundation
internal import AVKit
internal import Foundation
internal import NitroModules
internal import UIKit

/// The plugin strip's content, sent from JavaScript as JSON.
struct PlayerHudModel: Decodable, Sendable {
  struct Chip: Decodable, Sendable {
    let id: String
    let label: String
    let on: Bool?
  }
  let heat: [Double]
  let status: String
  let chips: [Chip]
}

/// Reports the player's state to plugins: a `state` event after every play, pause, buffering,
/// seek, rate change and end, a `tick` about once a second while playing, and `closed` once.
@MainActor
final class PlayerEventSource: NSObject {
  static let shared = PlayerEventSource()

  var callback: (any Callback<String, Void>)?
  /// Position fraction updates (about 10 per second) for the heat strip's marker.
  var onProgress: ((Double) -> Void)?

  private weak var player: AVPlayer?
  private var observations: [NSKeyValueObservation] = []
  private var timeToken: Any?
  private var progressToken: Any?
  private var notificationTokens: [NSObjectProtocol] = []
  private var lastState = ""
  private var lastRate = -1.0

  func attach(_ player: AVPlayer) {
    detach(emitClosed: false)
    self.player = player
    lastState = ""
    lastRate = -1
    observations = [
      player.observe(\.timeControlStatus, options: [.new]) { [weak self] _, _ in
        Task { @MainActor in self?.emitIfChanged() }
      },
      player.observe(\.rate, options: [.new]) { [weak self] _, _ in
        Task { @MainActor in self?.emitIfChanged() }
      },
    ]
    notificationTokens = [
      NotificationCenter.default.addObserver(forName: AVPlayerItem.timeJumpedNotification, object: nil, queue: .main) { [weak self] note in
        MainActor.assumeIsolated {
          guard let self, (note.object as? AVPlayerItem) === self.player?.currentItem else { return }
          self.emit("state")
        }
      },
      NotificationCenter.default.addObserver(forName: AVPlayerItem.didPlayToEndTimeNotification, object: nil, queue: .main) { [weak self] note in
        MainActor.assumeIsolated {
          guard let self, (note.object as? AVPlayerItem) === self.player?.currentItem else { return }
          self.emit("state", forceEnded: true)
        }
      },
    ]
    timeToken = player.addPeriodicTimeObserver(forInterval: CMTime(seconds: 1, preferredTimescale: 600), queue: .main) { [weak self] _ in
      MainActor.assumeIsolated {
        guard let self, self.player?.timeControlStatus == .playing else { return }
        self.emit("tick")
      }
    }
    progressToken = player.addPeriodicTimeObserver(forInterval: CMTime(seconds: 0.1, preferredTimescale: 600), queue: .main) { [weak self] time in
      MainActor.assumeIsolated {
        guard let self, let item = self.player?.currentItem else { return }
        let duration = item.duration.seconds
        if duration.isFinite, duration > 0 { self.onProgress?(min(1, max(0, time.seconds / duration))) }
      }
    }
  }

  func detach(emitClosed: Bool) {
    if emitClosed, player != nil { emit("closed") }
    observations.forEach { $0.invalidate() }
    observations = []
    if let player {
      if let timeToken { player.removeTimeObserver(timeToken) }
      if let progressToken { player.removeTimeObserver(progressToken) }
    }
    timeToken = nil
    progressToken = nil
    notificationTokens.forEach { NotificationCenter.default.removeObserver($0) }
    notificationTokens = []
    player = nil
  }

  private func stateName(forceEnded: Bool = false) -> String {
    guard let player else { return "paused" }
    if forceEnded { return "ended" }
    switch player.timeControlStatus {
    case .playing: return "playing"
    case .waitingToPlayAtSpecifiedRate: return "buffering"
    case .paused:
      if let item = player.currentItem, item.duration.isNumeric, item.duration.seconds > 0,
        player.currentTime().seconds >= item.duration.seconds - 0.05
      {
        return "ended"
      }
      return "paused"
    @unknown default: return "paused"
    }
  }

  private func emitIfChanged() {
    guard let player else { return }
    let state = stateName()
    let rate = state == "playing" ? Double(player.rate) : 1
    guard state != lastState || abs(rate - lastRate) > 0.001 else { return }
    emit("state")
  }

  private func emit(_ type: String, forceEnded: Bool = false) {
    guard let callback else { return }
    guard let player else {
      if type == "closed" { send(["type": "closed", "state": "paused", "positionMs": 0, "rate": 1, "durationMs": 0], callback) }
      return
    }
    let state = type == "closed" ? "paused" : stateName(forceEnded: forceEnded)
    let rate = state == "playing" ? Double(player.rate) : 1
    if type == "state" { lastState = state; lastRate = rate }
    let seconds = player.currentTime().seconds
    let duration = player.currentItem?.duration.seconds ?? 0
    send([
      "type": type, "state": state,
      "positionMs": seconds.isFinite ? Int((seconds * 1000).rounded()) : 0,
      "rate": rate,
      "durationMs": duration.isFinite ? Int((duration * 1000).rounded()) : 0,
    ], callback)
  }

  private func send(_ body: [String: Any], _ callback: any Callback<String, Void>) {
    var body = body
    body["wall"] = Int((Date().timeIntervalSince1970 * 1000).rounded())
    guard let data = try? JSONSerialization.data(withJSONObject: body), let text = String(data: data, encoding: .utf8) else { return }
    callback(text)
  }
}

/// A heatmap with a live position marker. Tapping or dragging it seeks.
private final class HeatStrip: UIView {
  var heat: [Double] = [] { didSet { setNeedsDisplay() } }
  var progress: Double = 0 { didSet { if abs(progress - oldValue) > 0.0005 { setNeedsDisplay() } } }
  var onSeek: ((Double) -> Void)?

  override init(frame: CGRect) {
    super.init(frame: frame)
    backgroundColor = .clear
    isOpaque = false
    layer.cornerRadius = 6
    layer.cornerCurve = .continuous
    clipsToBounds = true
    addGestureRecognizer(UITapGestureRecognizer(target: self, action: #selector(handle(_:))))
    addGestureRecognizer(UIPanGestureRecognizer(target: self, action: #selector(handle(_:))))
    isAccessibilityElement = true
    accessibilityLabel = L10n.text("Timeline heatmap")
    accessibilityTraits = .adjustable
  }

  @available(*, unavailable) required init?(coder: NSCoder) { fatalError() }

  @objc private func handle(_ gesture: UIGestureRecognizer) {
    guard bounds.width > 0 else { return }
    onSeek?(min(1, max(0, gesture.location(in: self).x / bounds.width)))
  }

  override func draw(_ rect: CGRect) {
    guard let context = UIGraphicsGetCurrentContext() else { return }
    context.setFillColor(UIColor(white: 1, alpha: 0.10).cgColor)
    context.fill(bounds)
    guard !heat.isEmpty else { return }
    let width = bounds.width / CGFloat(heat.count)
    for (index, value) in heat.enumerated() where value > 0.01 {
      let v = CGFloat(min(1, max(0, value)))
      // Cool amber for slow strokes to hot red for fast ones.
      context.setFillColor(UIColor(hue: 0.11 - 0.11 * v, saturation: 0.85, brightness: 0.55 + 0.45 * v, alpha: 1).cgColor)
      let height = max(2, bounds.height * (0.25 + 0.75 * v))
      context.fill(CGRect(x: CGFloat(index) * width, y: bounds.height - height, width: ceil(width), height: height))
    }
    context.setFillColor(UIColor.white.cgColor)
    context.fill(CGRect(x: bounds.width * CGFloat(progress) - 1, y: 0, width: 2, height: bounds.height))
  }
}

/// The plugin strip over the player: a status line, the heatmap and the chip buttons. It sits under
/// the top bar and stays while the player is open. Everything outside the strip passes
/// touches through to the video.
@MainActor
final class PlayerHudView: UIView {
  var onAction: ((String) -> Void)?
  var onSeekFraction: ((Double) -> Void)? { didSet { heat.onSeek = onSeekFraction } }

  private let panel = UIVisualEffectView(effect: UIBlurEffect(style: .systemUltraThinMaterialDark))
  private let status = UILabel()
  private let heat = HeatStrip()
  private let chips = UIStackView()
  private let scroll = UIScrollView()

  override init(frame: CGRect) {
    super.init(frame: frame)
    panel.translatesAutoresizingMaskIntoConstraints = false
    panel.layer.cornerRadius = 14
    panel.layer.cornerCurve = .continuous
    panel.clipsToBounds = true
    addSubview(panel)

    status.font = .preferredFont(forTextStyle: .caption1)
    status.adjustsFontForContentSizeCategory = true
    status.textColor = UIColor(white: 1, alpha: 0.85)
    status.numberOfLines = 2
    status.translatesAutoresizingMaskIntoConstraints = false
    heat.translatesAutoresizingMaskIntoConstraints = false
    chips.axis = .horizontal
    chips.spacing = 8
    chips.translatesAutoresizingMaskIntoConstraints = false
    scroll.showsHorizontalScrollIndicator = false
    scroll.translatesAutoresizingMaskIntoConstraints = false
    scroll.addSubview(chips)
    let stack = UIStackView(arrangedSubviews: [status, heat, scroll])
    stack.axis = .vertical
    stack.spacing = 8
    stack.translatesAutoresizingMaskIntoConstraints = false
    panel.contentView.addSubview(stack)

    let guide = safeAreaLayoutGuide
    let preferredWidth = panel.widthAnchor.constraint(equalToConstant: 520)
    preferredWidth.priority = .defaultHigh
    NSLayoutConstraint.activate([
      panel.topAnchor.constraint(equalTo: guide.topAnchor, constant: 52),
      panel.centerXAnchor.constraint(equalTo: centerXAnchor),
      preferredWidth,
      panel.leadingAnchor.constraint(greaterThanOrEqualTo: guide.leadingAnchor, constant: 12),
      panel.trailingAnchor.constraint(lessThanOrEqualTo: guide.trailingAnchor, constant: -12),
      stack.topAnchor.constraint(equalTo: panel.contentView.topAnchor, constant: 10),
      stack.bottomAnchor.constraint(equalTo: panel.contentView.bottomAnchor, constant: -10),
      stack.leadingAnchor.constraint(equalTo: panel.contentView.leadingAnchor, constant: 12),
      stack.trailingAnchor.constraint(equalTo: panel.contentView.trailingAnchor, constant: -12),
      heat.heightAnchor.constraint(equalToConstant: 28),
      scroll.heightAnchor.constraint(equalToConstant: 34),
      chips.topAnchor.constraint(equalTo: scroll.contentLayoutGuide.topAnchor),
      chips.bottomAnchor.constraint(equalTo: scroll.contentLayoutGuide.bottomAnchor),
      chips.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor),
      chips.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor),
      chips.heightAnchor.constraint(equalTo: scroll.frameLayoutGuide.heightAnchor),
    ])
  }

  @available(*, unavailable) required init?(coder: NSCoder) { fatalError() }

  override func hitTest(_ point: CGPoint, with event: UIEvent?) -> UIView? {
    let hit = super.hitTest(point, with: event)
    return hit === self ? nil : hit
  }

  func setProgress(_ fraction: Double) { heat.progress = fraction }

  func apply(_ model: PlayerHudModel) {
    status.text = model.status
    heat.heat = model.heat
    heat.isHidden = model.heat.isEmpty
    heat.accessibilityValue = status.text
    chips.arrangedSubviews.forEach { $0.removeFromSuperview() }
    for chip in model.chips {
      var config = UIButton.Configuration.filled()
      config.title = chip.label
      config.cornerStyle = .capsule
      config.contentInsets = NSDirectionalEdgeInsets(top: 6, leading: 12, bottom: 6, trailing: 12)
      config.baseBackgroundColor = chip.on == true ? UIColor(white: 1, alpha: 0.9) : UIColor(white: 1, alpha: 0.16)
      config.baseForegroundColor = chip.on == true ? .black : .white
      config.titleTextAttributesTransformer = UIConfigurationTextAttributesTransformer { attributes in
        var attributes = attributes
        attributes.font = UIFont.preferredFont(forTextStyle: .footnote).withWeight(.semibold)
        return attributes
      }
      let id = chip.id
      let button = UIButton(configuration: config, primaryAction: UIAction { [weak self] _ in self?.onAction?(id) })
      button.accessibilityLabel = chip.label
      button.accessibilityTraits = chip.on == true ? [.button, .selected] : .button
      chips.addArrangedSubview(button)
    }
  }
}

private extension UIFont {
  func withWeight(_ weight: UIFont.Weight) -> UIFont {
    UIFont.systemFont(ofSize: pointSize, weight: weight)
  }
}

/// Owns the HUD model and attaches it to whichever player is on screen.
@MainActor
final class PlayerHudHost {
  static let shared = PlayerHudHost()

  private var model: PlayerHudModel?
  private var action: (any Callback<String, Void>)?
  private var view: PlayerHudView?
  private weak var player: AVPlayer?

  func set(model json: String, action: (any Callback<String, Void>)?) {
    self.action = action
    if json.isEmpty {
      model = nil
      view?.removeFromSuperview()
      view = nil
      return
    }
    guard let decoded = try? JSONDecoder().decode(PlayerHudModel.self, from: Data(json.utf8)) else { return }
    model = decoded
    view?.apply(decoded)
  }

  func attach(to controller: AVPlayerViewController, player: AVPlayer) {
    self.player = player
    view?.removeFromSuperview()
    view = nil
    guard let model else { return }
    let hud = PlayerHudView()
    hud.translatesAutoresizingMaskIntoConstraints = false
    controller.view.addSubview(hud)
    NSLayoutConstraint.activate([
      hud.topAnchor.constraint(equalTo: controller.view.topAnchor),
      hud.bottomAnchor.constraint(equalTo: controller.view.bottomAnchor),
      hud.leadingAnchor.constraint(equalTo: controller.view.leadingAnchor),
      hud.trailingAnchor.constraint(equalTo: controller.view.trailingAnchor),
    ])
    hud.onAction = { [weak self] id in self?.action?(id) }
    hud.onSeekFraction = { [weak self] fraction in
      guard let player = self?.player, let item = player.currentItem, item.duration.seconds.isFinite, item.duration.seconds > 0 else { return }
      player.seek(to: CMTime(seconds: fraction * item.duration.seconds, preferredTimescale: 600), toleranceBefore: .zero, toleranceAfter: .zero)
    }
    hud.apply(model)
    PlayerEventSource.shared.onProgress = { [weak hud] fraction in hud?.setProgress(fraction) }
    view = hud
  }

  func detach() {
    view?.removeFromSuperview()
    view = nil
    player = nil
    PlayerEventSource.shared.onProgress = nil
    // The model stays: the app clears it (`set(model: "")`) when the player overlay session ends.
  }
}
