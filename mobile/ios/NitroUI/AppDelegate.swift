import NitroUIApp
import NitroUIDev
import NitroUIRuntime
import UIKit
import SuzakuNative

@main
final class AppDelegate: NitroUIAppDelegate {
  override var runtimeModules: [RuntimeModule] {
    return .app + .installed
  }

  func application(_ application: UIApplication, handleEventsForBackgroundURLSession identifier: String,
                   completionHandler: @escaping () -> Void) {
    reconnectUploads(identifier, completion: completionHandler)
  }

  override func application(
    _ application: UIApplication,
    didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?
  ) -> Bool {
    prepareUploads()
    registerDevLoader()
    return super.application(application, didFinishLaunchingWithOptions: launchOptions)
  }
}
