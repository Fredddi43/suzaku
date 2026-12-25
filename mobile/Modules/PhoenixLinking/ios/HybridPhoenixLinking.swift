internal import NitroModules
import Foundation

/// Forwards `suzaku://` (and legacy `phoenix://`) URLs to JavaScript.
///
/// The app target's `SceneDelegate` posts `PhoenixLinkingOpenURL` (userInfo `url`) when the
/// scene connects with a URL or the app is opened with one. The notification is the only
/// coupling: the app target does not link this package directly.
final class HybridPhoenixLinking: HybridPhoenixLinkingSpec {
  static let notificationName = Notification.Name("PhoenixLinkingOpenURL")

  private var listener: (any Callback<String, Void>)?
  private var pending: [String] = []
  private var observer: NSObjectProtocol?

  override init() throws {
    try super.init()
    observer = NotificationCenter.default.addObserver(
      forName: Self.notificationName, object: nil, queue: .main
    ) { [weak self] note in
      guard let url = note.userInfo?["url"] as? String else { return }
      guard let self else { return }
      (note.object as? NSMutableDictionary)?["received"] = true
      self.receive(url)
    }
    DispatchQueue.main.async {
      NotificationCenter.default.post(name: .init("PhoenixLinkingReady"), object: nil)
    }
  }

  deinit {
    if let observer { NotificationCenter.default.removeObserver(observer) }
  }

  private func receive(_ url: String) {
    if let listener {
      listener(url)
    } else {
      pending.append(url)
    }
  }

  func setOpenURLListener(listener: any Callback<String, Void>) throws {
    self.listener = listener
    let buffered = pending
    pending = []
    for url in buffered { listener(url) }
  }

  func clearOpenURLListener() throws {
    listener = nil
  }
}
