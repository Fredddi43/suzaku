internal import UIKit

/// App-wide keyboard behaviour for every text field and text view: a Done bar above the keyboard,
/// dismissal when the user drags anywhere outside the field (one window-level pan, so lists created
/// after typing started are covered and a text view's own scrolling is not), and a tap outside the
/// field's box that closes the keyboard. Installed once; it hooks the UIKit editing notifications so
/// it also covers inputs NitroUI creates without going through `configureInput`.
@MainActor
enum KeyboardSupport {
  private static var observer: Observer?
  private static let doneTag = 0x5A4B_D0E

  static func install() {
    guard observer == nil else { return }
    let created = Observer()
    observer = created
    let center = NotificationCenter.default
    for name in [UITextField.textDidBeginEditingNotification, UITextView.textDidBeginEditingNotification] {
      center.addObserver(created, selector: #selector(Observer.began(_:)), name: name, object: nil)
    }
    for name in [UITextField.textDidEndEditingNotification, UITextView.textDidEndEditingNotification] {
      center.addObserver(created, selector: #selector(Observer.ended(_:)), name: name, object: nil)
    }
  }

  /// Adds the Done bar before the keyboard shows so it does not pop in afterwards. Returns true when
  /// it attached a bar just now (a field that was already editing needs `reloadInputViews()`).
  @discardableResult
  static func prepare(_ view: UIView) -> Bool {
    install()
    if let field = view as? UITextField, field.inputAccessoryView == nil { field.inputAccessoryView = makeBar(); return true }
    if let text = view as? UITextView, text.inputAccessoryView == nil { text.inputAccessoryView = makeBar(); return true }
    return false
  }

  private static func makeBar() -> UIToolbar {
    let bar = UIToolbar(frame: CGRect(x: 0, y: 0, width: 320, height: 44))
    bar.tag = doneTag
    let done = UIBarButtonItem(
      title: L10n.text("Done"), image: nil,
      primaryAction: UIAction { _ in KeyboardSupport.hide() },
      menu: nil
    )
    done.style = .done
    done.accessibilityLabel = L10n.text("Hide keyboard")
    bar.items = [UIBarButtonItem(systemItem: .flexibleSpace), done]
    bar.sizeToFit()
    return bar
  }

  static func hide() {
    for case let scene as UIWindowScene in UIApplication.shared.connectedScenes {
      for window in scene.windows { window.endEditing(true) }
    }
  }

  fileprivate static func isInput(_ view: UIView?) -> Bool {
    var node = view
    while let current = node {
      if current is UITextField || current is UITextView { return true }
      node = current.superview
    }
    return false
  }

  /// The visible box around an input: the nearest rounded ancestor of a field-sized height (a search
  /// pill with its clear button and icon, the Assistant composer, the input's own rounded fill).
  /// Touches inside it count as touches on the field.
  fileprivate static func box(of input: UIView) -> UIView {
    var node: UIView? = input
    var depth = 0
    while let current = node, depth < 6, !(current is UIWindow) {
      if current.layer.cornerRadius > 0, current.bounds.height <= 160 { return current }
      node = current.superview
      depth += 1
    }
    return input
  }

  fileprivate static func isInside(_ view: UIView?, _ container: UIView) -> Bool {
    var node = view
    while let current = node {
      if current === container { return true }
      node = current.superview
    }
    return false
  }

  @MainActor
  final class Observer: NSObject, UIGestureRecognizerDelegate {
    private var tap: UITapGestureRecognizer?
    private var drag: UIPanGestureRecognizer?
    private weak var editing: UIView?

    @objc func began(_ note: Notification) {
      guard let input = note.object as? UIView, let window = input.window else { return }
      editing = input
      if KeyboardSupport.prepare(input) { input.reloadInputViews() }
      if tap?.view !== window {
        if let tap { tap.view?.removeGestureRecognizer(tap) }
        if let drag { drag.view?.removeGestureRecognizer(drag) }
        let recognizer = UITapGestureRecognizer(target: self, action: #selector(outside))
        recognizer.cancelsTouchesInView = false
        recognizer.delegate = self
        window.addGestureRecognizer(recognizer)
        tap = recognizer
        let pan = UIPanGestureRecognizer(target: self, action: #selector(dragged(_:)))
        pan.cancelsTouchesInView = false
        pan.delaysTouchesBegan = false
        pan.delegate = self
        window.addGestureRecognizer(pan)
        drag = pan
      }
      tap?.isEnabled = true
      drag?.isEnabled = true
    }

    @objc func ended(_ note: Notification) {
      tap?.isEnabled = false
      drag?.isEnabled = false
      editing = nil
    }

    @objc func outside() {
      KeyboardSupport.hide()
    }

    @objc func dragged(_ recognizer: UIPanGestureRecognizer) {
      if recognizer.state == .began { KeyboardSupport.hide() }
    }

    func gestureRecognizer(_ recognizer: UIGestureRecognizer, shouldReceive touch: UITouch) -> Bool {
      if KeyboardSupport.isInput(touch.view) { return false }
      if let editing, KeyboardSupport.isInside(touch.view, KeyboardSupport.box(of: editing)) { return false }
      return true
    }

    func gestureRecognizer(
      _ recognizer: UIGestureRecognizer, shouldRecognizeSimultaneouslyWith other: UIGestureRecognizer
    ) -> Bool { true }
  }
}
