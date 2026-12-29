internal import Foundation
internal import NitroModules

/// Persistent per-install device identity shared by native iOS HTTP loaders and JavaScript `fetch`.
/// Header names and limits match `crates/phoenixd/src/http.rs` and `crates/phoenixd/src/server.rs`
/// (`X-Suzaku-Device-Id` <= 128 chars, `X-Suzaku-Device-Name` <= 64 chars, printable ASCII).
final class DeviceIdentity: @unchecked Sendable {
  static let shared = DeviceIdentity()
  static let idHeader = "X-Suzaku-Device-Id"
  static let nameHeader = "X-Suzaku-Device-Name"
  private static let idDefaultsKey = "suzaku.device_id"
  private static let maxIdLength = 128
  private static let maxNameLength = 64

  private let lock = NSLock()
  private var cachedId: String?
  private var cachedName: String?
  private var nameResolved = false

  private init() {}

  static func sanitizeHeaderValue(_ raw: String, maxLength: Int) -> String {
    guard !raw.isEmpty, maxLength > 0 else { return "" }
    let normalized = raw
      .replacingOccurrences(of: "\u{2018}", with: "'")
      .replacingOccurrences(of: "\u{2019}", with: "'")
      .replacingOccurrences(of: "\u{2032}", with: "'")
      .replacingOccurrences(of: "\u{201C}", with: "\"")
      .replacingOccurrences(of: "\u{201D}", with: "\"")
      .replacingOccurrences(of: "\u{2033}", with: "\"")
      .replacingOccurrences(of: "\u{2013}", with: "-")
      .replacingOccurrences(of: "\u{2014}", with: "-")
      .replacingOccurrences(of: "\u{00A0}", with: " ")
    var out = ""
    out.reserveCapacity(min(normalized.count, maxLength))
    var prevSpace = false
    for scalar in normalized.unicodeScalars {
      let value = scalar.value
      if value >= 0x20 && value <= 0x7E {
        if value == 0x20 {
          if !out.isEmpty && !prevSpace {
            out.append(" ")
            prevSpace = true
          }
        } else {
          out.unicodeScalars.append(scalar)
          prevSpace = false
        }
      } else if value == 0x09 || value == 0x0A || value == 0x0D {
        if !out.isEmpty && !prevSpace {
          out.append(" ")
          prevSpace = true
        }
      }
    }
    let trimmed = out.trimmingCharacters(in: .whitespaces)
    if trimmed.count <= maxLength { return trimmed }
    return String(trimmed.prefix(maxLength)).trimmingCharacters(in: .whitespaces)
  }

  private static func fallbackDeviceName() -> String {
    if let simName = ProcessInfo.processInfo.environment["SIMULATOR_DEVICE_NAME"] {
      let cleaned = sanitizeHeaderValue(simName, maxLength: maxNameLength)
      if !cleaned.isEmpty { return cleaned }
    }
    var systemInfo = utsname()
    uname(&systemInfo)
    let machine = withUnsafeBytes(of: &systemInfo.machine) { raw in
      let bytes = raw.prefix { $0 != 0 }
      return String(decoding: bytes, as: UTF8.self)
    }
    if machine.hasPrefix("iPad") { return "iPad" }
    if machine.hasPrefix("iPhone") { return "iPhone" }
    if machine.hasPrefix("iPod") { return "iPod touch" }
    return "iOS Device"
  }

  func updateDeviceName(_ raw: String) {
    let cleaned = Self.sanitizeHeaderValue(raw, maxLength: Self.maxNameLength)
    lock.lock()
    cachedName = cleaned.isEmpty ? Self.fallbackDeviceName() : cleaned
    nameResolved = true
    lock.unlock()
  }

  func current() -> (id: String, name: String, resolved: Bool) {
    lock.lock()
    defer { lock.unlock() }
    let id: String
    if let cachedId, !cachedId.isEmpty {
      id = cachedId
    } else {
      let stored = UserDefaults.standard.string(forKey: Self.idDefaultsKey) ?? ""
      let cleaned = Self.sanitizeHeaderValue(stored, maxLength: Self.maxIdLength)
      if !cleaned.isEmpty {
        id = cleaned
      } else {
        id = UUID().uuidString.lowercased()
        UserDefaults.standard.set(id, forKey: Self.idDefaultsKey)
      }
      cachedId = id
    }
    if nameResolved, let cachedName, !cachedName.isEmpty {
      return (id, cachedName, true)
    }
    return (id, Self.fallbackDeviceName(), false)
  }

  func json() -> String {
    let (id, name, resolved) = current()
    let payload: [String: Any] = ["id": id, "name": name, "resolved": resolved]
    guard let data = try? JSONSerialization.data(withJSONObject: payload),
      let text = String(data: data, encoding: .utf8)
    else { return "{}" }
    return text
  }
}

/// Native file downloads. Bytes go from `URLSession` straight to disk and never cross the
/// JavaScript bridge.
enum Downloader {
  /// Dedicated ephemeral URLSession tuned for parallel thumbnail/original pin downloads over LAN/Tailnet.
  /// Ephemeral configuration with `urlCache = nil` ensures protected originals shared or saved to Photos
  /// are never persisted in an unmanaged HTTP cache outside `SuzakuCache`.
  private static let session: URLSession = {
    let config = URLSessionConfiguration.ephemeral
    config.httpMaximumConnectionsPerHost = 12
    config.timeoutIntervalForRequest = 30
    // Allow large pinned video/original downloads to finish over slower LAN/Tailnet links while
    // keeping a 30s per-chunk idle timeout (`timeoutIntervalForRequest`).
    config.timeoutIntervalForResource = 4 * 60 * 60
    config.waitsForConnectivity = false
    config.urlCache = nil
    config.requestCachePolicy = .reloadIgnoringLocalCacheData
    config.httpCookieStorage = nil
    config.urlCredentialStorage = nil
    return URLSession(configuration: config)
  }()

  /// A local file to hand to the share sheet or Photos, removed by `cleanup()` when temporary.
  struct LocalFile {
    let url: URL
    let temporaryDirectory: URL?

    func cleanup() {
      if let temporaryDirectory { try? FileManager.default.removeItem(at: temporaryDirectory) }
    }
  }

  static func parse(_ urlString: String) throws -> URL {
    guard let url = URL(string: urlString), let scheme = url.scheme?.lowercased(),
      ["http", "https", "file"].contains(scheme)
    else { throw RuntimeError("Invalid URL \"\(urlString)\".") }
    return url
  }

  static func headers(bearerToken: String) -> [String: String] {
    let trimmed = bearerToken.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty else { return [:] }
    let identity = DeviceIdentity.shared.current()
    var result: [String: String] = ["Authorization": "Bearer \(trimmed)"]
    if !identity.id.isEmpty { result[DeviceIdentity.idHeader] = identity.id }
    if !identity.name.isEmpty { result[DeviceIdentity.nameHeader] = identity.name }
    return result
  }

  /// Downloads `urlString` to `destination` (replacing it) and returns the number of bytes.
  /// Rejects on a non-2xx status; never leaves a partial file at `destination`.
  @discardableResult
  static func download(urlString: String, bearerToken: String, to destination: URL) async throws -> Int64 {
    let url = try parse(urlString)
    let fileManager = FileManager.default
    if url.isFileURL {
      let source = try OfflineCache.requireInside(url)
      try OfflineCache.ensureParent(of: destination)
      let staging = destination.deletingLastPathComponent()
        .appendingPathComponent(".\(UUID().uuidString).part")
      do {
        try fileManager.copyItem(at: source, to: staging)
        try replace(destination, with: staging)
      } catch {
        try? fileManager.removeItem(at: staging)
        throw error
      }
      return fileSize(destination)
    }
    var request = URLRequest(url: url)
    request.allowsCellularAccess = !TransferPolicy.shared.wifiOnly
    for (name, value) in headers(bearerToken: bearerToken) { request.setValue(value, forHTTPHeaderField: name) }
    let (temporary, response) = try await session.download(for: request)
    defer { try? fileManager.removeItem(at: temporary) }
    if let http = response as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
      throw RuntimeError("Download failed: HTTP \(http.statusCode) for \(url.path).")
    }
    try OfflineCache.ensureParent(of: destination)
    try replace(destination, with: temporary)
    return fileSize(destination)
  }

  /// Returns a local file for `urlString`: a `file://` URL inside the cache as is (copied under `filename` when
  /// it has no extension, so Photos and share targets can infer the type), or a remote URL
  /// downloaded into a fresh temporary directory as `filename`.
  static func localFile(urlString: String, bearerToken: String, filename: String) async throws -> LocalFile {
    let url = try parse(urlString)
    let name = sanitizedFilename(filename, fallback: url.lastPathComponent)
    if url.isFileURL {
      let source = try OfflineCache.requireInside(url)
      guard OfflineCache.isRegularFile(source) else { throw RuntimeError("File not found: \(source.lastPathComponent).") }
      if !source.pathExtension.isEmpty { return LocalFile(url: source, temporaryDirectory: nil) }
    }
    let directory = FileManager.default.temporaryDirectory
      .appendingPathComponent("SuzakuShare", isDirectory: true)
      .appendingPathComponent(UUID().uuidString, isDirectory: true)
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    let destination = directory.appendingPathComponent(name)
    do {
      try await download(urlString: urlString, bearerToken: bearerToken, to: destination)
    } catch {
      try? FileManager.default.removeItem(at: directory)
      throw error
    }
    return LocalFile(url: destination, temporaryDirectory: directory)
  }

  /// A single safe path component: no separators, no leading dots, at most 200 characters.
  static func sanitizedFilename(_ filename: String, fallback: String) -> String {
    func clean(_ value: String) -> String {
      var name = value.replacingOccurrences(of: "/", with: "_")
        .replacingOccurrences(of: "\\", with: "_")
        .replacingOccurrences(of: "\0", with: "")
        .trimmingCharacters(in: .whitespacesAndNewlines)
      while name.hasPrefix(".") { name.removeFirst() }
      return String(name.suffix(200))
    }
    let primary = clean(filename)
    if !primary.isEmpty { return primary }
    let secondary = clean(fallback)
    return secondary.isEmpty ? "file" : secondary
  }

  /// Moves `source` over `destination`; an existing file is swapped out atomically.
  private static func replace(_ destination: URL, with source: URL) throws {
    let fileManager = FileManager.default
    if fileManager.fileExists(atPath: destination.path) {
      _ = try fileManager.replaceItemAt(destination, withItemAt: source)
    } else {
      try fileManager.moveItem(at: source, to: destination)
    }
  }

  static func fileSize(_ url: URL) -> Int64 {
    // `fileSizeKey` only: file timestamp and disk-space APIs need a privacy-manifest reason.
    let values = try? url.resourceValues(forKeys: [.fileSizeKey])
    return Int64(values?.fileSize ?? 0)
  }
}
