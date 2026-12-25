internal import Foundation
internal import ImageIO
internal import QuickLookThumbnailing
internal import NitroModules
internal import PhotosUI
internal import UIKit
internal import UniformTypeIdentifiers

/// The phone import pickers (photo library and Files). The shared instance is the delegate of
/// both pickers, so it outlives every callback; one pick runs at a time.
///
/// Both pickers are shown with `isModalInPresentation`, so they close only through Cancel or a
/// selection and the delegate always gets a callback.
@MainActor
final class ImportPickers: NSObject, PHPickerViewControllerDelegate, UIDocumentPickerDelegate {
  static let shared = ImportPickers()

  nonisolated static let maxBytes: Int64 = 8 * 1024 * 1024 * 1024

  private var continuation: CheckedContinuation<String, any Error>?

  func pickPhotoOrVideo() async throws -> String {
    var configuration = PHPickerConfiguration()
    configuration.selectionLimit = 1
    configuration.filter = .any(of: [.images, .videos])
    configuration.preferredAssetRepresentationMode = .current
    let picker = PHPickerViewController(configuration: configuration)
    picker.delegate = self
    return try await present(picker)
  }

  func pickDocument() async throws -> String {
    let types: [UTType] = [.image, .movie, .pdf, .item]
    let picker = UIDocumentPickerViewController(forOpeningContentTypes: types, asCopy: true)
    picker.allowsMultipleSelection = false
    picker.delegate = self
    return try await present(picker)
  }

  private func present(_ picker: UIViewController) async throws -> String {
    guard continuation == nil else { throw RuntimeError(L10n.text("Another picker is already open.")) }
    picker.isModalInPresentation = true
    return try await withCheckedThrowingContinuation { continuation in
      self.continuation = continuation
      do {
        try TopViewController.present(picker)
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

  // ---- PHPickerViewControllerDelegate ----

  func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
    picker.dismiss(animated: true)
    guard let provider = results.first?.itemProvider else {
      finish(.success(""))
      return
    }
    // registeredTypeIdentifiers is in fidelity order; take the best image or movie type
    // (skipping e.g. the Live Photo bundle).
    let types = provider.registeredTypeIdentifiers.compactMap { UTType($0) }
    guard let type = types.first(where: { $0.conforms(to: .movie) || $0.conforms(to: .image) }) else {
      finish(.failure(RuntimeError(L10n.text("The selected item is not a photo or video."))))
      return
    }
    let suggestedName = provider.suggestedName
    provider.loadFileRepresentation(forTypeIdentifier: type.identifier) { url, error in
      // Runs on a background queue; the file is deleted when this closure returns.
      let result: Result<String, any Error>
      if let url {
        result = Result { try ImportPayload.json(fileURL: url, suggestedName: suggestedName, type: type) }
      } else {
        result = .failure(error ?? RuntimeError(L10n.text("Could not load the selected item.")))
      }
      Task { @MainActor in ImportPickers.shared.finish(result) }
    }
  }

  // ---- UIDocumentPickerDelegate ----

  func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
    guard let url = urls.first else {
      finish(.success(""))
      return
    }
    Task.detached {
      // `asCopy: true` gives an app-owned copy; read it, then delete it.
      let accessing = url.startAccessingSecurityScopedResource()
      let result = Result { try ImportPayload.json(fileURL: url, suggestedName: nil, type: nil) }
      if accessing { url.stopAccessingSecurityScopedResource() }
      try? FileManager.default.removeItem(at: url)
      await ImportPickers.shared.finish(result)
    }
  }

  func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
    finish(.success(""))
  }
}

/// Stage the picked file before the item provider invalidates its temporary URL.
enum ImportPayload {
  private static let launch = UUID().uuidString

  // Only sweep marked files from earlier launches. Pre-upgrade queues have no marker.
  static func recover(retaining paths: Set<String>) throws {
    let directory = try OfflineCache.fileURL(relPath: "uploads/_.transfer").deletingLastPathComponent()
    let entries = (try? FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)) ?? []
    for marker in entries where marker.pathExtension == "stage" {
      let file = marker.deletingPathExtension()
      guard !paths.contains("uploads/" + file.lastPathComponent),
            let record = try? JSONDecoder().decode([String].self, from: Data(contentsOf: marker)),
            record.first != launch else { continue }
      try? rollback(file)
    }
  }

  static func rollback(_ file: URL) throws {
    let marker = file.appendingPathExtension("stage")
    let record = try JSONDecoder().decode([String].self, from: Data(contentsOf: marker))
    if OfflineCache.isRegularFile(file) {
      if record.count == 2, !record[1].isEmpty, (record[1] as NSString).lastPathComponent == record[1] {
        var target = SharedInbox.imports.appendingPathComponent(record[1])
        if FileManager.default.fileExists(atPath: target.path) {
          target = SharedInbox.imports.appendingPathComponent(UUID().uuidString + "-" + record[1])
        }
        try OfflineCache.ensureParent(of: target)
        try FileManager.default.moveItem(at: file, to: target)
      } else { try FileManager.default.removeItem(at: file) }
    }
    try? FileManager.default.removeItem(at: file.appendingPathExtension("receipt"))
    try FileManager.default.removeItem(at: marker)
  }

  static func json(fileURL: URL, suggestedName: String?, type: UTType?, move: Bool = false) throws -> String {
    let size = Downloader.fileSize(fileURL)
    if size > ImportPickers.maxBytes {
      let megabytes = String(format: "%.1f", Double(size) / 1_048_576)
      throw RuntimeError(L10n.text("The selected file is {size} MiB; the import limit is 8 GiB.", ["size": megabytes]))
    }
    // PHPicker can register public.image, and suggest a JPEG name for
    // a current HEIC representation. Inspect the container without decoding.
    var fileType = UTType(filenameExtension: fileURL.pathExtension) ?? type
    if let image = CGImageSourceCreateWithURL(fileURL as CFURL, [kCGImageSourceShouldCache:false] as CFDictionary),
       let identifier = CGImageSourceGetType(image), let detected = UTType(identifier as String) {
      fileType = detected
    }
    var filename = Downloader.sanitizedFilename(suggestedName ?? "", fallback: fileURL.lastPathComponent)
    let ext = (filename as NSString).pathExtension
    if let suffix = fileType?.preferredFilenameExtension, UTType(filenameExtension: ext) != fileType {
      if let previous = UTType(filenameExtension: ext), previous.conforms(to: .image) || previous.conforms(to: .movie) {
        filename = (filename as NSString).deletingPathExtension
      }
      filename += "." + suffix
    }
    let mimeType = fileType?.preferredMIMEType ?? "application/octet-stream"
    let path = "uploads/" + UUID().uuidString + ".transfer"
    var destination = try OfflineCache.fileURL(relPath: path)
    try OfflineCache.ensureParent(of: destination)
    do {
      try JSONEncoder().encode([launch, move ? fileURL.lastPathComponent : ""]).write(to: destination.appendingPathExtension("stage"), options: .atomic)
      if move { try FileManager.default.moveItem(at: fileURL, to: destination) }
      else { try FileManager.default.copyItem(at: fileURL, to: destination) }
      try FileManager.default.setAttributes([.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication], ofItemAtPath: destination.path)
      var attributes = URLResourceValues()
      attributes.isExcludedFromBackup = true
      try destination.setResourceValues(attributes)
      let bytes = Downloader.fileSize(destination)
      guard bytes > 0, bytes <= ImportPickers.maxBytes else { throw RuntimeError(L10n.text("Choose a nonempty file up to 8 GiB.")) }
    } catch {
      if FileManager.default.fileExists(atPath: destination.appendingPathExtension("stage").path) {
        try? rollback(destination)
      } else if !move {
        try? FileManager.default.removeItem(at: destination)
      }
      throw error
    }
    let payload: [String: Any] = [
      "filename": filename, "mimeType": mimeType, "sizeBytes": Downloader.fileSize(destination),
      "transferPath": path, "base64Data": "",
    ]
    let json = try JSONSerialization.data(withJSONObject: payload, options: [])
    return String(decoding: json, as: UTF8.self)
  }
}

/// With opening-in-place disabled, iOS gives the app copies under Documents/Inbox.
/// Never read a path supplied in an incoming URL or remove the sender's original.
enum SharedInbox {
  static var root: URL {
    FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
      .appendingPathComponent("Inbox", isDirectory: true).resolvingSymlinksInPath()
  }

  static var imports: URL {
    var directory = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
      .appendingPathComponent("Shared", isDirectory: true).resolvingSymlinksInPath()
    var values = URLResourceValues()
    values.isExcludedFromBackup = true
    try? directory.setResourceValues(values)
    return directory
  }

  static func displayName(_ name: String) -> String {
    if UUID(uuidString: String(name.prefix(36))) != nil, name.dropFirst(36).first == "-" {
      return String(name.dropFirst(37))
    }
    return name
  }

  static func file(_ name: String) throws -> URL {
    let root = FileManager.default.fileExists(atPath: Self.root.appendingPathComponent(name).path) ? Self.root : imports
    let url = root.appendingPathComponent(name).standardizedFileURL
    guard !name.isEmpty, url.lastPathComponent == name,
      url.deletingLastPathComponent().path == root.path,
      try url.resourceValues(forKeys: [.isSymbolicLinkKey]).isSymbolicLink != true,
      OfflineCache.isRegularFile(url)
    else { throw RuntimeError(L10n.text("Shared file unavailable.")) }
    return url
  }

  private static let lock = NSLock()

  static func names() throws -> String {
    try lock.withLock {
      let fm = FileManager.default
      let receipt = imports.deletingLastPathComponent().appendingPathComponent("SharedReceipts.json")
      var times = (try? JSONDecoder().decode([String:Date].self, from: Data(contentsOf: receipt))) ?? [:]
      let candidates = try [root, imports].flatMap { directory -> [String] in
        guard fm.fileExists(atPath: directory.path) else { return [] }
        return try fm.contentsOfDirectory(atPath: directory.path)
      }
      let names = Set(candidates).filter { name in
        guard !name.hasPrefix(".") else {return false}
        guard let url = try? file(name) else { return false }
        // An old photo's creation date may be years before it was shared.
        let added = times[name] ?? Date()
        times[name] = added
        if added.timeIntervalSinceNow < -30 * 86400 {
          try? fm.removeItem(at: url)
          return false
        }
        return true
      }
      if !times.isEmpty {
        try OfflineCache.ensureParent(of: receipt)
        try JSONEncoder().encode(times.filter { names.contains($0.key) }).write(to: receipt, options: .atomic)
      }
      return String(decoding: try JSONEncoder().encode(names.sorted()), as: UTF8.self)
    }
  }
}

@MainActor
private final class IncomingFiles: UITableViewController, UIAdaptivePresentationControllerDelegate {
  var names: [String] = []
  var destination = ""
  var completion: (([String]) -> Void)?
  override func viewDidLoad() {
    super.viewDidLoad()
    title = L10n.text("Shared with Suzaku")
    navigationItem.leftBarButtonItem = UIBarButtonItem(systemItem: .cancel, primaryAction: UIAction { [weak self] _ in self?.finish([]) })
    if !destination.isEmpty {
      navigationItem.rightBarButtonItem = UIBarButtonItem(title:L10n.text("Import All"), primaryAction:UIAction { [weak self] _ in
        self?.finish(self?.names ?? [])
      })
    }
    tableView.rowHeight = 76
    tableView.register(UITableViewCell.self, forCellReuseIdentifier:"file")
  }
  private func finish(_ result:[String]) {
    let handler=completion
    completion=nil
    dismiss(animated:true) {handler?(result)}
  }
  func presentationControllerDidDismiss(_ presentationController: UIPresentationController) {completion?([]);completion=nil}
  override func tableView(_ tableView:UITableView, viewForHeaderInSection section:Int) -> UIView? {
    let header = UITableViewHeaderFooterView(reuseIdentifier: nil)
    var content = UIListContentConfiguration.groupedHeader()
    content.textProperties.transform = .none
    content.text = destination.isEmpty
      ? L10n.text("Pair a desktop to import files") : L10n.text("Import to {destination}", ["destination": destination])
    header.contentConfiguration = content
    return header
  }
  override func tableView(_ tableView:UITableView, titleForFooterInSection section:Int) -> String? {
    L10n.text("Swipe left to remove a copy. Unclaimed copies expire after 30 days.")
  }
  override func tableView(_ tableView:UITableView, numberOfRowsInSection section:Int) -> Int { names.count }
  override func tableView(_ tableView:UITableView, cellForRowAt indexPath:IndexPath) -> UITableViewCell {
    let cell=tableView.dequeueReusableCell(withIdentifier:"file", for:indexPath)
    let name=names[indexPath.row]
    var content=cell.defaultContentConfiguration()
    content.text=SharedInbox.displayName(name)
    content.textProperties.numberOfLines=1
    content.image=UIImage(systemName:"doc")
    content.imageProperties.maximumSize=CGSize(width:52,height:52)
    content.imageProperties.cornerRadius=8
    if let file=try? SharedInbox.file(name) {
      content.secondaryText=ByteCountFormatter.string(fromByteCount:Downloader.fileSize(file),countStyle:.file)
      let request=QLThumbnailGenerator.Request(fileAt:file,size:CGSize(width:52,height:52),scale:traitCollection.displayScale,representationTypes:.all)
      QLThumbnailGenerator.shared.generateBestRepresentation(for:request) { [weak self, weak cell] thumb,_ in
        guard let thumb else{return}
        DispatchQueue.main.async {
          guard let cell, let self, let row=self.tableView.indexPath(for:cell)?.row, self.names.indices.contains(row),
                self.names[row]==name, var config=cell.contentConfiguration as? UIListContentConfiguration else{return}
          config.image=thumb.uiImage
          cell.contentConfiguration=config
        }
      }
    }
    cell.contentConfiguration=content
    return cell
  }
  override func tableView(_ tableView:UITableView, didSelectRowAt indexPath:IndexPath) {
    tableView.deselectRow(at:indexPath,animated:true)
    guard !destination.isEmpty else{return}
    let name=names[indexPath.row]
    let prompt=UIAlertController(title:SharedInbox.displayName(name),message:L10n.text("Import to {destination}?", ["destination": destination]),preferredStyle:.alert)
    prompt.addAction(UIAlertAction(title:L10n.text("Cancel"),style:.cancel))
    prompt.addAction(UIAlertAction(title:L10n.text("Import"),style:.default){[weak self] _ in self?.finish([name])})
    present(prompt,animated:true)
  }
  override func tableView(_ tableView:UITableView, commit style:UITableViewCell.EditingStyle, forRowAt indexPath:IndexPath) {
    guard style == .delete, let file=try? SharedInbox.file(names[indexPath.row]) else{return}
    do {try FileManager.default.removeItem(at:file)} catch{return}
    names.remove(at:indexPath.row)
    tableView.deleteRows(at:[indexPath],with:.automatic)
    if names.isEmpty {finish([])}
  }
  static func review(_ names:[String],_ destination:String) async throws -> [String] {
    let list=IncomingFiles(style:.insetGrouped)
    list.names=names
    list.destination=destination
    let nav=UINavigationController(rootViewController:list)
    nav.sheetPresentationController?.detents=[.medium(),.large()]
    nav.sheetPresentationController?.prefersGrabberVisible=true
    nav.presentationController?.delegate=list
    return try await withCheckedThrowingContinuation { continuation in
      list.completion={continuation.resume(returning:$0)}
      do {try TopViewController.present(nav)}catch{list.completion=nil;continuation.resume(throwing:error)}
    }
  }
}

extension HybridSuzakuNative {
  func reviewInbox(destination:String) throws -> any Promise<String> {
    .async {
      let names=try JSONDecoder().decode([String].self,from:Data(SharedInbox.names().utf8))
      guard !names.isEmpty else{return "[]"}
      let picked=try await IncomingFiles.review(names,destination)
      return String(decoding:try JSONEncoder().encode(picked),as:UTF8.self)
    }
  }
}
