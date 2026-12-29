internal import BackgroundTasks
internal import Foundation
internal import NitroModules
internal import Photos
internal import UIKit
internal import UniformTypeIdentifiers
internal import CryptoKit
internal import SQLite3

private enum FailureReason {
  static let tooLarge = "too_large"
  static let storageFull = "storage_full"
  static let readError = "read_error"
  static let auth = "auth"
  static let libraryChanged = "library_changed"
  static let network = "network"
  static let serverRejected = "server_rejected"
  static let unknown = "unknown"
}

private struct BackupError: Error {
  let reason: String
}

private let sqliteTransient = unsafeBitCast(-1, to: sqlite3_destructor_type.self)

// A private, per-destination ledger. A row is final only after a matching
// server hash or a completed upload. Failed rows remain eligible next time.
// Never stores bearer tokens, full device file paths, or media bytes.
private final class BackupLedger: @unchecked Sendable {
  struct Record {
    let id: String
    let modified: Int64
    let status: String
    let errorCode: String?
    let label: String?
    let failedAtMs: Int64?
  }

  private let dbLock = NSLock()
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
      if let db { sqlite3_close(db) }
      db = nil
      throw CocoaError(.fileWriteUnknown)
    }
    sqlite3_busy_timeout(db, 1000)
    guard sqlite3_exec(db, "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;", nil, nil, nil) == SQLITE_OK else {
      throw CocoaError(.fileWriteUnknown)
    }
    guard sqlite3_exec(
      db,
      "CREATE TABLE IF NOT EXISTS assets (id TEXT PRIMARY KEY, modified INTEGER, status TEXT, error_code TEXT, label TEXT, failed_at INTEGER)",
      nil, nil, nil
    ) == SQLITE_OK else { throw CocoaError(.fileWriteUnknown) }
    try migrateColumns()
    guard sqlite3_exec(
      db,
      "CREATE INDEX IF NOT EXISTS idx_assets_status ON assets(status); " +
      "CREATE INDEX IF NOT EXISTS idx_assets_failed ON assets(status, failed_at DESC) WHERE status='failed';",
      nil, nil, nil
    ) == SQLITE_OK else { throw CocoaError(.fileWriteUnknown) }
  }

  deinit {
    dbLock.withLock {
      if let db { sqlite3_close(db) }
      db = nil
    }
  }

  private func migrateColumns() throws {
    var stmt: OpaquePointer?
    guard sqlite3_prepare_v2(db, "PRAGMA table_info(assets)", -1, &stmt, nil) == SQLITE_OK, let stmt else {
      throw CocoaError(.fileReadUnknown)
    }
    var columns = Set<String>()
    while sqlite3_step(stmt) == SQLITE_ROW {
      if let ptr = sqlite3_column_text(stmt, 1) {
        columns.insert(String(cString: ptr))
      }
    }
    sqlite3_finalize(stmt)
    if !columns.contains("error_code") {
      guard sqlite3_exec(db, "ALTER TABLE assets ADD COLUMN error_code TEXT", nil, nil, nil) == SQLITE_OK else {
        throw CocoaError(.fileWriteUnknown)
      }
    }
    if !columns.contains("label") {
      guard sqlite3_exec(db, "ALTER TABLE assets ADD COLUMN label TEXT", nil, nil, nil) == SQLITE_OK else {
        throw CocoaError(.fileWriteUnknown)
      }
    }
    if !columns.contains("failed_at") {
      guard sqlite3_exec(db, "ALTER TABLE assets ADD COLUMN failed_at INTEGER", nil, nil, nil) == SQLITE_OK else {
        throw CocoaError(.fileWriteUnknown)
      }
    }
  }

  func loadConfirmed() throws -> [String: Int64] {
    try dbLock.withLock {
      var stmt: OpaquePointer?
      guard sqlite3_prepare_v2(
        db,
        "SELECT id, modified FROM assets WHERE status IN ('backedUp','skipped')",
        -1, &stmt, nil
      ) == SQLITE_OK, let stmt else { throw CocoaError(.fileReadUnknown) }
      defer { sqlite3_finalize(stmt) }
      var confirmed = [String: Int64]()
      while sqlite3_step(stmt) == SQLITE_ROW {
        if let ptr = sqlite3_column_text(stmt, 0) {
          confirmed[String(cString: ptr)] = sqlite3_column_int64(stmt, 1)
        }
      }
      return confirmed
    }
  }

  /// Loads assets already recorded as `too_large` so subsequent backup passes do not re-read
  /// or re-download multi-GiB originals from PhotoKit/iCloud until modified or explicitly retried.
  func loadKnownTooLarge() throws -> [String: Int64] {
    try dbLock.withLock {
      var stmt: OpaquePointer?
      guard sqlite3_prepare_v2(
        db,
        "SELECT id, modified FROM assets WHERE status='failed' AND error_code='too_large'",
        -1, &stmt, nil
      ) == SQLITE_OK, let stmt else { throw CocoaError(.fileReadUnknown) }
      defer { sqlite3_finalize(stmt) }
      var oversized = [String: Int64]()
      while sqlite3_step(stmt) == SQLITE_ROW {
        if let ptr = sqlite3_column_text(stmt, 0) {
          oversized[String(cString: ptr)] = sqlite3_column_int64(stmt, 1)
        }
      }
      return oversized
    }
  }

  func recordBatch(_ records: [Record]) throws {
    guard !records.isEmpty else { return }
    try dbLock.withLock {
      guard sqlite3_exec(db, "BEGIN IMMEDIATE", nil, nil, nil) == SQLITE_OK else {
        throw CocoaError(.fileWriteUnknown)
      }
      var stmt: OpaquePointer?
      guard sqlite3_prepare_v2(
        db,
        "INSERT OR REPLACE INTO assets (id, modified, status, error_code, label, failed_at) VALUES (?,?,?,?,?,?)",
        -1, &stmt, nil
      ) == SQLITE_OK, let stmt else {
        _ = sqlite3_exec(db, "ROLLBACK", nil, nil, nil)
        throw CocoaError(.fileWriteUnknown)
      }
      defer { sqlite3_finalize(stmt) }
      for entry in records {
        sqlite3_reset(stmt)
        sqlite3_clear_bindings(stmt)
        sqlite3_bind_text(stmt, 1, entry.id, -1, sqliteTransient)
        sqlite3_bind_int64(stmt, 2, entry.modified)
        sqlite3_bind_text(stmt, 3, entry.status, -1, sqliteTransient)
        if entry.status == "failed" {
          let code = entry.errorCode ?? FailureReason.unknown
          let label = CameraBackup.sanitizeLabel(entry.label ?? entry.id)
          let at = entry.failedAtMs ?? Int64(Date().timeIntervalSince1970 * 1000)
          sqlite3_bind_text(stmt, 4, code, -1, sqliteTransient)
          sqlite3_bind_text(stmt, 5, label, -1, sqliteTransient)
          sqlite3_bind_int64(stmt, 6, at)
        } else {
          sqlite3_bind_null(stmt, 4)
          sqlite3_bind_null(stmt, 5)
          sqlite3_bind_null(stmt, 6)
        }
        guard sqlite3_step(stmt) == SQLITE_DONE else {
          _ = sqlite3_exec(db, "ROLLBACK", nil, nil, nil)
          throw CocoaError(.fileWriteUnknown)
        }
      }
      guard sqlite3_exec(db, "COMMIT", nil, nil, nil) == SQLITE_OK else {
        _ = sqlite3_exec(db, "ROLLBACK", nil, nil, nil)
        throw CocoaError(.fileWriteUnknown)
      }
    }
  }

  func pruneStaleFailures(retaining seenIds: Set<String>) throws {
    try dbLock.withLock {
      var selectStmt: OpaquePointer?
      guard sqlite3_prepare_v2(db, "SELECT id FROM assets WHERE status='failed'", -1, &selectStmt, nil) == SQLITE_OK,
            let selectStmt else {
        throw CocoaError(.fileReadUnknown)
      }
      var stale = [String]()
      while sqlite3_step(selectStmt) == SQLITE_ROW {
        if let ptr = sqlite3_column_text(selectStmt, 0) {
          let id = String(cString: ptr)
          if !seenIds.contains(id) { stale.append(id) }
        }
      }
      sqlite3_finalize(selectStmt)
      guard !stale.isEmpty else { return }
      guard sqlite3_exec(db, "BEGIN IMMEDIATE", nil, nil, nil) == SQLITE_OK else {
        throw CocoaError(.fileWriteUnknown)
      }
      var deleteStmt: OpaquePointer?
      guard sqlite3_prepare_v2(db, "DELETE FROM assets WHERE id=? AND status='failed'", -1, &deleteStmt, nil) == SQLITE_OK,
            let deleteStmt else {
        _ = sqlite3_exec(db, "ROLLBACK", nil, nil, nil)
        throw CocoaError(.fileWriteUnknown)
      }
      defer { sqlite3_finalize(deleteStmt) }
      for id in stale {
        sqlite3_reset(deleteStmt)
        sqlite3_clear_bindings(deleteStmt)
        sqlite3_bind_text(deleteStmt, 1, id, -1, sqliteTransient)
        guard sqlite3_step(deleteStmt) == SQLITE_DONE else {
          _ = sqlite3_exec(db, "ROLLBACK", nil, nil, nil)
          throw CocoaError(.fileWriteUnknown)
        }
      }
      guard sqlite3_exec(db, "COMMIT", nil, nil, nil) == SQLITE_OK else {
        _ = sqlite3_exec(db, "ROLLBACK", nil, nil, nil)
        throw CocoaError(.fileWriteUnknown)
      }
    }
  }

  func snapshot(inMemoryLastError: (reason: String, atMs: Int64)?, maxRecentFailures: Int) -> [String: Any] {
    dbLock.withLock {
      var result = [String: Any]()
      var countStmt: OpaquePointer?
      if sqlite3_prepare_v2(db, "SELECT status, count(*) FROM assets GROUP BY status", -1, &countStmt, nil) == SQLITE_OK,
         let countStmt {
        defer { sqlite3_finalize(countStmt) }
        while sqlite3_step(countStmt) == SQLITE_ROW {
          if let ptr = sqlite3_column_text(countStmt, 0) {
            result[String(cString: ptr)] = Int(sqlite3_column_int(countStmt, 1))
          }
        }
      }

      var reasonStmt: OpaquePointer?
      var failureReasons = [String: Int]()
      if sqlite3_prepare_v2(
        db,
        "SELECT COALESCE(error_code, 'unknown'), count(*) FROM assets WHERE status='failed' GROUP BY COALESCE(error_code, 'unknown')",
        -1, &reasonStmt, nil
      ) == SQLITE_OK, let reasonStmt {
        defer { sqlite3_finalize(reasonStmt) }
        while sqlite3_step(reasonStmt) == SQLITE_ROW {
          if let ptr = sqlite3_column_text(reasonStmt, 0) {
            failureReasons[String(cString: ptr)] = Int(sqlite3_column_int(reasonStmt, 1))
          }
        }
      }
      if !failureReasons.isEmpty {
        result["failureReasons"] = failureReasons
      }

      var recentStmt: OpaquePointer?
      var recentFailures = [[String: Any]]()
      var persistedLastError: (reason: String, atMs: Int64)?
      if sqlite3_prepare_v2(
        db,
        "SELECT id, COALESCE(label, id), COALESCE(error_code, 'unknown'), COALESCE(failed_at, 0) " +
        "FROM assets WHERE status='failed' ORDER BY failed_at DESC, id ASC LIMIT ?",
        -1, &recentStmt, nil
      ) == SQLITE_OK, let recentStmt {
        defer { sqlite3_finalize(recentStmt) }
        sqlite3_bind_int(recentStmt, 1, Int32(maxRecentFailures))
        while sqlite3_step(recentStmt) == SQLITE_ROW {
          let id = sqlite3_column_text(recentStmt, 0).map { String(cString: $0) } ?? ""
          let label = sqlite3_column_text(recentStmt, 1).map { String(cString: $0) } ?? id
          let reason = sqlite3_column_text(recentStmt, 2).map { String(cString: $0) } ?? FailureReason.unknown
          let failedAt = sqlite3_column_int64(recentStmt, 3)
          if persistedLastError == nil {
            persistedLastError = (reason, failedAt)
          }
          recentFailures.append([
            "id": id,
            "label": label,
            "reason": reason,
            "failedAt": failedAt,
          ])
        }
      }
      if !recentFailures.isEmpty {
        result["recentFailures"] = recentFailures
      }

      if let effective = inMemoryLastError ?? persistedLastError {
        result["lastError"] = [
          "reason": effective.reason,
          "at": effective.atMs,
        ]
      }
      return result
    }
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
  private static let maxCheckHashesBatch = 256
  private static let maxStagingBytes: Int64 = 128 * 1024 * 1024
  private static let maxRecentFailures = 20

  private let lock = NSLock()
  private let ledgerInitLock = NSLock()
  private var registeredPhotoObserver = false
  private var registeredBackgroundTask = false
  private var work: Task<Bool, Never>?
  private var generation = 0
  private var pending = 0
  private var cachedLedger: (scope: String, ledger: BackupLedger)?
  private var lastError: (scope: String, reason: String, atMs: Int64)?
  private static let staging = FileManager.default.temporaryDirectory.appendingPathComponent("CameraBackup", isDirectory: true)

  fileprivate static func sanitizeLabel(_ filename: String) -> String {
    let base = (filename as NSString).lastPathComponent.trimmingCharacters(in: .whitespacesAndNewlines)
    let clean = base.isEmpty ? "media" : base
    return clean.count <= 120 ? clean : String(clean.prefix(120))
  }

  private static func nowMs() -> Int64 {
    Int64(Date().timeIntervalSince1970 * 1000)
  }

  private static func isStorageFull(_ error: any Error) -> Bool {
    if let cocoa = error as? CocoaError, cocoa.code == .fileWriteOutOfSpace { return true }
    let ns = error as NSError
    if ns.domain == NSCocoaErrorDomain && ns.code == NSFileWriteOutOfSpaceError { return true }
    if ns.domain == NSPOSIXErrorDomain && ns.code == Int(POSIXErrorCode.ENOSPC.rawValue) { return true }
    if let underlying = ns.userInfo[NSUnderlyingErrorKey] as? NSError {
      return isStorageFull(underlying)
    }
    return false
  }

  private static func classifyError(_ error: any Error) -> String {
    if let err = error as? BackupError { return err.reason }
    if isStorageFull(error) { return FailureReason.storageFull }
    if let urlError = error as? URLError {
      switch urlError.code {
      case .userAuthenticationRequired, .userCancelledAuthentication:
        return FailureReason.auth
      case .badServerResponse, .cannotParseResponse, .cannotDecodeContentData, .cannotDecodeRawData,
           .redirectToNonExistentLocation, .httpTooManyRedirects:
        return FailureReason.serverRejected
      default:
        return FailureReason.network
      }
    }
    let ns = error as NSError
    if ns.domain == PHPhotosErrorDomain {
      if ns.code == PHPhotosError.networkAccessRequired.rawValue
        || ns.code == PHPhotosError.networkError.rawValue
      {
        return FailureReason.network
      }
      if ns.code == PHPhotosError.notEnoughSpace.rawValue {
        return FailureReason.storageFull
      }
      if let underlying = ns.userInfo[NSUnderlyingErrorKey] as? NSError {
        let nested = classifyError(underlying)
        if nested == FailureReason.network || nested == FailureReason.storageFull {
          return nested
        }
      }
      return FailureReason.readError
    }
    if let cocoa = error as? CocoaError {
      if cocoa.code == .fileReadTooLarge { return FailureReason.tooLarge }
      if let underlying = ns.userInfo[NSUnderlyingErrorKey] as? NSError {
        let nested = classifyError(underlying)
        if nested == FailureReason.network || nested == FailureReason.storageFull {
          return nested
        }
      }
      return FailureReason.readError
    }
    if let underlying = ns.userInfo[NSUnderlyingErrorKey] as? NSError {
      let nested = classifyError(underlying)
      if nested != FailureReason.unknown { return nested }
    }
    return FailureReason.unknown
  }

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

  private func openLedger(for scope: String) throws -> BackupLedger {
    if let existing = lock.withLock({ cachedLedger?.scope == scope ? cachedLedger?.ledger : nil }) {
      return existing
    }
    // Serialize initial open + ALTER TABLE migration so concurrent scan()/status() calls
    // cannot race on first upgrade.
    return try ledgerInitLock.withLock {
      if let existing = lock.withLock({ cachedLedger?.scope == scope ? cachedLedger?.ledger : nil }) {
        return existing
      }
      let created = try BackupLedger(scope: scope)
      lock.withLock { cachedLedger = (scope, created) }
      return created
    }
  }

  private func recordLastError(scope: String, reason: String, atMs: Int64) {
    lock.withLock {
      lastError = (scope, reason, atMs)
    }
  }

  private func clearLastError(scope: String) {
    lock.withLock {
      if lastError?.scope == scope { lastError = nil }
    }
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
        if !enabled || cachedLedger?.scope != config?.scope {
          cachedLedger = nil
        }
        if !enabled || lastError?.scope != config?.scope {
          lastError = nil
        }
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
                self.binding(raw, token) == UserDefaults.standard.data(forKey: Self.bindingKey) else {
            self.recordLastError(scope: config.scope, reason: FailureReason.auth, atMs: Self.nowMs())
            return false
          }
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
    let memError: (reason: String, atMs: Int64)? = lock.withLock {
      guard let lastError, lastError.scope == scope else { return nil }
      return (lastError.reason, lastError.atMs)
    }
    var result = (try? openLedger(for: scope).snapshot(
      inMemoryLastError: memError,
      maxRecentFailures: Self.maxRecentFailures
    )) ?? [:]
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

  private struct StagedRead {
    let digest: String
    let file: URL
    let sizeBytes: Int64
  }

  private struct Candidate {
    let id: String
    let collection: PHAssetCollection
    let modified: Int64
    let resource: PHAssetResource
    let label: String
    let digest: String
    let stagedFile: URL
    let sizeBytes: Int64
  }

  private func scan(_ config: Config, token: String) async throws -> Bool {
    let permission = PHPhotoLibrary.authorizationStatus(for: .readWrite)
    guard permission == .authorized || permission == .limited else { return false }
    try await gate(config)
    // Isolate each pass in its own staging subdirectory so a cancelled pass
    // cannot delete files staged by a newly overlapping pass.
    let passStaging = Self.staging.appendingPathComponent(UUID().uuidString, isDirectory: true)
    try FileManager.default.createDirectory(at: passStaging, withIntermediateDirectories: true)
    let ledger = try openLedger(for: config.scope)
    var confirmed = try ledger.loadConfirmed()
    let knownTooLarge = try ledger.loadKnownTooLarge()
    var seenInPass = Set<String>()
    let options = PHFetchOptions()
    options.sortDescriptors = [NSSortDescriptor(key: "modificationDate", ascending: false)]
    let collections = PHAssetCollection.fetchAssetCollections(withLocalIdentifiers: config.albumIds, options: nil)
    let session = URLSession(configuration: .ephemeral, delegate: NoBackupRedirects(), delegateQueue: nil)
    defer { session.invalidateAndCancel() }
    var failed = false
    var page = [Candidate]()
    var pendingFailures = [BackupLedger.Record]()
    var stagedBytes: Int64 = 0

    defer {
      for entry in page {
        try? FileManager.default.removeItem(at: entry.stagedFile)
      }
      page.removeAll()
      try? FileManager.default.removeItem(at: passStaging)
      if !pendingFailures.isEmpty {
        try? ledger.recordBatch(pendingFailures)
        pendingFailures.removeAll()
      }
    }

    func flush() async throws {
      guard !page.isEmpty || !pendingFailures.isEmpty else { return }
      var batchWrites = pendingFailures
      pendingFailures.removeAll(keepingCapacity: true)
      let currentPage = page
      page.removeAll(keepingCapacity: true)
      stagedBytes = 0

      defer {
        for entry in currentPage {
          try? FileManager.default.removeItem(at: entry.stagedFile)
        }
        // Best-effort commit only while unwinding after cancellation/errors;
        // normal completion commits via `try` below and clears `batchWrites`.
        if !batchWrites.isEmpty {
          try? ledger.recordBatch(batchWrites)
        }
      }

      guard !currentPage.isEmpty else {
        try ledger.recordBatch(batchWrites)
        batchWrites.removeAll()
        return
      }
      try await gate(config)
      lock.withLock { if !Task.isCancelled { pending = currentPage.count } }
      var existing: Set<String>
      do {
        existing = try await checkHashes(config, token, currentPage.map(\.digest), session)
      } catch {
        try await gate(config)
        let reason = Self.classifyError(error)
        let atMs = Self.nowMs()
        recordLastError(scope: config.scope, reason: reason, atMs: atMs)
        for entry in currentPage {
          batchWrites.append(BackupLedger.Record(
            id: entry.id,
            modified: entry.modified,
            status: "failed",
            errorCode: reason,
            label: entry.label,
            failedAtMs: atMs
          ))
        }
        throw error
      }
      for entry in currentPage {
        defer { try? FileManager.default.removeItem(at: entry.stagedFile) }
        try await gate(config)
        if existing.contains(entry.digest) {
          confirmed[entry.id] = entry.modified
          batchWrites.append(BackupLedger.Record(
            id: entry.id,
            modified: entry.modified,
            status: "skipped",
            errorCode: nil,
            label: nil,
            failedAtMs: nil
          ))
        } else {
          do {
            try await upload(entry, config, token, session)
            existing.insert(entry.digest)
            confirmed[entry.id] = entry.modified
            batchWrites.append(BackupLedger.Record(
              id: entry.id,
              modified: entry.modified,
              status: "backedUp",
              errorCode: nil,
              label: nil,
              failedAtMs: nil
            ))
          } catch {
            try await gate(config)
            let reason = Self.classifyError(error)
            let atMs = Self.nowMs()
            recordLastError(scope: config.scope, reason: reason, atMs: atMs)
            failed = true
            batchWrites.append(BackupLedger.Record(
              id: entry.id,
              modified: entry.modified,
              status: "failed",
              errorCode: reason,
              label: entry.label,
              failedAtMs: atMs
            ))
          }
        }
        try Task.checkCancellation()
        lock.withLock { if !Task.isCancelled { pending -= 1 } }
      }
      try ledger.recordBatch(batchWrites)
      batchWrites.removeAll()
    }

    // PHFetchResult is lazy. Walk every selected collection, retaining only
    // one bounded batch of single-pass staged candidates up to 256 items or 128 MiB.
    for i in 0..<collections.count {
      let collection = collections.object(at: i)
      let assets = PHAsset.fetchAssets(in: collection, options: options)
      for j in 0..<assets.count {
        try Task.checkCancellation()
        let asset = assets.object(at: j)
        guard asset.mediaType == .image || asset.mediaType == .video else { continue }
        let id = asset.localIdentifier
        guard seenInPass.insert(id).inserted else { continue }
        let modified = Int64(((asset.modificationDate ?? asset.creationDate)?.timeIntervalSince1970 ?? 0) * 1000)
        if confirmed[id] == modified { continue }
        if knownTooLarge[id] == modified {
          failed = true
          continue
        }
        try await gate(config)
        let resource = Self.primaryResource(for: asset)
        let label = Self.sanitizeLabel(resource?.originalFilename ?? "")
        do {
          guard let resource else { throw BackupError(reason: FailureReason.readError) }
          if let declaredSize = (resource.value(forKey: "fileSize") as? NSNumber)?.int64Value,
             declaredSize > ImportPickers.maxBytes {
            throw BackupError(reason: FailureReason.tooLarge)
          }
          let staged = try await readAndStage(resource, in: passStaging)
          page.append(Candidate(
            id: id,
            collection: collection,
            modified: modified,
            resource: resource,
            label: label,
            digest: staged.digest,
            stagedFile: staged.file,
            sizeBytes: staged.sizeBytes
          ))
          stagedBytes += staged.sizeBytes
        } catch {
          try await gate(config)
          let reason = Self.classifyError(error)
          let atMs = Self.nowMs()
          recordLastError(scope: config.scope, reason: reason, atMs: atMs)
          pendingFailures.append(BackupLedger.Record(
            id: id,
            modified: modified,
            status: "failed",
            errorCode: reason,
            label: label,
            failedAtMs: atMs
          ))
          failed = true
        }
        if page.count >= Self.maxCheckHashesBatch || stagedBytes >= Self.maxStagingBytes || pendingFailures.count >= Self.maxCheckHashesBatch {
          try await flush()
        }
      }
    }
    try await flush()
    try Task.checkCancellation()
    try ledger.pruneStaleFailures(retaining: seenInPass)
    if !failed {
      clearLastError(scope: config.scope)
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

  // Single-pass PhotoKit read: computes BLAKE3 while streaming bytes into a
  // bounded staging file with completeUntilFirstUserAuthentication protection.
  private func readAndStage(_ resource: PHAssetResource, in stagingDir: URL) async throws -> StagedRead {
    try FileManager.default.createDirectory(at: stagingDir, withIntermediateDirectories: true)
    let file = stagingDir.appendingPathComponent(UUID().uuidString)
    guard FileManager.default.createFile(
      atPath: file.path,
      contents: nil,
      attributes: [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication]
    ) else {
      throw BackupError(reason: FailureReason.readError)
    }
    let handle: FileHandle
    do {
      handle = try FileHandle(forWritingTo: file)
    } catch {
      try? FileManager.default.removeItem(at: file)
      throw BackupError(reason: FailureReason.readError)
    }

    let read = PhotoRead()
    let options = PHAssetResourceRequestOptions()
    options.isNetworkAccessAllowed = true
    do {
      return try await withTaskCancellationHandler {
        try Task.checkCancellation()
        return try await withCheckedThrowingContinuation { continuation in
          var total: Int64 = 0
          var hasher = Blake3Hasher()
          var failure: (any Error)?
          let id = PHAssetResourceManager.default().requestData(for: resource, options: options, dataReceivedHandler: { chunk in
            guard failure == nil else { return }
            total += Int64(chunk.count)
            do {
              guard total <= ImportPickers.maxBytes else {
                throw BackupError(reason: FailureReason.tooLarge)
              }
              hasher.update(chunk)
              try handle.write(contentsOf: chunk)
            } catch {
              failure = error
              read.cancel()
            }
          }, completionHandler: { error in
            do { try handle.close() } catch {
              if failure == nil { failure = BackupError(reason: FailureReason.readError) }
            }
            if let failure {
              try? FileManager.default.removeItem(at: file)
              continuation.resume(throwing: failure)
            } else if let error {
              try? FileManager.default.removeItem(at: file)
              continuation.resume(throwing: error)
            } else if total == 0 {
              try? FileManager.default.removeItem(at: file)
              continuation.resume(throwing: BackupError(reason: FailureReason.readError))
            } else {
              continuation.resume(returning: StagedRead(digest: hasher.finalizeHex(), file: file, sizeBytes: total))
            }
          })
          read.attach(id)
        }
      } onCancel: { read.cancel() }
    } catch {
      try? handle.close()
      try? FileManager.default.removeItem(at: file)
      throw error
    }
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
    guard let http = result.1 as? HTTPURLResponse else {
      throw BackupError(reason: FailureReason.network)
    }
    if http.statusCode == 401 || http.statusCode == 403 {
      throw BackupError(reason: FailureReason.auth)
    }
    if http.statusCode == 409 {
      throw BackupError(reason: FailureReason.libraryChanged)
    }
    if http.statusCode == 413 {
      throw BackupError(reason: FailureReason.tooLarge)
    }
    guard http.statusCode == 200,
          let json = try? JSONSerialization.jsonObject(with: result.0) as? [String: Any],
          json["status"] as? String == "success",
          let data = json["data"] as? [String: Any]
    else { throw BackupError(reason: FailureReason.serverRejected) }
    return data
  }

  private func checkHashes(_ config: Config, _ token: String, _ hashes: [String], _ session: URLSession) async throws -> Set<String> {
    guard let url = URL(string: config.serverUrl + "/api/item/check-hashes") else { throw URLError(.badURL) }
    var check = request(url, config, token)
    check.setValue("application/json", forHTTPHeaderField: "Content-Type")
    check.httpBody = try JSONSerialization.data(withJSONObject: ["hashes": hashes, "backupLibraryId": config.backupLibraryId])
    let data = try receipt(await session.data(for: check))
    guard data["backupLibraryId"] as? String == config.backupLibraryId else {
      throw BackupError(reason: FailureReason.libraryChanged)
    }
    guard let existing = data["existing"] as? [String] else {
      throw BackupError(reason: FailureReason.serverRejected)
    }
    return Set(existing)
  }

  private func upload(_ entry: Candidate, _ config: Config, _ token: String, _ session: URLSession) async throws {
    let membership = PHFetchOptions()
    membership.predicate = NSPredicate(format: "localIdentifier == %@", entry.id)
    guard PHAsset.fetchAssets(in: entry.collection, options: membership).firstObject != nil else {
      throw BackupError(reason: FailureReason.readError)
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
    try await gate(config)
    var post = request(url, config, token)
    post.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
    post.setValue(entry.digest, forHTTPHeaderField: "X-Suzaku-Blake3")
    let data = try receipt(await session.upload(for: post, fromFile: entry.stagedFile))
    guard let id = data["id"] as? String, !id.isEmpty else {
      throw BackupError(reason: FailureReason.serverRejected)
    }
  }
}

@MainActor
private func openAppSettingsScreen() async -> Bool {
  guard let url = URL(string: UIApplication.openSettingsURLString) else { return false }
  return await UIApplication.shared.open(url)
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

  func openAppSettings() throws -> any Promise<Bool> {
    .async { await openAppSettingsScreen() }
  }
}
