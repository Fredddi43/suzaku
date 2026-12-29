// Lightweight zero-dependency i18n helper for the popup and in-page overlays.

export const SUPPORTED_I18N_LANGS = Object.freeze(["en", "ja", "zh", "de"]);

const DEFAULT_LOCAL_URL = "http://127.0.0.1:47120";

const STRINGS = {
  en: {
    "common.back": "Back",
    "common.retry": "Retry",
    "common.refresh": "Refresh",
    "common.show": "Show",
    "common.hide": "Hide",
    "status.checking": "Connecting…",
    "status.pillTitle": "Click to refresh or configure connection",
    "status.defaultLibraryName": "Library",
    "status.offline": "Offline",
    "status.localOfflineLabel": "Local offline",
    "status.connectionError": "Connection error",
    "status.localOffline": "Start Suzaku Desktop to connect",
    "status.remoteOffline": "Remote server unreachable",
    "status.remoteAccessCodeRequired": "Access code required",
    "status.remoteAccessCodeInvalid": "Check the access code in Desktop Sync.",
    "status.permissionNeeded": "Host permission needed",
    "status.permissionNeededForOrigin": "Host permission required for {origin}.",
    "status.readOnly": "Suzaku library is in read-only mode.",
    "status.forbidden": "Action was rejected by Suzaku.",
    "status.localAuthRejected": "Local Suzaku Desktop rejected this request. Reload Suzaku Clipper or restart Suzaku Desktop.",
    "status.payloadTooLarge": "Media file exceeds the server size limit.",
    "status.unsupportedMedia": "This media format is not supported by Suzaku.",
    "action.menuLabel": "Capture actions",
    "action.saveUrl": "Save URL",
    "action.batchSave": "Batch Save",
    "action.captureArea": "Capture Area",
    "action.captureVisible": "Capture Visible",
    "action.capturePage": "Capture Page",
    "action.dragFeature": "Drag Feature",
    "action.preferences": "Preferences",
    "drag.popup": "Popup",
    "drag.bottom": "Bottom",
    "drag.disabled": "Disabled",
    "feedback.noActiveTab": "No active tab found.",
    "feedback.bookmarkDuplicate": "Bookmark is already in your Suzaku library.",
    "feedback.bookmarkSaved": "Saved \"{title}\".",
    "feedback.bookmarkSaveFailed": "Failed to save bookmark.",
    "feedback.screenshotHttpOnly": "Screenshots work on http:// and https:// pages.",
    "feedback.captureStartFailed": "Could not start capture on this page.",
    "prefs.title": "Preferences",
    "prefs.interface": "Interface Settings",
    "prefs.theme": "Theme",
    "prefs.theme.light": "Light",
    "prefs.theme.dark": "Dark",
    "prefs.theme.system": "System",
    "prefs.language": "Language",
    "prefs.language.auto": "Browser Language",
    "prefs.collect": "Collect Settings",
    "prefs.dragMode": "Drag Mode",
    "prefs.altRightClickSave": "Alt+Right-Click quick save",
    "prefs.altRightClickSaveDesc":
      "Hold Alt (Option on macOS) and right-click any image or video to save it in one step.",
    "prefs.askWhereToSave": "Ask where to save when saving images",
    "prefs.askWhereToSaveDesc": "Categorize, tag, and rate images immediately upon saving.",
    "prefs.downloadViaBrowser": "Download through the browser",
    "prefs.downloadViaBrowserDesc":
      "Once enabled, all downloads will go through the browser, allowing you to download images that require login access.",
    "prefs.screenshot": "Screenshot Settings",
    "prefs.screenshotFormat": "Screenshot Format",
    "prefs.retina": "Apply Retina Display resolution (2x) when available",
    "prefs.scrollDelay": "Scroll delay",
    "prefs.connection": "Connection Settings",
    "prefs.modeLocal": "Local (Auto-detect)",
    "prefs.modeRemote": "Remote / LAN",
    "prefs.localDetecting": "Auto-detecting http://127.0.0.1:47120…",
    "prefs.localProbing": "Probing {url}…",
    "prefs.localConnected": "Connected to {library} ({url})",
    "prefs.localHint":
      "Works automatically with Suzaku Desktop on this computer — no access code required.",
    "prefs.serverUrl": "Server URL",
    "prefs.accessCode": "Access code",
    "prefs.accessCodePlaceholder": "Paste access code from Desktop Sync",
    "prefs.accessCodeRequired": "Access code is required for remote servers.",
    "prefs.permissionDenied": "Host permission for {origin} was denied. Grant it to connect.",
    "prefs.remoteConnected": "Connected to remote Suzaku server.",
    "prefs.serverUrlRequired": "Server URL is required.",
    "prefs.serverUrlInvalid": "Enter a valid http:// or https:// server URL.",
    "prefs.serverUrlNoCredentials": "Server URL must not include embedded credentials.",
    "prefs.serverUrlRootOnly":
      "Server URL must point to the server root (no path, query, or fragment).",
    "prefs.saveAndTest": "Save & Test",
    "prefs.reconnect": "Reconnect",
    "prefs.defaultFolder": "Default Folder",
    "prefs.defaultTags": "Default Tags",
    "prefs.defaultTagsPlaceholder": "reference, web, inspiration",
    "prefs.shortcuts": "Shortcuts Settings",
    "prefs.browserShortcuts": "Browser Shortcuts…",
    "prefs.resetShortcuts": "Reset Defaults",
    "prefs.shortcutsBrowserHint":
      "Screenshot shortcuts (Area, Visible, Page) are configured via Browser Shortcuts so MV3 activeTab capture permissions are granted automatically.",
    "prefs.shortcutsFirefoxHint":
      "Click any shortcut above and press your preferred key combination. Screenshot shortcuts are saved directly to Firefox extension commands.",
    "prefs.shortcutsSafariGuide":
      "In Safari, configure extension shortcuts in Safari Settings → Extensions → Suzaku Clipper (or System Settings → Keyboard → Keyboard Shortcuts).",
    "prefs.shortcutsOpenFailed":
      "Could not open the browser shortcuts page automatically. Open your browser's extension shortcuts settings manually.",
    "prefs.shortcutUpdateFailed":
      "Could not update shortcut. Use a valid modifier combination (e.g. Alt+Shift+2 or Ctrl+Shift+2).",
    "prefs.shortcutResetFailed": "Could not reset browser shortcuts to defaults.",
    "prefs.shortcutPressKeys": "Press keys…",
    "prefs.shortcutNotSet": "Not set",
    "prefs.shortcutEditInlineTitle": "Click to change shortcut (Esc to cancel)",
    "prefs.shortcutOpenBrowserTitle":
      "Managed in Browser Shortcuts so screenshot permissions work cleanly — click to customize",
    "prefs.shortcutSafariTitle": "Configure in Safari Settings → Extensions → Suzaku Clipper",
    "prefs.support": "Support & Others",
    "prefs.debugReport": "Download Debug Report",
    "prefs.debugReportFailed": "Could not generate debug report.",
    "shortcut.saveBookmark": "Save Bookmark",
    "shortcut.batchSave": "Batch Save",
    "shortcut.captureArea": "Capture Area",
    "shortcut.captureVisible": "Capture Visible",
    "shortcut.capturePage": "Capture Page",
    "modal.close": "Close",
    "modal.stars": "{count} of 5 stars",
    "batch.filterGroupLabel": "Filter media type",
    "overlay.filterFolders": "Filter folders",
    "capture.confirm": "Capture",
    "capture.fullViewport": "Full viewport",
    "capture.twoClickMode": "Two-click mode",
    "capture.instructions":
      "Drag or enable two-click mode. Arrows move, Shift+Arrows resize, Esc cancels.",
    "capture.selection": "Selection {w} by {h} pixels at {x}, {y}",
    "capture.first": "Click the first corner.",
    "capture.opposite": "Click the opposite corner.",
    "capture.disabled": "Two-click mode disabled.",
    "overlay.dropHere": "Drag and drop files here",
    "overlay.quickFolders": "Quick drop folders",
    "overlay.createOrSelect": "+ Create or select folder",
    "overlay.createFolderPlaceholder": "New folder name…",
    "overlay.createBtn": "Create",
    "overlay.saved": "Saved to Suzaku",
    "overlay.duplicate": "Already in Suzaku library",
    "modal.title": "Save to Suzaku",
    "modal.name": "Name",
    "modal.folder": "Folder",
    "modal.tags": "Tags",
    "modal.rating": "Rating",
    "modal.note": "Note",
    "modal.cancel": "Cancel",
    "modal.save": "Save",
    "batch.rescan": "Rescan",
    "batch.filterAll": "All",
    "batch.filterImages": "Images",
    "batch.filterVideos": "Videos",
    "batch.kindImage": "Image",
    "batch.kindVideo": "Video",
    "batch.sizeFilterLabel": "Minimum dimension",
    "batch.sizeAny": "Any size",
    "batch.selectAll": "All",
    "batch.selectNone": "None",
    "batch.folderLabel": "Destination Folder",
    "batch.folderRoot": "(Library Root / Unfiled)",
    "batch.newFolder": "+ New",
    "batch.newFolderTitle": "Create folder",
    "batch.newFolderInputLabel": "New folder name",
    "batch.tagsLabel": "Tags (comma-separated)",
    "batch.tagsPlaceholder": "Tags (comma-separated)",
    "batch.summary": "{selected} of {total} selected",
    "batch.summaryFiltered": "{selected} of {visible} shown selected ({total} total)",
    "batch.saveSelected": "Save Selected ({count})",
    "batch.saving": "Saving…",
    "batch.savingCount": "Saving {count}…",
    "batch.emptyPage": "No capturable images or videos found on this page.",
    "batch.emptyFiltered": "No media matches the current filters.",
    "batch.skippedBlobVideos": "Skipped {count} streaming blob: video source(s).",
    "batch.resultSaved": "Saved",
    "batch.resultDuplicate": "Duplicate",
    "batch.resultError": "Error",
    "batch.statusSaved": "Saved {succeeded}/{total}.",
    "batch.statusSavedWithFailures": "Saved {succeeded}/{total} ({failed} failed).",
    "batch.errNoActiveTab": "No active tab available to scan.",
    "batch.errHttpOnly": "Batch Save works on http:// and https:// pages.",
    "batch.errScanFailed": "Failed to scan page media.",
    "batch.errSaveFailed": "Batch save failed.",
    "batch.folderCreated": "Created folder \"{name}\".",
    "batch.errCreateFolder": "Failed to create folder.",
    "batch.errFolderNameRequired": "Enter a folder name.",
    "batch.videoLabel": "VIDEO",
  },
  ja: {
    "common.back": "戻る",
    "common.retry": "再試行",
    "common.refresh": "更新",
    "common.show": "表示",
    "common.hide": "隠す",
    "status.checking": "接続確認中…",
    "status.pillTitle": "クリックして接続を更新または設定",
    "status.defaultLibraryName": "ライブラリ",
    "status.offline": "オフライン",
    "status.localOfflineLabel": "未接続",
    "status.connectionError": "接続エラー",
    "status.localOffline": "Suzaku Desktopを起動して接続",
    "status.remoteOffline": "リモートサーバーに接続できません",
    "status.remoteAccessCodeRequired": "アクセスコードが必要です",
    "status.remoteAccessCodeInvalid": "「デスクトップ同期」でアクセスコードを確認してください。",
    "status.permissionNeeded": "ホスト権限が必要です",
    "status.permissionNeededForOrigin": "{origin} へのホスト権限が必要です。",
    "status.readOnly": "Suzaku ライブラリは読み取り専用モードです。",
    "status.forbidden": "Suzaku により操作が拒否されました。",
    "status.localAuthRejected": "ローカルの Suzaku Desktop によりリクエストが拒否されました。Suzaku Clipper を再読み込みするか Suzaku Desktop を再起動してください。",
    "status.payloadTooLarge": "メディアファイルがサーバーのサイズ上限を超えています。",
    "status.unsupportedMedia": "このメディア形式は Suzaku でサポートされていません。",
    "action.menuLabel": "キャプチャ操作",
    "action.saveUrl": "URLを保存",
    "action.batchSave": "一括保存",
    "action.captureArea": "選択範囲をキャプチャ",
    "action.captureVisible": "表示領域をキャプチャ",
    "action.capturePage": "ページ全体をキャプチャ",
    "action.dragFeature": "ドラッグ保存",
    "action.preferences": "環境設定",
    "drag.popup": "ポップアップ",
    "drag.bottom": "下部ドック",
    "drag.disabled": "オフ",
    "feedback.noActiveTab": "アクティブなタブが見つかりません。",
    "feedback.bookmarkDuplicate": "ブックマークはすでに Suzaku ライブラリに存在します。",
    "feedback.bookmarkSaved": "「{title}」を保存しました。",
    "feedback.bookmarkSaveFailed": "ブックマークの保存に失敗しました。",
    "feedback.screenshotHttpOnly": "スクリーンショットは http:// および https:// ページでのみ利用できます。",
    "feedback.captureStartFailed": "このページでキャプチャを開始できませんでした。",
    "prefs.title": "環境設定",
    "prefs.interface": "インターフェース設定",
    "prefs.theme": "テーマ",
    "prefs.theme.light": "ライト",
    "prefs.theme.dark": "ダーク",
    "prefs.theme.system": "システム",
    "prefs.language": "言語",
    "prefs.language.auto": "ブラウザの言語",
    "prefs.collect": "収集設定",
    "prefs.dragMode": "ドラッグモード",
    "prefs.altRightClickSave": "Alt+右クリックでクイック保存",
    "prefs.altRightClickSaveDesc":
      "Alt（macOSではOption）を押しながら画像や動画を右クリックしてワンステップで保存します。",
    "prefs.askWhereToSave": "画像保存時に保存先を確認する",
    "prefs.askWhereToSaveDesc": "保存時にフォルダ分類・タグ・評価をその場で設定します。",
    "prefs.downloadViaBrowser": "ブラウザ経由でダウンロード",
    "prefs.downloadViaBrowserDesc":
      "有効にするとブラウザ経由で画像を取得し、ログインが必要なサイトの画像も保存できます。",
    "prefs.screenshot": "スクリーンショット設定",
    "prefs.screenshotFormat": "保存形式",
    "prefs.retina": "Retina解像度 (2x) を適用",
    "prefs.scrollDelay": "スクロール待機時間",
    "prefs.connection": "接続設定",
    "prefs.modeLocal": "ローカル (自動検出)",
    "prefs.modeRemote": "リモート / LAN",
    "prefs.localDetecting": "http://127.0.0.1:47120 を自動検出中…",
    "prefs.localProbing": "{url} を確認中…",
    "prefs.localConnected": "{library}（{url}）に接続済み",
    "prefs.localHint":
      "このコンピュータ上の Suzaku Desktop と自動的に連携します（アクセスコード不要）。",
    "prefs.serverUrl": "サーバーURL",
    "prefs.accessCode": "アクセスコード",
    "prefs.accessCodePlaceholder": "デスクトップ同期のアクセスコードを貼り付け",
    "prefs.accessCodeRequired": "リモートサーバーにはアクセスコードが必要です。",
    "prefs.permissionDenied": "{origin} へのホスト権限が拒否されました。接続するには許可してください。",
    "prefs.remoteConnected": "リモート Suzaku サーバーに接続しました。",
    "prefs.serverUrlRequired": "サーバーURLを入力してください。",
    "prefs.serverUrlInvalid": "有効な http:// または https:// のサーバーURLを入力してください。",
    "prefs.serverUrlNoCredentials": "サーバーURLに認証情報を含めることはできません。",
    "prefs.serverUrlRootOnly":
      "サーバーURLはルートアドレスのみを指定してください（パス・クエリ・フラグメント不可）。",
    "prefs.saveAndTest": "保存して接続テスト",
    "prefs.reconnect": "再接続",
    "prefs.defaultFolder": "デフォルトフォルダ",
    "prefs.defaultTags": "デフォルトタグ",
    "prefs.defaultTagsPlaceholder": "資料, Web, インスピレーション",
    "prefs.shortcuts": "ショートカット設定",
    "prefs.browserShortcuts": "ブラウザのショートカット…",
    "prefs.resetShortcuts": "デフォルトに戻す",
    "prefs.shortcutsBrowserHint":
      "スクリーンショットのショートカット（範囲・表示領域・ページ全体）は、MV3 の activeTab 権限を自動で取得するためブラウザのショートカット設定で管理されます。",
    "prefs.shortcutsFirefoxHint":
      "上のショートカットをクリックして希望のキーを押してください。スクリーンショットのショートカットは Firefox の拡張機能コマンドに直接保存されます。",
    "prefs.shortcutsSafariGuide":
      "Safari では「Safari 設定 → 機能拡張 → Suzaku Clipper」（または「システム設定 → キーボード → キーボードショートカット」）から拡張機能のショートカットを設定してください。",
    "prefs.shortcutsOpenFailed":
      "ブラウザのショートカット設定ページを開けませんでした。ブラウザの拡張機能ショートカット設定を手動で開いてください。",
    "prefs.shortcutUpdateFailed":
      "ショートカットを更新できませんでした。有効な修飾キーの組み合わせ（例: Alt+Shift+2 や Ctrl+Shift+2）を使用してください。",
    "prefs.shortcutResetFailed": "ブラウザのショートカットをデフォルトに戻せませんでした。",
    "prefs.shortcutPressKeys": "キーを入力…",
    "prefs.shortcutNotSet": "未設定",
    "prefs.shortcutEditInlineTitle": "クリックしてショートカットを変更（Escでキャンセル）",
    "prefs.shortcutOpenBrowserTitle":
      "スクリーンショット権限のためブラウザのショートカットで管理されています — クリックして設定",
    "prefs.shortcutSafariTitle": "Safari 設定 → 機能拡張 → Suzaku Clipper で設定してください",
    "prefs.support": "サポートとその他",
    "prefs.debugReport": "デバッグレポートをダウンロード",
    "prefs.debugReportFailed": "デバッグレポートを生成できませんでした。",
    "shortcut.saveBookmark": "ブックマークを保存",
    "shortcut.batchSave": "一括保存",
    "shortcut.captureArea": "選択範囲をキャプチャ",
    "shortcut.captureVisible": "表示領域をキャプチャ",
    "shortcut.capturePage": "ページ全体をキャプチャ",
    "modal.close": "閉じる",
    "modal.stars": "5つ星のうち{count}つ",
    "batch.filterGroupLabel": "メディアの種類で絞り込み",
    "overlay.filterFolders": "フォルダの絞り込み",
    "capture.confirm": "キャプチャ",
    "capture.fullViewport": "表示範囲全体",
    "capture.twoClickMode": "2クリックモード",
    "capture.instructions":
      "ドラッグまたは2クリックモードで選択。矢印で移動、Shift＋矢印でサイズ変更、Escでキャンセル。",
    "capture.selection": "選択範囲 {w} × {h} ピクセル、位置 {x}、{y}",
    "capture.first": "最初の角をクリックしてください。",
    "capture.opposite": "反対側の角をクリックしてください。",
    "capture.disabled": "2クリックモードを無効にしました。",
    "overlay.dropHere": "ここにドラッグ＆ドロップ",
    "overlay.quickFolders": "クイックドロップフォルダ",
    "overlay.createOrSelect": "+ フォルダを作成または選択",
    "overlay.createFolderPlaceholder": "新しいフォルダ名…",
    "overlay.createBtn": "作成",
    "overlay.saved": "Suzakuに保存しました",
    "overlay.duplicate": "すでにライブラリに存在します",
    "modal.title": "Suzakuに保存",
    "modal.name": "名前",
    "modal.folder": "フォルダ",
    "modal.tags": "タグ",
    "modal.rating": "評価",
    "modal.note": "メモ",
    "modal.cancel": "キャンセル",
    "modal.save": "保存",
    "batch.rescan": "再スキャン",
    "batch.filterAll": "すべて",
    "batch.filterImages": "画像",
    "batch.filterVideos": "動画",
    "batch.kindImage": "画像",
    "batch.kindVideo": "動画",
    "batch.sizeFilterLabel": "最小サイズ",
    "batch.sizeAny": "すべてのサイズ",
    "batch.selectAll": "すべて選択",
    "batch.selectNone": "選択解除",
    "batch.folderLabel": "保存先フォルダ",
    "batch.folderRoot": "(ライブラリルート / 未分類)",
    "batch.newFolder": "+ 新規",
    "batch.newFolderTitle": "フォルダを作成",
    "batch.newFolderInputLabel": "新しいフォルダ名",
    "batch.tagsLabel": "タグ（カンマ区切り）",
    "batch.tagsPlaceholder": "タグ（カンマ区切り）",
    "batch.summary": "{total}件中 {selected}件を選択",
    "batch.summaryFiltered": "表示中の{visible}件中 {selected}件を選択（全{total}件）",
    "batch.saveSelected": "選択項目を保存 ({count})",
    "batch.saving": "保存中…",
    "batch.savingCount": "{count}件を保存中…",
    "batch.emptyPage": "このページに保存可能な画像や動画が見つかりませんでした。",
    "batch.emptyFiltered": "現在のフィルタに一致するメディアがありません。",
    "batch.skippedBlobVideos": "{count}件のストリーミング（blob:）動画ソースをスキップしました。",
    "batch.resultSaved": "保存済み",
    "batch.resultDuplicate": "重複",
    "batch.resultError": "エラー",
    "batch.statusSaved": "{succeeded}/{total}件を保存しました。",
    "batch.statusSavedWithFailures": "{succeeded}/{total}件を保存しました（{failed}件失敗）。",
    "batch.errNoActiveTab": "スキャン可能なアクティブタブがありません。",
    "batch.errHttpOnly": "一括保存は http:// および https:// ページでのみ利用できます。",
    "batch.errScanFailed": "ページ内メディアのスキャンに失敗しました。",
    "batch.errSaveFailed": "一括保存に失敗しました。",
    "batch.folderCreated": "フォルダ「{name}」を作成しました。",
    "batch.errCreateFolder": "フォルダの作成に失敗しました。",
    "batch.errFolderNameRequired": "フォルダ名を入力してください。",
    "batch.videoLabel": "動画",
  },
  zh: {
    "common.back": "返回",
    "common.retry": "重试",
    "common.refresh": "刷新",
    "common.show": "显示",
    "common.hide": "隐藏",
    "status.checking": "正在连接…",
    "status.pillTitle": "点击刷新或配置连接",
    "status.defaultLibraryName": "资源库",
    "status.offline": "离线",
    "status.localOfflineLabel": "本地离线",
    "status.connectionError": "连接错误",
    "status.localOffline": "请启动 Suzaku Desktop 以连接",
    "status.remoteOffline": "无法连接到远程服务器",
    "status.remoteAccessCodeRequired": "需要填写访问码",
    "status.remoteAccessCodeInvalid": "请在“桌面同步”中检查访问码。",
    "status.permissionNeeded": "需要授予站点权限",
    "status.permissionNeededForOrigin": "需要授予 {origin} 的站点权限。",
    "status.readOnly": "Suzaku 资源库处于只读模式。",
    "status.forbidden": "Suzaku 拒绝了此操作。",
    "status.localAuthRejected": "本地 Suzaku Desktop 拒绝了此请求。请重新加载 Suzaku Clipper 或重启 Suzaku Desktop。",
    "status.payloadTooLarge": "媒体文件超出服务器大小限制。",
    "status.unsupportedMedia": "Suzaku 不支持此媒体格式。",
    "action.menuLabel": "采集操作",
    "action.saveUrl": "保存网址",
    "action.batchSave": "批量收藏",
    "action.captureArea": "区域截图",
    "action.captureVisible": "可视区域截图",
    "action.capturePage": "整页截图",
    "action.dragFeature": "拖拽收藏",
    "action.preferences": "偏好设置",
    "drag.popup": "弹窗",
    "drag.bottom": "底部栏",
    "drag.disabled": "禁用",
    "feedback.noActiveTab": "未找到活动标签页。",
    "feedback.bookmarkDuplicate": "此书签已存在于您的 Suzaku 资源库中。",
    "feedback.bookmarkSaved": "已保存“{title}”。",
    "feedback.bookmarkSaveFailed": "保存书签失败。",
    "feedback.screenshotHttpOnly": "截图仅适用于 http:// 和 https:// 页面。",
    "feedback.captureStartFailed": "无法在此页面启动截图。",
    "prefs.title": "偏好设置",
    "prefs.interface": "界面设置",
    "prefs.theme": "外观主题",
    "prefs.theme.light": "浅色",
    "prefs.theme.dark": "深色",
    "prefs.theme.system": "跟随系统",
    "prefs.language": "语言",
    "prefs.language.auto": "浏览器语言",
    "prefs.collect": "收藏设置",
    "prefs.dragMode": "拖拽模式",
    "prefs.altRightClickSave": "Alt+右键快速收藏",
    "prefs.altRightClickSaveDesc": "按住 Alt（macOS 为 Option）并右键点击图片或视频即可一步保存。",
    "prefs.askWhereToSave": "收藏图片时询问保存位置",
    "prefs.askWhereToSaveDesc": "保存时立即选择文件夹、标签与评分。",
    "prefs.downloadViaBrowser": "通过浏览器下载",
    "prefs.downloadViaBrowserDesc": "启用后通过浏览器直接获取图片字节，支持需要登录的网站图片。",
    "prefs.screenshot": "截图设置",
    "prefs.screenshotFormat": "截图格式",
    "prefs.retina": "可用时使用 Retina 分辨率 (2x)",
    "prefs.scrollDelay": "滚动延迟",
    "prefs.connection": "连接设置",
    "prefs.modeLocal": "本地（自动检测）",
    "prefs.modeRemote": "远程 / 局域网",
    "prefs.localDetecting": "正在自动检测 http://127.0.0.1:47120…",
    "prefs.localProbing": "正在检测 {url}…",
    "prefs.localConnected": "已连接到 {library}（{url}）",
    "prefs.localHint": "自动连接本机上的 Suzaku Desktop，无需填写访问码。",
    "prefs.serverUrl": "服务器地址",
    "prefs.accessCode": "访问码",
    "prefs.accessCodePlaceholder": "粘贴桌面同步中的访问码",
    "prefs.accessCodeRequired": "远程服务器需要填写访问码。",
    "prefs.permissionDenied": "{origin} 的站点权限已被拒绝，请授予权限以连接。",
    "prefs.remoteConnected": "已连接到远程 Suzaku 服务器。",
    "prefs.serverUrlRequired": "请填写服务器地址。",
    "prefs.serverUrlInvalid": "请输入有效的 http:// 或 https:// 服务器地址。",
    "prefs.serverUrlNoCredentials": "服务器地址不能包含内嵌凭据。",
    "prefs.serverUrlRootOnly": "服务器地址必须指向根路径（不能包含路径、查询参数或锚点）。",
    "prefs.saveAndTest": "保存并测试",
    "prefs.reconnect": "重新连接",
    "prefs.defaultFolder": "默认文件夹",
    "prefs.defaultTags": "默认标签",
    "prefs.defaultTagsPlaceholder": "参考, 网页, 灵感",
    "prefs.shortcuts": "快捷键设置",
    "prefs.browserShortcuts": "浏览器快捷键…",
    "prefs.resetShortcuts": "恢复默认",
    "prefs.shortcutsBrowserHint":
      "截图快捷键（区域、可视区域、整页）通过浏览器快捷键进行配置，以便 MV3 自动授予 activeTab 截图权限。",
    "prefs.shortcutsFirefoxHint":
      "点击上方任意快捷键并按下新的组合键即可修改。截图快捷键将直接保存到 Firefox 扩展命令中。",
    "prefs.shortcutsSafariGuide":
      "在 Safari 中，请前往「Safari 浏览器设置 → 扩展 → Suzaku Clipper」（或「系统设置 → 键盘 → 键盘快捷键」）配置扩展快捷键。",
    "prefs.shortcutsOpenFailed":
      "无法自动打开浏览器快捷键页面，请手动打开浏览器的扩展快捷键设置。",
    "prefs.shortcutUpdateFailed":
      "无法更新快捷键，请使用有效的修饰键组合（例如 Alt+Shift+2 或 Ctrl+Shift+2）。",
    "prefs.shortcutResetFailed": "无法将浏览器快捷键恢复为默认值。",
    "prefs.shortcutPressKeys": "请按键…",
    "prefs.shortcutNotSet": "未设置",
    "prefs.shortcutEditInlineTitle": "点击修改快捷键（按 Esc 取消）",
    "prefs.shortcutOpenBrowserTitle":
      "由浏览器快捷键管理以确保截图权限正常 — 点击自定义",
    "prefs.shortcutSafariTitle": "请在 Safari 设置 → 扩展 → Suzaku Clipper 中配置",
    "prefs.support": "支持与其他",
    "prefs.debugReport": "下载调试报告",
    "prefs.debugReportFailed": "无法生成调试报告。",
    "shortcut.saveBookmark": "保存书签",
    "shortcut.batchSave": "批量收藏",
    "shortcut.captureArea": "区域截图",
    "shortcut.captureVisible": "可视区域截图",
    "shortcut.capturePage": "整页截图",
    "modal.close": "关闭",
    "modal.stars": "5 星中的 {count} 星",
    "batch.filterGroupLabel": "按媒体类型筛选",
    "overlay.filterFolders": "筛选文件夹",
    "capture.confirm": "截图",
    "capture.fullViewport": "整个可见区域",
    "capture.twoClickMode": "两次点击模式",
    "capture.instructions": "拖动或启用两次点击模式。方向键移动，Shift+方向键调整大小，Esc 取消。",
    "capture.selection": "选区 {w} × {h} 像素，位置 {x}，{y}",
    "capture.first": "点击第一个角。",
    "capture.opposite": "点击对角。",
    "capture.disabled": "已关闭两次点击模式。",
    "overlay.dropHere": "将文件拖拽到此处",
    "overlay.quickFolders": "快速投递文件夹",
    "overlay.createOrSelect": "+ 创建或选择文件夹",
    "overlay.createFolderPlaceholder": "新文件夹名称…",
    "overlay.createBtn": "创建",
    "overlay.saved": "已保存到 Suzaku",
    "overlay.duplicate": "素材已存在于资源库",
    "modal.title": "保存到 Suzaku",
    "modal.name": "名称",
    "modal.folder": "文件夹",
    "modal.tags": "标签",
    "modal.rating": "评分",
    "modal.note": "备注",
    "modal.cancel": "取消",
    "modal.save": "保存",
    "batch.rescan": "重新扫描",
    "batch.filterAll": "全部",
    "batch.filterImages": "图片",
    "batch.filterVideos": "视频",
    "batch.kindImage": "图片",
    "batch.kindVideo": "视频",
    "batch.sizeFilterLabel": "最小尺寸",
    "batch.sizeAny": "不限尺寸",
    "batch.selectAll": "全选",
    "batch.selectNone": "取消全选",
    "batch.folderLabel": "目标文件夹",
    "batch.folderRoot": "（资源库根目录 / 未分类）",
    "batch.newFolder": "+ 新建",
    "batch.newFolderTitle": "新建文件夹",
    "batch.newFolderInputLabel": "新文件夹名称",
    "batch.tagsLabel": "标签（逗号分隔）",
    "batch.tagsPlaceholder": "标签（逗号分隔）",
    "batch.summary": "已选 {selected} / {total} 项",
    "batch.summaryFiltered": "当前显示 {visible} 项中已选 {selected} 项（共 {total} 项）",
    "batch.saveSelected": "保存已选 ({count})",
    "batch.saving": "正在保存…",
    "batch.savingCount": "正在保存 {count} 项…",
    "batch.emptyPage": "当前页面未找到可收藏的图片或视频。",
    "batch.emptyFiltered": "没有符合当前筛选条件的媒体。",
    "batch.skippedBlobVideos": "已跳过 {count} 个流式 blob: 视频源。",
    "batch.resultSaved": "已保存",
    "batch.resultDuplicate": "重复",
    "batch.resultError": "错误",
    "batch.statusSaved": "已保存 {succeeded}/{total} 项。",
    "batch.statusSavedWithFailures": "已保存 {succeeded}/{total} 项（{failed} 项失败）。",
    "batch.errNoActiveTab": "没有可供扫描的活动标签页。",
    "batch.errHttpOnly": "批量收藏仅适用于 http:// 和 https:// 页面。",
    "batch.errScanFailed": "扫描页面媒体失败。",
    "batch.errSaveFailed": "批量保存失败。",
    "batch.folderCreated": "已创建文件夹“{name}”。",
    "batch.errCreateFolder": "创建文件夹失败。",
    "batch.errFolderNameRequired": "请输入文件夹名称。",
    "batch.videoLabel": "视频",
  },
  de: {
    "common.back": "Zurück",
    "common.retry": "Erneut versuchen",
    "common.refresh": "Aktualisieren",
    "common.show": "Anzeigen",
    "common.hide": "Ausblenden",
    "status.checking": "Verbinde…",
    "status.pillTitle": "Klicken zum Aktualisieren oder Konfigurieren der Verbindung",
    "status.defaultLibraryName": "Bibliothek",
    "status.offline": "Offline",
    "status.localOfflineLabel": "Lokal offline",
    "status.connectionError": "Verbindungsfehler",
    "status.localOffline": "Suzaku Desktop starten zum Verbinden",
    "status.remoteOffline": "Remote-Server nicht erreichbar",
    "status.remoteAccessCodeRequired": "Zugangscode erforderlich",
    "status.remoteAccessCodeInvalid": "Prüfe den Zugangscode unter „Desktop-Sync“.",
    "status.permissionNeeded": "Host-Berechtigung erforderlich",
    "status.permissionNeededForOrigin": "Host-Berechtigung für {origin} erforderlich.",
    "status.readOnly": "Die Suzaku-Bibliothek befindet sich im Schreibschutzmodus.",
    "status.forbidden": "Aktion wurde von Suzaku abgelehnt.",
    "status.localAuthRejected": "Das lokale Suzaku Desktop hat diese Anfrage abgelehnt. Laden Sie Suzaku Clipper neu oder starten Sie Suzaku Desktop neu.",
    "status.payloadTooLarge": "Die Mediendatei überschreitet das Server-Größenlimit.",
    "status.unsupportedMedia": "Dieses Medienformat wird von Suzaku nicht unterstützt.",
    "action.menuLabel": "Erfassungsaktionen",
    "action.saveUrl": "URL speichern",
    "action.batchSave": "Stapel-Speichern",
    "action.captureArea": "Bereich aufnehmen",
    "action.captureVisible": "Sichtbaren Bereich aufnehmen",
    "action.capturePage": "Ganze Seite aufnehmen",
    "action.dragFeature": "Drag-Funktion",
    "action.preferences": "Einstellungen",
    "drag.popup": "Popup",
    "drag.bottom": "Unten",
    "drag.disabled": "Deaktiviert",
    "feedback.noActiveTab": "Kein aktiver Tab gefunden.",
    "feedback.bookmarkDuplicate": "Lesezeichen ist bereits in Ihrer Suzaku-Bibliothek.",
    "feedback.bookmarkSaved": "„{title}“ gespeichert.",
    "feedback.bookmarkSaveFailed": "Lesezeichen konnte nicht gespeichert werden.",
    "feedback.screenshotHttpOnly": "Screenshots funktionieren nur auf http://- und https://-Seiten.",
    "feedback.captureStartFailed": "Aufnahme konnte auf dieser Seite nicht gestartet werden.",
    "prefs.title": "Einstellungen",
    "prefs.interface": "Oberfläche",
    "prefs.theme": "Design",
    "prefs.theme.light": "Hell",
    "prefs.theme.dark": "Dunkel",
    "prefs.theme.system": "System",
    "prefs.language": "Sprache",
    "prefs.language.auto": "Browsersprache",
    "prefs.collect": "Sammeln",
    "prefs.dragMode": "Drag-Modus",
    "prefs.altRightClickSave": "Alt+Rechtsklick Schnellspeichern",
    "prefs.altRightClickSaveDesc":
      "Alt (Option unter macOS) gedrückt halten und auf ein Bild oder Video rechtsklicken, um es in einem Schritt zu speichern.",
    "prefs.askWhereToSave": "Beim Speichern von Bildern nach Speicherort fragen",
    "prefs.askWhereToSaveDesc": "Bilder direkt beim Speichern kategorisieren, taggen und bewerten.",
    "prefs.downloadViaBrowser": "Über den Browser herunterladen",
    "prefs.downloadViaBrowserDesc":
      "Lädt Bilder über die aktive Browser-Sitzung herunter, damit auch geschützte Seiten funktionieren.",
    "prefs.screenshot": "Screenshot-Einstellungen",
    "prefs.screenshotFormat": "Screenshot-Format",
    "prefs.retina": "Retina-Auflösung (2x) verwenden, wenn verfügbar",
    "prefs.scrollDelay": "Scroll-Verzögerung",
    "prefs.connection": "Verbindung",
    "prefs.modeLocal": "Lokal (Automatisch)",
    "prefs.modeRemote": "Remote / LAN",
    "prefs.localDetecting": "Suche automatisch nach http://127.0.0.1:47120…",
    "prefs.localProbing": "Prüfe {url}…",
    "prefs.localConnected": "Verbunden mit {library} ({url})",
    "prefs.localHint":
      "Funktioniert automatisch mit Suzaku Desktop auf diesem Computer — kein Zugangscode erforderlich.",
    "prefs.serverUrl": "Server-URL",
    "prefs.accessCode": "Zugangscode",
    "prefs.accessCodePlaceholder": "Zugangscode aus Desktop-Sync einfügen",
    "prefs.accessCodeRequired": "Für Remote-Server ist ein Zugangscode erforderlich.",
    "prefs.permissionDenied":
      "Host-Berechtigung für {origin} wurde verweigert. Erteilen Sie sie, um eine Verbindung herzustellen.",
    "prefs.remoteConnected": "Mit dem Remote-Suzaku-Server verbunden.",
    "prefs.serverUrlRequired": "Server-URL ist erforderlich.",
    "prefs.serverUrlInvalid": "Geben Sie eine gültige http://- oder https://-Server-URL ein.",
    "prefs.serverUrlNoCredentials":
      "Die Server-URL darf keine eingebetteten Zugangsdaten enthalten.",
    "prefs.serverUrlRootOnly":
      "Die Server-URL muss auf das Stammverzeichnis zeigen (ohne Pfad, Abfrage oder Fragment).",
    "prefs.saveAndTest": "Speichern & Testen",
    "prefs.reconnect": "Neu verbinden",
    "prefs.defaultFolder": "Standardordner",
    "prefs.defaultTags": "Standard-Tags",
    "prefs.defaultTagsPlaceholder": "Referenz, Web, Inspiration",
    "prefs.shortcuts": "Tastenkürzel",
    "prefs.browserShortcuts": "Browser-Tastenkürzel…",
    "prefs.resetShortcuts": "Zurücksetzen",
    "prefs.shortcutsBrowserHint":
      "Screenshot-Tastenkürzel (Bereich, Sichtbar, Ganze Seite) werden über die Browser-Tastenkürzel verwaltet, damit MV3 activeTab-Berechtigungen automatisch erteilt werden.",
    "prefs.shortcutsFirefoxHint":
      "Klicken Sie oben auf ein Tastenkürzel und drücken Sie die gewünschte Tastenkombination. Screenshot-Tastenkürzel werden direkt in den Firefox-Erweiterungsbefehlen gespeichert.",
    "prefs.shortcutsSafariGuide":
      "Konfigurieren Sie Erweiterungs-Tastenkürzel in Safari unter „Safari-Einstellungen → Erweiterungen → Suzaku Clipper“ (oder „Systemeinstellungen → Tastatur → Tastaturkurzbefehle“).",
    "prefs.shortcutsOpenFailed":
      "Die Browser-Tastenkürzelseite konnte nicht automatisch geöffnet werden. Öffnen Sie die Tastenkürzel-Einstellungen Ihres Browsers manuell.",
    "prefs.shortcutUpdateFailed":
      "Tastenkürzel konnte nicht aktualisiert werden. Verwenden Sie eine gültige Tastenkombination (z. B. Alt+Shift+2 oder Ctrl+Shift+2).",
    "prefs.shortcutResetFailed":
      "Browser-Tastenkürzel konnten nicht auf die Standardwerte zurückgesetzt werden.",
    "prefs.shortcutPressKeys": "Tasten drücken…",
    "prefs.shortcutNotSet": "Nicht festgelegt",
    "prefs.shortcutEditInlineTitle": "Klicken zum Ändern des Tastenkürzels (Esc zum Abbrechen)",
    "prefs.shortcutOpenBrowserTitle":
      "Wird in den Browser-Tastenkürzeln verwaltet, damit Screenshot-Berechtigungen funktionieren — zum Anpassen klicken",
    "prefs.shortcutSafariTitle": "In Safari-Einstellungen → Erweiterungen → Suzaku Clipper konfigurieren",
    "prefs.support": "Support & Sonstiges",
    "prefs.debugReport": "Debug-Bericht herunterladen",
    "prefs.debugReportFailed": "Debug-Bericht konnte nicht erstellt werden.",
    "shortcut.saveBookmark": "Lesezeichen speichern",
    "shortcut.batchSave": "Stapel-Speichern",
    "shortcut.captureArea": "Bereich aufnehmen",
    "shortcut.captureVisible": "Sichtbaren Bereich aufnehmen",
    "shortcut.capturePage": "Ganze Seite aufnehmen",
    "modal.close": "Schließen",
    "modal.stars": "{count} von 5 Sternen",
    "batch.filterGroupLabel": "Medientyp filtern",
    "overlay.filterFolders": "Ordner filtern",
    "capture.confirm": "Aufnehmen",
    "capture.fullViewport": "Gesamter Ausschnitt",
    "capture.twoClickMode": "Zwei-Klick-Modus",
    "capture.instructions":
      "Ziehen oder Zwei-Klick-Modus wählen. Pfeile verschieben, Umschalt+Pfeile ändern die Größe, Esc bricht ab.",
    "capture.selection": "Auswahl {w} mal {h} Pixel bei {x}, {y}",
    "capture.first": "Erste Ecke anklicken.",
    "capture.opposite": "Gegenüberliegende Ecke anklicken.",
    "capture.disabled": "Zwei-Klick-Modus deaktiviert.",
    "overlay.dropHere": "Dateien hierher ziehen",
    "overlay.quickFolders": "Schnell-Ordner",
    "overlay.createOrSelect": "+ Ordner erstellen oder wählen",
    "overlay.createFolderPlaceholder": "Neuer Ordnername…",
    "overlay.createBtn": "Erstellen",
    "overlay.saved": "In Suzaku gespeichert",
    "overlay.duplicate": "Bereits in der Suzaku-Bibliothek",
    "modal.title": "In Suzaku speichern",
    "modal.name": "Name",
    "modal.folder": "Ordner",
    "modal.tags": "Tags",
    "modal.rating": "Bewertung",
    "modal.note": "Notiz",
    "modal.cancel": "Abbrechen",
    "modal.save": "Speichern",
    "batch.rescan": "Neu scannen",
    "batch.filterAll": "Alle",
    "batch.filterImages": "Bilder",
    "batch.filterVideos": "Videos",
    "batch.kindImage": "Bild",
    "batch.kindVideo": "Video",
    "batch.sizeFilterLabel": "Mindestgröße",
    "batch.sizeAny": "Alle Größen",
    "batch.selectAll": "Alle",
    "batch.selectNone": "Keine",
    "batch.folderLabel": "Zielordner",
    "batch.folderRoot": "(Bibliotheksstamm / Nicht zugeordnet)",
    "batch.newFolder": "+ Neu",
    "batch.newFolderTitle": "Ordner erstellen",
    "batch.newFolderInputLabel": "Neuer Ordnername",
    "batch.tagsLabel": "Tags (kommagetrennt)",
    "batch.tagsPlaceholder": "Tags (kommagetrennt)",
    "batch.summary": "{selected} von {total} ausgewählt",
    "batch.summaryFiltered": "{selected} von {visible} angezeigten ausgewählt ({total} gesamt)",
    "batch.saveSelected": "Auswahl speichern ({count})",
    "batch.saving": "Speichere…",
    "batch.savingCount": "Speichere {count}…",
    "batch.emptyPage": "Keine erfassbaren Bilder oder Videos auf dieser Seite gefunden.",
    "batch.emptyFiltered": "Keine Medien entsprechen den aktuellen Filtern.",
    "batch.skippedBlobVideos": "{count} Streaming-Videoquelle(n) (blob:) übersprungen.",
    "batch.resultSaved": "Gespeichert",
    "batch.resultDuplicate": "Duplikat",
    "batch.resultError": "Fehler",
    "batch.statusSaved": "{succeeded}/{total} gespeichert.",
    "batch.statusSavedWithFailures": "{succeeded}/{total} gespeichert ({failed} fehlgeschlagen).",
    "batch.errNoActiveTab": "Kein aktiver Tab zum Scannen verfügbar.",
    "batch.errHttpOnly": "Stapel-Speichern funktioniert nur auf http://- und https://-Seiten.",
    "batch.errScanFailed": "Scannen der Seitenmedien fehlgeschlagen.",
    "batch.errSaveFailed": "Stapel-Speichern fehlgeschlagen.",
    "batch.folderCreated": "Ordner „{name}“ erstellt.",
    "batch.errCreateFolder": "Ordner konnte nicht erstellt werden.",
    "batch.errFolderNameRequired": "Bitte einen Ordnernamen eingeben.",
    "batch.videoLabel": "VIDEO",
  },
};

export function formatMessage(template, vars) {
  if (!vars || typeof vars !== "object") {
    return template;
  }
  return String(template).replace(/\{(\w+)\}/g, (match, name) =>
    Object.prototype.hasOwnProperty.call(vars, name) && vars[name] !== undefined
      ? String(vars[name])
      : match,
  );
}

export function resolveLanguage(languagePref = "auto", browserLang = "") {
  if (languagePref && languagePref !== "auto" && STRINGS[languagePref]) {
    return languagePref;
  }
  const detected = String(
    browserLang || (typeof navigator !== "undefined" ? navigator.language : "en") || "en",
  )
    .toLowerCase()
    .split("-")[0];
  return STRINGS[detected] ? detected : "en";
}

export function t(lang, key, vars) {
  const dict = STRINGS[lang] || STRINGS.en;
  const template = dict[key] ?? STRINGS.en[key] ?? key;
  return formatMessage(template, vars);
}

export function getMessagesForLanguage(languagePref = "auto", browserLang = "") {
  const lang = resolveLanguage(languagePref, browserLang);
  return { lang, messages: { ...STRINGS.en, ...(STRINGS[lang] || {}) } };
}

export function getRawMessagesForLanguage(lang) {
  return STRINGS[lang] ? { ...STRINGS[lang] } : {};
}

export function formatAccessCodeToggleLabel(lang, visible) {
  return t(lang, visible ? "common.hide" : "common.show");
}

export function localizeServerUrlError(lang, error) {
  switch (error?.code) {
    case "SERVER_URL_REQUIRED":
      return t(lang, "prefs.serverUrlRequired");
    case "SERVER_URL_CREDENTIALS":
      return t(lang, "prefs.serverUrlNoCredentials");
    case "SERVER_URL_ROOT_ONLY":
      return t(lang, "prefs.serverUrlRootOnly");
    default:
      return t(lang, "prefs.serverUrlInvalid");
  }
}

export function localizeErrorResponse(lang, res, fallbackKey) {
  const code = res?.code;
  const params = res?.params;
  switch (code) {
    case "LOCAL_OFFLINE":
      return t(lang, "status.localOffline");
    case "AUTH_REQUIRED":
      return t(
        lang,
        params?.reason === "missing"
          ? "prefs.accessCodeRequired"
          : "status.remoteAccessCodeInvalid",
      );
    case "PERMISSION_REQUIRED":
      return params?.origin
        ? t(lang, "status.permissionNeededForOrigin", { origin: params.origin })
        : t(lang, "status.permissionNeeded");
    case "NETWORK_ERROR":
      return t(lang, "status.remoteOffline");
    case "READ_ONLY":
      return t(lang, "status.readOnly");
    case "FORBIDDEN":
      return t(lang, "status.forbidden");
    case "PAYLOAD_TOO_LARGE":
      return t(lang, "status.payloadTooLarge");
    case "UNSUPPORTED_MEDIA":
      return t(lang, "status.unsupportedMedia");
    case "FOLDER_NAME_REQUIRED":
      return t(lang, "batch.errFolderNameRequired");
    case "NO_ACTIVE_TAB":
      return t(lang, "feedback.noActiveTab");
    case "HTTP_ONLY":
      return t(lang, "feedback.screenshotHttpOnly");
    default:
      return t(lang, fallbackKey);
  }
}

export function formatConnectionStatus(lang, connectionState) {
  const state = connectionState || { kind: "checking" };
  if (state.kind === "checking") {
    return {
      pillState: "checking",
      pillText: t(lang, "status.checking"),
      showBanner: false,
      bannerText: "",
      localStatusText: t(lang, "prefs.localProbing", {
        url: state.serverUrl || DEFAULT_LOCAL_URL,
      }),
    };
  }

  if (state.kind === "connected") {
    const libraryName = state.libraryName || t(lang, "status.defaultLibraryName");
    const total = Number.isFinite(state.totalItems)
      ? ` · ${state.totalItems.toLocaleString()}`
      : "";
    return {
      pillState: "connected",
      pillText: `${libraryName}${total}`,
      showBanner: false,
      bannerText: "",
      localStatusText: t(lang, "prefs.localConnected", {
        library: libraryName,
        url: state.serverUrl || DEFAULT_LOCAL_URL,
      }),
    };
  }

  const mode = state.mode === "remote" ? "remote" : "local";
  const code = state.code || "ERROR";
  const params = state.params || null;

  if (mode === "local") {
    if (code === "LOCAL_OFFLINE" || code === "NETWORK_ERROR") {
      const detail = t(lang, "status.localOffline");
      return {
        pillState: "error",
        pillText: t(lang, "status.localOfflineLabel"),
        showBanner: true,
        bannerText: detail,
        localStatusText: detail,
      };
    }
    if (code === "AUTH_REQUIRED") {
      const detail = t(lang, "status.localAuthRejected");
      return {
        pillState: "error",
        pillText: t(lang, "status.connectionError"),
        showBanner: true,
        bannerText: detail,
        localStatusText: detail,
      };
    }
    const detail = localizeErrorResponse(lang, { code, params }, "status.connectionError");
    return {
      pillState: "error",
      pillText: t(lang, "status.connectionError"),
      showBanner: true,
      bannerText: detail,
      localStatusText: detail,
    };
  }

  if (code === "AUTH_REQUIRED") {
    const missing = params?.reason === "missing" || state.hasToken === false;
    return {
      pillState: "warn",
      pillText: t(lang, "status.remoteAccessCodeRequired"),
      showBanner: true,
      bannerText: t(
        lang,
        missing ? "prefs.accessCodeRequired" : "status.remoteAccessCodeInvalid",
      ),
      localStatusText: "",
    };
  }

  if (code === "PERMISSION_REQUIRED") {
    const detail = params?.origin
      ? t(lang, "status.permissionNeededForOrigin", { origin: params.origin })
      : t(lang, "status.permissionNeeded");
    return {
      pillState: "warn",
      pillText: t(lang, "status.permissionNeeded"),
      showBanner: true,
      bannerText: detail,
      localStatusText: "",
    };
  }

  if (code === "NETWORK_ERROR") {
    return {
      pillState: "error",
      pillText: t(lang, "status.offline"),
      showBanner: true,
      bannerText: t(lang, "status.remoteOffline"),
      localStatusText: "",
    };
  }

  const detail = localizeErrorResponse(lang, { code, params }, "status.connectionError");
  return {
    pillState: "error",
    pillText: t(lang, "status.connectionError"),
    showBanner: true,
    bannerText: detail,
    localStatusText: "",
  };
}
