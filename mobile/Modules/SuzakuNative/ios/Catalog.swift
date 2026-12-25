internal import Foundation
internal import CryptoKit
internal import SQLite3
internal import NitroModules

// A library's offline store: item bodies, sync checkpoint and the derived index. Each batch of
// bound statements commits atomically. No calls to UIKit or JavaScript from inside the transaction.
actor Catalog {
  static let shared = Catalog()

  private var handle: OpaquePointer?
  private var opened = ""
  private var incrementalVacuum = false
  private func flagCheck(_ name: String) {
    FileManager.default.createFile(atPath: root.appendingPathComponent(name + ".check").path, contents: nil)
  }

  private let version: Int32 = 5
  private let vacuumMaxBytes: Int64 = 64 * 1024 * 1024
  private let vacuumExtraMargin: Int64 = 32 * 1024 * 1024
  private let incrementalVacuumThreshold: Int64 = 64
  private let incrementalVacuumPages: Int32 = 256
  private let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
  private var root: URL { support.appendingPathComponent("Search-v4", isDirectory: true) }

  private func close(optimize: Bool = false) {
    if let db = handle {
      if optimize && !opened.isEmpty {
        sqlite3_exec(db, "PRAGMA optimize", nil, nil, nil)
      }
      sqlite3_close(db)
    }
    handle = nil
    opened = ""
    incrementalVacuum = false
  }

  func clear() throws {
    close(optimize: false)
    if FileManager.default.fileExists(atPath: root.path) { try FileManager.default.removeItem(at: root) }
    removeObsolete()
  }

  private func removeObsolete() {
    for name in ["Search-v1", "Search-v2", "Search-v3"] {
      try? FileManager.default.removeItem(at: support.appendingPathComponent(name))
    }
  }

  func size() -> Int64 {
    let files = (try? FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: [.fileSizeKey])) ?? []
    return files.reduce(0) { $0 + Downloader.fileSize($1) }
  }

  private func remove(_ url: URL) {
    close(optimize: false)
    for suffix in ["", "-wal", "-shm"] { try? FileManager.default.removeItem(atPath: url.path + suffix) }
  }

  private func open(_ name: String, _ url: URL) throws {
    close(optimize: true)
    removeObsolete()
    var directory = root
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    var values = URLResourceValues()
    values.isExcludedFromBackup = true
    try directory.setResourceValues(values)
    let marker = root.appendingPathComponent(name + ".check")
    for attempt in 0...1 {
      guard sqlite3_open(url.path, &handle) == SQLITE_OK, let db = handle else {
        close(optimize: false)
        throw RuntimeError("Cannot open the offline index.")
      }
      sqlite3_busy_timeout(db, 3000)
      func first(_ sql: String) -> String? {
        var stmt: OpaquePointer?
        defer { sqlite3_finalize(stmt) }
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, sqlite3_step(stmt) == SQLITE_ROW,
              let value = sqlite3_column_text(stmt, 0) else { return nil }
        return String(cString: value)
      }
      let stored = first("PRAGMA user_version")
      // Set auto_vacuum=INCREMENTAL before journal_mode=WAL on a fresh file so page 1 records it
      // directly without requiring a full VACUUM.
      let configure = (stored == "0" ? "PRAGMA auto_vacuum=INCREMENTAL; " : "")
        + "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-32768; PRAGMA analysis_limit=400"
        + (stored == "0" ? "; PRAGMA user_version=\(version)" : "")
      if (stored == String(version) || stored == "0"),
         (!FileManager.default.fileExists(atPath: marker.path) || first("PRAGMA quick_check(1)") == "ok"),
         sqlite3_exec(db, configure, nil,nil,nil) == SQLITE_OK {
        var mode = first("PRAGMA auto_vacuum")
        if mode == "0" {
          let size = Downloader.fileSize(url)
          let needed = max(size * 2 + vacuumExtraMargin, 128 * 1024 * 1024)
          if size > 0, size <= vacuumMaxBytes,
             let available = try? root.resourceValues(forKeys: [.volumeAvailableCapacityKey]).volumeAvailableCapacity,
             Int64(available) >= needed {
            if sqlite3_exec(db, "PRAGMA auto_vacuum=INCREMENTAL; VACUUM; PRAGMA wal_checkpoint(PASSIVE)", nil, nil, nil) != SQLITE_OK {
              sqlite3_exec(db, "PRAGMA auto_vacuum=NONE", nil, nil, nil)
            }
            mode = first("PRAGMA auto_vacuum")
          }
        }
        incrementalVacuum = (mode == "2")
        try? FileManager.default.removeItem(at: marker)
        opened = name
        return
      }
      let error = sqlite3_errcode(db)
      if attempt == 0 && [SQLITE_CORRUPT, SQLITE_NOTADB, SQLITE_OK, SQLITE_ROW].contains(error) {
        remove(url)
      } else {
        close(optimize: false)
        throw RuntimeError("Offline index check failed.")
      }
    }
  }

  func run(_ server: String, _ request: String, rebuild: Bool) throws -> String {
    let name = SHA256.hash(data: Data(server.utf8)).map { String(format: "%02x", $0) }.joined()
    let url = root.appendingPathComponent(name + ".db")
    // Only dropping an older catalog layout needs reserve space.
    // Sync pages, edits and deletes must continue on a nearly full phone.
    if rebuild { remove(url) }
    if opened != name { try open(name, url) }
    if rebuild,
       let available = try? root.resourceValues(forKeys: [.volumeAvailableCapacityKey]).volumeAvailableCapacity,
       available < 128 * 1024 * 1024 {
      throw RuntimeError("Free up space before rebuilding offline search.")
    }
    do { return try transact(request) }
    catch {
      let code = sqlite3_errcode(handle)
      if [SQLITE_CORRUPT, SQLITE_NOTADB].contains(code) { remove(url) }
      else {
        if code == SQLITE_IOERR { flagCheck(name) }
        close(optimize: false)
      }
      throw error
    }
  }

  private func transact(_ request: String) throws -> String {
    guard let db = handle,
          let plan = try JSONSerialization.jsonObject(with: Data(request.utf8)) as? [[Any]]
    else { throw RuntimeError("Cannot open the offline index.") }
    func error() -> RuntimeError {
      // ROLLBACK resets sqlite3_errcode before run() can inspect it.
      let code = sqlite3_errcode(db)
      if [SQLITE_IOERR,SQLITE_CORRUPT,SQLITE_NOTADB].contains(code) { flagCheck(opened) }
      return RuntimeError(String(cString: sqlite3_errmsg(db)))
    }
    func execute(_ sql: String) throws {
      guard sqlite3_exec(db, sql, nil, nil, nil) == SQLITE_OK else { throw error() }
    }
    let changesBefore = sqlite3_total_changes(db)
    try execute("BEGIN")
    var committed = false
    defer { if !committed { try? execute("ROLLBACK") } }
    var results: [String] = []
    for entry in plan {
      guard let sql = entry.first as? String else { throw RuntimeError("Invalid index operation.") }
      var statement: OpaquePointer?
      guard sqlite3_prepare_v2(db, sql, -1, &statement, nil) == SQLITE_OK else { throw error() }
      defer { sqlite3_finalize(statement) }
      let rows = entry.count > 1 ? (entry[1] as? [[Any]] ?? []) : [[]]
      for row in rows {
        sqlite3_reset(statement)
        guard row.count == sqlite3_bind_parameter_count(statement) else { throw RuntimeError("Missing index parameter.") }
        for (index,value) in row.enumerated() {
          let pos = Int32(index + 1)
          let result: Int32
          if let n = value as? NSNumber {
            result = n.doubleValue == Double(n.int64Value) ? sqlite3_bind_int64(statement, pos, n.int64Value) : sqlite3_bind_double(statement, pos, n.doubleValue)
          } else if let text = value as? String {
            result = sqlite3_bind_text(statement, pos, text, Int32(text.utf8.count), unsafeBitCast(-1, to: sqlite3_destructor_type.self))
          } else { throw RuntimeError("Invalid index value.") }
          guard result == SQLITE_OK else { throw error() }
        }
        var step = sqlite3_step(statement)
        while step == SQLITE_ROW {
          if let text = sqlite3_column_text(statement,0) { results.append(String(cString:text)) }
          step = sqlite3_step(statement)
        }
        guard step == SQLITE_DONE else { throw error() }
      }
    }
    try execute("COMMIT")
    committed = true
    if incrementalVacuum && sqlite3_total_changes(db) != changesBefore {
      var freeStmt: OpaquePointer?
      if sqlite3_prepare_v2(db, "PRAGMA freelist_count", -1, &freeStmt, nil) == SQLITE_OK {
        let shouldVacuum = sqlite3_step(freeStmt) == SQLITE_ROW && sqlite3_column_int64(freeStmt, 0) >= incrementalVacuumThreshold
        sqlite3_finalize(freeStmt)
        if shouldVacuum {
          var vacStmt: OpaquePointer?
          if sqlite3_prepare_v2(db, "PRAGMA incremental_vacuum(\(incrementalVacuumPages))", -1, &vacStmt, nil) == SQLITE_OK {
            while sqlite3_step(vacStmt) == SQLITE_ROW {}
            sqlite3_finalize(vacStmt)
          }
        }
      }
    }
    return String(decoding: try JSONEncoder().encode(results), as: UTF8.self)
  }
}

extension HybridSuzakuNative {
  func catalog(server: String, statements: String, rebuild: Bool) throws -> any Promise<String> {
    .async { try await Catalog.shared.run(server, statements, rebuild: rebuild) }
  }
}
