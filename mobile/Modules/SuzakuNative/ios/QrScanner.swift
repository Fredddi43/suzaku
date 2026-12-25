@preconcurrency internal import AVFoundation
internal import CoreGraphics
internal import Dispatch
internal import Foundation
internal import NitroModules
internal import QuartzCore
internal import UIKit

/// Native camera QR code scanner for pairing with Suzaku Desktop. One scan runs at a time.
/// Resolves the scanned QR payload string, or `""` when cancelled. Rejects when camera
/// permission is denied or no camera is available (for example, in the iOS Simulator).
@MainActor
final class QrScanner {
  static let shared = QrScanner()

  private var busy = false
  private var continuation: CheckedContinuation<String, any Error>?

  func scan() async throws -> String {
    guard !busy, continuation == nil else {
      throw RuntimeError(L10n.text("The QR scanner is already open."))
    }
    busy = true
    defer { busy = false }

    guard AVCaptureDevice.default(for: .video) != nil else {
      throw RuntimeError(L10n.text("No camera is available on this device. Paste the pairing link instead."))
    }
    let granted = await ensureCameraAuthorization()
    guard granted else {
      throw RuntimeError(L10n.text("Camera permission is required to scan QR codes. Enable Camera access in Settings or paste the pairing link instead."))
    }

    return try await withCheckedThrowingContinuation { continuation in
      self.continuation = continuation
      let controller = QrScannerViewController { [weak self] result in
        self?.finish(result)
      }
      controller.modalPresentationStyle = .fullScreen
      controller.isModalInPresentation = true
      do {
        try TopViewController.present(controller)
      } catch {
        finish(.failure(error))
      }
    }
  }

  private func finish(_ result: Result<String, any Error>) {
    guard let continuation else { return }
    self.continuation = nil
    continuation.resume(with: result)
  }

  private func ensureCameraAuthorization() async -> Bool {
    switch AVCaptureDevice.authorizationStatus(for: .video) {
    case .authorized:
      return true
    case .notDetermined:
      return await withCheckedContinuation { cont in
        AVCaptureDevice.requestAccess(for: .video) { granted in
          cont.resume(returning: granted)
        }
      }
    case .denied, .restricted:
      return false
    @unknown default:
      return false
    }
  }
}

/// Full-screen AVFoundation QR viewfinder with a dimmed cutout, corner brackets, torch toggle,
/// and instant haptic feedback on scan.
@MainActor
private final class QrScannerViewController: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
  private let onComplete: (Result<String, any Error>) -> Void
  private var settled = false
  private var didAppear = false
  private var pendingDismiss = false

  private let session = AVCaptureSession()
  private let sessionQueue = DispatchQueue(label: "com.lipphardt.suzaku.qr-scanner")
  private var previewLayer: AVCaptureVideoPreviewLayer?
  private var videoDevice: AVCaptureDevice?
  private var torchOn = false

  private let scrimLayer = CAShapeLayer()
  private let frameLayer = CAShapeLayer()
  private let cancelButton = UIButton(type: .system)
  private let torchButton = UIButton(type: .system)
  private let titleLabel = UILabel()
  private let hintLabel = UILabel()

  init(onComplete: @escaping (Result<String, any Error>) -> Void) {
    self.onComplete = onComplete
    super.init(nibName: nil, bundle: nil)
  }

  @available(*, unavailable)
  required init?(coder: NSCoder) {
    fatalError("init(coder:) has not been implemented")
  }

  override var preferredStatusBarStyle: UIStatusBarStyle { .lightContent }

  override func viewDidLoad() {
    super.viewDidLoad()
    view.backgroundColor = .black

    let preview = AVCaptureVideoPreviewLayer(session: session)
    preview.videoGravity = .resizeAspectFill
    preview.frame = view.bounds
    view.layer.addSublayer(preview)
    self.previewLayer = preview

    scrimLayer.fillRule = .evenOdd
    scrimLayer.fillColor = UIColor.black.withAlphaComponent(0.58).cgColor
    view.layer.addSublayer(scrimLayer)

    frameLayer.fillColor = UIColor.clear.cgColor
    frameLayer.strokeColor = UIColor.white.cgColor
    frameLayer.lineWidth = 3.5
    frameLayer.lineCap = .round
    frameLayer.lineJoin = .round
    view.layer.addSublayer(frameLayer)

    setupChrome()
    configureSession()
  }

  override func viewDidAppear(_ animated: Bool) {
    super.viewDidAppear(animated)
    didAppear = true
    if pendingDismiss {
      pendingDismiss = false
      dismiss(animated: true)
    }
  }

  override func viewDidLayoutSubviews() {
    super.viewDidLayoutSubviews()
    previewLayer?.frame = view.bounds
    updatePreviewOrientation()
    updateViewfinderOverlay()
  }

  override func viewWillDisappear(_ animated: Bool) {
    super.viewWillDisappear(animated)
    stopSession()
  }

  override func viewDidDisappear(_ animated: Bool) {
    super.viewDidDisappear(animated)
    if (isBeingDismissed || presentingViewController == nil), !settled {
      settled = true
      stopSession()
      onComplete(.success(""))
    }
  }

  private func setupChrome() {
    var cancelConfig = UIButton.Configuration.filled()
    cancelConfig.title = L10n.text("Cancel")
    cancelConfig.baseBackgroundColor = UIColor.black.withAlphaComponent(0.55)
    cancelConfig.baseForegroundColor = .white
    cancelConfig.cornerStyle = .capsule
    cancelConfig.contentInsets = NSDirectionalEdgeInsets(top: 8, leading: 16, bottom: 8, trailing: 16)
    cancelButton.configuration = cancelConfig
    cancelButton.translatesAutoresizingMaskIntoConstraints = false
    cancelButton.addTarget(self, action: #selector(handleCancel), for: .touchUpInside)
    view.addSubview(cancelButton)

    var torchConfig = UIButton.Configuration.filled()
    torchConfig.image = UIImage(systemName: "flashlight.off.fill")
    torchConfig.baseBackgroundColor = UIColor.black.withAlphaComponent(0.55)
    torchConfig.baseForegroundColor = .white
    torchConfig.cornerStyle = .capsule
    torchConfig.contentInsets = NSDirectionalEdgeInsets(top: 10, leading: 12, bottom: 10, trailing: 12)
    torchButton.configuration = torchConfig
    torchButton.accessibilityLabel = L10n.text("Toggle flashlight")
    torchButton.translatesAutoresizingMaskIntoConstraints = false
    torchButton.addTarget(self, action: #selector(handleTorch), for: .touchUpInside)
    torchButton.isHidden = true
    view.addSubview(torchButton)

    titleLabel.text = L10n.text("Pair Suzaku Desktop")
    titleLabel.font = .systemFont(ofSize: 18, weight: .semibold)
    titleLabel.textColor = .white
    titleLabel.textAlignment = .center
    titleLabel.translatesAutoresizingMaskIntoConstraints = false
    view.addSubview(titleLabel)

    hintLabel.text = L10n.text("Point your camera at the QR code in Suzaku Desktop")
    hintLabel.font = .systemFont(ofSize: 14, weight: .medium)
    hintLabel.textColor = UIColor.white.withAlphaComponent(0.88)
    hintLabel.textAlignment = .center
    hintLabel.numberOfLines = 2
    hintLabel.translatesAutoresizingMaskIntoConstraints = false
    view.addSubview(hintLabel)

    let safe = view.safeAreaLayoutGuide
    NSLayoutConstraint.activate([
      cancelButton.leadingAnchor.constraint(equalTo: safe.leadingAnchor, constant: 16),
      cancelButton.topAnchor.constraint(equalTo: safe.topAnchor, constant: 12),

      torchButton.trailingAnchor.constraint(equalTo: safe.trailingAnchor, constant: -16),
      torchButton.topAnchor.constraint(equalTo: safe.topAnchor, constant: 12),

      titleLabel.centerXAnchor.constraint(equalTo: safe.centerXAnchor),
      titleLabel.topAnchor.constraint(equalTo: cancelButton.bottomAnchor, constant: 20),
      titleLabel.leadingAnchor.constraint(greaterThanOrEqualTo: safe.leadingAnchor, constant: 24),
      titleLabel.trailingAnchor.constraint(lessThanOrEqualTo: safe.trailingAnchor, constant: -24),

      hintLabel.centerXAnchor.constraint(equalTo: safe.centerXAnchor),
      hintLabel.bottomAnchor.constraint(equalTo: safe.bottomAnchor, constant: -36),
      hintLabel.leadingAnchor.constraint(greaterThanOrEqualTo: safe.leadingAnchor, constant: 28),
      hintLabel.trailingAnchor.constraint(lessThanOrEqualTo: safe.trailingAnchor, constant: -28),
    ])
  }

  private func viewfinderRect() -> CGRect {
    let minSide = min(view.bounds.width, view.bounds.height)
    let side = min(260, max(180, minSide * 0.66))
    return CGRect(
      x: (view.bounds.width - side) / 2,
      y: (view.bounds.height - side) / 2,
      width: side,
      height: side
    )
  }

  private func updateViewfinderOverlay() {
    let rect = viewfinderRect()
    let scrimPath = UIBezierPath(rect: view.bounds)
    let cutout = UIBezierPath(roundedRect: rect, cornerRadius: 20)
    scrimPath.append(cutout)
    scrimLayer.path = scrimPath.cgPath

    // Crisp corner brackets around the viewfinder cutout.
    let corner: CGFloat = 28
    let radius: CGFloat = 20
    let brackets = UIBezierPath()
    // Top-left
    brackets.move(to: CGPoint(x: rect.minX, y: rect.minY + corner))
    brackets.addLine(to: CGPoint(x: rect.minX, y: rect.minY + radius))
    brackets.addArc(withCenter: CGPoint(x: rect.minX + radius, y: rect.minY + radius), radius: radius, startAngle: .pi, endAngle: 1.5 * .pi, clockwise: true)
    brackets.addLine(to: CGPoint(x: rect.minX + corner, y: rect.minY))
    // Top-right
    brackets.move(to: CGPoint(x: rect.maxX - corner, y: rect.minY))
    brackets.addLine(to: CGPoint(x: rect.maxX - radius, y: rect.minY))
    brackets.addArc(withCenter: CGPoint(x: rect.maxX - radius, y: rect.minY + radius), radius: radius, startAngle: 1.5 * .pi, endAngle: 0, clockwise: true)
    brackets.addLine(to: CGPoint(x: rect.maxX, y: rect.minY + corner))
    // Bottom-right
    brackets.move(to: CGPoint(x: rect.maxX, y: rect.maxY - corner))
    brackets.addLine(to: CGPoint(x: rect.maxX, y: rect.maxY - radius))
    brackets.addArc(withCenter: CGPoint(x: rect.maxX - radius, y: rect.maxY - radius), radius: radius, startAngle: 0, endAngle: 0.5 * .pi, clockwise: true)
    brackets.addLine(to: CGPoint(x: rect.maxX - corner, y: rect.maxY))
    // Bottom-left
    brackets.move(to: CGPoint(x: rect.minX + corner, y: rect.maxY))
    brackets.addLine(to: CGPoint(x: rect.minX + radius, y: rect.maxY))
    brackets.addArc(withCenter: CGPoint(x: rect.minX + radius, y: rect.maxY - radius), radius: radius, startAngle: 0.5 * .pi, endAngle: .pi, clockwise: true)
    brackets.addLine(to: CGPoint(x: rect.minX, y: rect.maxY - corner))

    frameLayer.path = brackets.cgPath
  }

  private func updatePreviewOrientation() {
    guard let connection = previewLayer?.connection else { return }
    let orientation = view.window?.windowScene?.interfaceOrientation ?? .portrait
    if #available(iOS 17.0, *) {
      let angle: CGFloat
      switch orientation {
      case .landscapeLeft: angle = 180
      case .landscapeRight: angle = 0
      case .portraitUpsideDown: angle = 270
      default: angle = 90
      }
      if connection.isVideoRotationAngleSupported(angle) {
        connection.videoRotationAngle = angle
      }
    } else if connection.isVideoOrientationSupported {
      switch orientation {
      case .landscapeLeft: connection.videoOrientation = .landscapeLeft
      case .landscapeRight: connection.videoOrientation = .landscapeRight
      case .portraitUpsideDown: connection.videoOrientation = .portraitUpsideDown
      default: connection.videoOrientation = .portrait
      }
    }
  }

  private func configureSession() {
    guard let device = AVCaptureDevice.default(for: .video) else {
      complete(.failure(RuntimeError(L10n.text("No camera is available on this device."))))
      return
    }
    self.videoDevice = device
    torchButton.isHidden = !device.hasTorch

    let session = self.session
    sessionQueue.async { [weak self] in
      do {
        let input = try AVCaptureDeviceInput(device: device)
        session.beginConfiguration()
        if session.canAddInput(input) {
          session.addInput(input)
        } else {
          session.commitConfiguration()
          Task { @MainActor [weak self] in
            self?.complete(.failure(RuntimeError(L10n.text("Could not start the camera input."))))
          }
          return
        }
        let metadataOutput = AVCaptureMetadataOutput()
        if session.canAddOutput(metadataOutput) {
          session.addOutput(metadataOutput)
          metadataOutput.setMetadataObjectsDelegate(self, queue: DispatchQueue.main)
          guard metadataOutput.availableMetadataObjectTypes.contains(.qr) else {
            session.commitConfiguration()
            Task { @MainActor [weak self] in
              self?.complete(.failure(RuntimeError(L10n.text("QR code scanning is not supported by this camera."))))
            }
            return
          }
          metadataOutput.metadataObjectTypes = [.qr]
        } else {
          session.commitConfiguration()
          Task { @MainActor [weak self] in
            self?.complete(.failure(RuntimeError(L10n.text("Could not attach the QR code detector."))))
          }
          return
        }
        session.commitConfiguration()
        session.startRunning()
      } catch {
        Task { @MainActor [weak self] in
          self?.complete(.failure(RuntimeError(L10n.text("Could not start the camera: {reason}", ["reason": error.localizedDescription]))))
        }
      }
    }
  }

  private func stopSession() {
    setTorch(false)
    let session = self.session
    sessionQueue.async {
      if session.isRunning {
        session.stopRunning()
      }
    }
  }

  private func setTorch(_ enabled: Bool) {
    guard let device = videoDevice, device.hasTorch else { return }
    // Serialize camera mutations with startup and shutdown, including cancellation
    // while the session is still configuring.
    sessionQueue.async { [weak self] in
      do {
        try device.lockForConfiguration()
        device.torchMode = enabled ? .on : .off
        device.unlockForConfiguration()
        Task { @MainActor [weak self] in
          guard let self, !self.settled else { return }
          self.torchOn = enabled
          var config = self.torchButton.configuration
          config?.image = UIImage(systemName: enabled ? "flashlight.on.fill" : "flashlight.off.fill")
          self.torchButton.configuration = config
        }
      } catch {
        // The camera may no longer be available as the view closes.
      }
    }
  }

  @objc private func handleCancel() {
    complete(.success(""))
  }

  @objc private func handleTorch() {
    setTorch(!torchOn)
  }

  nonisolated func metadataOutput(
    _ output: AVCaptureMetadataOutput,
    didOutput metadataObjects: [AVMetadataObject],
    from connection: AVCaptureConnection
  ) {
    for object in metadataObjects {
      guard let readable = object as? AVMetadataMachineReadableCodeObject,
        readable.type == .qr,
        let payload = readable.stringValue,
        !payload.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
      else { continue }
      Task { @MainActor [weak self] in
        guard let self, !self.settled else { return }
        let feedback = UINotificationFeedbackGenerator()
        feedback.notificationOccurred(.success)
        self.complete(.success(payload))
      }
      return
    }
  }

  private func complete(_ result: Result<String, any Error>) {
    guard !settled else { return }
    settled = true
    stopSession()
    // Resume the Swift continuation immediately so UIKit presentation-in-flight can never hang JS.
    onComplete(result)
    if didAppear {
      dismiss(animated: true)
    } else {
      pendingDismiss = true
    }
  }
}
