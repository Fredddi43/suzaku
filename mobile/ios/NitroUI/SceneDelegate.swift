import NitroUIRuntime
import UIKit

/// Forwards `suzaku://` (and legacy `phoenix://`) URLs to the app-local `PhoenixLinking` module. NitroUI's `Linking`
/// can only open URLs, so this is how a pairing link reaches JavaScript. The module observes
/// the notification and buffers a URL that arrives before JavaScript subscribes.
final class SceneDelegate: NitroUISceneDelegate {
  private static let openURLNotification = Notification.Name("PhoenixLinkingOpenURL")

  private var pending = [URL]()

  @objc private func linkingReady() {
    let urls = pending
    pending.removeAll()
    for url in urls { forward(url) }
  }

  override func scene(
    _ scene: UIScene,
    willConnectTo session: UISceneSession,
    options connectionOptions: UIScene.ConnectionOptions
  ) {
    #if targetEnvironment(simulator) && SUZAKU_INBOX_FIXTURE
    // Reproducible large-file test. Use a sparse copy so the fixture adds no bundle weight.
    let fm = FileManager.default
    let inbox = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0].appendingPathComponent("Shared")
    let example = inbox.appendingPathComponent("Studio reel.mp4")
    if let source = Bundle.main.url(forResource: "study-0", withExtension: "mp4"), !fm.fileExists(atPath: inbox.path) {
      try? fm.createDirectory(at: inbox, withIntermediateDirectories: true)
      try? fm.copyItem(at: source, to: example)
      if let file = try? FileHandle(forWritingTo: example) {
        try? file.truncate(atOffset: 33 * 1024 * 1024)
        try? file.close()
      }
    }
    #endif
    NotificationCenter.default.addObserver(self, selector: #selector(linkingReady), name: .init("PhoenixLinkingReady"), object: nil)
    super.scene(scene, willConnectTo: session, options: connectionOptions)
    let accent = UIColor { traits in
      traits.userInterfaceStyle == .dark
        ? UIColor(red: 1, green: 128/255, blue: 102/255, alpha: 1)
        : UIColor(red: 182/255, green: 49/255, blue: 28/255, alpha: 1)
    }
    for window in (scene as? UIWindowScene)?.windows ?? [] { window.tintColor = accent }
    for context in connectionOptions.urlContexts { forward(context.url) }
  }

  override func scene(_ scene: UIScene, openURLContexts URLContexts: Set<UIOpenURLContext>) {
    super.scene(scene, openURLContexts: URLContexts)
    for context in URLContexts { forward(context.url) }
  }

  override func sceneDidBecomeActive(_ scene: UIScene) {
    super.sceneDidBecomeActive(scene)
    // The group identifier is supplied only by builds provisioned for the Share extension.
    guard let group = Bundle.main.object(forInfoDictionaryKey: "SuzakuShareGroup") as? String,
          group == "group.com.lipphardt.suzaku",
          let shared = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group) else { return }
    DispatchQueue.global(qos: .userInitiated).async {
      let fm = FileManager.default
      ShareStaging.sweep(in: shared)
      let source = shared.appendingPathComponent("Incoming", isDirectory: true)
      var target = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        .appendingPathComponent("Shared", isDirectory: true)
      guard let files = try? fm.contentsOfDirectory(at: source, includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey],
                                                   options: .skipsHiddenFiles), !files.isEmpty else { return }
      try? fm.createDirectory(at: target, withIntermediateDirectories: true)
      var values = URLResourceValues()
      values.isExcludedFromBackup = true
      do { try target.setResourceValues(values) } catch { return }
      var received = false
      for file in files {
        guard let properties = try? file.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey]),
              properties.isRegularFile == true, properties.isSymbolicLink != true else { continue }
        let name = file.lastPathComponent
        guard name.count > 37, UUID(uuidString: String(name.prefix(36))) != nil else { continue }
        let short = String(name.dropFirst(37))
        guard !short.isEmpty, !short.hasPrefix("."), !short.contains("/") else { continue }
        var destination = target.appendingPathComponent(short)
        if fm.fileExists(atPath: destination.path) { destination = target.appendingPathComponent(name) }
        if fm.fileExists(atPath: destination.path) {
          destination = target.appendingPathComponent(UUID().uuidString + "-" + short)
        }
        do {
          try fm.moveItem(at: file, to: destination)
          received = true
        } catch { continue }
      }
      if received {
        DispatchQueue.main.async {
          NotificationCenter.default.post(name: Self.openURLNotification, object: nil, userInfo: ["url":"suzaku://inbox"])
        }
      }
    }
  }

  private func forward(_ url: URL) {
    let receipt = NSMutableDictionary()
    NotificationCenter.default.post(
      name: Self.openURLNotification, object: receipt, userInfo: ["url": url.isFileURL ? "suzaku://inbox" : url.absoluteString])
    if receipt["received"] == nil { pending.append(url) }
  }
}
