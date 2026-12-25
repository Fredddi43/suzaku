internal import Foundation
internal import NitroModules
internal import UIKit

/// Platform gesture and accessibility registrations for the Studio workspace on iOS:
/// point-bearing single tap, edge drawer drag, timeline touch + adjustable accessibility surface,
/// focused Back / Escape handler, and accessibility preference observer.
@MainActor
enum WorkspaceGestures {
  private final class BackEntry {
    weak var view: UIView?
    let onBack: any Callback<(), Void>
    init(view: UIView, onBack: any Callback<(), Void>) {
      self.view = view
      self.onBack = onBack
    }
  }

  private final class KeyCommandEntry {
    weak var view: UIView?
    let onKey: any Callback<String, Void>
    init(view: UIView, onKey: any Callback<String, Void>) {
      self.view = view
      self.onKey = onKey
    }
  }

  private static var accessObservers: [NSObjectProtocol] = []
  private static var lastAccessJson: String?
  private static var backEntries: [BackEntry] = []
  private static var keyCommandEntries: [KeyCommandEntry] = []

  private nonisolated static let touchStartLock = NSLock()
  private nonisolated(unsafe) static var lastTouchStart: (viewId: ObjectIdentifier, x: Double, y: Double)?

  nonisolated static func recordTouchStart(view: UIView, point: CGPoint) {
    let x = Double(point.x), y = Double(point.y)
    guard x.isFinite, y.isFinite else { return }
    let viewId = ObjectIdentifier(view)
    touchStartLock.lock()
    lastTouchStart = (viewId: viewId, x: x, y: y)
    touchStartLock.unlock()
  }

  nonisolated static func lastTouchPoint(for view: UIView) -> String {
    let viewId = ObjectIdentifier(view)
    touchStartLock.lock()
    let hit = lastTouchStart
    touchStartLock.unlock()
    guard let hit, hit.viewId == viewId else { return "" }
    return "\(hit.x),\(hit.y)"
  }

  // ---- Point Tap ----

  static func setPointTap(view: UIView, tap: (any Callback<(Double, Double), Void>)?) {
    for case let existing as PointTapRecognizer in view.gestureRecognizers ?? [] {
      existing.onTap = nil
      view.removeGestureRecognizer(existing)
    }
    guard let tap else { return }
    let recognizer = PointTapRecognizer(target: nil, action: nil)
    recognizer.onTap = tap
    view.addGestureRecognizer(recognizer)
  }

  // ---- Edge Drag ----

  static func setEdgeDrag(
    view: UIView,
    edge: String,
    width: Double,
    change: (any Callback<(String, Double, Double), Void>)?
  ) {
    for case let existing as EdgeDragRecognizer in view.gestureRecognizers ?? [] {
      existing.onChange = nil
      existing.delegate = nil
      view.removeGestureRecognizer(existing)
    }
    guard let change else { return }
    let normalizedEdge = edge.lowercased()
    guard (normalizedEdge == "left" || normalizedEdge == "right"), width.isFinite, width > 0 else { return }
    let recognizer = EdgeDragRecognizer(edge: normalizedEdge, bandWidth: CGFloat(width), onChange: change)
    view.addGestureRecognizer(recognizer)
  }

  // ---- Timeline Input ----

  static func setTimelineInput(
    view: UIView,
    change: (any Callback<(String, Double), Void>)?
  ) {
    for case let existing as TimelineInputSurface in view.subviews {
      existing.clear()
      existing.removeFromSuperview()
    }
    guard let change else { return }
    let surface = TimelineInputSurface(frame: view.bounds, onChange: change)
    view.isUserInteractionEnabled = true
    view.addSubview(surface)
  }

  // ---- Back / Escape Handler ----

  static func setBackHandler(view: UIView, onBack: (any Callback<(), Void>)?) {
    backEntries.removeAll { $0.view == nil || $0.view === view }
    guard let onBack else { return }
    backEntries.append(BackEntry(view: view, onBack: onBack))
    SystemUIController.installEscapeSupportIfNeeded()
  }

  static var hasActiveBackHandler: Bool {
    backEntries.removeAll { $0.view == nil }
    return backEntries.contains { entry in
      guard let view = entry.view else { return false }
      return view.window != nil && !view.isHidden && view.alpha > 0.01
    }
  }

  @discardableResult
  static func triggerTopBack() -> Bool {
    backEntries.removeAll { $0.view == nil }
    for entry in backEntries.reversed() {
      guard let view = entry.view, view.window != nil, !view.isHidden, view.alpha > 0.01 else { continue }
      try? entry.onBack.callSync()
      return true
    }
    return false
  }

  // ---- Hardware Key Command Handler ----

  static func setKeyCommandHandler(view: UIView, onKey: (any Callback<String, Void>)?) {
    keyCommandEntries.removeAll { $0.view == nil || $0.view === view }
    guard let onKey else { return }
    keyCommandEntries.append(KeyCommandEntry(view: view, onKey: onKey))
    SystemUIController.installEscapeSupportIfNeeded()
  }

  static var hasActiveKeyCommandHandler: Bool {
    keyCommandEntries.removeAll { $0.view == nil }
    return keyCommandEntries.contains { entry in
      guard let view = entry.view else { return false }
      return view.window != nil && !view.isHidden && view.alpha > 0.01
    }
  }

  @discardableResult
  static func triggerTopKeyCommand(_ key: String) -> Bool {
    keyCommandEntries.removeAll { $0.view == nil }
    for entry in keyCommandEntries.reversed() {
      guard let view = entry.view, view.window != nil, !view.isHidden, view.alpha > 0.01 else { continue }
      try? entry.onKey.callSync(key)
      return true
    }
    return false
  }

  // ---- Accessibility Observer ----

  static func observeAccess(callback: (any Callback<String, Void>)?) {
    for token in accessObservers {
      NotificationCenter.default.removeObserver(token)
    }
    accessObservers = []
    lastAccessJson = nil
    guard let callback else { return }

    let emit = {
      let json = currentAccessJson()
      if json != lastAccessJson {
        lastAccessJson = json
        callback(json)
      }
    }

    let center = NotificationCenter.default
    let names: [Notification.Name] = [
      UIAccessibility.voiceOverStatusDidChangeNotification,
      UIAccessibility.reduceTransparencyStatusDidChangeNotification,
      UIAccessibility.reduceMotionStatusDidChangeNotification,
    ]
    accessObservers = names.map { name in
      center.addObserver(forName: name, object: nil, queue: .main) { _ in
        MainActor.assumeIsolated { emit() }
      }
    }
    emit()
  }

  static func stopAccessObserver() {
    for token in accessObservers {
      NotificationCenter.default.removeObserver(token)
    }
    accessObservers = []
    lastAccessJson = nil
  }

  private static func currentAccessJson() -> String {
    let payload: [String: Any] = [
      "screenReader": UIAccessibility.isVoiceOverRunning,
      "reduceTransparency": UIAccessibility.isReduceTransparencyEnabled,
      "reduceMotion": UIAccessibility.isReduceMotionEnabled,
    ]
    guard let data = try? JSONSerialization.data(withJSONObject: payload),
          let text = String(data: data, encoding: .utf8)
    else {
      return "{\"screenReader\":false,\"reduceTransparency\":false,\"reduceMotion\":false}"
    }
    return text
  }
}

// MARK: - Point Tap Recognizer

@MainActor
private final class PointTapRecognizer: UIGestureRecognizer, UIGestureRecognizerDelegate {
  var onTap: (any Callback<(Double, Double), Void>)?

  private var startPoint: CGPoint = .zero
  private var startTimestamp: TimeInterval = 0
  private var trackingTouch: UITouch?
  private let maxMovePoints: CGFloat = 10
  private let maxHoldSeconds: TimeInterval = 0.30

  override init(target: Any?, action: Selector?) {
    super.init(target: target, action: action)
    cancelsTouchesInView = false
    delaysTouchesBegan = false
    delaysTouchesEnded = false
    delegate = self
  }

  deinit {
    onTap = nil
  }

  private static func isExcludedView(_ target: UIView?) -> Bool {
    var node = target
    while let current = node {
      if current is UIControl || current is UITextField || current is UITextView || current is TimelineInputSurface {
        return true
      }
      node = current.superview
    }
    return false
  }

  override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent) {
    super.touchesBegan(touches, with: event)
    guard let view,
          trackingTouch == nil,
          touches.count == 1,
          (event.allTouches?.count ?? 1) == 1,
          let touch = touches.first,
          !Self.isExcludedView(touch.view)
    else {
      state = .failed
      return
    }
    trackingTouch = touch
    startPoint = touch.location(in: view)
    startTimestamp = touch.timestamp
    WorkspaceGestures.recordTouchStart(view: view, point: startPoint)
  }

  override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent) {
    super.touchesMoved(touches, with: event)
    guard let view, let touch = trackingTouch else {
      state = .failed
      return
    }
    if (event.allTouches?.count ?? 1) > 1 {
      state = .failed
      return
    }
    let current = touch.location(in: view)
    if hypot(current.x - startPoint.x, current.y - startPoint.y) > maxMovePoints {
      state = .failed
    }
  }

  override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent) {
    super.touchesEnded(touches, with: event)
    guard let view, let touch = trackingTouch, touches.contains(touch) else {
      state = .failed
      return
    }
    let elapsed = touch.timestamp - startTimestamp
    let endPoint = touch.location(in: view)
    let moved = hypot(endPoint.x - startPoint.x, endPoint.y - startPoint.y)
    guard elapsed <= maxHoldSeconds, moved <= maxMovePoints, (event.allTouches?.count ?? 1) == 1 else {
      state = .failed
      return
    }
    state = .recognized
    try? onTap?.callSync((Double(endPoint.x), Double(endPoint.y)))
  }

  override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent) {
    super.touchesCancelled(touches, with: event)
    state = .cancelled
  }

  override func reset() {
    trackingTouch = nil
    startPoint = .zero
    startTimestamp = 0
    super.reset()
  }

  func gestureRecognizer(
    _ gestureRecognizer: UIGestureRecognizer,
    shouldRecognizeSimultaneouslyWith otherGestureRecognizer: UIGestureRecognizer
  ) -> Bool {
    true
  }
}

// MARK: - Edge Drag Recognizer

@MainActor
private final class EdgeDragRecognizer: UIPanGestureRecognizer, UIGestureRecognizerDelegate {
  private let edge: String
  private let bandWidth: CGFloat
  private var initialTouchPoint: CGPoint?
  var onChange: (any Callback<(String, Double, Double), Void>)?

  init(
    edge: String,
    bandWidth: CGFloat,
    onChange: any Callback<(String, Double, Double), Void>
  ) {
    self.edge = edge
    self.bandWidth = bandWidth
    self.onChange = onChange
    super.init(target: nil, action: nil)
    maximumNumberOfTouches = 1
    cancelsTouchesInView = true
    delegate = self
    addTarget(self, action: #selector(handlePan))
  }

  deinit {
    onChange = nil
  }

  override func reset() {
    initialTouchPoint = nil
    super.reset()
  }

  @objc private func handlePan() {
    guard let view else { return }
    let dx = Double(translation(in: view).x)
    let vx = Double(velocity(in: view).x)
    switch state {
    case .began:
      try? onChange?.callSync(("begin", dx, vx))
    case .changed:
      try? onChange?.callSync(("change", dx, vx))
    case .ended:
      try? onChange?.callSync(("end", dx, vx))
    case .cancelled, .failed:
      try? onChange?.callSync(("cancel", dx, vx))
    default:
      break
    }
  }

  private func isInsideEdgeBand(_ point: CGPoint, in view: UIView) -> Bool {
    guard view.bounds.width > 0 else { return false }
    if edge == "right" {
      return point.x >= view.bounds.width - bandWidth
    }
    return point.x <= bandWidth
  }

  override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent) {
    super.touchesBegan(touches, with: event)
    if (event.allTouches?.count ?? 1) > 1 {
      state = .failed
    }
  }

  func gestureRecognizer(_ gestureRecognizer: UIGestureRecognizer, shouldReceive touch: UITouch) -> Bool {
    guard let view, state == .possible, numberOfTouches == 0 else { return false }
    let point = touch.location(in: view)
    guard isInsideEdgeBand(point, in: view) else {
      initialTouchPoint = nil
      return false
    }
    initialTouchPoint = point
    return true
  }

  func gestureRecognizerShouldBegin(_ gestureRecognizer: UIGestureRecognizer) -> Bool {
    guard let view else { return false }
    let t = translation(in: view)
    let start = initialTouchPoint ?? {
      let current = location(in: view)
      return CGPoint(x: current.x - t.x, y: current.y - t.y)
    }()
    guard isInsideEdgeBand(start, in: view) else { return false }
    let v = velocity(in: view)
    let ax = abs(v.x) > 0 ? abs(v.x) : abs(t.x)
    let ay = abs(v.y) > 0 ? abs(v.y) : abs(t.y)
    guard ax > 1.15 * ay else { return false }
    let dirX = v.x != 0 ? v.x : t.x
    return edge == "right" ? dirX <= 0 : dirX >= 0
  }

  func gestureRecognizer(
    _ gestureRecognizer: UIGestureRecognizer,
    shouldBeRequiredToFailBy otherGestureRecognizer: UIGestureRecognizer
  ) -> Bool {
    otherGestureRecognizer.view is UIScrollView || otherGestureRecognizer is UIScreenEdgePanGestureRecognizer
  }
}

// MARK: - Timeline Input Surface

@MainActor
private final class TimelineScrubRecognizer: UIGestureRecognizer {
  var onPhase: ((String, CGFloat) -> Void)?
  private var activeTouch: UITouch?

  override init(target: Any?, action: Selector?) {
    super.init(target: target, action: action)
    cancelsTouchesInView = true
  }

  override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent) {
    super.touchesBegan(touches, with: event)
    guard let view else {
      state = .failed
      return
    }
    if let existing = activeTouch {
      state = .cancelled
      onPhase?("cancel", existing.location(in: view).x)
      return
    }
    guard touches.count == 1, let touch = touches.first else {
      state = .failed
      return
    }
    activeTouch = touch
    state = .began
    onPhase?("begin", touch.location(in: view).x)
  }

  override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent) {
    super.touchesMoved(touches, with: event)
    guard let view, let touch = activeTouch, touches.contains(touch) else { return }
    if (event.allTouches?.count ?? 1) > 1 {
      state = .cancelled
      onPhase?("cancel", touch.location(in: view).x)
      return
    }
    state = .changed
    onPhase?("change", touch.location(in: view).x)
  }

  override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent) {
    super.touchesEnded(touches, with: event)
    guard let view, let touch = activeTouch, touches.contains(touch) else { return }
    state = .ended
    onPhase?("end", touch.location(in: view).x)
  }

  override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent) {
    super.touchesCancelled(touches, with: event)
    guard let view, let touch = activeTouch else { return }
    state = .cancelled
    onPhase?("cancel", touch.location(in: view).x)
  }

  override func reset() {
    activeTouch = nil
    super.reset()
  }
}

@MainActor
private final class TimelineInputSurface: UIView, UIGestureRecognizerDelegate {
  private var onChange: (any Callback<(String, Double), Void>)?
  private let scrub = TimelineScrubRecognizer(target: nil, action: nil)
  private var lastFraction: Double = 0

  init(frame: CGRect, onChange: any Callback<(String, Double), Void>) {
    self.onChange = onChange
    super.init(frame: frame)
    autoresizingMask = [.flexibleWidth, .flexibleHeight]
    backgroundColor = .clear
    isOpaque = false
    isUserInteractionEnabled = true
    isAccessibilityElement = true
    accessibilityTraits = [.adjustable]
    accessibilityLabel = L10n.text("Timeline")

    scrub.delegate = self
    scrub.onPhase = { [weak self] phase, x in
      if phase == "begin" {
        let gen = UIImpactFeedbackGenerator(style: .light)
        gen.prepare()
        gen.impactOccurred()
      }
      self?.emit(phase: phase, x: x)
    }
    addGestureRecognizer(scrub)
  }

  override func point(inside point: CGPoint, with event: UIEvent?) -> Bool {
    bounds.insetBy(dx: -8, dy: -6).contains(point)
  }

  func gestureRecognizer(
    _ gestureRecognizer: UIGestureRecognizer,
    shouldRecognizeSimultaneouslyWith otherGestureRecognizer: UIGestureRecognizer
  ) -> Bool {
    false
  }

  func gestureRecognizer(
    _ gestureRecognizer: UIGestureRecognizer,
    shouldBeRequiredToFailBy otherGestureRecognizer: UIGestureRecognizer
  ) -> Bool {
    otherGestureRecognizer is UIPanGestureRecognizer
  }

  @available(*, unavailable)
  required init?(coder: NSCoder) { fatalError() }

  func clear() {
    scrub.onPhase = nil
    onChange = nil
  }

  private func clampedFraction(for x: CGFloat) -> Double {
    guard bounds.width > 0 else { return 0 }
    return min(1.0, max(0.0, Double(x / bounds.width)))
  }

  private func emit(phase: String, x: CGFloat) {
    let fraction = clampedFraction(for: x)
    lastFraction = fraction
    try? onChange?.callSync((phase, fraction))
  }

  private func accessibilityStep() -> Double {
    let durationMs = InlineVideoPlayer.shared.activeDurationMs
    if durationMs > 0 {
      return min(0.25, max(0.01, 10_000.0 / durationMs))
    }
    return 0.05
  }

  private func currentFraction() -> Double {
    InlineVideoPlayer.shared.activeProgressFraction ?? lastFraction
  }

  override var accessibilityValue: String? {
    get { "\(Int(round(currentFraction() * 100)))%" }
    set {}
  }

  override func accessibilityIncrement() {
    let next = min(1.0, max(0.0, currentFraction() + accessibilityStep()))
    lastFraction = next
    try? onChange?.callSync(("end", next))
  }

  override func accessibilityDecrement() {
    let next = min(1.0, max(0.0, currentFraction() - accessibilityStep()))
    lastFraction = next
    try? onChange?.callSync(("end", next))
  }
}
