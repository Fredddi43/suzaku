import UIKit
import UniformTypeIdentifiers

/// Shares copies only. No desktop URL or credentials enter this process.
final class ShareController: UIViewController {
  private let progress = UIProgressView(progressViewStyle: .default)
  private let previews = UIStackView()
  private let titleLabel = UILabel()
  private let status = UILabel()
  private let close = UIButton(type: .system)
  private var started = false
  private var pending: Progress?
  private var closed = false
  private var staging: URL?
  private var heartbeat: ShareStaging.Heartbeat?

  override func viewDidLoad() {
    super.viewDidLoad()
    view.tintColor = UIColor { traits in
      traits.userInterfaceStyle == .dark
        ? UIColor(red: 1, green: 128/255, blue: 102/255, alpha: 1)
        : UIColor(red: 182/255, green: 49/255, blue: 28/255, alpha: 1)
    }
    previews.spacing = 6
    previews.alignment = .center
    view.backgroundColor = .systemBackground
    preferredContentSize = CGSize(width: 400, height: 240)
    titleLabel.font = .preferredFont(forTextStyle: .title2)
    titleLabel.text = ShareText.text("Share with Suzaku")
    status.font = .preferredFont(forTextStyle: .body)
    for label in [titleLabel, status] {
      label.adjustsFontForContentSizeCategory = true
      label.numberOfLines = 0
    }
    close.configuration = .tinted()
    close.setTitle(ShareText.text("Cancel"), for: .normal)
    close.addTarget(self, action: #selector(finish), for: .touchUpInside)
    let stack = UIStackView(arrangedSubviews: [titleLabel, previews, status, progress, close])
    stack.axis = .vertical
    stack.spacing = 16
    stack.translatesAutoresizingMaskIntoConstraints = false
    view.addSubview(stack)
    NSLayoutConstraint.activate([
      stack.leadingAnchor.constraint(equalTo: view.layoutMarginsGuide.leadingAnchor),
      stack.trailingAnchor.constraint(equalTo: view.layoutMarginsGuide.trailingAnchor),
      stack.centerYAnchor.constraint(equalTo: view.safeAreaLayoutGuide.centerYAnchor),
      close.heightAnchor.constraint(greaterThanOrEqualToConstant: 44)
    ])
  }

  override func viewDidAppear(_ animated: Bool) {
    super.viewDidAppear(animated)
    guard !started else { return }
    started = true
    let providers = (extensionContext?.inputItems as? [NSExtensionItem] ?? []).flatMap { $0.attachments ?? [] }
    guard !providers.isEmpty, let root = FileManager.default.containerURL(
      forSecurityApplicationGroupIdentifier: "group.com.lipphardt.suzaku") else {
      complete(ShareText.text("Shared storage is unavailable. Open the file in Suzaku instead."))
      return
    }
    ShareStaging.sweep(in: root)
    let directory = root.appendingPathComponent(".share-" + UUID().uuidString, isDirectory: true)
    staging = directory
    do { try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true) }
    catch { complete(ShareText.text("Could not prepare shared storage.")); return }
    heartbeat = ShareStaging.Heartbeat(directory)
    copy(providers, at: 0, into: directory)
  }

  private func copy(_ providers: [NSItemProvider], at index: Int, into root: URL) {
    guard !closed else { return }
    guard index < providers.count else {
      let fm = FileManager.default
      var inbox = root.deletingLastPathComponent().appendingPathComponent("Incoming", isDirectory: true)
      do {
        try fm.createDirectory(at: inbox, withIntermediateDirectories: true)
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try inbox.setResourceValues(values)
        for file in try fm.contentsOfDirectory(at: root, includingPropertiesForKeys: nil, options: .skipsHiddenFiles) {
          try fm.moveItem(at: file, to: inbox.appendingPathComponent(file.lastPathComponent))
        }
      } catch { complete(ShareText.text("Some files could not be shared. Check the inbox in Suzaku.")); return }
      close.isHidden = true
      status.text = ShareText.text("Saved to Suzaku")
      DispatchQueue.main.asyncAfter(deadline: .now() + 0.7) { [weak self] in self?.finish() }
      return
    }
    let provider = providers[index]
    guard let type = provider.registeredTypeIdentifiers.first(where: {
      guard let type = UTType($0) else { return false }
      return type.conforms(to: .image) || type.conforms(to: .movie) || type.conforms(to: .pdf)
    }) else { complete(ShareText.text("Choose images, movies or PDFs.")); return }
    status.text = ShareText.text("Copying file {index} of {count}", ["index": String(index+1), "count": String(providers.count)])
    if index < 4 {
      provider.loadPreviewImage(options: [NSItemProviderPreferredImageSizeKey:NSValue(cgSize:CGSize(width:112,height:112))]) { [weak self] object,_ in
        guard let image = object as? UIImage else {return}
        DispatchQueue.main.async {
          guard let self, !self.closed else { return }
          let preview=UIImageView(image:image)
          preview.contentMode = .scaleAspectFill
          preview.clipsToBounds=true
          preview.layer.cornerRadius=9
          preview.widthAnchor.constraint(equalToConstant:56).isActive=true
          preview.heightAnchor.constraint(equalToConstant:56).isActive=true
          self.previews.addArrangedSubview(preview)
        }
      }
    }
    let suggested = provider.suggestedName
    pending = provider.loadFileRepresentation(forTypeIdentifier: type) { [weak self] file, _ in
      do {
        guard let file, try file.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey]).isRegularFile == true,
              try file.resourceValues(forKeys: [.isSymbolicLinkKey]).isSymbolicLink != true else { throw CocoaError(.fileReadUnknown) }
        let fm = FileManager.default
        let id = UUID().uuidString
        let temp = root.appendingPathComponent("."+id)
        defer { try? fm.removeItem(at: temp) }
        var name = ((suggested ?? file.lastPathComponent) as NSString).lastPathComponent
        if name.isEmpty || name.hasPrefix(".") { name = "Share" }
        if (name as NSString).pathExtension.isEmpty { name += "." + file.pathExtension }
        let destination = root.appendingPathComponent(id+"-"+String(name.suffix(90)))
        try fm.copyItem(at: file, to: temp)
        try fm.moveItem(at: temp, to: destination)
        DispatchQueue.main.async {
          self?.progress.progress = Float(index+1)/Float(providers.count)
          self?.copy(providers, at: index+1, into: root)
        }
      } catch {
        DispatchQueue.main.async { self?.complete(ShareText.text("Could not copy file {index}. Nothing was shared.", ["index": String(index+1)])) }
      }
    }
  }

  private func complete(_ text: String) {
    heartbeat = nil
    progress.isHidden = true
    status.text = text
    close.setTitle(ShareText.text("Done"), for: .normal)
  }

  @objc private func finish() {
    guard !closed else {return}
    closed = true
    pending?.cancel()
    if let staging { try? FileManager.default.removeItem(at: staging) }
    heartbeat = nil
    extensionContext?.completeRequest(returningItems: nil)
  }
}

/// The extension's few texts, in the language the app last used (`L10n.swift` in SuzakuNative leaves
/// it in the App Group container), else the system language. Keys are the English texts.
private enum ShareText {
  private static let language: String = {
    if let root = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: "group.com.lipphardt.suzaku"),
       let data = try? Data(contentsOf: root.appendingPathComponent("Language", isDirectory: false)) {
      let stored = String(decoding: data, as: UTF8.self)
      if stored == "en" || tables[stored] != nil { return stored }
    }
    let parts = (Locale.preferredLanguages.first ?? "en").lowercased().split(separator: "-").map(String.init)
    guard let language = parts.first else { return "en" }
    if language == "zh" {
      return parts.contains(where: { ["hant", "tw", "hk", "mo"].contains($0) }) ? "zh-Hant" : "zh-Hans"
    }
    return language == "pt" ? "pt-BR" : language
  }()

  static func text(_ english: String, _ values: [String: String] = [:]) -> String {
    var result = tables[language]?[english] ?? english
    for (name, value) in values { result = result.replacingOccurrences(of: "{" + name + "}", with: value) }
    return result
  }

  private static let tables: [String: [String: String]] = [
    "zh-Hans": [
      "Cancel": "取消",
      "Done": "完成",
      "Share with Suzaku": "共享至 Suzaku",
      "Shared storage is unavailable. Open the file in Suzaku instead.": "共享存储不可用，请改为在 Suzaku 中打开文件。",
      "Could not prepare shared storage.": "无法准备共享存储。",
      "Some files could not be shared. Check the inbox in Suzaku.": "部分文件无法共享，请查看 Suzaku 的收件箱。",
      "Saved to Suzaku": "已保存到 Suzaku",
      "Choose images, movies or PDFs.": "请选择图片、视频或 PDF。",
      "Copying file {index} of {count}": "正在复制第 {index} 个文件，共 {count} 个",
      "Could not copy file {index}. Nothing was shared.": "无法复制第 {index} 个文件，未共享任何内容。",
    ],
    "zh-Hant": [
      "Cancel": "取消",
      "Done": "完成",
      "Share with Suzaku": "分享至 Suzaku",
      "Shared storage is unavailable. Open the file in Suzaku instead.": "共享儲存空間無法使用，請改為在 Suzaku 中開啟檔案。",
      "Could not prepare shared storage.": "無法準備共享儲存空間。",
      "Some files could not be shared. Check the inbox in Suzaku.": "部分檔案無法分享，請查看 Suzaku 的收件匣。",
      "Saved to Suzaku": "已儲存至 Suzaku",
      "Choose images, movies or PDFs.": "請選擇圖片、影片或 PDF。",
      "Copying file {index} of {count}": "正在拷貝第 {index} 個檔案，共 {count} 個",
      "Could not copy file {index}. Nothing was shared.": "無法拷貝第 {index} 個檔案，未分享任何內容。",
    ],
    "ja": [
      "Cancel": "キャンセル",
      "Done": "完了",
      "Share with Suzaku": "Suzakuに共有",
      "Shared storage is unavailable. Open the file in Suzaku instead.": "共有ストレージを利用できません。代わりにSuzakuでファイルを開いてください。",
      "Could not prepare shared storage.": "共有ストレージを準備できませんでした。",
      "Some files could not be shared. Check the inbox in Suzaku.": "一部のファイルを共有できませんでした。Suzakuの受信ボックスを確認してください。",
      "Saved to Suzaku": "Suzakuに保存しました",
      "Choose images, movies or PDFs.": "画像、動画、PDFのいずれかを選択してください。",
      "Copying file {index} of {count}": "ファイルをコピー中: {index}/{count}",
      "Could not copy file {index}. Nothing was shared.": "{index}番目のファイルをコピーできませんでした。何も共有されていません。",
    ],
    "ko": [
      "Cancel": "취소",
      "Done": "완료",
      "Share with Suzaku": "Suzaku로 공유",
      "Shared storage is unavailable. Open the file in Suzaku instead.": "공유 저장소를 사용할 수 없습니다. 대신 Suzaku에서 파일을 여세요.",
      "Could not prepare shared storage.": "공유 저장소를 준비할 수 없습니다.",
      "Some files could not be shared. Check the inbox in Suzaku.": "일부 파일을 공유할 수 없습니다. Suzaku의 받은 항목을 확인하세요.",
      "Saved to Suzaku": "Suzaku에 저장됨",
      "Choose images, movies or PDFs.": "이미지, 동영상 또는 PDF를 선택하세요.",
      "Copying file {index} of {count}": "파일 복사 중: {index}/{count}",
      "Could not copy file {index}. Nothing was shared.": "{index}번째 파일을 복사할 수 없습니다. 공유된 항목이 없습니다.",
    ],
    "es": [
      "Cancel": "Cancelar",
      "Done": "Listo",
      "Share with Suzaku": "Compartir con Suzaku",
      "Shared storage is unavailable. Open the file in Suzaku instead.": "El almacenamiento compartido no está disponible. Abre el archivo en Suzaku.",
      "Could not prepare shared storage.": "No se pudo preparar el almacenamiento compartido.",
      "Some files could not be shared. Check the inbox in Suzaku.": "No se pudieron compartir algunos archivos. Revisa la bandeja de entrada de Suzaku.",
      "Saved to Suzaku": "Guardado en Suzaku",
      "Choose images, movies or PDFs.": "Elige imágenes, vídeos o archivos PDF.",
      "Copying file {index} of {count}": "Copiando archivo {index} de {count}",
      "Could not copy file {index}. Nothing was shared.": "No se pudo copiar el archivo {index}. No se compartió nada.",
    ],
    "de": [
      "Cancel": "Abbrechen",
      "Done": "Fertig",
      "Share with Suzaku": "Mit Suzaku teilen",
      "Shared storage is unavailable. Open the file in Suzaku instead.": "Der gemeinsame Speicher ist nicht verfügbar. Öffne die Datei stattdessen in Suzaku.",
      "Could not prepare shared storage.": "Der gemeinsame Speicher konnte nicht vorbereitet werden.",
      "Some files could not be shared. Check the inbox in Suzaku.": "Einige Dateien konnten nicht geteilt werden. Prüfe den Eingang in Suzaku.",
      "Saved to Suzaku": "In Suzaku gesichert",
      "Choose images, movies or PDFs.": "Wähle Bilder, Videos oder PDFs.",
      "Copying file {index} of {count}": "Datei {index} von {count} wird kopiert",
      "Could not copy file {index}. Nothing was shared.": "Datei {index} konnte nicht kopiert werden. Es wurde nichts geteilt.",
    ],
    "fr": [
      "Cancel": "Annuler",
      "Done": "Terminé",
      "Share with Suzaku": "Partager avec Suzaku",
      "Shared storage is unavailable. Open the file in Suzaku instead.": "Le stockage partagé n'est pas disponible. Ouvrez plutôt le fichier dans Suzaku.",
      "Could not prepare shared storage.": "Impossible de préparer le stockage partagé.",
      "Some files could not be shared. Check the inbox in Suzaku.": "Certains fichiers n'ont pas pu être partagés. Consultez la boîte de réception dans Suzaku.",
      "Saved to Suzaku": "Enregistré dans Suzaku",
      "Choose images, movies or PDFs.": "Choisissez des images, des vidéos ou des PDF.",
      "Copying file {index} of {count}": "Copie du fichier {index} sur {count}",
      "Could not copy file {index}. Nothing was shared.": "Impossible de copier le fichier {index}. Rien n'a été partagé.",
    ],
    "pt-BR": [
      "Cancel": "Cancelar",
      "Done": "Concluído",
      "Share with Suzaku": "Compartilhar com o Suzaku",
      "Shared storage is unavailable. Open the file in Suzaku instead.": "O armazenamento compartilhado não está disponível. Abra o arquivo no Suzaku.",
      "Could not prepare shared storage.": "Não foi possível preparar o armazenamento compartilhado.",
      "Some files could not be shared. Check the inbox in Suzaku.": "Não foi possível compartilhar alguns arquivos. Confira a caixa de entrada no Suzaku.",
      "Saved to Suzaku": "Salvo no Suzaku",
      "Choose images, movies or PDFs.": "Escolha imagens, vídeos ou PDFs.",
      "Copying file {index} of {count}": "Copiando arquivo {index} de {count}",
      "Could not copy file {index}. Nothing was shared.": "Não foi possível copiar o arquivo {index}. Nada foi compartilhado.",
    ],
    "ru": [
      "Cancel": "Отмена",
      "Done": "Готово",
      "Share with Suzaku": "Отправить в Suzaku",
      "Shared storage is unavailable. Open the file in Suzaku instead.": "Общее хранилище недоступно. Откройте файл в Suzaku.",
      "Could not prepare shared storage.": "Не удалось подготовить общее хранилище.",
      "Some files could not be shared. Check the inbox in Suzaku.": "Не удалось отправить некоторые файлы. Проверьте раздел «Входящие» в Suzaku.",
      "Saved to Suzaku": "Сохранено в Suzaku",
      "Choose images, movies or PDFs.": "Выберите изображения, видео или PDF.",
      "Copying file {index} of {count}": "Копирование файла {index} из {count}",
      "Could not copy file {index}. Nothing was shared.": "Не удалось скопировать файл {index}. Ничего не отправлено.",
    ],
    "it": [
      "Cancel": "Annulla",
      "Done": "Fine",
      "Share with Suzaku": "Condividi con Suzaku",
      "Shared storage is unavailable. Open the file in Suzaku instead.": "L'archivio condiviso non è disponibile. Apri invece il file in Suzaku.",
      "Could not prepare shared storage.": "Impossibile preparare l'archivio condiviso.",
      "Some files could not be shared. Check the inbox in Suzaku.": "Impossibile condividere alcuni file. Controlla i file in arrivo in Suzaku.",
      "Saved to Suzaku": "Salvato in Suzaku",
      "Choose images, movies or PDFs.": "Scegli immagini, video o PDF.",
      "Copying file {index} of {count}": "Copia del file {index} di {count}",
      "Could not copy file {index}. Nothing was shared.": "Impossibile copiare il file {index}. Nulla è stato condiviso.",
    ],
  ]
}
