import Foundation

enum ShareStaging {
  // A provider can spend hours preparing a single file without changing the
  // directory. Refresh its mtime without holding an App Group lock on suspend.
  final class Heartbeat {
    private let timer = DispatchSource.makeTimerSource(queue: .global(qos: .utility))

    init(_ directory: URL) {
      timer.schedule(deadline: .now() + 60, repeating: 60, leeway: .seconds(5))
      timer.setEventHandler { ShareStaging.touch(directory) }
      timer.resume()
    }

    deinit { timer.cancel() }
  }

  nonisolated static func touch(_ directory: URL, now: Date = Date()) {
    try? FileManager.default.setAttributes([.modificationDate: now], ofItemAtPath: directory.path)
  }

  // The extension may be terminated without finish(). Never sweep Incoming,
  // a live copy, a symbolic link, or anything outside our UUID namespace.
  nonisolated static func sweep(in root: URL, now: Date = Date()) {
    let fm = FileManager.default
    let keys: Set<URLResourceKey> = [.isDirectoryKey, .isSymbolicLinkKey, .contentModificationDateKey]
    guard let entries = try? fm.contentsOfDirectory(at: root, includingPropertiesForKeys: Array(keys)) else { return }
    for entry in entries {
      let name = entry.lastPathComponent
      guard name.hasPrefix(".share-"), name.count == 43,
            UUID(uuidString: String(name.dropFirst(7))) != nil,
            let values = try? entry.resourceValues(forKeys: keys),
            values.isDirectory == true, values.isSymbolicLink == false,
            let modified = values.contentModificationDate, now.timeIntervalSince(modified) > 3600 else { continue }
      try? fm.removeItem(at: entry)
    }
  }
}
