internal import Foundation
internal import NitroModules

/// Files under `Library/Application Support/SuzakuCache/` (excluded from iCloud/device backups
/// and safe from OS Caches eviction so offline pins persist reliably). Paths from JavaScript are
/// relative; anything that could escape the root (absolute paths, `.`/`..` segments, empty
/// segments, backslashes, NUL) is rejected before it touches the file system.
enum OfflineCache {
  private static let legacyRoot: URL = {
    let caches = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0]
    return caches.appendingPathComponent("SuzakuCache", isDirectory: true)
  }()

  private static func migrateDirectory(from sourceDir: URL, to destDir: URL) {
    let fm = FileManager.default
    guard fm.fileExists(atPath: sourceDir.path) else { return }
    try? fm.createDirectory(at: destDir, withIntermediateDirectories: true)
    guard let children = try? fm.contentsOfDirectory(
      at: sourceDir,
      includingPropertiesForKeys: [.isDirectoryKey],
      options: []
    ) else { return }
    for child in children {
      let dest = destDir.appendingPathComponent(child.lastPathComponent)
      let isDir = (try? child.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) ?? false
      if isDir {
        migrateDirectory(from: child, to: dest)
        if let remaining = try? fm.contentsOfDirectory(atPath: child.path), remaining.isEmpty {
          try? fm.removeItem(at: child)
        }
      } else {
        if fm.fileExists(atPath: dest.path) {
          // Newer file already exists under Application Support; drop the stale legacy copy.
          try? fm.removeItem(at: child)
        } else {
          do {
            try fm.moveItem(at: child, to: dest)
          } catch {
            let staging = destDir.appendingPathComponent(".\(child.lastPathComponent).\(UUID().uuidString).mig")
            do {
              try fm.copyItem(at: child, to: staging)
              try fm.moveItem(at: staging, to: dest)
              try? fm.removeItem(at: child)
            } catch {
              try? fm.removeItem(at: staging)
            }
          }
        }
      }
    }
    if let remaining = try? fm.contentsOfDirectory(atPath: sourceDir.path), remaining.isEmpty {
      try? fm.removeItem(at: sourceDir)
    }
  }

  static let root: URL = {
    let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
    let dir = support.appendingPathComponent("SuzakuCache", isDirectory: true)
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    migrateDirectory(from: legacyRoot, to: dir)
    var values = URLResourceValues()
    values.isExcludedFromBackup = true
    var mutableDir = dir
    try? mutableDir.setResourceValues(values)
    return dir
  }()

  private static let standardizedRoot: URL = root.standardizedFileURL
  private static let rootPrefix: String = {
    let path = standardizedRoot.path
    return path.hasSuffix("/") ? path : path + "/"
  }()

  private static let standardizedQueueRoot: URL = {
    let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
    return support.appendingPathComponent("SuzakuQueue", isDirectory: true).standardizedFileURL
  }()
  private static let queuePrefix: String = {
    let path = standardizedQueueRoot.path
    return path.hasSuffix("/") ? path : path + "/"
  }()

  /// Validates `relPath` and returns its URL inside the cache root.
  static func fileURL(relPath: String) throws -> URL {
    if relPath.isEmpty || relPath.hasPrefix("/") || relPath.contains("\\") || relPath.contains("\0") {
      throw RuntimeError("Invalid cache path \"\(relPath)\".")
    }
    let segments = relPath.split(separator: "/", omittingEmptySubsequences: false)
    for segment in segments where segment.isEmpty || segment == "." || segment == ".." {
      throw RuntimeError("Invalid cache path \"\(relPath)\".")
    }
    // Originals awaiting upload must survive cache pressure and remain excluded from backups.
    let isUpload = relPath.hasPrefix("uploads/") && relPath.hasSuffix(".transfer")
    let base = isUpload ? standardizedQueueRoot : standardizedRoot
    let prefix = isUpload ? queuePrefix : rootPrefix
    var url = base
    for segment in segments { url.appendPathComponent(String(segment)) }
    url = url.standardizedFileURL
    guard url.path.hasPrefix(prefix) else {
      throw RuntimeError("Invalid cache path \"\(relPath)\".")
    }
    return url
  }

  /// Returns `url` if it is a file URL inside the cache root. Local `file://` URLs passed to
  /// the media methods may only point there.
  static func requireInside(_ url: URL) throws -> URL {
    let base = root.standardizedFileURL.resolvingSymlinksInPath().path
    let target = url.standardizedFileURL.resolvingSymlinksInPath()
    guard url.isFileURL, target.path.hasPrefix(base.hasSuffix("/") ? base : base + "/") else {
      throw RuntimeError("Local files must be in the Suzaku cache.")
    }
    return target
  }

  static func ensureParent(of url: URL) throws {
    try FileManager.default.createDirectory(
      at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    var values = URLResourceValues()
    values.isExcludedFromBackup = true
    var rootDir = root
    try? rootDir.setResourceValues(values)
  }

  static func write(relPath: String, base64: String) throws -> Bool {
    guard let data = Data(base64Encoded: base64, options: .ignoreUnknownCharacters) else {
      throw RuntimeError("writeCacheFile: data is not valid base64.")
    }
    return try write(relPath: relPath, data: data)
  }

  static func write(relPath: String, data: Data) throws -> Bool {
    let url = try fileURL(relPath: relPath)
    try ensureParent(of: url)
    try data.write(to: url, options: .atomic)
    return true
  }

  static func read(relPath: String) throws -> String {
    try readBytes(relPath: relPath).base64EncodedString()
  }

  static func readBytes(relPath: String) throws -> Data {
    let url = try fileURL(relPath: relPath)
    guard isRegularFile(url) else { return Data() }
    return try Data(contentsOf: url)
  }

  static func has(relPath: String) throws -> Bool {
    return isRegularFile(try fileURL(relPath: relPath))
  }

  private static func isPdfPageSibling(_ name: String, of primaryName: String) -> Bool {
    let prefix = primaryName + "-pdf-p"
    guard name.hasPrefix(prefix) else { return false }
    let suffix = name.dropFirst(prefix.count)
    return !suffix.isEmpty && suffix.allSatisfy { $0.isASCII && $0.isNumber }
  }

  private static func isPdfPageFileName(_ name: String) -> Bool {
    guard let range = name.range(of: "-pdf-p", options: .backwards) else { return false }
    let suffix = name[range.upperBound...]
    return !suffix.isEmpty && suffix.allSatisfy { $0.isASCII && $0.isNumber }
  }

  static func delete(relPath: String) throws -> Bool {
    let url = try fileURL(relPath: relPath)
    if url.pathExtension == "transfer" {
      for suffix in ["receipt", "stage", "chunk"] { try? FileManager.default.removeItem(at: url.appendingPathExtension(suffix)) }
    }
    if FileManager.default.fileExists(atPath: url.path) {
      do {
        try FileManager.default.removeItem(at: url)
      } catch CocoaError.fileNoSuchFile {
        // Already removed by a concurrent purge (e.g. primary thumbnail + per-page PDF sweep).
      } catch POSIXError.ENOENT {
        // Already removed by a concurrent purge.
      }
    }
    let parent = url.deletingLastPathComponent()
    let targetName = url.lastPathComponent
    if parent.lastPathComponent == "thumbnail",
      targetName.hasPrefix("item-"),
      !isPdfPageFileName(targetName),
      let siblings = try? FileManager.default.contentsOfDirectory(at: parent, includingPropertiesForKeys: nil)
    {
      for entry in siblings where isPdfPageSibling(entry.lastPathComponent, of: targetName) && isRegularFile(entry) {
        try? FileManager.default.removeItem(at: entry)
      }
    }
    return true
  }

  static func fileURI(relPath: String) throws -> String {
    let url = try fileURL(relPath: relPath)
    return isRegularFile(url) ? url.absoluteString : ""
  }

  /// Queued upload payloads live here. They are user data, not cache: `clear()` keeps them and
  /// `sizeBytes()` does not count them, so "Clear Disk Cache" always ends at 0 B.
  static let uploadsDirectory = "uploads"

  private static func directorySizeBytes(at base: URL) -> Int64 {
    let keys: [URLResourceKey] = [.isRegularFileKey, .fileSizeKey]
    guard FileManager.default.fileExists(atPath: base.path),
      let enumerator = FileManager.default.enumerator(
        at: base, includingPropertiesForKeys: keys, options: [], errorHandler: { _, _ in true })
    else { return 0 }
    var total: Int64 = 0
    let uploads = base.appendingPathComponent(uploadsDirectory, isDirectory: true).standardizedFileURL.path
    for case let url as URL in enumerator {
      if url.standardizedFileURL.path == uploads {
        enumerator.skipDescendants()
        continue
      }
      guard let values = try? url.resourceValues(forKeys: Set(keys)),
        values.isRegularFile == true
      else { continue }
      total += Int64(values.fileSize ?? 0)
    }
    return total
  }

  /// Sum of file sizes outside `uploads/` (`fileSizeKey` only; no disk-space or timestamp APIs).
  static func sizeBytes() -> Int64 {
    return directorySizeBytes(at: root) + directorySizeBytes(at: legacyRoot)
  }

  static func clear() throws -> Bool {
    let fileManager = FileManager.default
    if fileManager.fileExists(atPath: root.path) {
      for entry in try fileManager.contentsOfDirectory(at: root, includingPropertiesForKeys: nil)
      where entry.lastPathComponent != uploadsDirectory {
        try fileManager.removeItem(at: entry)
      }
    }
    if fileManager.fileExists(atPath: legacyRoot.path) {
      for entry in try fileManager.contentsOfDirectory(at: legacyRoot, includingPropertiesForKeys: nil)
      where entry.lastPathComponent != uploadsDirectory {
        try fileManager.removeItem(at: entry)
      }
      if let remaining = try? fileManager.contentsOfDirectory(atPath: legacyRoot.path), remaining.isEmpty {
        try? fileManager.removeItem(at: legacyRoot)
      }
    }
    return true
  }

  static func isRegularFile(_ url: URL) -> Bool {
    var isDirectory: ObjCBool = false
    return FileManager.default.fileExists(atPath: url.path, isDirectory: &isDirectory) && !isDirectory.boolValue
  }
}
