internal import AVFoundation
internal import MediaPlayer
internal import ObjectiveC.runtime
internal import UIKit

/// Controls iOS system bars (status bar visibility, light-content style for the darkroom viewer,
/// and home indicator auto-hide). Patches only NitroUI's `CustomViewController` class so system
/// pickers, share sheets, alerts and `AVPlayerViewController` keep their native appearance.
@MainActor
enum SystemUIController {
  private static var isHidden = false
  private static var useLightStatusBar = false
  private static var patchedClasses: Set<ObjectIdentifier> = []
  private static var savedBrightness: CGFloat?
  private static var volumeHostView: MPVolumeView?

  private static func activeScreen() -> UIScreen? {
    let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
    if let active = scenes.first(where: { $0.activationState == .foregroundActive }) {
      return active.screen
    }
    return scenes.first?.screen
  }

  static func getScreenBrightness() -> Double {
    guard let screen = activeScreen() else { return -1.0 }
    let value = Double(screen.brightness)
    return value.isFinite ? min(1.0, max(0.0, value)) : -1.0
  }

  static func setScreenBrightness(_ value: Double) -> Bool {
    guard let screen = activeScreen() else { return false }
    if value < 0 {
      if let saved = savedBrightness {
        screen.brightness = saved
        savedBrightness = nil
      }
      return true
    }
    guard value.isFinite else { return false }
    if savedBrightness == nil {
      savedBrightness = screen.brightness
    }
    screen.brightness = CGFloat(min(1.0, max(0.0, value)))
    return true
  }

  static func getMediaVolume() -> Double {
    let session = AVAudioSession.sharedInstance()
    let volume = Double(session.outputVolume)
    return volume.isFinite ? min(1.0, max(0.0, volume)) : -1.0
  }

  static func setMediaVolume(_ value: Double) -> Bool {
    guard value.isFinite else { return false }
    let clamped = min(1.0, max(0.0, value))
    if volumeHostView == nil {
      let host = MPVolumeView(frame: CGRect(x: -1000, y: -1000, width: 1, height: 1))
      host.alpha = 0.01
      host.isUserInteractionEnabled = false
      volumeHostView = host
    }
    if let host = volumeHostView, host.superview == nil,
       let window = UIApplication.shared.connectedScenes
         .compactMap({ $0 as? UIWindowScene })
         .flatMap(\.windows)
         .first(where: \.isKeyWindow) {
      window.addSubview(host)
    }
    if let slider = volumeHostView?.subviews.first(where: { $0 is UISlider }) as? UISlider {
      slider.value = Float(clamped)
      slider.sendActions(for: .valueChanged)
      return true
    }
    return InlineVideoPlayer.shared.setActivePlayerVolume(clamped)
  }

  private static func isEditingTextInput() -> Bool {
    let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
    for scene in scenes {
      for window in scene.windows {
        if findFirstResponder(in: window) is UITextInput {
          return true
        }
      }
    }
    return false
  }

  private static func findFirstResponder(in view: UIView) -> UIResponder? {
    if view.isFirstResponder { return view }
    for subview in view.subviews {
      if let found = findFirstResponder(in: subview) { return found }
    }
    return nil
  }

  static func setSystemBarsHidden(_ hidden: Bool) -> Bool {
    let unchanged = isHidden == hidden && !patchedClasses.isEmpty
    isHidden = hidden
    if unchanged { return true }
    return refreshAllWindows()
  }

  static func setStatusBarLight(_ light: Bool) -> Bool {
    let unchanged = useLightStatusBar == light && !patchedClasses.isEmpty
    useLightStatusBar = light
    if unchanged { return true }
    return refreshAllWindows()
  }

  static func refreshEdgeDeferral() {
    let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
    for scene in scenes {
      for window in scene.windows {
        guard let root = window.rootViewController else { continue }
        refreshEdgeDeferralRecursive(on: root)
      }
    }
  }

  private static func refreshEdgeDeferralRecursive(on controller: UIViewController) {
    installOverridesIfNeeded(on: type(of: controller))
    controller.setNeedsUpdateOfScreenEdgesDeferringSystemGestures()
    for child in controller.children {
      refreshEdgeDeferralRecursive(on: child)
    }
  }

  static func triggerHaptic(_ style: String) -> Bool {
    switch style {
    case "selection":
      let gen = UISelectionFeedbackGenerator()
      gen.prepare()
      gen.selectionChanged()
    case "medium":
      let gen = UIImpactFeedbackGenerator(style: .medium)
      gen.prepare()
      gen.impactOccurred()
    case "success":
      let gen = UINotificationFeedbackGenerator()
      gen.prepare()
      gen.notificationOccurred(.success)
    case "warning":
      let gen = UINotificationFeedbackGenerator()
      gen.prepare()
      gen.notificationOccurred(.warning)
    case "error":
      let gen = UINotificationFeedbackGenerator()
      gen.prepare()
      gen.notificationOccurred(.error)
    default:
      let gen = UIImpactFeedbackGenerator(style: .light)
      gen.prepare()
      gen.impactOccurred()
    }
    return true
  }

  static func copyToPasteboard(_ text: String) -> Bool {
    UIPasteboard.general.string = text
    return true
  }

  static func dismissKeyboard() -> Bool {
    UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
    let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
    for scene in scenes {
      for window in scene.windows {
        window.endEditing(true)
      }
    }
    return true
  }

  static func isReduceMotionEnabled() -> Bool {
    return UIAccessibility.isReduceMotionEnabled
  }

  /// Ensures NitroUI's `CustomViewController` routes VoiceOver escape and hardware Escape key
  /// presses to the topmost active `WorkspaceGestures.setBackHandler` registration.
  static func installEscapeSupportIfNeeded() {
    let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
    for scene in scenes {
      for window in scene.windows {
        if let root = window.rootViewController {
          installEscapeOverridesRecursive(on: root)
        }
      }
    }
  }

  private static func installEscapeOverridesRecursive(on controller: UIViewController) {
    installOverridesIfNeeded(on: type(of: controller))
    for child in controller.children {
      installEscapeOverridesRecursive(on: child)
    }
  }

  private static func refreshAllWindows() -> Bool {
    let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
    var updated = false
    for scene in scenes {
      for window in scene.windows {
        guard let root = window.rootViewController else { continue }
        applyUpdate(to: root)
        updated = true
      }
    }
    return updated
  }

  private static func applyUpdate(to controller: UIViewController) {
    installOverridesIfNeeded(on: type(of: controller))
    UIView.animate(withDuration: 0.2) {
      controller.setNeedsStatusBarAppearanceUpdate()
    }
    controller.setNeedsUpdateOfHomeIndicatorAutoHidden()
    controller.setNeedsUpdateOfScreenEdgesDeferringSystemGestures()
    for child in controller.children {
      applyUpdate(to: child)
    }
  }

  private static func isInsidePresentedModal(_ controller: UIViewController) -> Bool {
    if controller.presentingViewController != nil { return true }
    if controller.navigationController?.presentingViewController != nil { return true }
    return false
  }

  private static func installOverridesIfNeeded(on cls: AnyClass) {
    let className = NSStringFromClass(cls)
    guard className.contains("CustomViewController") else { return }
    let id = ObjectIdentifier(cls)
    guard !patchedClasses.contains(id) else { return }
    patchedClasses.insert(id)

    let statusBarSel = #selector(getter: UIViewController.prefersStatusBarHidden)
    if let method = class_getInstanceMethod(UIViewController.self, statusBarSel) {
      let block: @convention(block) (UIViewController) -> Bool = { vc in
        if SystemUIController.isInsidePresentedModal(vc) { return false }
        return SystemUIController.isHidden
      }
      _ = class_replaceMethod(cls, statusBarSel, imp_implementationWithBlock(block), method_getTypeEncoding(method))
    }

    let styleSel = #selector(getter: UIViewController.preferredStatusBarStyle)
    if let method = class_getInstanceMethod(UIViewController.self, styleSel) {
      let block: @convention(block) (UIViewController) -> Int = { vc in
        if SystemUIController.isInsidePresentedModal(vc) { return UIStatusBarStyle.default.rawValue }
        return SystemUIController.useLightStatusBar ? UIStatusBarStyle.lightContent.rawValue : UIStatusBarStyle.darkContent.rawValue
      }
      _ = class_replaceMethod(cls, styleSel, imp_implementationWithBlock(block), method_getTypeEncoding(method))
    }

    let animSel = #selector(getter: UIViewController.preferredStatusBarUpdateAnimation)
    if let method = class_getInstanceMethod(UIViewController.self, animSel) {
      let block: @convention(block) (UIViewController) -> Int = { _ in
        return UIStatusBarAnimation.fade.rawValue
      }
      _ = class_replaceMethod(cls, animSel, imp_implementationWithBlock(block), method_getTypeEncoding(method))
    }

    let homeSel = #selector(getter: UIViewController.prefersHomeIndicatorAutoHidden)
    if let method = class_getInstanceMethod(UIViewController.self, homeSel) {
      let block: @convention(block) (UIViewController) -> Bool = { vc in
        if SystemUIController.isInsidePresentedModal(vc) { return false }
        return SystemUIController.isHidden
      }
      _ = class_replaceMethod(cls, homeSel, imp_implementationWithBlock(block), method_getTypeEncoding(method))
    }

    let deferEdgesSel = #selector(getter: UIViewController.preferredScreenEdgesDeferringSystemGestures)
    if let method = class_getInstanceMethod(UIViewController.self, deferEdgesSel) {
      let block: @convention(block) (UIViewController) -> UInt = { vc in
        MainActor.assumeIsolated {
          if SystemUIController.isInsidePresentedModal(vc) { return 0 }
          if SystemUIController.isHidden {
            return UIRectEdge([.top, .bottom]).rawValue
          }
          if InlineVideoPlayer.shared.hasActiveSession {
            return UIRectEdge.bottom.rawValue
          }
          return 0
        }
      }
      _ = class_replaceMethod(cls, deferEdgesSel, imp_implementationWithBlock(block), method_getTypeEncoding(method))
    }

    let escapeSel = #selector(NSObject.accessibilityPerformEscape)
    if let method = class_getInstanceMethod(UIViewController.self, escapeSel) {
      let block: @convention(block) (UIViewController) -> Bool = { _ in
        MainActor.assumeIsolated { WorkspaceGestures.triggerTopBack() }
      }
      _ = class_replaceMethod(cls, escapeSel, imp_implementationWithBlock(block), method_getTypeEncoding(method))
    }

    let keyActionSel = NSSelectorFromString("suzakuHandleEscapeKeyCommand:")
    if class_getInstanceMethod(cls, keyActionSel) == nil {
      let block: @convention(block) (UIViewController, AnyObject?) -> Void = { _, _ in
        MainActor.assumeIsolated { _ = WorkspaceGestures.triggerTopBack() }
      }
      _ = class_addMethod(cls, keyActionSel, imp_implementationWithBlock(block), "v@:@")
    }

    let videoKeyActionSel = NSSelectorFromString("suzakuHandleVideoKeyCommand:")
    if class_getInstanceMethod(cls, videoKeyActionSel) == nil {
      let block: @convention(block) (UIViewController, AnyObject?) -> Void = { _, sender in
        MainActor.assumeIsolated {
          guard !SystemUIController.isEditingTextInput() else { return }
          if let command = sender as? UIKeyCommand, let input = command.input {
            _ = WorkspaceGestures.triggerTopKeyCommand(input)
          }
        }
      }
      _ = class_addMethod(cls, videoKeyActionSel, imp_implementationWithBlock(block), "v@:@")
    }

    let keyCommandsSel = #selector(getter: UIResponder.keyCommands)
    if let method = class_getInstanceMethod(UIResponder.self, keyCommandsSel) {
      let block: @convention(block) (UIViewController) -> NSArray? = { _ in
        MainActor.assumeIsolated {
          var commands: [UIKeyCommand] = []
          if WorkspaceGestures.hasActiveBackHandler {
            commands.append(UIKeyCommand(
              input: UIKeyCommand.inputEscape,
              modifierFlags: [],
              action: keyActionSel
            ))
          }
          if WorkspaceGestures.hasActiveKeyCommandHandler && !SystemUIController.isEditingTextInput() {
            for key in [",", "."] {
              let cmd = UIKeyCommand(input: key, modifierFlags: [], action: videoKeyActionSel)
              cmd.wantsPriorityOverSystemBehavior = true
              commands.append(cmd)
            }
          }
          return commands.isEmpty ? nil : (commands as NSArray)
        }
      }
      _ = class_replaceMethod(cls, keyCommandsSel, imp_implementationWithBlock(block), method_getTypeEncoding(method))
    }
  }
}
