internal import Foundation
internal import ImageIO
internal import Network
internal import NitroModules
internal import NitroUIRenderer
internal import UIKit

final class TransferPolicy: @unchecked Sendable {
  static let shared = TransferPolicy()
  private let lock = NSLock()
  private let monitor = NWPathMonitor()
  private init() { monitor.start(queue: DispatchQueue(label: "Suzaku.Path")) }
  var waiting: Bool {
    let path = monitor.currentPath
    return wifiOnly && path.status == .satisfied && !path.usesInterfaceType(.wifi) && !path.usesInterfaceType(.wiredEthernet)
  }
  private var wifi = false
  var wifiOnly: Bool {
    get { lock.withLock { wifi } }
    set { lock.withLock { wifi = newValue } }
  }
  private var charging = false
  var chargingOnly: Bool {
    get { lock.withLock { charging } }
    set {
      lock.withLock { charging = newValue }
      if newValue {
        Task { @MainActor in UIDevice.current.isBatteryMonitoringEnabled = true }
      }
    }
  }
  var waitingForCharging: Bool {
    guard chargingOnly else { return false }
    let state = UIDevice.current.batteryState
    return state != .charging && state != .full
  }
}

@MainActor
public func prepareUploads() {
  LaunchProbe.start = ProcessInfo.processInfo.systemUptime
  BackgroundUploads.shared.attach()
  CameraBackup.shared.registerBackgroundTasks()
}

@MainActor
public func reconnectUploads(_ id: String, completion: @escaping () -> Void) {
  BackgroundUploads.shared.reconnect(id, completion: completion)
}

private final class ProgressSink: @unchecked Sendable {
  let send: any Callback<Double, Void>
  var last = -1
  var confirmed: Int64 = 0
  init(_ send: any Callback<Double, Void>) { self.send = send }
}

// The OS owns the file task. The JS queue holds the intent until the desktop's
// response has been applied, including a completion delivered after relaunch.
@MainActor
final class BackgroundUploads: NSObject, @preconcurrency URLSessionDataDelegate {
  static let shared = BackgroundUploads()
  private let identifier = "com.lipphardt.suzaku.imports"
  private var finish: (() -> Void)?
  private var data = [ObjectIdentifier: Data]()
  private var waiters = [String: [(ProgressSink, CheckedContinuation<String, Error>)]]()
  #if targetEnvironment(simulator)
  // Some unsigned slim simulators reject every background task with URLError.unknown
  // before opening a socket. Keep testing the same from-file request and delegate.
  private lazy var simulatorTransport = URLSession(configuration: .default, delegate: self, delegateQueue: .main)
  #endif
  private lazy var session: URLSession = {
    let configuration = URLSessionConfiguration.background(withIdentifier: identifier)
    configuration.isDiscretionary = false
    configuration.sessionSendsLaunchEvents = true
    configuration.timeoutIntervalForResource = 7 * 86400
    configuration.httpMaximumConnectionsPerHost = 2
    return URLSession(configuration: configuration, delegate: self, delegateQueue: .main)
  }()

  // Task identifiers are stable across process death and unique within a session.
  // Never let a late delegate event satisfy another attempt for the same file.
  private struct Attempt: Equatable {
    let session: ObjectIdentifier
    let id: Int
    init(_ session: URLSession, _ task: URLSessionTask) {
      self.session = ObjectIdentifier(session)
      id = task.taskIdentifier
    }
  }
  private var active = [String: Attempt]()
  private func start(_ task: URLSessionTask, in session: URLSession, path: String) {
    task.taskDescription = path
    active[path] = Attempt(session, task)
    task.resume()
  }

  private var drain: Task<Bool, Never>?
  private var staging = Set<String>()
  private var eventsDelivered = false

  // getAllTasks itself can stall. A task group would still wait for a
  // non-cooperative child on exit. Only the first callback wins this race.
  @MainActor
  private final class Enumeration {
    var reply: CheckedContinuation<[URLSessionTask]?, Never>?
    var timer: Task<Void, Never>?
    func complete(_ tasks: [URLSessionTask]?) {
      timer?.cancel()
      timer = nil
      reply?.resume(returning: tasks)
      reply = nil
    }
  }

  private func tasks(until deadline: ContinuousClock.Instant) async -> [URLSessionTask]? {
    guard ContinuousClock.now < deadline else { return nil }
    return await withCheckedContinuation { continuation in
      let pending = Enumeration()
      pending.reply = continuation
      pending.timer = Task {
        do { try await Task.sleep(until: deadline, clock: .continuous) }
        catch { return }
        pending.complete(nil)
      }
      let background = session
      background.getAllTasks { tasks in
        // Cross the serial delegate queue so delivered receipts are visible.
        background.delegateQueue.addOperation {
          Task { @MainActor in pending.complete(tasks) }
        }
      }
    }
  }

  func attach() {
    guard drain == nil else { return }
    drain = Task {
      let deadline = ContinuousClock.now + .seconds(10)
      while let current = await tasks(until: deadline) {
        if !current.contains(where: { $0.state == .completed }) { return true }
        try? await Task.sleep(for: .milliseconds(100))
      }
      drain = nil // A manual Retry starts a fresh enumeration.
      return false
    }
  }

  func reconnect(_ id: String, completion: @escaping () -> Void) {
    guard id == identifier else { completion(); return }
    finish = completion
    attach()
    finishIfReady()
  }

  func urlSessionDidFinishEvents(forBackgroundURLSession session: URLSession) {
    eventsDelivered = true
    finishIfReady()
  }

  private func finishIfReady() {
    guard eventsDelivered, staging.isEmpty, finish != nil else { return }
    eventsDelivered = false
    let callback = finish
    finish = nil
    callback?()
  }

  // The first attempt hands the complete file to iOS. After an interruption,
  // stage at most 32 MiB of the remaining suffix at a time.
  private nonisolated static func slice(_ source: URL, start: Int64, count: Int64) throws -> URL {
    let chunk = source.appendingPathExtension("chunk")
    let input = try FileHandle(forReadingFrom: source)
    defer { try? input.close() }
    try input.seek(toOffset: UInt64(start))
    guard let data = try input.read(upToCount: Int(count)), data.count == count else {
      throw RuntimeError("Queued file unavailable.")
    }
    try data.write(to: chunk, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
    return chunk
  }

  func enqueueDetached(_ original: URLRequest, source: URL, path: String) {
    attach()
    let total = Downloader.fileSize(source)
    var request = original
    request.setValue(String(total), forHTTPHeaderField: "Content-Length")
    let task = session.uploadTask(with: request, fromFile: source)
    start(task, in: session, path: path)
  }

  fileprivate func upload(_ original: URLRequest, source: URL, path: String, sink: ProgressSink) async throws -> String {
    attach()
    let timedOut = "Background transfer stalled. Check the desktop, then tap Retry."
    guard await drain?.value == true else { throw RuntimeError(timedOut) }
    let receipt = source.appendingPathExtension("receipt")
    var conflicts = 0
    var previousOffset: Int64 = 0
    func backoff() async throws {
      conflicts += 1
      guard conflicts <= 4 else { throw RuntimeError("Upload offset still changing. Retrying automatically.") }
      try await Task.sleep(for: .milliseconds(250 << (conflicts - 1)))
    }
    let total = Downloader.fileSize(source)
    let resumable = total > 16*1024*1024 && original.url?.query?.hasSuffix("&resume=1") == true
    var request = original
    request.setValue(String(total), forHTTPHeaderField: "Content-Length")
    if resumable {
      let key = source.deletingPathExtension().lastPathComponent.replacingOccurrences(of: "-", with: "")
      request.setValue(key, forHTTPHeaderField: "X-Suzaku-Transfer")
    }
    var deadline = ContinuousClock.now + .seconds(10)
    while true {
      guard let tasks = await tasks(until: deadline) else { throw RuntimeError(timedOut) }
      let running = tasks.first { $0.taskDescription == path }
      if running?.state == .completed || staging.contains(path) || finish != nil {
        try await Task.sleep(for: .milliseconds(100))
        continue
      }
      deadline = ContinuousClock.now + .seconds(10)
      if FileManager.default.fileExists(atPath: receipt.path) {
        let saved = try Data(contentsOf: receipt)
        guard let result = try? JSONSerialization.jsonObject(with: saved) as? [String:Any],
              let status = result["status"] as? Int else {
          // A broken receipt must never turn the offset probe into an endless loop.
          try FileManager.default.removeItem(at: receipt)
          throw RuntimeError("Could not read the transfer receipt. Check the desktop before retrying.")
        }
        // Consume failed responses once so Retry starts a new request. Successful
        // receipts remain until the persistent JS queue acknowledges the item.
        if status != 200 { try? FileManager.default.removeItem(at: receipt) }
        if status == 409 && resumable { try await backoff(); continue }
        if status != 202 { return String(decoding: saved, as: UTF8.self) }
      }
      var file = source
      if resumable && running == nil {
        var probe = request
        probe.timeoutInterval = 20
        probe.setValue("0", forHTTPHeaderField: "Content-Length")
        probe.setValue("bytes */\(total)", forHTTPHeaderField: "Content-Range")
        let (bytes,response) = try await URLSession.shared.data(for: probe)
        deadline = ContinuousClock.now + .seconds(10)
        let status = (response as? HTTPURLResponse)?.statusCode ?? 0
        if FileManager.default.fileExists(atPath: receipt.path) || staging.contains(path) { continue }
        if status == 409 { try await backoff(); continue }
        guard status == 200 else { return "{\"status\":\(status),\"body\":\"\"}" }
        guard let json = try JSONSerialization.jsonObject(with: bytes) as? [String:Any],
              let data = json["data"] as? [String:Any], let start = data["offset"] as? Int64,
              start >= 0, start < total else { throw RuntimeError("Invalid upload offset.") }
        // Count durable desktop bytes, never bytes queued in the network stack.
        if start > previousOffset {
          conflicts = 0
          previousOffset = start
          sink.confirmed = max(sink.confirmed, start)
        }
        let count = start == 0 ? total : min(total - start, 32*1024*1024)
        if start > 0 {
          file = try await Task.detached { try Self.slice(source, start: start, count: count) }.value
        } else { try? FileManager.default.removeItem(at: source.appendingPathExtension("chunk")) }
        request.setValue(String(count), forHTTPHeaderField: "Content-Length")
        request.setValue("bytes \(start)-\(start+count-1)/\(total)", forHTTPHeaderField: "Content-Range")
      }
      let reply: String = try await withCheckedThrowingContinuation { continuation in
        waiters[path, default: []].append((sink, continuation))
        guard waiters[path]?.count == 1 else { return }
        if let task = running {
          active[path] = Attempt(session, task)
          if task.state == .suspended { task.resume() }
        } else {
          let task = session.uploadTask(with: request, fromFile: file)
          start(task, in: session, path: path)
        }
      }
      deadline = ContinuousClock.now + .seconds(10)
      let result = try JSONSerialization.jsonObject(with: Data(reply.utf8)) as? [String:Any]
      let status = result?["status"] as? Int
      if status != 200 { try? FileManager.default.removeItem(at: receipt) }
      if status == 409 && resumable { try await backoff(); continue }
      if status != 202 { return reply }
      guard resumable else { throw RuntimeError("Unexpected upload response.") }
    }
  }

  func cancel(_ path: String) async {
    staging.remove(path)
    for task in await session.allTasks where task.taskDescription == path { task.cancel() }
    #if targetEnvironment(simulator)
    for task in await simulatorTransport.allTasks where task.taskDescription == path { task.cancel() }
    #endif
  }

  func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive chunk: Data) {
    if (data[ObjectIdentifier(dataTask)]?.count ?? 0) < 2_097_152 {
      data[ObjectIdentifier(dataTask), default: Data()].append(chunk)
    }
  }

  func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
    let body = data.removeValue(forKey: ObjectIdentifier(task)) ?? Data()
    guard let path = task.taskDescription,
          active[path] == nil || active[path] == Attempt(session, task) else { return }
    active.removeValue(forKey: path)
    #if targetEnvironment(simulator)
    if session === self.session, let failure = error as? URLError, failure.code == .unknown,
       task.countOfBytesSent == 0, let request = task.originalRequest,
       let source = try? OfflineCache.fileURL(relPath: path), OfflineCache.isRegularFile(source) {
      let chunk = source.appendingPathExtension("chunk")
      let retry = simulatorTransport.uploadTask(with: request, fromFile: OfflineCache.isRegularFile(chunk) ? chunk : source)
      start(retry, in: simulatorTransport, path: path)
      return
    }
    #endif
    // A background relaunch may have no React instance or foreground waiter.
    // Schedule the next file task before releasing the OS completion handler.
    if error == nil, (task.response as? HTTPURLResponse)?.statusCode == 202,
       var request = task.originalRequest,
       let range = request.value(forHTTPHeaderField: "Content-Range"),
       let source = try? OfflineCache.fileURL(relPath: path),
       let json = try? JSONSerialization.jsonObject(with: body) as? [String:Any],
       let data = json["data"] as? [String:Any], let start = data["offset"] as? Int64 {
      let total = Downloader.fileSize(source)
      let parts = range.split { !$0.isNumber }.compactMap { Int64($0) }
      if parts.count == 3, start == parts[1]+1, total == parts[2], start > 0, start < total {
        for (sink, _) in waiters[path] ?? [] { sink.confirmed = max(sink.confirmed, start) }
        let count = min(total-start, 32*1024*1024)
        request.setValue("bytes \(start)-\(start+count-1)/\(total)", forHTTPHeaderField: "Content-Range")
        request.setValue(String(count), forHTTPHeaderField: "Content-Length")
        staging.insert(path)
        Task {
          defer { staging.remove(path); finishIfReady() }
          do {
            let chunk = try await Task.detached { try Self.slice(source, start: start, count: count) }.value
            guard staging.contains(path), OfflineCache.isRegularFile(source) else {
              try? FileManager.default.removeItem(at: chunk)
              throw CancellationError()
            }
            let next = session.uploadTask(with: request, fromFile: chunk)
            self.start(next, in: session, path: path)
          } catch {
            for (_, continuation) in waiters.removeValue(forKey: path) ?? [] {
              continuation.resume(throwing: RuntimeError("Could not stage the next upload piece."))
            }
          }
        }
        return
      }
    }
    let result = Result<String, Error> {
      let status = (task.response as? HTTPURLResponse)?.statusCode ?? 0
      if let error, status < 400 {
        // Keep request URLs and headers out of diagnostics.
        throw RuntimeError("Transfer interrupted (\((error as NSError).code)).")
      }
      let response: [String:Any] = ["status": status, "body": String(decoding: body, as: UTF8.self)]
      let reply = try JSONSerialization.data(withJSONObject: response)
      if status > 0, let source = try? OfflineCache.fileURL(relPath: path),
         OfflineCache.isRegularFile(source) {
        try? reply.write(to: source.appendingPathExtension("receipt"), options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
      }
      return String(decoding: reply, as: UTF8.self)
    }
    for (_, continuation) in waiters.removeValue(forKey: path) ?? [] { continuation.resume(with: result) }
  }

  func urlSession(_ session: URLSession, task: URLSessionTask, didSendBodyData count: Int64,
                  totalBytesSent sent: Int64, totalBytesExpectedToSend total: Int64) {
    guard total > 0, let path = task.taskDescription, active[path] == Attempt(session, task) else { return }
    var percent = Int(100 * sent / total)
    if let range = task.originalRequest?.value(forHTTPHeaderField: "Content-Range") {
      let parts = range.split { !$0.isNumber }.compactMap { Int64($0) }
      if parts.count == 3, parts[2] > 0 { percent = Int(100 * (parts[0]+sent) / parts[2]) }
    }
    for (sink, _) in waiters[path] ?? [] where sink.last != percent {
      sink.last = percent
      sink.send(Double(percent))
    }
  }
}

@MainActor
private final class Nearby: NSObject, NetServiceDelegate {
  // NWBrowser controls discovery. Resolve the SRV name separately so a saved
  // pairing follows the desktop when its DHCP address changes.
  private let browser = NWBrowser(for: .bonjour(type: "_suzaku._tcp", domain: "local."), using: .tcp)
  private var services = [NetService]()
  private var denied = false
  private var scanning = false

  static func discover() async -> String {
    let nearby = Nearby()
    defer { nearby.stop() }
    return await nearby.scan()
  }

  private func stop() {
    scanning = false
    browser.cancel()
    for service in services {
      service.delegate = nil
      service.stop()
    }
  }

  private func scan() async -> String {
    scanning = true
    browser.stateUpdateHandler = { [weak self] state in
      if case .waiting(.dns(let code)) = state, code == -65570 {
        Task { @MainActor in self?.denied = true }
      }
    }
    browser.browseResultsChangedHandler = { [weak self] results, _ in
      Task { @MainActor in
        guard let self, self.scanning else { return }
        for result in results {
          guard case let .service(name,type,domain,_) = result.endpoint,
                !self.services.contains(where: { $0.name == name }) else { continue }
          let service = NetService(domain: domain, type: type, name: name)
          self.services.append(service)
          service.delegate = self
          service.resolve(withTimeout: 2)
        }
      }
    }
    browser.start(queue: .main)
    try? await Task.sleep(nanoseconds: 2_500_000_000)
    if denied { return "denied" }
    let results = services.compactMap { service -> [String:String]? in
      guard let hostname = service.hostName, service.port > 0 else { return nil }
      let host = hostname.trimmingCharacters(in: CharacterSet(charactersIn: "."))
      return ["name": service.name, "url":"http://\(host):\(service.port)"]
    }
    return (try? String(decoding: JSONEncoder().encode(results), as: UTF8.self)) ?? "[]"
  }
}

extension HybridSuzakuNative {
  func scanDesktops() throws -> any Promise<String> {
    .async { await Nearby.discover() }
  }

  func setWifiOnly(enabled: Bool) throws { TransferPolicy.shared.wifiOnly = enabled }

  func uploadFile(url: String, bearerToken: String, path: String, progress: any Callback<Double,Void>) throws -> any Promise<String> {
    let delegate = ProgressSink(progress)
    return .async {
      let address = try Downloader.parse(url)
      let source = try OfflineCache.fileURL(relPath: path)
      guard !address.isFileURL, address.path.hasSuffix("/api/item/upload/stream"),
            path.hasPrefix("uploads/"), path.hasSuffix(".transfer"),
            UUID(uuidString: source.deletingPathExtension().lastPathComponent) != nil,
            OfflineCache.isRegularFile(source) else { throw RuntimeError("Queued file unavailable.") }
      var request = URLRequest(url: address, timeoutInterval: 1800)
      request.httpMethod = "POST"
      if let image = CGImageSourceCreateWithURL(source as CFURL, [kCGImageSourceShouldCache: false] as CFDictionary),
         let meta = CGImageSourceCopyPropertiesAtIndex(image, 0, nil) as? [CFString: Any],
         let width = meta[kCGImagePropertyPixelWidth] as? Int,
         let height = meta[kCGImagePropertyPixelHeight] as? Int {
        let rotated = (5...8).contains(meta[kCGImagePropertyOrientation] as? Int ?? 1)
        request.setValue(String(rotated ? height : width), forHTTPHeaderField: "X-Suzaku-Width")
        request.setValue(String(rotated ? width : height), forHTTPHeaderField: "X-Suzaku-Height")
      }
      request.allowsCellularAccess = !TransferPolicy.shared.wifiOnly
      request.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
      if let checksum = try? Blake3Hasher.hashFile(at: source), checksum.count == 64 {
        request.setValue(checksum, forHTTPHeaderField: "X-Suzaku-Blake3")
      }
      for (name, value) in Downloader.headers(bearerToken: bearerToken) {
        request.setValue(value, forHTTPHeaderField: name)
      }
      do {
        let reply = try await BackgroundUploads.shared.upload(request, source: source, path: path, sink: delegate)
        guard delegate.confirmed > 0,
              var result = try JSONSerialization.jsonObject(with: Data(reply.utf8)) as? [String:Any],
              result["status"] as? Int != 200 else { return reply }
        result["confirmedBytes"] = delegate.confirmed
        return String(decoding: try JSONSerialization.data(withJSONObject: result), as: UTF8.self)
      } catch {
        // Return the offset with the failure, even if the UI progress callback
        // has not run yet. Do not include request URLs in the error.
        let message = error is RuntimeError ? String(describing: error) : "Transfer interrupted (\((error as NSError).code))."
        let body = try JSONSerialization.data(withJSONObject: ["transferError": message, "confirmedBytes": delegate.confirmed])
        return String(decoding: body, as: UTF8.self)
      }
    }
  }

  func waitingForWifi() throws -> Bool { TransferPolicy.shared.waiting }

  func rollbackTransfer(path: String) throws -> any Promise<Bool> {
    .async {
      try ImportPayload.rollback(OfflineCache.fileURL(relPath: path))
      return true
    }
  }

  func recoverTransfers(paths: String) throws -> any Promise<Bool> {
    .async {
      let retained = try JSONDecoder().decode([String].self, from: Data(paths.utf8))
      try ImportPayload.recover(retaining: Set(retained))
      return true
    }
  }
}
