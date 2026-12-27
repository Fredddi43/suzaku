internal import BackgroundTasks
internal import Foundation
internal import NitroModules
internal import Photos
internal import UIKit
internal import UniformTypeIdentifiers

/// Opt-in background camera-roll backup on iOS:
/// - Requests `.readWrite` photo library access (handling `.authorized` and `.limited`).
/// - Enumerates `PHAssetCollection` albums and candidate `PHAsset`s.
/// - Streams asset bytes through `Blake3Hasher` and directly to `uploads/<uuid>.transfer` on disk.
/// - Observes `PHPhotoLibraryChangeObserver` and schedules `BGProcessingTaskRequest` with
///   network and optional external power gates, handing staged files to `BackgroundUploads.shared`.
final class CameraBackup: NSObject, PHPhotoLibraryChangeObserver, @unchecked Sendable {
  static let shared = CameraBackup()
  static let backgroundTaskIdentifier = "com.lipphardt.suzaku.camera-backup"

  private static let configDefaultsKey = "suzaku.cameraBackup.config"
  private static let verifiedDefaultsKey = "suzaku.cameraBackup.verified"
  private static let checkHashesBatch = 256

  private let lock = NSLock()
  private var observerCallback: (any Callback<String, Void>)?
  private var registeredPhotoObserver = false
  private var registeredBackgroundTask = false

  struct Config: Codable {
    var enabled: Bool
    var albumIds: [String]
    var wifiOnly: Bool
    var chargingOnly: Bool
    var serverUrl: String
    var folderId: String?
    var tags: [String]
  }

  struct VerifiedRecord: Codable {
    var hash: String
    var modifiedAtMs: Int64
    var status: String
  }

  func registerBackgroundTasks() {
    lock.lock()
    let alreadyRegistered = registeredBackgroundTask
    registeredBackgroundTask = true
    lock.unlock()
    guard !alreadyRegistered else { return }

    BGTaskScheduler.shared.register(forTaskWithIdentifier: Self.backgroundTaskIdentifier, using: nil) { task in
      guard let processingTask = task as? BGProcessingTask else {
        task.setTaskCompleted(success: false)
        return
      }
      self.handleBackgroundProcessingTask(processingTask)
    }
  }

  // ---- Permissions ----

  static func mapAuthorization(_ status: PHAuthorizationStatus) -> String {
    switch status {
    case .authorized: return "authorized"
    case .limited: return "limited"
    case .denied, .restricted: return "denied"
    case .notDetermined: return "not_determined"
    @unknown default: return "denied"
    }
  }

  func permission(request: Bool) async -> String {
    let current = PHPhotoLibrary.authorizationStatus(for: .readWrite)
    if !request || current == .authorized || current == .limited {
      return Self.mapAuthorization(current)
    }
    let updated = await PHPhotoLibrary.requestAuthorization(for: .readWrite)
    return Self.mapAuthorization(updated)
  }

  // ---- Album & asset enumeration ----

  func listAlbums() -> String {
    let status = PHPhotoLibrary.authorizationStatus(for: .readWrite)
    guard status == .authorized || status == .limited else { return "[]" }

    var seen = Set<String>()
    var albums = [[String: Any]]()
    let mediaPredicate = NSPredicate(
      format: "mediaType == %d || mediaType == %d",
      PHAssetMediaType.image.rawValue,
      PHAssetMediaType.video.rawValue
    )

    func appendCollections(_ result: PHFetchResult<PHAssetCollection>) {
      result.enumerateObjects { collection, _, _ in
        let id = collection.localIdentifier
        guard !id.isEmpty, seen.insert(id).inserted else { return }
        let options = PHFetchOptions()
        options.predicate = mediaPredicate
        let count = PHAsset.fetchAssets(in: collection, options: options).count
        guard count > 0 else { return }
        albums.append([
          "id": id,
          "title": collection.localizedTitle ?? id,
          "count": count,
        ])
      }
    }

    appendCollections(PHAssetCollection.fetchAssetCollections(with: .smartAlbum, subtype: .smartAlbumUserLibrary, options: nil))
    appendCollections(PHAssetCollection.fetchAssetCollections(with: .smartAlbum, subtype: .smartAlbumFavorites, options: nil))
    appendCollections(PHAssetCollection.fetchAssetCollections(with: .smartAlbum, subtype: .smartAlbumScreenshots, options: nil))
    appendCollections(PHAssetCollection.fetchAssetCollections(with: .smartAlbum, subtype: .smartAlbumVideos, options: nil))
    appendCollections(PHAssetCollection.fetchAssetCollections(with: .album, subtype: .any, options: nil))

    guard let data = try? JSONSerialization.data(withJSONObject: albums) else { return "[]" }
    return String(decoding: data, as: UTF8.self)
  }

  func listAssets(albumIdsJson: String, sinceMs: Int64, limit: Int) -> String {
    let albumIds = (try? JSONDecoder().decode([String].self, from: Data(albumIdsJson.utf8))) ?? []
    let items = queryAssets(albumIds: albumIds, sinceMs: sinceMs, limit: max(1, min(limit, 2000)))
    guard let data = try? JSONSerialization.data(withJSONObject: items) else { return "[]" }
    return String(decoding: data, as: UTF8.self)
  }

  private func queryAssets(albumIds: [String], sinceMs: Int64, limit: Int) -> [[String: Any]] {
    let status = PHPhotoLibrary.authorizationStatus(for: .readWrite)
    guard status == .authorized || status == .limited, !albumIds.isEmpty else { return [] }

    let collections = PHAssetCollection.fetchAssetCollections(withLocalIdentifiers: albumIds, options: nil)
    var seenAssets = Set<String>()
    var results = [[String: Any]]()
    let sinceDate = sinceMs > 0 ? Date(timeIntervalSince1970: Double(sinceMs) / 1000.0) : nil

    collections.enumerateObjects { collection, _, stopCollections in
      let options = PHFetchOptions()
      options.sortDescriptors = [NSSortDescriptor(key: "modificationDate", ascending: false)]
      let assets = PHAsset.fetchAssets(in: collection, options: options)
      assets.enumerateObjects { asset, _, stopAssets in
        if results.count >= limit {
          stopAssets.pointee = true
          stopCollections.pointee = true
          return
        }
        guard asset.mediaType == .image || asset.mediaType == .video else { return }
        guard seenAssets.insert(asset.localIdentifier).inserted else { return }
        let modDate = asset.modificationDate ?? asset.creationDate ?? Date(timeIntervalSince1970: 0)
        if let sinceDate, modDate < sinceDate { return }
        let isVideo = asset.mediaType == .video
        let resource = Self.primaryResource(for: asset)
        let filename = resource?.originalFilename ?? (isVideo ? "video.mov" : "photo.jpg")
        let utType = resource.flatMap { UTType($0.uniformTypeIdentifier) }
        let mimeType = utType?.preferredMIMEType ?? (isVideo ? "video/quicktime" : "image/jpeg")
        let sizeBytes = (resource?.value(forKey: "fileSize") as? Int64) ?? 0
        results.append([
          "id": asset.localIdentifier,
          "albumId": collection.localIdentifier,
          "filename": filename,
          "mimeType": mimeType,
          "sizeBytes": max(0, sizeBytes),
          "modifiedAtMs": Int64(modDate.timeIntervalSince1970 * 1000.0),
          "isVideo": isVideo,
        ])
      }
    }
    return results
  }

  private static func primaryResource(for asset: PHAsset) -> PHAssetResource? {
    let resources = PHAssetResource.assetResources(for: asset)
    if asset.mediaType == .video {
      return resources.first(where: { $0.type == .video || $0.type == .fullSizeVideo }) ?? resources.first
    }
    return resources.first(where: { $0.type == .photo || $0.type == .fullSizePhoto }) ?? resources.first
  }

  // ---- Streaming BLAKE3 hashing & disk staging ----

  func hashAsset(assetId: String) async -> String {
    guard let asset = PHAsset.fetchAssets(withLocalIdentifiers: [assetId], options: nil).firstObject,
          let resource = Self.primaryResource(for: asset) else {
      return ""
    }
    let options = PHAssetResourceRequestOptions()
    options.isNetworkAccessAllowed = true
    return await withCheckedContinuation { continuation in
      var hasher = Blake3Hasher()
      var totalBytes: Int64 = 0
      PHAssetResourceManager.default().requestData(for: resource, options: options, dataReceivedHandler: { chunk in
        totalBytes += Int64(chunk.count)
        if totalBytes <= ImportPickers.maxBytes {
          hasher.update(chunk)
        }
      }, completionHandler: { error in
        if error != nil || totalBytes <= 0 || totalBytes > ImportPickers.maxBytes {
          continuation.resume(returning: "")
        } else {
          continuation.resume(returning: hasher.finalizeHex())
        }
      })
    }
  }

  func stageAsset(assetId: String) async -> String {
    guard let asset = PHAsset.fetchAssets(withLocalIdentifiers: [assetId], options: nil).firstObject,
          let resource = Self.primaryResource(for: asset) else {
      return ""
    }
    let isVideo = asset.mediaType == .video
    let utType = UTType(resource.uniformTypeIdentifier)
    let mimeType = utType?.preferredMIMEType ?? (isVideo ? "video/quicktime" : "image/jpeg")
    let filename = Downloader.sanitizedFilename(resource.originalFilename, fallback: isVideo ? "video.mov" : "photo.jpg")
    let relPath = "uploads/" + UUID().uuidString + ".transfer"
    guard let destination = try? OfflineCache.fileURL(relPath: relPath) else { return "" }
    do {
      try OfflineCache.ensureParent(of: destination)
      FileManager.default.createFile(atPath: destination.path, contents: nil, attributes: [
        .protectionKey: FileProtectionType.completeUntilFirstUserAuthentication
      ])
    } catch {
      return ""
    }
    guard let handle = try? FileHandle(forWritingTo: destination) else {
      try? FileManager.default.removeItem(at: destination)
      return ""
    }

    let options = PHAssetResourceRequestOptions()
    options.isNetworkAccessAllowed = true

    let result: (Int64, String)? = await withCheckedContinuation { continuation in
      var hasher = Blake3Hasher()
      var totalBytes: Int64 = 0
      var writeFailed = false
      PHAssetResourceManager.default().requestData(for: resource, options: options, dataReceivedHandler: { chunk in
        guard !writeFailed else { return }
        totalBytes += Int64(chunk.count)
        if totalBytes > ImportPickers.maxBytes {
          writeFailed = true
          return
        }
        do {
          try handle.write(contentsOf: chunk)
          hasher.update(chunk)
        } catch {
          writeFailed = true
        }
      }, completionHandler: { error in
        try? handle.close()
        if error != nil || writeFailed || totalBytes <= 0 {
          try? FileManager.default.removeItem(at: destination)
          continuation.resume(returning: nil)
        } else {
          var values = URLResourceValues()
          values.isExcludedFromBackup = true
          var destCopy = destination
          try? destCopy.setResourceValues(values)
          continuation.resume(returning: (totalBytes, hasher.finalizeHex()))
        }
      })
    }

    guard let (sizeBytes, blake3) = result else { return "" }
    let payload: [String: Any] = [
      "filename": filename,
      "mimeType": mimeType,
      "sizeBytes": sizeBytes,
      "transferPath": relPath,
      "blake3": blake3,
      "base64Data": "",
    ]
    guard let json = try? JSONSerialization.data(withJSONObject: payload) else { return "" }
    return String(decoding: json, as: UTF8.self)
  }

  // ---- Configuration, observer, and BGProcessingTask ----

  func configure(configJson: String) -> Bool {
    guard let config = try? JSONDecoder().decode(Config.self, from: Data(configJson.utf8)) else {
      return false
    }
    UserDefaults.standard.set(configJson, forKey: Self.configDefaultsKey)
    TransferPolicy.shared.wifiOnly = config.wifiOnly
    TransferPolicy.shared.chargingOnly = config.chargingOnly

    if !config.enabled || config.albumIds.isEmpty || config.serverUrl.isEmpty {
      BGTaskScheduler.shared.cancel(taskRequestWithIdentifier: Self.backgroundTaskIdentifier)
      return true
    }
    scheduleBackgroundProcessing(chargingOnly: config.chargingOnly)
    return true
  }

  private func scheduleBackgroundProcessing(chargingOnly: Bool) {
    let request = BGProcessingTaskRequest(identifier: Self.backgroundTaskIdentifier)
    request.requiresNetworkConnectivity = true
    request.requiresExternalPower = chargingOnly
    request.earliestBeginDate = Date(timeIntervalSinceNow: 15 * 60)
    try? BGTaskScheduler.shared.submit(request)
  }

  func observe(callback: (any Callback<String, Void>)?) {
    lock.lock()
    observerCallback = callback
    let shouldRegister = callback != nil && !registeredPhotoObserver
    let shouldUnregister = callback == nil && registeredPhotoObserver
    if shouldRegister { registeredPhotoObserver = true }
    if shouldUnregister { registeredPhotoObserver = false }
    lock.unlock()

    if shouldRegister {
      PHPhotoLibrary.shared().register(self)
    } else if shouldUnregister {
      PHPhotoLibrary.shared().unregisterChangeObserver(self)
    }
  }

  func photoLibraryDidChange(_ changeInstance: PHChange) {
    lock.lock()
    let cb = observerCallback
    lock.unlock()
    cb?.callAndForget("{\"type\":\"library_changed\"}")
  }

  private func handleBackgroundProcessingTask(_ task: BGProcessingTask) {
    let work = Task {
      let ok = await self.runBackgroundPass()
      task.setTaskCompleted(success: ok)
    }
    task.expirationHandler = {
      work.cancel()
    }
  }

  private func runBackgroundPass() async -> Bool {
    guard let raw = UserDefaults.standard.string(forKey: Self.configDefaultsKey),
          let config = try? JSONDecoder().decode(Config.self, from: Data(raw.utf8)),
          config.enabled, !config.albumIds.isEmpty, !config.serverUrl.isEmpty else {
      return true
    }
    defer { scheduleBackgroundProcessing(chargingOnly: config.chargingOnly) }

    if TransferPolicy.shared.waiting || TransferPolicy.shared.waitingForCharging {
      return false
    }
    let status = PHPhotoLibrary.authorizationStatus(for: .readWrite)
    guard status == .authorized || status == .limited else { return true }

    let token = (try? SecretStore.get(key: "bearer_token")) ?? ""
    var verifiedAll = (UserDefaults.standard.data(forKey: Self.verifiedDefaultsKey)
      .flatMap { try? JSONDecoder().decode([String: [String: VerifiedRecord]].self, from: $0) }) ?? [:]
    var serverVerified = verifiedAll[config.serverUrl] ?? [:]

    let assets = queryAssets(albumIds: config.albumIds, sinceMs: 0, limit: 128)
    let candidates = assets.filter { item in
      guard let id = item["id"] as? String,
            let mod = item["modifiedAtMs"] as? Int64 else { return false }
      return serverVerified[id]?.modifiedAtMs != mod
    }
    if candidates.isEmpty { return true }

    var hashed = [(asset: [String: Any], id: String, mod: Int64, digest: String)]()
    for asset in candidates {
      if Task.isCancelled || TransferPolicy.shared.waiting || TransferPolicy.shared.waitingForCharging {
        return false
      }
      guard let id = asset["id"] as? String, let mod = asset["modifiedAtMs"] as? Int64 else { continue }
      let digest = await hashAsset(assetId: id)
      if digest.count == 64 {
        hashed.append((asset, id, mod, digest))
      }
    }

    var existing = Set<String>()
    var supported = true
    var idx = 0
    while idx < hashed.count && supported {
      let end = min(idx + Self.checkHashesBatch, hashed.count)
      let batch = hashed[idx..<end].map(\.digest)
      if let matched = await checkHashesRemote(serverUrl: config.serverUrl, token: token, hashes: batch) {
        existing.formUnion(matched)
      } else {
        supported = false
      }
      idx = end
    }

    for entry in hashed {
      if Task.isCancelled { break }
      if existing.contains(entry.digest) {
        serverVerified[entry.id] = VerifiedRecord(hash: entry.digest, modifiedAtMs: entry.mod, status: "skipped")
        continue
      }
      let stagedRaw = await stageAsset(assetId: entry.id)
      guard let stagedData = stagedRaw.data(using: .utf8),
            let staged = try? JSONSerialization.jsonObject(with: stagedData) as? [String: Any],
            let transferPath = staged["transferPath"] as? String,
            let filename = staged["filename"] as? String,
            let mimeType = staged["mimeType"] as? String,
            let sourceURL = try? OfflineCache.fileURL(relPath: transferPath),
            let streamURL = buildStreamURL(config: config, filename: filename, mimeType: mimeType) else {
        continue
      }
      var request = URLRequest(url: streamURL, timeoutInterval: 1800)
      request.httpMethod = "POST"
      request.allowsCellularAccess = !config.wifiOnly
      request.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
      request.setValue(entry.digest, forHTTPHeaderField: "X-Suzaku-Blake3")
      for (name, value) in Downloader.headers(bearerToken: token) {
        request.setValue(value, forHTTPHeaderField: name)
      }
      await BackgroundUploads.shared.enqueueDetached(request, source: sourceURL, path: transferPath)
      serverVerified[entry.id] = VerifiedRecord(hash: entry.digest, modifiedAtMs: entry.mod, status: "queued")
    }

    verifiedAll[config.serverUrl] = serverVerified
    if let encoded = try? JSONEncoder().encode(verifiedAll) {
      UserDefaults.standard.set(encoded, forKey: Self.verifiedDefaultsKey)
    }
    return true
  }

  private func checkHashesRemote(serverUrl: String, token: String, hashes: [String]) async -> Set<String>? {
    guard !hashes.isEmpty, let url = URL(string: "\(serverUrl.trimmingCharacters(in: CharacterSet(charactersIn: "/")))/api/item/check-hashes") else {
      return []
    }
    var request = URLRequest(url: url, timeoutInterval: 20)
    request.httpMethod = "POST"
    request.setValue("application/json", forHTTPHeaderField: "Content-Type")
    for (name, value) in Downloader.headers(bearerToken: token) {
      request.setValue(value, forHTTPHeaderField: name)
    }
    request.httpBody = try? JSONSerialization.data(withJSONObject: ["hashes": hashes])
    guard let (data, response) = try? await URLSession.shared.data(for: request),
          let http = response as? HTTPURLResponse else {
      return nil
    }
    if http.statusCode == 404 || http.statusCode == 405 || !(200...299).contains(http.statusCode) {
      return nil
    }
    guard let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }
    let inner = (obj["data"] as? [String: Any]) ?? obj
    let list = (inner["existing"] as? [String]) ?? []
    return Set(list.map { $0.lowercased() }.filter { $0.count == 64 })
  }

  private func buildStreamURL(config: Config, filename: String, mimeType: String) -> URL? {
    let base = config.serverUrl.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
    guard var components = URLComponents(string: "\(base)/api/item/upload/stream") else { return nil }
    var items = [
      URLQueryItem(name: "filename", value: filename),
      URLQueryItem(name: "mimeType", value: mimeType),
    ]
    if let folderId = config.folderId, !folderId.isEmpty {
      items.append(URLQueryItem(name: "folderId", value: folderId))
    }
    if !config.tags.isEmpty {
      items.append(URLQueryItem(name: "tags", value: config.tags.joined(separator: ",")))
    }
    items.append(URLQueryItem(name: "resume", value: "1"))
    components.queryItems = items
    return components.url
  }
}

extension HybridSuzakuNative {
  func waitingForCharging() throws -> Bool { TransferPolicy.shared.waitingForCharging }

  func setChargingOnly(enabled: Bool) throws { TransferPolicy.shared.chargingOnly = enabled }

  func cameraBackupPermission(request: Bool) throws -> any Promise<String> {
    .async { await CameraBackup.shared.permission(request: request) }
  }

  func cameraBackupAlbums() throws -> any Promise<String> {
    .async { CameraBackup.shared.listAlbums() }
  }

  func cameraBackupAssets(albumIdsJson: String, sinceMs: Double, limit: Double) throws -> any Promise<String> {
    .async { CameraBackup.shared.listAssets(albumIdsJson: albumIdsJson, sinceMs: Int64(sinceMs), limit: Int(limit)) }
  }

  func hashCameraAsset(assetId: String) throws -> any Promise<String> {
    .async { await CameraBackup.shared.hashAsset(assetId: assetId) }
  }

  func stageCameraAsset(assetId: String) throws -> any Promise<String> {
    .async { await CameraBackup.shared.stageAsset(assetId: assetId) }
  }

  func configureCameraBackup(configJson: String) throws -> any Promise<Bool> {
    .async { CameraBackup.shared.configure(configJson: configJson) }
  }

  func observeCameraBackup(callback: (any Callback<String, Void>)?) throws {
    CameraBackup.shared.observe(callback: callback)
  }
}
