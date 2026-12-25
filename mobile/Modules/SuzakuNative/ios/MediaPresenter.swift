internal import AVFoundation
internal import AVKit
internal import Dispatch
internal import Foundation
internal import NitroModules
internal import Photos
internal import UIKit
internal import UniformTypeIdentifiers

/// Finds the view controller to present from: the key window of the foreground scene
/// (`UIWindowScene.keyWindow`, not the deprecated `UIApplication.keyWindow`), then the top of
/// its presentation chain.
@MainActor
enum TopViewController {
  static func find() -> UIViewController? {
    let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
    let scene = scenes.first(where: { $0.activationState == .foregroundActive }) ?? scenes.first
    guard let scene else { return nil }
    let window = scene.keyWindow ?? scene.windows.first(where: { $0.isKeyWindow }) ?? scene.windows.first
    var top = window?.rootViewController
    while let presented = top?.presentedViewController, !presented.isBeingDismissed {
      top = presented
    }
    return top
  }

  static func require() throws -> UIViewController {
    guard let top = find() else { throw RuntimeError("No visible window to present from.") }
    return top
  }

  /// Presents `controller` from the top view controller. UIKit drops a presentation silently
  /// while another one is still closing; that is reported as an error instead, so no caller
  /// waits for a delegate callback that will never come.
  static func present(_ controller: UIViewController, completion: (() -> Void)? = nil) throws {
    let top = try require()
    // PHPicker can attach asynchronously. Checking presentingViewController immediately
    // after present() would reject a successful selection before its delegate runs.
    guard top.viewIfLoaded?.window != nil, !top.isBeingDismissed,
          top.presentedViewController == nil else {
      throw RuntimeError(L10n.text("Another screen is still closing. Try again."))
    }
    top.present(controller, animated: true, completion: completion)
  }
}

/// A playable local or remote video URL. AVFoundation identifies a local file's container by
/// its extension, and cached originals have none, so an extensionless cache file is linked
/// (or copied) into a temporary directory under a name with a video extension.
struct VideoSource: Sendable {
  let url: URL
  let temporaryDirectory: URL?

  /// Runs off the main thread: may copy a large file.
  static func prepare(urlString: String, title: String) throws -> VideoSource {
    let url = try Downloader.parse(urlString)
    guard url.isFileURL else { return VideoSource(url: url, temporaryDirectory: nil) }
    let file = try OfflineCache.requireInside(url)
    guard OfflineCache.isRegularFile(file) else { throw RuntimeError("File not found: \(file.lastPathComponent).") }
    if !file.pathExtension.isEmpty { return VideoSource(url: file, temporaryDirectory: nil) }

    let directory = FileManager.default.temporaryDirectory
      .appendingPathComponent("SuzakuPlay", isDirectory: true)
      .appendingPathComponent(UUID().uuidString, isDirectory: true)
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    let link = directory.appendingPathComponent("video.\(videoExtension(for: file, title: title))")
    do {
      do {
        try FileManager.default.linkItem(at: file, to: link)
      } catch {
        try FileManager.default.copyItem(at: file, to: link)
      }
    } catch {
      try? FileManager.default.removeItem(at: directory)
      throw error
    }
    return VideoSource(url: link, temporaryDirectory: directory)
  }

  /// The title's extension when it names a video type, else `mov`/`mp4` from the ISO-BMFF
  /// `ftyp` brand, else `mp4`.
  private static func videoExtension(for file: URL, title: String) -> String {
    let titleExtension = (title as NSString).pathExtension.lowercased()
    if !titleExtension.isEmpty, let type = UTType(filenameExtension: titleExtension),
      type.conforms(to: .audiovisualContent)
    {
      return titleExtension
    }
    if let handle = try? FileHandle(forReadingFrom: file) {
      defer { try? handle.close() }
      let header = (try? handle.read(upToCount: 12)) ?? Data()
      if header.count == 12, header[4..<8] == Data("ftyp".utf8) {
        return header[8..<12] == Data("qt  ".utf8) ? "mov" : "mp4"
      }
    }
    return "mp4"
  }

  func cleanup() {
    if let temporaryDirectory { try? FileManager.default.removeItem(at: temporaryDirectory) }
  }

  /// Builds an authenticated `AVPlayerItem` using HTTP header fields for remote URLs (never
  /// embedding credentials in the URL) and optional title metadata.
  func makePlayerItem(bearerToken: String, title: String) -> AVPlayerItem {
    var options: [String: Any] = [:]
    let headers = Downloader.headers(bearerToken: bearerToken)
    if !url.isFileURL && !headers.isEmpty {
      // Sends the bearer header on every request, including the HTTP Range requests
      // AVFoundation makes while streaming and seeking.
      options["AVURLAssetHTTPHeaderFieldsKey"] = headers
    }
    let item = AVPlayerItem(asset: AVURLAsset(url: url, options: options))
    if !title.isEmpty {
      let metadata = AVMutableMetadataItem()
      metadata.identifier = .commonIdentifierTitle
      metadata.value = title as NSString
      metadata.extendedLanguageTag = "und"
      item.externalMetadata = [metadata]
    }
    return item
  }
}

/// Native video player and share sheet. The player controller is kept while it is on screen
/// or in Picture in Picture, so PiP can restore it.
@MainActor
final class MediaPresenter: NSObject, @MainActor AVPlayerViewControllerDelegate {
  static let shared = MediaPresenter()

  private var playerController: AVPlayerViewController?
  private var playerSource: VideoSource?
  private var pictureInPictureActive = false
  /// Bumped by every presentation; a call overtaken by a newer one while awaiting gives up.
  private var presentGeneration = 0

  // ---- Video ----

  func presentVideo(source: VideoSource, bearerToken: String, title: String) async throws -> Bool {
    // Release (and wait for the dismissal of) a current player first, so the new one is not
    // presented from a controller that is leaving the screen.
    presentGeneration += 1
    let generation = presentGeneration
    await releasePlayer()
    guard generation == presentGeneration else {
      throw RuntimeError("A newer video replaced this one.")
    }

    let item = source.makePlayerItem(bearerToken: bearerToken, title: title)
    let player = AVPlayer(playerItem: item)

    // Plays with the ring/silent switch on and keeps audio in Picture in Picture.
    let session = AVAudioSession.sharedInstance()
    try? session.setCategory(.playback, mode: .moviePlayback)
    try? session.setActive(true)

    let controller = AVPlayerViewController()
    controller.player = player
    controller.allowsPictureInPicturePlayback = true
    controller.canStartPictureInPictureAutomaticallyFromInline = true
    controller.delegate = self
    controller.modalPresentationStyle = .fullScreen
    playerController = controller
    playerSource = source
    PlayerEventSource.shared.attach(player)
    PlayerHudHost.shared.attach(to: controller, player: player)
    do {
      try TopViewController.present(controller) { player.play() }
    } catch {
      endPlayback(controller)
      throw error
    }
    return true
  }

  /// The dismissal of the previous player, awaited by every later `presentVideo`.
  private var pendingRelease: Task<Void, Never>?

  /// Stops and dismisses the current player (also one in Picture in Picture) and waits until
  /// it is off screen, including a dismissal another call started.
  private func releasePlayer() async {
    if let controller = playerController {
      endPlayback(controller)
      let previous = pendingRelease
      pendingRelease = Task { @MainActor in
        await previous?.value
        await MediaPresenter.dismissPlayer(controller)
      }
    }
    await pendingRelease?.value
  }

  /// Dismisses a presented player. Waits for the player's running transition first: UIKit
  /// ignores a dismiss during a transition and never calls its completion. Both waits give up
  /// after a second, so a dropped callback cannot block later players (the stopped player may
  /// then stay on screen).
  private static func dismissPlayer(_ controller: AVPlayerViewController) async {
    if let coordinator = controller.transitionCoordinator {
      await waitOnce(timeout: 1) { done in
        coordinator.animate(alongsideTransition: { _ in }, completion: { _ in done() })
      }
    }
    // Dismiss from the presenter, so an AirPlay or subtitle menu on the player is not all
    // that closes.
    guard let presenter = controller.presentingViewController, !controller.isBeingDismissed else { return }
    await waitOnce(timeout: 1) { done in
      presenter.dismiss(animated: false, completion: done)
    }
  }

  /// Calls `start` with a callback and returns when the callback runs or after `timeout`
  /// seconds, whichever is first. Everything runs on the main thread.
  private static func waitOnce(timeout: TimeInterval, _ start: (@escaping () -> Void) -> Void) async {
    await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
      var resumed = false
      let resume = {
        guard !resumed else { return }
        resumed = true
        continuation.resume()
      }
      DispatchQueue.main.asyncAfter(deadline: .now() + timeout) { resume() }
      start(resume)
    }
  }

  /// Tears down `controller` if it is the current player: stops playback,
  /// deletes a temporary link and hands audio back to other apps.
  private func endPlayback(_ controller: AVPlayerViewController) {
    guard playerController === controller else { return }
    PlayerEventSource.shared.detach(emitClosed: true)
    PlayerHudHost.shared.detach()
    controller.delegate = nil
    controller.player?.pause()
    controller.player?.replaceCurrentItem(with: nil)
    controller.player = nil
    playerController = nil
    pictureInPictureActive = false
    playerSource?.cleanup()
    playerSource = nil
    try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
  }

  func playerViewController(
    _ playerViewController: AVPlayerViewController,
    willEndFullScreenPresentationWithAnimationCoordinator coordinator: any UIViewControllerTransitionCoordinator
  ) {
    coordinator.animate(alongsideTransition: nil) { [weak self] context in
      guard let self, !context.isCancelled, !self.pictureInPictureActive else { return }
      self.endPlayback(playerViewController)
    }
  }

  func playerViewControllerWillStartPictureInPicture(_ playerViewController: AVPlayerViewController) {
    pictureInPictureActive = true
  }

  func playerViewController(
    _ playerViewController: AVPlayerViewController,
    failedToStartPictureInPictureWithError error: any Error
  ) {
    pictureInPictureActive = false
    if playerViewController.presentingViewController == nil {
      endPlayback(playerViewController)
    }
  }

  func playerViewControllerDidStopPictureInPicture(_ playerViewController: AVPlayerViewController) {
    pictureInPictureActive = false
    if playerViewController.presentingViewController == nil {
      endPlayback(playerViewController)
    }
  }

  func playerViewController(
    _ playerViewController: AVPlayerViewController,
    restoreUserInterfaceForPictureInPictureStopWithCompletionHandler completionHandler: @escaping (Bool) -> Void
  ) {
    guard playerViewController.presentingViewController == nil else {
      completionHandler(true)
      return
    }
    do {
      try TopViewController.present(playerViewController) { completionHandler(true) }
    } catch {
      completionHandler(false)
    }
  }

  // ---- Share sheet ----

  /// Resolves `true` when the user completed a share action, `false` when they dismissed it.
  func presentShareSheet(fileURL: URL) async throws -> Bool {
    let top = try TopViewController.require()
    let controller = UIActivityViewController(activityItems: [fileURL], applicationActivities: nil)
    if let popover = controller.popoverPresentationController {
      popover.sourceView = top.view
      popover.sourceRect = CGRect(x: top.view.bounds.midX, y: top.view.bounds.midY, width: 0, height: 0)
      popover.permittedArrowDirections = []
    }
    return try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Bool, any Error>) in
      var resumed = false
      // Can run more than once (an action extension returns to the sheet); resume once.
      controller.completionWithItemsHandler = { _, completed, _, _ in
        guard !resumed else { return }
        resumed = true
        continuation.resume(returning: completed)
      }
      do {
        try TopViewController.present(controller)
      } catch {
        guard !resumed else { return }
        resumed = true
        continuation.resume(throwing: error)
      }
    }
  }
}

/// Saves a local photo or video file to the photo library with add-only access.
enum PhotoLibrarySaver {
  static func save(fileURL: URL, isVideo: Bool) async throws {
    let status = await PHPhotoLibrary.requestAuthorization(for: .addOnly)
    guard status == .authorized || status == .limited else {
      throw RuntimeError(
        "Suzaku may not add to your Photos library. Allow it in Settings > Privacy & Security > Photos.")
    }
    try await PHPhotoLibrary.shared().performChanges {
      let options = PHAssetResourceCreationOptions()
      options.shouldMoveFile = false
      options.originalFilename = fileURL.lastPathComponent
      PHAssetCreationRequest.forAsset().addResource(with: isVideo ? .video : .photo, fileURL: fileURL, options: options)
    }
  }
}
