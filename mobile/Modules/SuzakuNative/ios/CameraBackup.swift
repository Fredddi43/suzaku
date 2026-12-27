internal import BackgroundTasks
internal import Foundation
internal import NitroModules
internal import Photos
internal import UIKit
internal import UniformTypeIdentifiers
internal import CryptoKit
internal import SQLite3

// A private, per-destination ledger. A row is final only after a matching
// server hash or a completed upload. Failed rows remain eligible next time.
private final class BackupLedger {
  private var db: OpaquePointer?

  init(scope: String) throws {
    var root = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
      .appendingPathComponent("CameraBackup", isDirectory: true)
    try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    var values = URLResourceValues()
    values.isExcludedFromBackup = true
    try root.setResourceValues(values)
    let name = SHA256.hash(data: Data(scope.utf8)).map { String(format: "%02x", $0) }.joined()
    guard sqlite3_open(root.appendingPathComponent(name).path, &db) == SQLITE_OK else {
      throw CocoaError(.fileWriteUnknown)
    }
    sqlite3_busy_timeout(db, 1000)
    guard sqlite3_exec(db, "CREATE TABLE IF NOT EXISTS assets (id TEXT PRIMARY KEY, modified INTEGER, status TEXT)",
                       nil, nil, nil) == SQLITE_OK else { throw CocoaError(.fileWriteUnknown) }
  }

  deinit { sqlite3_close(db) }

  private func statement(_ sql: String, id: String, modified: Int64) throws -> OpaquePointer {
    var stmt: OpaquePointer?
    guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else { throw CocoaError(.fileReadUnknown) }
    sqlite3_bind_text(stmt, 1, id, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self))
    sqlite3_bind_int64(stmt, 2, modified)
    return stmt
  }

  func confirmed(_ id: String, _ modified: Int64) throws -> Bool {
    let stmt = try statement("SELECT 1 FROM assets WHERE id=? AND modified=? AND status IN ('backedUp','skipped')",
                             id: id, modified: modified)
    defer { sqlite3_finalize(stmt) }
    return sqlite3_step(stmt) == SQLITE_ROW
  }

  func record(_ id: String, _ modified: Int64, _ status: String) throws {
    let stmt = try statement("INSERT OR REPLACE INTO assets VALUES(?,?,?)", id: id, modified: modified)
    defer { sqlite3_finalize(stmt) }
    sqlite3_bind_text(stmt, 3, status, -1, unsafeBitCast(-1, to: sqlite3_destructor_type.self))
    guard sqlite3_step(stmt) == SQLITE_DONE else { throw CocoaError(.fileWriteUnknown) }
  }

  func counts() -> [String: Any] {
    var stmt: OpaquePointer?
    var result = [String: Any]()
    guard sqlite3_prepare_v2(db, "SELECT status,count(*) FROM assets GROUP BY status", -1, &stmt, nil) == SQLITE_OK else { return result }
    defer { sqlite3_finalize(stmt) }
    while sqlite3_step(stmt) == SQLITE_ROW {
      result[String(cString: sqlite3_column_text(stmt, 0))] = Int(sqlite3_column_int(stmt, 1))
    }
    return result
  }
}

private final class NoBackupRedirects: NSObject, URLSessionTaskDelegate, @unchecked Sendable {
  func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                  newRequest request: URLRequest, completionHandler: @escaping (URLRequest?) -> Void) {
    completionHandler(nil)
  }
}

final class CameraBackup: NSObject, PHPhotoLibraryChangeObserver, @unchecked Sendable {
  static let shared = CameraBackup()
  static let backgroundTaskIdentifier = "com.lipphardt.suzaku.camera-backup"

  private static let configDefaultsKey = "suzaku.cameraBackup.config"
  private static let bindingKey = "suzaku.cameraBackup.binding"
  private let lock = NSLock()
  private var registeredPhotoObserver = false
  private var registeredBackgroundTask = false
  private var work: Task<Bool, Never>?
  private var generation = 0
  private var pending = 0
  private static let staging = FileManager.default.temporaryDirectory.appendingPathComponent("CameraBackup", isDirectory: true)

  struct Config: Codable {
    var enabled: Bool
    var albumIds: [String]
    var wifiOnly: Bool
    var chargingOnly: Bool
    var serverUrl: String
    var scope: String
    var profileId: String
    var backupLibraryId: String
    var folderId: String?
    var tags: [String]
  }

  func registerBackgroundTasks() {
    lock.lock()
    let alreadyRegistered = registeredBackgroundTask
    registeredBackgroundTask = true
    lock.unlock()
    guard !alreadyRegistered else { return }

    try? FileManager.default.removeItem(at: Self.staging)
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

  private static func primaryResource(for asset: PHAsset) -> PHAssetResource? {
    let resources = PHAssetResource.assetResources(for: asset)
    if asset.mediaType == .video {
      return resources.first(where: { $0.type == .video || $0.type == .fullSizeVideo })
    }
    return resources.first(where: { $0.type == .photo || $0.type == .fullSizePhoto })
  }

  private func saved() -> (Config, String)? {
    guard let raw = UserDefaults.standard.string(forKey: Self.configDefaultsKey),
          let config = try? JSONDecoder().decode(Config.self, from: Data(raw.utf8)),
          config.enabled, !config.albumIds.isEmpty, !config.scope.isEmpty, !config.backupLibraryId.isEmpty
    else { return nil }
    return (config, raw)
  }

  private func binding(_ raw: String, _ token: String) -> Data {
    Data(SHA256.hash(data: Data((raw + "\0" + token).utf8)))
  }

  func configure(_ raw: String, token: String) -> Bool {
    let config = try? JSONDecoder().decode(Config.self, from: Data(raw.utf8))
    let enabled = config?.enabled == true && config?.albumIds.isEmpty == false && !token.isEmpty
    let digest = binding(raw, token)
    let defaults = UserDefaults.standard
    return lock.withLock {
      if defaults.data(forKey: Self.bindingKey) != digest || !enabled {
        generation += 1
        work?.cancel()
        work = nil
        pending = 0
        defaults.removeObject(forKey: Self.bindingKey)
        defaults.removeObject(forKey: Self.configDefaultsKey)
        BGTaskScheduler.shared.cancel(taskRequestWithIdentifier: Self.backgroundTaskIdentifier)
      }
      if !enabled {
        if registeredPhotoObserver {
          PHPhotoLibrary.shared().unregisterChangeObserver(self)
          registeredPhotoObserver = false
        }
        return raw.isEmpty || config?.enabled == false
      }
      guard let config else { return false }
      defaults.set(raw, forKey: Self.configDefaultsKey)
      defaults.set(digest, forKey: Self.bindingKey)
      if !registeredPhotoObserver {
        PHPhotoLibrary.shared().register(self)
        registeredPhotoObserver = true
      }
      schedule(config)
      return true
    }
  }

  private func schedule(_ config: Config) {
    let request = BGProcessingTaskRequest(identifier: Self.backgroundTaskIdentifier)
    request.requiresNetworkConnectivity = true
    request.requiresExternalPower = config.chargingOnly
    request.earliestBeginDate = Date(timeIntervalSinceNow: 15 * 60)
    try? BGTaskScheduler.shared.submit(request)
  }

  func photoLibraryDidChange(_ changeInstance: PHChange) {
    _ = start()
  }

  private func handleBackgroundProcessingTask(_ task: BGProcessingTask) {
    guard let pass = start(background: true) else { task.setTaskCompleted(success: true); return }
    task.expirationHandler = { pass.cancel() }
    Task { task.setTaskCompleted(success: await pass.value) }
  }

  // One owner for both BGProcessing and foreground work. Revoke by cancelling
  // the actual URLSession/PhotoKit task, including on A -> B -> A switches.
  func start(scope: String? = nil, background: Bool = false) -> Task<Bool, Never>? {
    lock.withLock {
      guard let (config, raw) = saved(), scope == nil || scope == config.scope else { return nil }
      if background { schedule(config) }
      if let work { return work }
      let epoch = generation
      let pass = Task.detached(priority: .utility) {
        defer {
          self.lock.withLock {
            if self.generation == epoch {
              self.work = nil
              self.pending = 0
            }
          }
        }
        do {
          try Task.checkCancellation()
          guard let token = try SecretStore.get(key: "profile_token_" + config.profileId), !token.isEmpty,
                self.binding(raw, token) == UserDefaults.standard.data(forKey: Self.bindingKey) else { return false }
          // A cold BGProcessing launch may precede the first NWPath update.
          if config.wifiOnly && !TransferPolicy.shared.backupWifiAvailable {
            try await Task.sleep(nanoseconds: 1_000_000_000)
          }
          // PhotoKit can fetch iCloud originals and an upload can span a
          // power change. Cancel either operation when its gate closes.
          let monitor = Task {
            guard config.wifiOnly || config.chargingOnly else { return }
            while !Task.isCancelled {
              do { try await Task.sleep(nanoseconds: 1_000_000_000) } catch { return }
              if await self.pause(config) != nil {
                self.lock.withLock {
                  if self.generation == epoch { self.work?.cancel() }
                }
                return
              }
            }
          }
          defer { monitor.cancel() }
          return try await self.scan(config, token: token)
        } catch { return false }
      }
      work = pass
      return pass
    }
  }

  @MainActor
  private func pause(_ config: Config) -> String? {
    if config.wifiOnly && !TransferPolicy.shared.backupWifiAvailable { return "wifi" }
    if config.chargingOnly {
      UIDevice.current.isBatteryMonitoringEnabled = true
      let state = UIDevice.current.batteryState
      if state != .charging && state != .full { return "charging" }
    }
    return nil
  }

  func status(_ scope: String) async -> String {
    guard let (config, _) = saved(), config.scope == scope else { return "{}" }
    var result = (try? BackupLedger(scope: scope).counts()) ?? [:]
    lock.withLock {
      result["pending"] = pending
      result["running"] = work != nil
    }
    result["pausedReason"] = await pause(config)
    guard let data = try? JSONSerialization.data(withJSONObject: result) else { return "{}" }
    return String(decoding: data, as: UTF8.self)
  }

  private func gate(_ config: Config) async throws {
    try Task.checkCancellation()
    guard await pause(config) == nil else { throw CancellationError() }
    try Task.checkCancellation()
  }

  private struct Candidate {
    let id: String
    let collection: PHAssetCollection
    let modified: Int64
    let resource: PHAssetResource
    let digest: String
  }

  private func scan(_ config: Config, token: String) async throws -> Bool {
    let permission = PHPhotoLibrary.authorizationStatus(for: .readWrite)
    guard permission == .authorized || permission == .limited else { return false }
    try await gate(config)
    let ledger = try BackupLedger(scope: config.scope)
    let options = PHFetchOptions()
    options.sortDescriptors = [NSSortDescriptor(key: "modificationDate", ascending: false)]
    let collections = PHAssetCollection.fetchAssetCollections(withLocalIdentifiers: config.albumIds, options: nil)
    let session = URLSession(configuration: .ephemeral, delegate: NoBackupRedirects(), delegateQueue: nil)
    defer { session.invalidateAndCancel() }
    var failed = false
    var page = [Candidate]()
    func flush() async throws {
      guard !page.isEmpty else { return }
      try await gate(config)
      lock.withLock { if !Task.isCancelled { pending = page.count } }
      var existing: Set<String>
      do {
        existing = try await checkHashes(config, token, page.map(\.digest), session)
      } catch {
        try await gate(config)
        for entry in page { try ledger.record(entry.id, entry.modified, "failed") }
        throw error
      }
      for entry in page {
        try await gate(config)
        var status = "skipped"
        if !existing.contains(entry.digest) {
          do {
            try await upload(entry, config, token, session)
            existing.insert(entry.digest)
            status = "backedUp"
          } catch {
            try await gate(config)
            failed = true
            status = "failed"
          }
        }
        try Task.checkCancellation()
        try ledger.record(entry.id, entry.modified, status)
        lock.withLock { if !Task.isCancelled { pending -= 1 } }
      }
      page.removeAll(keepingCapacity: true)
    }

    // PHFetchResult is lazy. Walk every selected collection, retaining only
    // one batch of unconfirmed resources, including older videos.
    for i in 0..<collections.count {
      let collection = collections.object(at: i)
      let assets = PHAsset.fetchAssets(in: collection, options: options)
      for j in 0..<assets.count {
        try Task.checkCancellation()
        let asset = assets.object(at: j)
        guard asset.mediaType == .image || asset.mediaType == .video else { continue }
        let id = asset.localIdentifier
        let modified = Int64(((asset.modificationDate ?? asset.creationDate)?.timeIntervalSince1970 ?? 0) * 1000)
        if try ledger.confirmed(id, modified) { continue }
        if asset.mediaType == .video { try await flush() }
        try await gate(config)
        do {
          guard let resource = Self.primaryResource(for: asset) else { throw CocoaError(.fileReadUnknown) }
          let digest = try await read(resource, to: nil)
          page.append(Candidate(id: id, collection: collection, modified: modified, resource: resource, digest: digest))
        } catch {
          try await gate(config)
          try ledger.record(id, modified, "failed")
          failed = true
        }
        if page.count == 16 || asset.mediaType == .video { try await flush() }
      }
      try await flush()
    }
    return !failed
  }

  // PhotoKit can call back even after cancellation. Cancel the request itself
  // and let its completion handler settle the continuation exactly once.
  private final class PhotoRead: @unchecked Sendable {
    private let lock = NSLock()
    private var request: PHAssetResourceDataRequestID?
    private var cancelled = false
    func attach(_ id: PHAssetResourceDataRequestID) {
      if lock.withLock({ request = id; return cancelled }) {
        PHAssetResourceManager.default().cancelDataRequest(id)
      }
    }
    func cancel() {
      if let id = lock.withLock({ cancelled = true; return request }) {
        PHAssetResourceManager.default().cancelDataRequest(id)
      }
    }
  }

  private func read(_ resource: PHAssetResource, to file: FileHandle?) async throws -> String {
    let read = PhotoRead()
    let options = PHAssetResourceRequestOptions()
    options.isNetworkAccessAllowed = true
    return try await withTaskCancellationHandler {
      try Task.checkCancellation()
      return try await withCheckedThrowingContinuation { continuation in
        var total: Int64 = 0
        var hasher = Blake3Hasher()
        var failed = false
        let id = PHAssetResourceManager.default().requestData(for: resource, options: options, dataReceivedHandler: { chunk in
          guard !failed else { return }
          total += Int64(chunk.count)
          do {
            guard total <= ImportPickers.maxBytes else { throw CocoaError(.fileReadTooLarge) }
            if let file { try file.write(contentsOf: chunk) } else { hasher.update(chunk) }
          } catch {
            failed = true
            read.cancel()
          }
        }, completionHandler: { error in
          if let error { continuation.resume(throwing: error) }
          else if failed || total == 0 { continuation.resume(throwing: CocoaError(.fileReadUnknown)) }
          else { continuation.resume(returning: file == nil ? hasher.finalizeHex() : "") }
        })
        read.attach(id)
      }
    } onCancel: { read.cancel() }
  }

  private func request(_ url: URL, _ config: Config, _ token: String) -> URLRequest {
    var request = URLRequest(url: url, timeoutInterval: 60)
    request.httpMethod = "POST"
    request.allowsCellularAccess = !config.wifiOnly
    request.setValue(config.backupLibraryId, forHTTPHeaderField: "X-Suzaku-Backup-Library")
    for (name, value) in Downloader.headers(bearerToken: token) { request.setValue(value, forHTTPHeaderField: name) }
    return request
  }

  private func receipt(_ result: (Data, URLResponse)) throws -> [String: Any] {
    guard (result.1 as? HTTPURLResponse)?.statusCode == 200,
          let json = try JSONSerialization.jsonObject(with: result.0) as? [String: Any],
          json["status"] as? String == "success", let data = json["data"] as? [String: Any]
    else { throw URLError(.badServerResponse) }
    return data
  }

  private func checkHashes(_ config: Config, _ token: String, _ hashes: [String], _ session: URLSession) async throws -> Set<String> {
    guard let url = URL(string: config.serverUrl + "/api/item/check-hashes") else { throw URLError(.badURL) }
    var check = request(url, config, token)
    check.setValue("application/json", forHTTPHeaderField: "Content-Type")
    check.httpBody = try JSONSerialization.data(withJSONObject: ["hashes": hashes, "backupLibraryId": config.backupLibraryId])
    let data = try receipt(await session.data(for: check))
    guard data["backupLibraryId"] as? String == config.backupLibraryId,
          let existing = data["existing"] as? [String] else { throw URLError(.badServerResponse) }
    return Set(existing)
  }

  private func upload(_ entry: Candidate, _ config: Config, _ token: String, _ session: URLSession) async throws {
    let membership = PHFetchOptions()
    membership.predicate = NSPredicate(format: "localIdentifier == %@", entry.id)
    guard PHAsset.fetchAssets(in: entry.collection, options: membership).firstObject != nil else {
      throw CocoaError(.fileReadNoSuchFile)
    }
    let resource = entry.resource
    guard var components = URLComponents(string: config.serverUrl + "/api/item/upload/stream") else { throw URLError(.badURL) }
    var items = [
      URLQueryItem(name: "filename", value: resource.originalFilename),
      URLQueryItem(name: "mimeType", value: UTType(resource.uniformTypeIdentifier)?.preferredMIMEType ?? "application/octet-stream"),
    ]
    if let folder = config.folderId { items.append(URLQueryItem(name: "folderId", value: folder)) }
    if !config.tags.isEmpty { items.append(URLQueryItem(name: "tags", value: config.tags.joined(separator: ","))) }
    components.queryItems = items
    components.percentEncodedQuery = components.percentEncodedQuery?.replacingOccurrences(of: "+", with: "%2B")
    guard let url = components.url else { throw URLError(.badURL) }
    let file = Self.staging.appendingPathComponent(UUID().uuidString)
    try FileManager.default.createDirectory(at: Self.staging, withIntermediateDirectories: true)
    guard FileManager.default.createFile(atPath: file.path, contents: nil,
      attributes: [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication]) else { throw CocoaError(.fileWriteUnknown) }
    defer { try? FileManager.default.removeItem(at: file) }
    let handle = try FileHandle(forWritingTo: file)
    do {
      _ = try await read(resource, to: handle)
      try handle.close()
    } catch {
      try? handle.close()
      throw error
    }
    try await gate(config)
    var post = request(url, config, token)
    post.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
    post.setValue(entry.digest, forHTTPHeaderField: "X-Suzaku-Blake3")
    let data = try receipt(await session.upload(for: post, fromFile: file))
    guard let id = data["id"] as? String, !id.isEmpty else { throw URLError(.badServerResponse) }
  }
}

extension HybridSuzakuNative {
  func cameraBackupPermission(request: Bool) throws -> any Promise<String> {
    .async { await CameraBackup.shared.permission(request: request) }
  }

  func cameraBackupAlbums() throws -> any Promise<String> {
    .async { CameraBackup.shared.listAlbums() }
  }

  func configureCameraBackup(configJson: String, bearerToken: String) throws -> Bool {
    CameraBackup.shared.configure(configJson, token: bearerToken)
  }

  func runCameraBackup(scope: String) throws -> any Promise<Bool> {
    .async { await CameraBackup.shared.start(scope: scope)?.value ?? false }
  }

  func cameraBackupStatus(scope: String) throws -> any Promise<String> {
    .async { await CameraBackup.shared.status(scope) }
  }
}
