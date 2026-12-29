internal import Foundation
internal import UIKit
internal import AVFoundation
internal import ImageIO
internal import NitroUIRenderer
internal import NitroModules

@MainActor
enum LaunchProbe {
  static var start = ProcessInfo.processInfo.systemUptime
  static var mounted: Int?

  static func snapshot() -> String {
    if mounted == nil { mounted = Int((ProcessInfo.processInfo.systemUptime - start) * 1000) }
    var info = task_vm_info_data_t()
    var count = mach_msg_type_number_t(MemoryLayout.size(ofValue: info) / MemoryLayout<integer_t>.size)
    let capacity = Int(count)
    let result = withUnsafeMutablePointer(to: &info) { pointer in
      pointer.withMemoryRebound(to: integer_t.self, capacity: capacity) {
        task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), $0, &count)
      }
    }
    let memory = result == KERN_SUCCESS ? "\(info.phys_footprint / 1_048_576) MiB" : L10n.text("Unavailable")
    return L10n.text("Launch to mount · {ms} ms", ["ms": String(mounted ?? 0)]) + "\n"
      + L10n.text("Memory footprint · {size}", ["size": memory])
  }
}

/// Native services for Suzaku: secure storage, the offline cache, media presentation and
/// the phone import pickers. Blocking work runs off the
/// JavaScript thread and every UIKit presentation hops to the main actor.
final class HybridSuzakuNative: HybridSuzakuNativeSpec {
  private var motionObserver: NSObjectProtocol?
  private var textObserver: NSObjectProtocol?
  private var backgroundObserver: NSObjectProtocol?

  deinit {
    if let backgroundObserver { NotificationCenter.default.removeObserver(backgroundObserver) }
    if let motionObserver { NotificationCenter.default.removeObserver(motionObserver) }
    if let textObserver { NotificationCenter.default.removeObserver(textObserver) }
    Task { @MainActor in WorkspaceGestures.stopAccessObserver() }
  }

  override init() throws {
    try super.init()
    Task { @MainActor in
      KeyboardSupport.install()
      let device = UIDevice.current
      let candidate = DeviceIdentity.sanitizeHeaderValue(device.name, maxLength: 64)
      DeviceIdentity.shared.updateDeviceName(candidate.isEmpty ? device.model : candidate)
    }
  }

  // ---- Secure storage ----

  func getSecret(key: String) throws -> any Promise<String> {
    return .async { try SuzakuErrors.wrap { try SecretStore.get(key: key) ?? "" } }
  }

  func setSecret(key: String, value: String) throws -> any Promise<Bool> {
    if key == L10n.channelKey {
      L10n.select(value)
      return .async { true }
    }
    return .async { try SuzakuErrors.wrap { try SecretStore.set(key: key, value: value) } }
  }

  func deleteSecret(key: String) throws -> any Promise<Bool> {
    return .async { try SuzakuErrors.wrap { try SecretStore.delete(key: key) } }
  }

  // ---- Offline cache ----

  func writeCacheFile(relPath: String, base64Data: String) throws -> any Promise<Bool> {
    return .async { try SuzakuErrors.wrap { try OfflineCache.write(relPath: relPath, base64: base64Data) } }
  }

  func readCacheFile(relPath: String) throws -> any Promise<String> {
    return .async { try SuzakuErrors.wrap { try OfflineCache.read(relPath: relPath) } }
  }

  func readCacheBytes(relPath: String) throws -> any Promise<ArrayBuffer> {
    .async {
      try SuzakuErrors.wrap {
        let data = try OfflineCache.readBytes(relPath: relPath)
        return try ArrayBuffer.copy(data: data)
      }
    }
  }

  func writeCacheBytes(relPath: String, source: any Callback<(), ArrayBuffer>) throws -> any Promise<Bool> {
    // Take ownership before leaving the JS call.
    let data = try source.callSync().toData(copyIfNeeded: true)
    return .async { try SuzakuErrors.wrap { try OfflineCache.write(relPath: relPath, data: data) } }
  }

  func hasCacheFile(relPath: String) throws -> any Promise<Bool> {
    return .async { try SuzakuErrors.wrap { try OfflineCache.has(relPath: relPath) } }
  }

  func deleteCacheFile(relPath: String) throws -> any Promise<Bool> {
    return .async {
      if relPath.hasSuffix(".transfer") { await BackgroundUploads.shared.cancel(relPath) }
      return try SuzakuErrors.wrap { try OfflineCache.delete(relPath: relPath) }
    }
  }

  func downloadToCache(url: String, bearerToken: String, relPath: String) throws -> any Promise<Double> {
    return .async {
      try await SuzakuErrors.wrapAsync {
        let destination = try OfflineCache.fileURL(relPath: relPath)
        let bytes = try await Downloader.download(urlString: url, bearerToken: bearerToken, to: destination)
        return Double(bytes)
      }
    }
  }

  func getCacheFileUri(relPath: String) throws -> any Promise<String> {
    return .async { try SuzakuErrors.wrap { try OfflineCache.fileURI(relPath: relPath) } }
  }

  func clockTime(milliseconds: Double) throws -> String {
    DateFormatter.localizedString(from: Date(timeIntervalSince1970: milliseconds / 1000), dateStyle: .none, timeStyle: .short)
  }

  func diagnostics() throws -> any Promise<String> {
    .async { await LaunchProbe.snapshot() }
  }

  func getCacheSizeBytes() throws -> any Promise<Double> {
    return .async { Double(await Catalog.shared.size() + OfflineCache.sizeBytes()) }
  }

  func clearCache() throws -> any Promise<Bool> {
    // The catalog holds the offline library, not cached media: clearing the cache keeps it.
    return .async { try OfflineCache.clear() }
  }

  // ---- Media ----

  func presentVideoPlayer(url: String, bearerToken: String, title: String) throws -> any Promise<Bool> {
    return .async {
      try await SuzakuErrors.wrapAsync {
        let source = try VideoSource.prepare(urlString: url, title: title)
        do {
          return try await MediaPresenter.shared.presentVideo(source: source, bearerToken: bearerToken, title: title)
        } catch {
          source.cleanup()
          throw error
        }
      }
    }
  }

  func presentShareSheet(url: String, bearerToken: String, filename: String) throws -> any Promise<Bool> {
    return .async {
      try await SuzakuErrors.wrapAsync {
        let file = try await Downloader.localFile(urlString: url, bearerToken: bearerToken, filename: filename)
        defer { file.cleanup() }
        return try await MediaPresenter.shared.presentShareSheet(fileURL: file.url)
      }
    }
  }

  func saveMediaToPhotos(url: String, bearerToken: String, filename: String, isVideo: Bool) throws -> any Promise<Bool> {
    return .async {
      try await SuzakuErrors.wrapAsync {
        let file = try await Downloader.localFile(urlString: url, bearerToken: bearerToken, filename: filename)
        defer { file.cleanup() }
        try await PhotoLibrarySaver.save(fileURL: file.url, isVideo: isVideo)
        return true
      }
    }
  }

  // ---- Import pickers ----

  func pickPhotoOrVideo() throws -> any Promise<String> {
    return .async {
      try await SuzakuErrors.wrapAsync { try await ImportPickers.shared.pickPhotoOrVideo() }
    }
  }

  func pickDocumentFile() throws -> any Promise<String> {
    return .async {
      try await SuzakuErrors.wrapAsync { try await ImportPickers.shared.pickDocument() }
    }
  }

  // ---- QR code scanner ----

  func scanQrCode() throws -> any Promise<String> {
    return .async {
      try await SuzakuErrors.wrapAsync { try await QrScanner.shared.scan() }
    }
  }

  // ---- System UI ----

  func setSystemBarsHidden(hidden: Bool) throws -> any Promise<Bool> {
    return .async {
      await MainActor.run { SystemUIController.setSystemBarsHidden(hidden) }
    }
  }

  func setStatusBarLight(light: Bool) throws -> any Promise<Bool> {
    return .async {
      await MainActor.run { SystemUIController.setStatusBarLight(light) }
    }
  }

  // ---- Interaction, accessibility & clipboard ----

  func haptic(style: String) throws -> any Promise<Bool> {
    return .async {
      await MainActor.run { SystemUIController.triggerHaptic(style) }
    }
  }

  func copyText(text: String) throws -> any Promise<Bool> {
    return .async {
      await MainActor.run { SystemUIController.copyToPasteboard(text) }
    }
  }

  func dismissKeyboard() throws -> any Promise<Bool> {
    return .async {
      await MainActor.run { SystemUIController.dismissKeyboard() }
    }
  }

  func isReduceMotionEnabled() throws -> any Promise<Bool> {
    return .async {
      await MainActor.run { SystemUIController.isReduceMotionEnabled() }
    }
  }
}

/// Turns any thrown error into a `RuntimeError` with a readable message, so JavaScript sees
/// `localizedDescription` rather than an `NSError` dump.
enum SuzakuErrors {
  static func message(_ error: any Error) -> RuntimeError {
    if let runtime = error as? RuntimeError { return runtime }
    return RuntimeError(error.localizedDescription)
  }

  static func wrap<T>(_ body: () throws -> T) throws -> T {
    do { return try body() } catch { throw message(error) }
  }

  static func wrapAsync<T>(_ body: () async throws -> T) async throws -> T {
    do { return try await body() } catch { throw message(error) }
  }
}

/// The recognizer belongs to this mounted media surface, never to the whole window.
private final class MediaPinch: UIPinchGestureRecognizer {
  var handler: (any Callback<(Double, Bool, Double, Double), Void>)?

  private var focus = CGPoint.zero
  @objc func updateScale() {
    if let view, (state == .began || state == .changed), numberOfTouches >= 2 {
      let p = location(in: view)
      focus = CGPoint(x: p.x - view.bounds.midX, y: p.y - view.bounds.midY)
    }
    let x = Double(focus.x), y = Double(focus.y)
    switch state {
    case .began, .changed: try? handler?.callSync((Double(scale), false, x, y))
    case .ended: try? handler?.callSync((Double(scale), true, x, y))
    case .cancelled, .failed: try? handler?.callSync((1, true, x, y))
    default: break
    }
  }
}

/// NitroUI extends form content for the keyboard, but leaves the focused row behind it.
private final class InputVisibility: NSObject {
  private weak var field: UITextField?

  init(_ field: UITextField) {
    self.field = field
    super.init()
    NotificationCenter.default.addObserver(
      self, selector: #selector(reveal), name: UIResponder.keyboardDidChangeFrameNotification, object: nil
    )
  }

  @objc func reveal() {
    guard let field, field.isFirstResponder, let window = field.window else { return }
    var ancestor = field.superview
    while let view = ancestor, !(view is UIScrollView) { ancestor = view.superview }
    guard let scroll = ancestor as? UIScrollView else { return }
    let bottom = field.convert(field.bounds, to: window).maxY
    let overlap = bottom + 72 - window.keyboardLayoutGuide.layoutFrame.minY
    let limit = scroll.contentSize.height - scroll.bounds.height + scroll.adjustedContentInset.bottom
    let offset = min(limit, scroll.contentOffset.y + overlap)
    guard offset > scroll.contentOffset.y else { return }
    scroll.setContentOffset(CGPoint(x: scroll.contentOffset.x, y: offset), animated: !UIAccessibility.isReduceMotionEnabled)
  }
}

extension HybridSuzakuNative {
  func configureInput(view: any HybridViewSpec, placeholder: String, secure: Bool, address: Bool, onReturn: (any Callback<(), Void>)?) throws {
    _ = MainActor.assumeIsolated { KeyboardSupport.prepare(view.view) }
    let color = UIColor { traits in
      traits.userInterfaceStyle == .dark ? UIColor(white: 0.75, alpha: 1) : UIColor(white: 0.36, alpha: 1)
    }
    if let textView = view.view as? UITextView {
      if !placeholder.isEmpty { textView.accessibilityLabel = placeholder }
      for subview in textView.subviews {
        if let label = subview as? UILabel {
          label.textColor = color
        }
      }
      return
    }
    guard let field = view.view as? UITextField else { return }
    let visibility = InputVisibility(field)
    field.addAction(UIAction(identifier: .init("suzaku.reveal")) { _ in visibility.reveal() }, for: .editingDidBegin)
    field.addAction(UIAction(identifier: .init("suzaku.dismiss")) { [weak field] _ in
      field?.resignFirstResponder()
      if let onReturn { try? onReturn.callSync() }
    }, for: .primaryActionTriggered)
    field.font = UIFontMetrics(forTextStyle: .body).scaledFont(for: .systemFont(ofSize:17), maximumPointSize:26)
    field.adjustsFontForContentSizeCategory = true
    field.isSecureTextEntry = secure
    if secure || address {
      field.textContentType = secure ? .oneTimeCode : .URL
      field.keyboardType = secure ? .asciiCapable : .URL
      field.autocorrectionType = .no
      field.autocapitalizationType = .none
      field.spellCheckingType = .no
    }
    guard !placeholder.isEmpty else { return }
    field.accessibilityLabel = placeholder
    field.attributedPlaceholder = NSAttributedString(string: placeholder, attributes: [.foregroundColor: color, .font: field.font ?? UIFont.systemFont(ofSize:17)])
  }

  func setSymbol(view: any HybridViewSpec, name: String, points: Double, red: Double, green: Double, blue: Double, alpha: Double) throws {
    let host = view.view
    let symbol: UIImageView
    if let existing = host.subviews.first as? UIImageView {
      symbol = existing
    } else {
      symbol = UIImageView(frame: host.bounds)
      symbol.autoresizingMask = [.flexibleWidth, .flexibleHeight]
      symbol.contentMode = .center
      symbol.isAccessibilityElement = false
      host.addSubview(symbol)
    }
    let config = UIImage.SymbolConfiguration(pointSize: points, weight: points < 14 ? .semibold : .medium)
    symbol.image = UIImage(systemName: name, withConfiguration: config)
    symbol.tintColor = UIColor(red: red / 255, green: green / 255, blue: blue / 255, alpha: alpha)
  }

  func setModal(view: any HybridViewSpec, modal: Bool) throws {
    view.view.accessibilityViewIsModal = modal
  }

  func configureButton(view: any HybridViewSpec, label: String, selected: Bool, disabled: Bool) throws {
    let control = view.view
    if let feedback = control.gestureRecognizers?.first(where: { $0 is TouchHighlight }) {
      feedback.isEnabled = !disabled
    } else if !disabled {
      let feedback = TouchHighlight(target: nil, action: nil)
      feedback.cancelsTouchesInView = false
      feedback.delaysTouchesEnded = false
      control.addGestureRecognizer(feedback)
    }
    control.isAccessibilityElement = !label.isEmpty
    control.accessibilityLabel = label.isEmpty ? nil : label
    control.accessibilityTraits = selected ? [.button, .selected] : .button
    if disabled { control.accessibilityTraits.insert(.notEnabled) }
  }

  func setPinchHandler(view: any HybridViewSpec, onPinch: (any Callback<(Double, Bool, Double, Double), Void>)?) throws {
    let host = view.view
    for case let pinch as MediaPinch in host.gestureRecognizers ?? [] {
      pinch.handler = nil
      host.removeGestureRecognizer(pinch)
    }
    if let onPinch {
      let pinch = MediaPinch(target: nil, action: nil)
      pinch.addTarget(pinch, action: #selector(MediaPinch.updateScale))
      pinch.handler = onPinch
      host.addGestureRecognizer(pinch)
    }
  }

  func observeTextScale(onChange: (any Callback<Double, Void>)?) throws {
    if let observer = textObserver { NotificationCenter.default.removeObserver(observer) }
    textObserver = nil
    guard let onChange else { return }
    let update = {
      onChange(Double(UIFont.preferredFont(forTextStyle: .body).pointSize) / 17.0)
    }
    textObserver = NotificationCenter.default.addObserver(
      forName: UIContentSizeCategory.didChangeNotification, object: nil, queue: .main
    ) { _ in update() }
    update()
  }
}

extension HybridSuzakuNative {
  func demoVideo(index: Double) throws -> any Promise<String> {
    return .async {
      guard (0...5).contains(index), index.rounded() == index else { return "" }
      let name = "study-\(Int(index))"
      guard let source = Bundle.main.url(forResource: name, withExtension: "mp4") else { return "" }
      let target = try OfflineCache.fileURL(relPath: "sample/\(name).mp4")
      if !OfflineCache.isRegularFile(target) {
        try OfflineCache.ensureParent(of: target)
        try Data(contentsOf: source).write(to: target, options: .atomic)
      }
      return target.absoluteString
    }
  }

  func sharedFiles() throws -> any Promise<String> {
    return .async { try SharedInbox.names() }
  }

  func readSharedFile(name: String) throws -> any Promise<String> {
    return .async {
      try ImportPayload.json(fileURL: SharedInbox.file(name), suggestedName: SharedInbox.displayName(name), type: nil, move: true)
    }
  }

  func removeSharedFile(name: String) throws -> any Promise<Bool> {
    return .async {
      try FileManager.default.removeItem(at: SharedInbox.file(name))
      return true
    }
  }
}

// Passive tracking leaves the tap, scroll and back recognizers in charge of recognition.
private final class TouchHighlight: UIGestureRecognizer {
  private var start = CGPoint.zero
  private var original: Float?
  override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent) {
    // A second finger (e.g. pinch) must cancel highlight without overwriting `original`,
    // otherwise lifting both fingers leaves the view permanently stuck dimmed.
    if original != nil || touches.count > 1 || (event.allTouches?.count ?? 0) > 1 {
      finish()
      return
    }
    guard let view, let touch = touches.first else { return }
    start = touch.location(in: view)
    original = view.layer.opacity
    view.layer.opacity *= 0.68
  }
  override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent) {
    guard let point = touches.first?.location(in: view) else { return }
    if hypot(point.x - start.x, point.y - start.y) > 9 { finish() }
  }
  override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent) { finish() }
  override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent) { finish() }
  override func reset() { restore(); super.reset() }
  private func finish() { restore(); state = .failed }
  private func restore() { if let original { view?.layer.opacity = original }; original = nil }
}

private final class LoopView: UIView {
  override class var layerClass: AnyClass { AVPlayerLayer.self }
  private let player = AVQueuePlayer()
  private var looper: AVPlayerLooper?
  private var source: VideoSource?
  func play(_ url: String, token: String) throws {
    let media = try VideoSource.prepare(urlString: url, title: "")
    source = media
    let headers = Downloader.headers(bearerToken: token)
    let options = media.url.isFileURL || headers.isEmpty ? nil : ["AVURLAssetHTTPHeaderFieldsKey": headers]
    let asset = AVURLAsset(url: media.url, options: options)
    player.isMuted = true
    looper = AVPlayerLooper(player: player, templateItem: AVPlayerItem(asset: asset))
    (layer as? AVPlayerLayer)?.player = player
    player.play()
  }
  func stop() {
    player.pause()
    looper?.disableLooping()
    player.removeAllItems()
    source?.cleanup()
    source = nil
    removeFromSuperview()
  }
}

extension HybridSuzakuNative {
  func transferThumbnail(view: any HybridViewSpec, path: String, percent: Double) throws {
    guard path.hasPrefix("uploads/"), path.hasSuffix(".transfer"),
          let url = try? OfflineCache.fileURL(relPath: path),
          UUID(uuidString: url.deletingPathExtension().lastPathComponent) != nil else { return }
    let host = view.view
    let tile = host.subviews.compactMap { $0 as? UploadTile }.first ?? UploadTile(frame: host.bounds)
    tile.ring.isHidden = percent < 0
    tile.ring.strokeEnd = max(0,min(1,percent/100))
    if tile.superview == nil { host.addSubview(tile) }
    guard tile.path != path else { return }
    tile.path = path
    tile.image.image = UIImage(systemName: "doc.fill")
    DispatchQueue.global(qos: .utility).async { [weak tile] in
      guard OfflineCache.isRegularFile(url),
            let source = CGImageSourceCreateWithURL(url as CFURL, nil),
            let image = CGImageSourceCreateThumbnailAtIndex(source, 0, [
              kCGImageSourceCreateThumbnailFromImageAlways: true,
              kCGImageSourceCreateThumbnailWithTransform: true,
              kCGImageSourceThumbnailMaxPixelSize: 144,
            ] as CFDictionary) else { return }
      DispatchQueue.main.async { [weak tile] in
        if tile?.path == path { tile?.image.image = UIImage(cgImage: image) }
      }
    }
  }

  func previewThumbnail(view: any HybridViewSpec, relPath: String) throws {
    guard let held = view.view.subviews.compactMap({ $0 as? MediaMenu }).first?.preview,
          relPath.hasPrefix("libraries/"), relPath.contains("/thumbnail/") else { return }
    let url = try OfflineCache.fileURL(relPath: relPath)
    DispatchQueue.global(qos: .userInitiated).async { [weak held] in
      guard OfflineCache.isRegularFile(url),
            let source = CGImageSourceCreateWithURL(url as CFURL, nil),
            let image = CGImageSourceCreateThumbnailAtIndex(source, 0, [
              kCGImageSourceCreateThumbnailFromImageAlways: true,
              kCGImageSourceCreateThumbnailWithTransform: true,
              kCGImageSourceShouldCacheImmediately: true,
              kCGImageSourceThumbnailMaxPixelSize: 1080,
            ] as CFDictionary) else { return }
      DispatchQueue.main.async { [weak held] in
        (held?.view as? UIImageView)?.image = UIImage(cgImage: image)
      }
    }
  }

  func setLoop(view: any HybridViewSpec, url: String, bearerToken: String) throws {
    if let menu = view.view.subviews.compactMap({ $0 as? MediaMenu }).first {
      guard let preview = menu.preview, !UIAccessibility.isReduceMotionEnabled else { return }
      try preview.play(url, token: bearerToken)
      return
    }
    let host = view.view
    for case let loop as LoopView in host.subviews { loop.stop() }
    guard !url.isEmpty, !UIAccessibility.isReduceMotionEnabled else { return }
    let loop = LoopView(frame: host.bounds)
    loop.autoresizingMask = [.flexibleWidth, .flexibleHeight]
    loop.isUserInteractionEnabled = false
    try loop.play(url, token: bearerToken)
    host.addSubview(loop)
  }

  func configureMenu(view: any HybridViewSpec, options: String, action: (any Callback<String,Void>)?) throws {
    let host = view.view
    for case let button as MenuButton in host.subviews { button.removeFromSuperview() }
    guard let action, let model = try? JSONDecoder().decode(MenuOptions.self, from: Data(options.utf8)) else { return }
    let button = MenuButton(frame: host.bounds)
    button.autoresizingMask = [.flexibleWidth, .flexibleHeight]
    button.accessibilityLabel = model.label ?? model.title
    button.accessibilityValue = model.selected
    button.showsMenuAsPrimaryAction = true
    button.preferredMenuElementOrder = .fixed
    func choice(_ label:String) -> UIAction {
      var attributes: UIMenuElement.Attributes = label == model.destructive ? .destructive : []
      if model.disabled?.contains(label) == true { attributes.insert(.disabled) }
      return UIAction(title: label, attributes: attributes,
               state: label == model.selected ? .on : .off) { _ in action(label) }
    }
    var entries = [UIMenuElement]()
    for label in model.choices {
      if label == model.destructive { continue }
      if let group = model.groups?.first(where: { $0.choices.contains(label) }) {
        if label == group.choices.first {
          entries.append(UIMenu(title: group.title, children: group.choices.map(choice)))
        }
      } else {
        entries.append(choice(label))
      }
    }
    if let last = model.destructive, model.choices.contains(last) {
      entries.append(UIMenu(options: .displayInline, children: [choice(last)]))
    }
    button.menu = UIMenu(title: model.title, children: entries)
    host.isUserInteractionEnabled = true
    host.addSubview(button)
  }

  func configureMedia(view: any HybridViewSpec, favorite: Bool, action: (any Callback<String, Void>)?) throws {
    let host = view.view
    for interaction in host.interactions where interaction is UIContextMenuInteraction { host.removeInteraction(interaction) }
    for case let helper as MediaMenu in host.subviews { helper.removeFromSuperview() }
    guard let action else { host.accessibilityCustomActions = nil; return }
    let helper = MediaMenu()
    helper.favorite = favorite
    helper.action = action
    helper.isHidden = true
    host.addSubview(helper)
    host.addInteraction(UIContextMenuInteraction(delegate: helper))
    view.view.accessibilityCustomActions = ["Select", favorite ? "Unfavorite" : "Favorite", "Rate", "More actions"].map { name in
      UIAccessibilityCustomAction(name: L10n.text(name)) { _ in action(name); return true }
    }
  }

  func observeMotion(callback: (any Callback<Bool, Void>)?) throws {
    if let motionObserver { NotificationCenter.default.removeObserver(motionObserver) }
    motionObserver = nil
    guard let callback else { return }
    motionObserver = NotificationCenter.default.addObserver(
      forName: UIAccessibility.reduceMotionStatusDidChangeNotification, object: nil, queue: .main
    ) { _ in callback(UIAccessibility.isReduceMotionEnabled) }
    callback(UIAccessibility.isReduceMotionEnabled)
  }

  func observeBackground(callback: (any Callback<(), Void>)?) throws {
    if let backgroundObserver { NotificationCenter.default.removeObserver(backgroundObserver) }
    backgroundObserver = nil
    guard let callback else { return }
    backgroundObserver = NotificationCenter.default.addObserver(
      forName: UIApplication.willResignActiveNotification, object: nil, queue: .main
    ) { _ in try? callback.callSync() }
  }

  func observePlayer(callback: (any Callback<String, Void>)?) throws {
    MainActor.assumeIsolated { PlayerEventSource.shared.callback = callback }
  }

  func setPlayerHud(model: String, action: (any Callback<String, Void>)?) throws {
    MainActor.assumeIsolated { PlayerHudHost.shared.set(model: model, action: action) }
  }

  func supportsMenus() throws -> Bool { true }
  func supportsSymbols() throws -> Bool { true }

  func configurePaste(view: any HybridViewSpec, onLink: (any Callback<String,Void>)?) throws {
    let host = view.view
    for case let target as LinkPasteTarget in host.subviews { target.removeFromSuperview() }
    guard let onLink else { return }
    let target = LinkPasteTarget(frame: host.bounds)
    target.autoresizingMask = [.flexibleWidth,.flexibleHeight]
    target.receive = onLink
    target.pasteConfiguration = UIPasteConfiguration(forAccepting: NSString.self)
    let config = UIPasteControl.Configuration()
    config.displayMode = .iconAndLabel
    config.baseBackgroundColor = UIColor(red: 182/255, green: 49/255, blue: 28/255, alpha: 1)
    config.baseForegroundColor = .white
    let button = UIPasteControl(configuration: config)
    button.frame = target.bounds
    button.autoresizingMask = [.flexibleWidth,.flexibleHeight]
    button.accessibilityLabel = L10n.text("Paste pairing link")
    button.target = target
    target.install(button)
    host.addSubview(target)
  }

  func deviceIdentity() throws -> String {
    return DeviceIdentity.shared.json()
  }

}

private final class UploadTile: UIView {
  let ring = CAShapeLayer()
  let image = UIImageView()
  var path = ""
  override init(frame: CGRect) {
    super.init(frame: frame)
    autoresizingMask = [.flexibleWidth, .flexibleHeight]
    image.frame = CGRect(x: 6, y: 6, width: 36, height: 36)
    image.contentMode = .scaleAspectFill
    image.layer.cornerRadius = 18
    image.clipsToBounds = true
    addSubview(image)
    ring.path = UIBezierPath(arcCenter: CGPoint(x:24,y:24), radius:22, startAngle: -.pi/2, endAngle: 1.5 * .pi, clockwise: true).cgPath
    ring.fillColor = UIColor.clear.cgColor
    ring.strokeColor = tintColor.cgColor
    ring.lineWidth = 3
    ring.lineCap = .round
    layer.addSublayer(ring)
  }
  required init?(coder: NSCoder) { nil }
  override func tintColorDidChange() {
    super.tintColorDidChange()
    ring.strokeColor = tintColor.cgColor
  }
}

private final class MenuButton: UIButton {}
private struct MenuOptions: Decodable {
  struct Group: Decodable {
    let title: String
    let choices: [String]
  }
  let groups: [Group]?
  let disabled: [String]?
  let title: String
  /// Spoken name of the button that opens the menu; defaults to the title.
  let label: String?
  let choices: [String]
  let selected, destructive: String?
}

private final class LinkPasteTarget: UIView {
  private let hint = UIButton(type: .system)
  private weak var pasteButton: UIPasteControl?
  func install(_ control: UIPasteControl) {
    pasteButton = control
    addSubview(control)
    hint.frame = bounds
    hint.autoresizingMask = [.flexibleWidth, .flexibleHeight]
    hint.configuration = .tinted()
    hint.setTitle(L10n.text("Enter link"), for: .normal)
    hint.addTarget(self, action: #selector(enterLink), for: .touchUpInside)
    addSubview(hint)
    for name in [UIApplication.didBecomeActiveNotification, UIPasteboard.changedNotification] {
      NotificationCenter.default.addObserver(self, selector: #selector(refresh), name: name, object: nil)
    }
    refresh()
  }
  @objc private func enterLink() {
    guard var presenter = window?.rootViewController else { return }
    while let next = presenter.presentedViewController { presenter = next }
    let alert = UIAlertController(title: L10n.text("Enter pairing link"), message: nil, preferredStyle: .alert)
    alert.addTextField { field in
      field.placeholder = "suzaku://…"
      field.isSecureTextEntry = true
      field.keyboardType = .URL
      field.autocapitalizationType = .none
      field.autocorrectionType = .no
    }
    alert.addAction(UIAlertAction(title: L10n.text("Cancel"), style: .cancel))
    alert.addAction(UIAlertAction(title: L10n.text("Continue"), style: .default) { [weak self, weak alert] _ in
      self?.receive?(alert?.textFields?.first?.text ?? "")
    })
    presenter.present(alert, animated: true)
  }

  // Only inspect advertised types. UIPasteControl owns access to the text.
  @objc private func refresh() {
    let available = UIPasteboard.general.hasStrings
    hint.isHidden = available
    pasteButton?.isHidden = !available
  }

  var receive: (any Callback<String,Void>)?
  override func paste(itemProviders: [NSItemProvider]) {
    guard let item = itemProviders.first else { return }
    item.loadObject(ofClass: NSString.self) { [weak self] object, _ in
      let value = (object as? String) ?? ""
      DispatchQueue.main.async { self?.receive?(value) }
    }
  }
}

// Only the held tile may request a movie. Never create players while scrolling.
private final class HeldMedia: UIViewController {
  private var loop: LoopView?

  func play(_ url: String, token: String) throws {
    loop?.stop()
    let player = LoopView(frame: view.bounds)
    player.autoresizingMask = [.flexibleWidth, .flexibleHeight]
    try player.play(url, token: token)
    view.addSubview(player)
    loop = player
  }

  override func viewDidDisappear(_ animated: Bool) {
    super.viewDidDisappear(animated)
    loop?.stop()
    loop = nil
  }
}

private final class MediaMenu: UIView, UIContextMenuInteractionDelegate {
  var favorite = false
  weak var preview: HeldMedia?

  func contextMenuInteraction(_ interaction: UIContextMenuInteraction,
                              willPerformPreviewActionForMenuWith configuration: UIContextMenuConfiguration,
                              animator: any UIContextMenuInteractionCommitAnimating) {
    animator.addCompletion { [weak self] in self?.action?("Open") }
  }

  var action: (any Callback<String,Void>)?
  func contextMenuInteraction(_ interaction: UIContextMenuInteraction, configurationForMenuAtLocation point: CGPoint) -> UIContextMenuConfiguration? {
    guard let action else { return nil }
    return UIContextMenuConfiguration(identifier:nil, previewProvider: { [weak self, weak host = interaction.view] in
      guard let self, let host, host.bounds.width > 0, host.bounds.height > 0,
            host.bounds.width / host.bounds.height < 4 else { return nil }
      // Use the decoded image, without selection overlays or the grid's crop. The
      // held cell alone can then refine it from the encoded thumbnail in the cache.
      func media(in view: UIView) -> UIImage? {
        if let image = (view as? UIImageView)?.image, view.bounds.width > 28 { return image }
        for child in view.subviews {
          if let image = media(in: child) { return image }
        }
        return nil
      }
      guard let image = media(in: host) else { return nil }
      let held = HeldMedia()
      held.preferredContentSize = AVMakeRect(aspectRatio: image.size, insideRect: CGRect(x:0, y:0, width:300, height:360)).size
      held.view = UIImageView(image: image)
      held.view.contentMode = .scaleAspectFit
      held.view.backgroundColor = .black
      self.preview = held
      action("Preview")
      return held
    }) { [favorite] _ in
      // `label` is the command name JavaScript matches on; only the title is translated.
      func command(_ label: String, _ icon: String, _ destructive: Bool = false) -> UIAction {
        UIAction(title:L10n.text(label), image:UIImage(systemName:icon), attributes:destructive ? .destructive : []) { _ in action(label) }
      }
      return UIMenu(children:[
        command("Select","checkmark.circle"), command(favorite ? "Unfavorite" : "Favorite", favorite ? "heart.slash" : "heart"),
        UIMenu(title:L10n.text("Rate"), image:UIImage(systemName:"star"), children:(1...5).map { command(String($0)+($0 == 1 ? " star" : " stars"),"star") } + [command("Clear rating", "star.slash")]),
        command("Add to folder","folder.badge.plus"), command("Share","square.and.arrow.up"),
        command("Move to Trash","trash",true)
      ])
    }
  }
}

private struct ChoiceSheet: Decodable, Sendable {
  let title, message, destructive, cancel: String
  let choices: [String]

  @MainActor func show() async throws -> String {
    let host = try TopViewController.require()
    let style: UIAlertController.Style = host.traitCollection.userInterfaceIdiom == .pad ? .alert : .actionSheet
    let sheet = UIAlertController(title: title, message: message.isEmpty ? nil : message, preferredStyle: style)
    return try await withCheckedThrowingContinuation { continuation in
      @MainActor func add(_ label: String, _ style: UIAlertAction.Style) {
        sheet.addAction(UIAlertAction(title: label, style: style) { [weak sheet] _ in
          let value = style == .cancel ? "" : label
          if let transition = sheet?.transitionCoordinator {
            transition.animate(alongsideTransition: nil) { _ in continuation.resume(returning: value) }
          } else {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.38) { continuation.resume(returning: value) }
          }
        })
      }
      for label in choices { add(label, label == destructive ? .destructive : .default) }
      add(cancel, .cancel)
      do { try TopViewController.present(sheet) } catch { continuation.resume(throwing: error) }
    }
  }
}

extension HybridSuzakuNative {
  func choose(options: String) throws -> any Promise<String> {
    .async {
      let sheet = try JSONDecoder().decode(ChoiceSheet.self, from: Data(options.utf8))
      return try await sheet.show()
    }
  }

  // ---- Inline video player & platform gesture/accessibility bridge ----

  func mountInlineVideo(
    view: any HybridViewSpec,
    session: String,
    url: String,
    bearerToken: String,
    title: String,
    options: String,
    event: any Callback<String, Void>
  ) throws -> any Promise<Bool> {
    let hostView = view.view
    return .async {
      try await SuzakuErrors.wrapAsync {
        try await InlineVideoPlayer.shared.mount(
          hostView: hostView,
          session: session,
          url: url,
          bearerToken: bearerToken,
          title: title,
          optionsJson: options,
          event: event
        )
      }
    }
  }

  func controlInlineVideo(session: String, command: String) throws -> any Promise<Bool> {
    return .async {
      await InlineVideoPlayer.shared.control(session: session, commandJson: command)
    }
  }

  func unmountInlineVideo(session: String) throws -> any Promise<Bool> {
    return .async {
      await InlineVideoPlayer.shared.unmount(session: session)
    }
  }

  func setPointTap(view: any HybridViewSpec, tap: (any Callback<(Double, Double), Void>)?) throws {
    let host = view.view
    MainActor.assumeIsolated { WorkspaceGestures.setPointTap(view: host, tap: tap) }
  }

  func setEdgeDrag(
    view: any HybridViewSpec,
    edge: String,
    width: Double,
    change: (any Callback<(String, Double, Double), Void>)?
  ) throws {
    let host = view.view
    MainActor.assumeIsolated { WorkspaceGestures.setEdgeDrag(view: host, edge: edge, width: width, change: change) }
  }

  func setTimelineInput(
    view: any HybridViewSpec,
    change: (any Callback<(String, Double), Void>)?
  ) throws {
    let host = view.view
    MainActor.assumeIsolated { WorkspaceGestures.setTimelineInput(view: host, change: change) }
  }

  func setBackHandler(view: any HybridViewSpec, onBack: (any Callback<(), Void>)?) throws {
    let host = view.view
    MainActor.assumeIsolated { WorkspaceGestures.setBackHandler(view: host, onBack: onBack) }
  }

  func lastTouchPoint(view: any HybridViewSpec) throws -> String {
    WorkspaceGestures.lastTouchPoint(for: view.view)
  }

  func setKeyCommandHandler(view: any HybridViewSpec, onKey: (any Callback<String, Void>)?) throws {
    let host = view.view
    MainActor.assumeIsolated { WorkspaceGestures.setKeyCommandHandler(view: host, onKey: onKey) }
  }

  func getScreenBrightness() throws -> any Promise<Double> {
    return .async {
      await MainActor.run { SystemUIController.getScreenBrightness() }
    }
  }

  func setScreenBrightness(value: Double) throws -> any Promise<Bool> {
    return .async {
      await MainActor.run { SystemUIController.setScreenBrightness(value) }
    }
  }

  func getMediaVolume() throws -> any Promise<Double> {
    return .async {
      await MainActor.run { SystemUIController.getMediaVolume() }
    }
  }

  func setMediaVolume(value: Double) throws -> any Promise<Bool> {
    return .async {
      await MainActor.run { SystemUIController.setMediaVolume(value) }
    }
  }

  func observeAccess(callback: (any Callback<String, Void>)?) throws {
    MainActor.assumeIsolated { WorkspaceGestures.observeAccess(callback: callback) }
  }
}
