import { LOCALE_PREFERENCES, localeChoiceLabels, tr, useLocale, useT, type TranslateFn, type TranslationKey } from "../../i18n/index.ts";
import type { DesktopProfileSummary, ThemeChoice } from "../studioContracts.ts";
import { saveVideoPreferences, videoPreferences, VIDEO_RATES, type StudioStore, type VideoPreferences } from "../videoPrefs.ts";
import { guardInspector } from "../viewer/inspector.ts";
import {RecentChanges, useBatchActivity} from "./RecentChanges.tsx";
import { Menu } from "./ToolSheet.tsx";
import { PluginsGroup } from "./PluginsPanel.tsx";
import { pluginSearchTerms } from "../../plugins/index.ts";
// Desktop Sync hub: connection status, compact inline library summary, offline pins,
// sync queue, disk cache, and desktop pairing. Removes the no-op rail icon when unpaired,
// auto-expands pairing when requested, and drops decorative filler graphics.

import { useCallback, useLayoutEffect, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Application, GestureRecognizerState,PanGestureRecognizer,type ViewRef,ScrollView, ScrollViewContent, View, useKeyboardInset, useSafeAreaInsets } from "nitro-ui-renderer";
import { storage } from "../storage.ts";
import {
  cameraBackupAlbums,
  cameraBackupPermission,
  openAppSettings,
  runCameraBackup,
  transferThumbnail, validTransfer, choose, waitingForWifi, scanDesktops, configurePaste, transferProgress, wifiOnly, sharedFiles, readSharedFile, reviewInbox, dismissKeyboard, diagnostics, getCacheSizeBytes, scanQrCode, triggerHaptic,
  type CameraBackupAlbum,
  type CameraBackupPermissionStatus,
} from "../nativeBridge.ts";
import {
  disableCameraBackupOffline,
  emptySummary,
  savedCameraBackupEnabled,
  readCameraBackupStatus,
  loadCameraBackupConfig,
  normalizeBackupTags,
  saveCameraBackupConfig,
  startCameraBackupStatusMonitor,
  type CameraBackupConfig,
  type CameraBackupFailedItem,
  type CameraBackupFailureReason,
  type CameraBackupLastError,
  type CameraBackupStatus,
  type CameraBackupSummary,
} from "../cameraBackup.ts";
import type { QueueEntry } from "../offline.ts";
import { failureText } from "../errorText.ts";
import { DISPLAY_MODES, THUMBNAIL_ASPECTS, disambiguateFolderLabels, folderIndex } from "../logic.ts";
import { formatBytes, formatCount, normalizeServerUrl } from "../protocol.ts";
import { Field, SearchField, SecretField } from "../inputs.tsx";
import {
  Thumb, ProgressBar, Toggle, Dot, GlassButton, Label, StatusBanner, Tap, css, formatAgo, useConnectionSummary, useTheme, useToast,
} from "../kit.tsx";
import { SvgIcon } from "../icons.tsx";
import { AppFrame } from "../chrome/AppFrame.tsx";
import { useFrameInfo, useScreenChrome } from "../chrome/ChromeContext.tsx";
import { desktopSyncLabel } from "../chrome/sections.ts";
import { ScreenHeader } from "./WallChrome.tsx";
import { usePhoenix } from "../store.tsx";

function describe(entry: QueueEntry, name: string, t: TranslateFn): { title: string; detail: string } {
  if (entry.type === "upload") return { title: entry.filename, detail: entry.sizeBytes ? formatBytes(entry.sizeBytes) : t("syncui.upload") };
  const change = entry.update;
  const tags = t("syncui.update_tags"), folders = t("syncui.change_folders");
  const labels:Record<string,string> = {
    trash:change.trash?t("viewer.move_to_trash"):t("viewer.restore"), seen:change.seen?t("syncui.mark_seen"):t("syncui.mark_unseen"),
    favourite:change.favourite?t("viewer.favorite"):t("syncui.remove_favorite"),star:change.star?t("syncui.rate_stars", {stars:change.star}):t("syncui.clear_rating"),
    annotation:t("syncui.edit_note"),url:t("syncui.edit_source"),name:t("common.rename"),tags,folders,addTags:tags,removeTags:tags,addFolders:folders,removeFolders:folders,imageEdit:t("syncui.edit_image"),
  };
  return { title: [...new Set(Object.keys(change).map(key=>labels[key]??t("syncui.update_file")))].join(", "), detail:name };
}

function QueueRow({entry,percent}:{entry:QueueEntry;percent:number}){
  const t=useT(), {palette}=useTheme(), store=usePhoenix();
  const file=entry.type==="edit"?store.getItem(entry.id):undefined;
  const text=describe(entry,file?.name??(entry.type==="edit"?entry.id:""),t);
  const path=entry.type==="upload"?entry.payloadPath:undefined;
  const host=useRef<ViewRef>(null);
  useLayoutEffect(()=>{
    if(host.current&&validTransfer(path))transferThumbnail(host.current,path,percent);
  },[path,percent]);
  const [revealed,reveal]=useState(false);
  const swipe=useMemo(()=>{
    const g=new PanGestureRecognizer();
    g.gestureRecognizerShouldBegin=(pan,v)=>Math.abs(pan.velocity(v).x)>Math.abs(pan.velocity(v).y)*1.5;
    g.onPan=(pan,v)=>{if(pan.state===GestureRecognizerState.Ended)reveal(pan.translation(v).x< -36);};
    return [g];
  },[]);
  const discard=async()=>{
    if(!await choose(t("confirm.discard_change_title"),[t("common.discard")],t("common.discard"),text.title))return;
    try{store.discardQueued(entry.key);}catch(e){await choose(t("syncui.could_not_discard"),[],"",e instanceof Error?e.message:String(e),t("common.ok"));}
  };
  const busy=entry.type==="upload"&&entry.retryAt&&entry.retryAt>Date.now();
  return <View gestureRecognizers={swipe} layout={{paddingVertical:10,flexDirection:"row",alignItems:"center",gap:10}}>
    <View ref={host} layout={{width:48,height:48,justifyContent:"center",alignItems:"center"}}>
      {file?<Thumb item={file} height={48} badges={false} cornerRadius={10}/>:!validTransfer(path)?<SvgIcon name="sync" size={21} color={palette.text3}/>:null}
    </View>
    <View layout={{flex:1}}>
      <Label role="body" weight={500} oneLine color={palette.text}>{text.title}</Label>
      <Label role="meta" oneLine color={palette.text2}>{text.detail+(percent>=0?" · "+percent+"%":"")}</Label>
      {busy?<Label role="meta" color={palette.text2}>{t("syncui.desktop_busy")}</Label>:null}
      {entry.error?<Label role="meta" color={palette.danger} lines={3}>{failureText(entry,t)}</Label>:null}
    </View>
    {revealed?<Tap label={t("common.discard")} onTap={()=>void discard()} layout={{height:44,justifyContent:"center"}}><Label role="body" color={palette.danger}>{t("common.discard")}</Label></Tap>:
      <Menu title={text.title} choices={entry.error?[t("common.retry"),t("common.discard")]:[t("common.discard")]} destructive={t("common.discard")} onPick={v=>v===t("common.retry")?void store.retryQueued(entry.key):void discard()} layout={{width:44,height:44,alignItems:"center",justifyContent:"center"}}>
        <SvgIcon name="ellipsis" size={21} color={palette.text2}/>
      </Menu>}
  </View>;
}

function InlineStat({ label, value, half }: { readonly label: string; readonly value: string; readonly half?: boolean }) {
  const { palette } = useTheme();
  return (
    <View layout={half ? { width: "50%", paddingVertical: 4 } : { flex: 1 }}>
      <Label role="body" weight={600} oneLine color={palette.text}>
        {value}
      </Label>
      <Label role="meta" oneLine color={palette.text3} marginTop={1}>
        {label}
      </Label>
    </View>
  );
}

function SettingsGroup({children}: {children: ReactNode}) {
  const {palette} = useTheme();
  return <View layout={{marginHorizontal:16,overflow:"hidden"}}
    style={{cornerRadius:16,cornerCurve:"continuous",background:css(palette.row)}}>{children}</View>;
}

function SettingsRow({title,detail,onTap,last,variant,disabled}: {
  title: string; detail?: string; onTap:()=>void; last?: boolean; variant?: "danger" | "subtitle"; disabled?: boolean;
}) {
  const {palette} = useTheme();
  return <Tap label={detail ? title + ", " + detail : title} disabled={disabled} onTap={onTap}
    layout={{minHeight:52,flexDirection:"row",alignItems:"center",paddingHorizontal:16}}>
    {variant === "subtitle" ? (
      <View layout={{flex:1,gap:4,paddingVertical:10}}>
        <Label role="body" color={palette.text}>{title}</Label>
        {detail ? <Label role="meta" color={palette.text2}>{detail}</Label> : null}
      </View>
    ) : variant === "danger" ? (
      <Label role="body" color={palette.danger}>{title}</Label>
    ) : <RowText title={title} detail={detail}/>}
    {!last ? <View layout={{position:"absolute",height:1,left:16,bottom:0,right:0}} style={{background:css(palette.hair)}}/> : null}
  </Tap>;
}

function RowText({ title, detail }: { readonly title: string; readonly detail?: string }) {
  const { palette } = useTheme();
  return (
    <>
      <View layout={{ flex: 1, marginRight: 8 }}>
        <Label role="body" weight={400} lines={2} color={palette.text}>
          {title}
        </Label>
      </View>
      {detail === undefined ? null : (
        <View layout={{ maxWidth: "46%" }}>
          <Label role="meta" oneLine color={palette.text3}>{detail}</Label>
        </View>
      )}
      <View layout={{ marginLeft: 8 }}>
        <SvgIcon name="chevron-right" color={palette.text3} size={14} />
      </View>
    </>
  );
}

function Expand({ id, children }: { readonly id: string; readonly children: ReactNode }) {
  const { palette } = useTheme();
  return (
    <View key={id} layout={{ paddingHorizontal: 16, paddingVertical: 12 }}>
      {children}
      <View layout={{ position: "absolute", height: 1, left: 16, bottom: 0, right: 0 }} style={{ background: css(palette.hair) }} />
    </View>
  );
}

function SectionTitle({ title }: { readonly title: string }) {
  const { palette } = useTheme();
  return (
    <View layout={{ paddingHorizontal: 16, paddingTop: 24, paddingBottom: 8 }}>
      <Label role="meta" weight={600} oneLine color={palette.text3}>
        {title}
      </Label>
    </View>
  );
}

type Open = "pinned" | "queue" | "pair" | null;

/**
 * Scans a pairing QR code with the native scanner and opens the pairing confirmation. A synchronous
 * ref guards double taps; `onFailure` lets the caller reveal the manual pairing form.
 */
export function useQrPairing(show: (text: string) => void, onFailure?: () => void) {
  const store = usePhoenix();
  const [scanning, setScanning] = useState(false);
  const busy = useRef(false);
  const scan = async () => {
    if (busy.current) return;
    busy.current = true;
    setScanning(true);
    void dismissKeyboard();
    void triggerHaptic("light");
    try {
      const scanned = await scanQrCode();
      if (scanned === null) return;
      if (store.submitPairingUri(scanned)) {
        void triggerHaptic("success");
      } else {
        void triggerHaptic("warning");
        onFailure?.();
        show(tr("syncui.qr_not_pairing"));
      }
    } catch (error) {
      void triggerHaptic("error");
      onFailure?.();
      show(error instanceof Error ? error.message : String(error));
    } finally {
      busy.current = false;
      setScanning(false);
    }
  };
  return { scanning, scan };
}

/** Desktop Sync hub: connection, sync, cache and pairing. Shows Sync action only when paired. */
export function ServerScreen() {
  const t = useT();
  const store = usePhoenix();
  const { connectionStatus } = store;
  const canSync = store.hasDesktop && !store.needsAccessCode && connectionStatus !== "connecting";
  const { show, toast } = useToast();
  const live = connectionStatus === "connected";
  const sync = () => {
    void triggerHaptic("light");
    if (live) { void store.syncNow(); show(t("toast.syncing_library")); }
    else if (canSync) { void store.connect(); show(t("toast.reconnecting")); }
  };
  const chrome = useScreenChrome({
    title: t("nav.settings"),
    back: true,
    activeSection: null,
    sections: false,
    search: false,
    sidebar: false,
    actions: canSync ? [{ id: "sync", label: live ? t("sync.sync_now") : t("sync.reconnect"), icon: "sync", prominent: true, onPress: sync }] : [],
  });
  return (
    <AppFrame chrome={chrome}>
      <ServerBody toast={toast} show={show} />
    </AppFrame>
  );
}

function compact(n:number) {
  return n>=1_000_000 ? Number((n/1_000_000).toFixed(1))+" M" : n>=10_000 ? Number((n/1000).toFixed(1))+" K" : formatCount(n);
}

function SettingToggle({title,value,change,last}:{title:string;value:boolean;change:(next:boolean)=>void;last?:boolean}) {
  const {palette} = useTheme();
  return <View layout={{minHeight:52,paddingHorizontal:16,flexDirection:"row",alignItems:"center",gap:8}}>
    <View layout={{flex:1}}><Label role="body" color={palette.text}>{title}</Label></View>
    <Toggle label={title} value={value} onChange={change}/>
    {!last ? <View layout={{position:"absolute",height:1,left:16,bottom:0,right:0}} style={{background:css(palette.hair)}}/> : null}
  </View>;
}

function Choice({title,names,index,select,last}:{title:string;names:string[];index:number;select:(index:number)=>void;last?:boolean}) {
  const t = useT();
  const {palette} = useTheme();
  return <Menu title={title} choices={names} selected={names[index]}
    onPick={label=>select(names.indexOf(label))}
    layout={{minHeight:52,paddingHorizontal:16,flexDirection:"row",alignItems:"center",gap:6}}>
    <View layout={{flex:1}}><Label role="body" color={palette.text}>{title}</Label></View>
    <Label role="meta" weight={500} color={palette.text2}>{names[index] ?? t("sync.automatic")}</Label>
    <SvgIcon name="chevron-down" size={13} color={palette.text3}/>
    {!last ? <View layout={{position:"absolute",height:1,left:16,bottom:0,right:0}} style={{background:css(palette.hair)}}/> : null}
  </Menu>;
}

const settingTerms = {
  library:"library desktop profiles desktop sync status pairing pair address manual nearby qr code connection upload inbox edits queued retry sample desktop name performance",
  appearance:"appearance theme system obsidian dark light language locale translation english chinese japanese korean spanish german french portuguese russian italian",
  display:"grid display layout default size columns compact wide uniform justified masonry list aspect thumbnails names captions metadata extension badges subfolders folders",
  viewer:"viewer video autoplay mute muted sound loop playback speed rate filmstrip swipe right left rtl direction gesture help pinch zoom rating gps location strip share privacy exif",
  offline:"offline cache storage disk limit clear wi-fi wifi transfers pinned download folders uploads edits queue sync history recent changes",
  backup:"camera backup auto automatic photos videos albums roll charging power wifi wi-fi folder tags blake3 deduplication",
  plugins: pluginSearchTerms,
};
// The terms above are English; the visible titles make the same rows findable in the UI language.
const settingTitles:Record<keyof typeof settingTerms,readonly TranslationKey[]> = {
  library:["nav.desktop_sync","sync.connection","sync.sync_now","sync.reconnect","sync.desktop_name","sync.measure_performance","sync.pair_another_desktop","sync.switch_to_sample","settings.pair_a_desktop","settings.scan_qr_code","settings.pairing_link","settings.nearby_desktops","settings.connect_manually"],
  appearance:["settings.appearance","settings.theme","settings.system","settings.obsidian","settings.light","settings.language"],
  display:["settings.grid_display","settings.layout","settings.phone_columns","settings.wide_columns","settings.thumbnail_shape","settings.filenames","settings.extensions","settings.dimensions_and_size","settings.ratings_and_badges","settings.subfolder_strip","settings.include_subfolders"],
  viewer:["settings.viewer_and_video","viewer.filmstrip","settings.swipe_rtl","settings.strip_gps_on_share","settings.autoplay_videos","settings.start_muted","settings.loop_videos","viewer.playback_speed","viewer.gestures_help"],
  offline:["sync.offline_cache_transfers","sync.pinned_folders","sync.uploads_and_edits","sync.wifi_only","sync.offline_storage_limit","sync.clear_disk_cache"],
  backup:["backup.section_title","backup.enable","backup.albums","sync.wifi_only","backup.charging_only","backup.destination_folder","backup.tags","backup.scan_now","backup.diagnostics_title","backup.open_settings"],
  plugins:["settings.plugins"],
};
function Preferences({match}:{match:(key:keyof typeof settingTerms)=>boolean}) {
  const t = useT();
  const { preference: languagePref, setPreference: setLanguagePref } = useLocale();
  const languageNames = useMemo(() => localeChoiceLabels(t), [t]);
  const store = usePhoenix();
  const studio = store as StudioStore;
  const prefs = studio.studioPrefs;
  const patch = studio.setStudioPrefs;
  const [local,setLocal] = useState(()=>videoPreferences(studio));
  const value = prefs ?? local;
  const save = (change:Partial<VideoPreferences>)=>{
    saveVideoPreferences(change,studio);
    setLocal(p=>({...p,...change}));
  };
  const schemes:ThemeChoice[] = ["system","dark","light"];
  const strips = [undefined,true,false];
  return <>
    {match("appearance") ? <>
      <SectionTitle title={t("settings.appearance")}/>
      <SettingsGroup>
        <Choice title={t("settings.theme")} names={[t("settings.system"),t("settings.obsidian"),t("settings.light")]} index={schemes.indexOf(value.scheme)}
          select={i=>save({scheme:schemes[i]})}/>
        <Choice last title={t("settings.language")} names={languageNames} index={Math.max(0, LOCALE_PREFERENCES.indexOf(languagePref))}
          select={i=>{const next=LOCALE_PREFERENCES[i];if(next)setLanguagePref(next);}}/>
      </SettingsGroup>
    </> : null}
    {match("display") ? <>
      <SectionTitle title={t("settings.grid_display")}/>
      <SettingsGroup>
        <Choice title={t("settings.layout")} names={DISPLAY_MODES.map(m=>t(m.labelKey))} index={DISPLAY_MODES.findIndex(m=>m.id===store.displayMode)}
          select={i=>{const mode=DISPLAY_MODES[i];if(mode)store.setDisplay({displayMode:mode.id});}}/>
        <Choice title={t("settings.phone_columns")} names={["2","3","4","5"]} index={store.columns-2} select={i=>store.setColumns(i+2)}/>
        {prefs && patch ? <Choice title={t("settings.wide_columns")} names={["3","4","5","6","7","8"]} index={prefs.wideColumns-3}
          select={i=>patch({wideColumns:i+3})}/> : null}
        <Choice title={t("settings.thumbnail_shape")} names={THUMBNAIL_ASPECTS.map(a=>a.labelKey ? t(a.labelKey) : a.label)}
          index={THUMBNAIL_ASPECTS.findIndex(a=>a.id===store.thumbnailAspect)}
          select={i=>{const aspect=THUMBNAIL_ASPECTS[i];if(aspect)store.setDisplay({thumbnailAspect:aspect.id});}}/>
        <SettingToggle title={t("settings.filenames")} value={store.showFilenames} change={showFilenames=>store.setDisplay({showFilenames})}/>
        {prefs && patch ? <SettingToggle title={t("settings.extensions")} value={prefs.showExtension} change={showExtension=>patch({showExtension})}/> : null}
        <SettingToggle title={t("settings.dimensions_and_size")} value={store.showMetadata} change={showMetadata=>store.setDisplay({showMetadata})}/>
        <SettingToggle title={t("settings.ratings_and_badges")} value={store.showBadges} change={showBadges=>store.setDisplay({showBadges})}/>
        <SettingToggle last={!(prefs && patch)} title={t("settings.subfolder_strip")} value={store.showSubfoldersStrip} change={showSubfoldersStrip=>store.setDisplay({showSubfoldersStrip})}/>
        {prefs && patch ? <SettingToggle last title={t("settings.include_subfolders")} value={prefs.includeSubfolders} change={includeSubfolders=>patch({includeSubfolders})}/> : null}
      </SettingsGroup>
    </> : null}
    {match("viewer") ? <>
      <SectionTitle title={t("settings.viewer_and_video")}/>
      <SettingsGroup>
        <Choice title={t("viewer.filmstrip")} names={[t("sync.automatic"),t("settings.open"),t("settings.closed")]} index={strips.indexOf(value.filmstripOpen)}
          select={i=>save({filmstripOpen:strips[i]})}/>
        <SettingToggle title={t("settings.swipe_rtl")} value={value.viewerSwipeRtl} change={viewerSwipeRtl=>save({viewerSwipeRtl})}/>
        <SettingToggle title={t("settings.strip_gps_on_share")} value={value.stripLocationOnShare} change={stripLocationOnShare=>save({stripLocationOnShare})}/>
        <SettingToggle title={t("settings.autoplay_videos")} value={value.videoAutoplay} change={videoAutoplay=>save({videoAutoplay})}/>
        <SettingToggle title={t("settings.start_muted")} value={value.videoMuted} change={videoMuted=>save({videoMuted})}/>
        <SettingToggle title={t("settings.loop_videos")} value={value.videoLoop} change={videoLoop=>save({videoLoop})}/>
        <Choice title={t("viewer.playback_speed")} names={VIDEO_RATES.map(n=>n+"×")} index={VIDEO_RATES.indexOf(value.videoRate)}
          select={i=>save({videoRate:VIDEO_RATES[i]})}/>
        <SettingsRow title={t("viewer.gestures_help")} detail={t("viewer.help_detail")} last onTap={()=>void choose(t("viewer.help_title"),[],"",
          t("syncui.gestures_body"),t("common.done"))}/>
      </SettingsGroup>
    </> : null}
  </>;
}

interface Profiles {
  readonly profiles?: readonly DesktopProfileSummary[];
  switchProfile?(id:string):Promise<void>;
  removeProfile?(id:string):Promise<void>;
}

export function ServerBody({ toast, show, queuePage, openQueue, initialPair }: {queuePage?:boolean; openQueue?:()=>void; initialPair?:boolean; readonly toast: ReturnType<typeof useToast>["toast"]; readonly show: (text: string) => void }) {
  const t = useT();
  const { palette } = useTheme();
  const store = usePhoenix();
  const keyboard = useKeyboardInset();
  const insets = useSafeAreaInsets();
  const frame = useFrameInfo();
  const contentWidth = Math.min(640, frame.width);
  const profiles = store as Profiles;
  const [query,search] = useState("");
  const words = query.trim().toLowerCase().split(/\s+/);
  const titles = useMemo(() => Object.fromEntries(Object.entries(settingTitles).map(([key, keys]) => [key, keys.map(k => t(k)).join("\n").toLowerCase()])), [t]);
  const match = (key:keyof typeof settingTerms) => words.every(word => settingTerms[key].includes(word) || titles[key]!.includes(word));
  const noResults = !(Object.keys(settingTerms) as (keyof typeof settingTerms)[]).some(match);
  const switchDesktop = (id:string) => void guardInspector(() => {
    void profiles.switchProfile?.(id).catch(()=>show(tr("syncui.could_not_connect")));
  });
  const summary = useConnectionSummary();
  const activity = useBatchActivity(store.serverUrl);
  const [inbox, setInbox] = useState<string[]>([]);
  const [importing, setImporting] = useState("");
  const inboxTitle = importing ? t("sync.importing") : t("sync.shared_with_suzaku");
  const inboxDetail = t("count.files", { count: formatCount(inbox.length) });
  useEffect(() => {
    let current = true;
    void sharedFiles().then(names => { if (current) setInbox(names); });
    return () => { current = false; };
  }, [store.inboxRevision]);
  const review = async () => {
    if(importing)return;
    try {
      const selected=await reviewInbox(store.demoMode?"":store.libraryStats.name||"Suzaku Desktop");
      for (const name of selected) {
        setImporting(name);
        const file=await readSharedFile(name);
        if(!file)throw Error(tr("syncui.shared_file_unavailable"));
        const result=await store.uploadItem({filename:file.filename,mimeType:file.mimeType,dataBase64:file.base64Data,transferPath:file.transferPath,sizeBytes:file.sizeBytes});
        if(result.status==="failed")throw Error(result.error??tr("syncui.could_not_import"));
        show(result.status==="queued"?tr("syncui.queued_for_upload"):tr("syncui.imported_file", {name:file.filename}));
      }
    } catch(error) { show(error instanceof Error?error.message:tr("syncui.could_not_read_shared")); }
    finally {setInbox(await sharedFiles());setImporting("");}
  };
  const [wifi,setWifi]=useState(()=>storage.getString("cache/wifi")==="yes");
  const sizes=[0,2,5,10,20,50];
  const names=sizes.map(gb=>gb?gb+" GB":t("sync.unlimited"));
  const [budget,setBudget]=useState(()=>Number(storage.getString("cache/limitGiB")??0));
  const [waiting,setWaiting] = useState(false);
  useEffect(() => {
    const update = () => setWaiting(wifi && waitingForWifi());
    update();
    const timer = setInterval(update, 2500);
    return () => clearInterval(timer);
  }, [wifi]);
  const [percent,setPercent]=useState(-1);
  const [activePath,activeUpload]=useState("");
  const [limit,showMore]=useState(40);
  useEffect(()=>transferProgress((n,path)=>{setPercent(n);activeUpload(path);}),[]);
  const aliasKey="desktop/name/"+store.serverUrl;
  const [alias,rename]=useState(()=>storage.getString(aliasKey)??"");
  useEffect(()=>rename(storage.getString(aliasKey)??""),[aliasKey]);
  const [naming,setNaming]=useState(false);
  const [draft,write]=useState("");
  const [cacheBytes, setCacheBytes] = useState<number | null>(null);
  const [busyPinId, setBusyPinId] = useState<string | null>(null);

  const failures = store.pendingQueue.filter(entry => entry.error).length;
  const [open, setOpen] = useState<Open>(store.needsAccessCode || initialPair ? "pair" : null);
  useLayoutEffect(() => {
    if (store.needsAccessCode || initialPair) setOpen("pair");
  }, [store.needsAccessCode, initialPair]);
  const ongoing = useRef(false);
  useLayoutEffect(() => {
    if (store.connectionStatus === "connecting") ongoing.current = true;
    else if (ongoing.current) {
      ongoing.current = false;
      if (store.connectionStatus === "connected") setOpen(null);
    }
  }, [store.connectionStatus]);
  const { libraryStats, pendingQueue, pinnedFolderIds, folders, items, lastSyncedAt, demoMode, connectionStatus } = store;

  const [probe, setProbe] = useState("");
  const refreshCache = useCallback(() => { void getCacheSizeBytes().then(setCacheBytes); }, []);
  useEffect(refreshCache, [refreshCache, pinnedFolderIds.length, Math.floor(store.indexedFiles / 50000), store.indexedFiles === store.libraryStats.totalItems]);

  const folderById = folderIndex(folders).byId;
  const pinned = [...new Set([...pinnedFolderIds,...store.pendingPinFolderIds,...(store.pinProgress?[store.pinProgress.folderId]:[])])].map(id => {
    const folder = folderById.get(id);
    return { id, name: folder?.name ?? id, files: folder?.recursiveItemCount ?? 0 };
  });
  const pinnedFiles = pinned.reduce((sum, entry) => sum + entry.files, 0);
  const live = connectionStatus === "connected";
  const dot = live || summary.tone === "success" ? palette.online : summary.tone === "warn" ? palette.warn : summary.tone === "danger" ? palette.danger : palette.text2;
  const toggle = (section: Exclude<Open, null>) => {
    void triggerHaptic("selection");
    setOpen((current) => (current === section ? null : section));
  };

  const clear = async () => {
    if (!await choose(t("confirm.clear_cache_title"),[t("common.confirm")],t("common.confirm"),t("syncui.clear_cache_body")))return;
    void triggerHaptic("success");
    show((await store.clearDiskCache()).message);
    refreshCache();
  };

  const removePin = async (entry: { id: string; name: string }, activeDownload: boolean) => {
    if (busyPinId === entry.id) return;
    if (!activeDownload) {
      const ok = await choose(
        t("confirm.unpin_title", { name: entry.name }),
        [t("sync.unpin")],
        t("sync.unpin"),
        t("syncui.unpin_body"),
      );
      if (!ok) return;
    }
    setBusyPinId(entry.id);
    try {
      if (activeDownload) store.cancelPinFolder(entry.id);
      await store.unpinFolderOffline(entry.id);
      void triggerHaptic("success");
      refreshCache();
    } catch (error) {
      show(error instanceof Error && error.message ? error.message : tr("syncui.could_not_unpin", { name: entry.name }));
    } finally {
      setBusyPinId((current) => (current === entry.id ? null : current));
    }
  };

  if (queuePage || open==="queue") return <ScrollView layout={{flex:1,marginTop:frame.scrollTop}}>
    <ScrollViewContent layout={{alignItems:"center",paddingBottom:frame.scrollBottom+20}}>
      <View layout={{width:contentWidth}}>
        {frame.titleInContent ? <ScreenHeader title={t("sync.uploads_and_edits")} /> : null}
        {!openQueue?<Tap label={desktopSyncLabel(t)} onTap={()=>setOpen(null)} layout={{height:44,paddingHorizontal:16}}><Label role="body" color={palette.accent}>{desktopSyncLabel(t)}</Label></Tap>:null}
        {pendingQueue.length || !activity.entries.length ? <View layout={{paddingHorizontal:16,paddingVertical:16}}>
          <Label role="meta" color={palette.text2}>{pendingQueue.length ? (waiting?t("sync.waiting_for_wifi"):live?t("sync.connected"):t("sync.offline"))+" · "+t("count.queued",{count:formatCount(pendingQueue.length-failures)})+(failures?" · "+t("count.failed",{count:failures}):"") : activity.summary || t("sync.all_changes_synced")}</Label>
          {pendingQueue.some(e=>e.type==="upload")?<Label role="meta" color={palette.text2} marginTop={4}>{t("syncui.uploads")+" · "+formatBytes(pendingQueue.reduce((n,e)=>n+(e.type==="upload"?e.sizeBytes??0:0),0))}</Label>:null}
          {percent>=0 && percent<100?<ProgressBar value={percent/100}/>:null}
        </View> : null}
        {pendingQueue.length?<SettingsGroup><View layout={{paddingHorizontal:16}}>
          {pendingQueue.slice(0,limit).map(entry=><QueueRow key={entry.key} entry={entry} percent={entry.type==="upload"&&activePath===entry.payloadPath?percent:-1}/>)}
          {pendingQueue.length>limit?<GlassButton compact label={t("common.show_more")} onTap={()=>showMore(n=>n+40)}/>:null}
        </View></SettingsGroup>:null}
        <RecentChanges activity={activity}/>
        {live && pendingQueue.length>failures?<Tap label={t("sync.sync_now")} onTap={()=>void store.flushQueue()} layout={{height:52,paddingHorizontal:16,justifyContent:"center"}}><Label role="body" color={palette.accent}>{t("sync.sync_now")}</Label></Tap>:null}
      </View>
    </ScrollViewContent>
  </ScrollView>;

  return (
    <View layout={{ flex: 1 }}>
      <ScrollView key={open === "pair" ? "pair" : "settings"} contentInsetAdjustmentBehavior="never" layout={{ flex: 1,marginTop:frame.scrollTop }}>
        <ScrollViewContent layout={{ paddingTop: 0, paddingBottom: keyboard > 0 ? keyboard + insets.bottom + 24 : frame.scrollBottom + 20, alignItems: "center" }}>
          <View layout={{ width: contentWidth }}>
            {frame.titleInContent ? <ScreenHeader title={t("nav.settings")} /> : null}
            <View layout={{paddingHorizontal:16,paddingVertical:8}}>
              <SearchField value={query} onChange={search} placeholder={t("settings.search_settings")}/>
            </View>
            {noResults ? (
              <View layout={{ paddingHorizontal: 16, paddingVertical: 16 }}>
                <Label role="body" align="center" color={palette.text2}>{t("settings.no_matching_settings")}</Label>
              </View>
            ) : null}
            {match("library") ? <>
            <SectionTitle title={desktopSyncLabel(t)}/>
            {profiles.profiles?.length && profiles.switchProfile ? <SettingsGroup>
              {profiles.profiles.map((p, idx) => {
                const name = p.label || p.libraryName || p.serverUrl;
                const isLast = idx === profiles.profiles!.length - 1;
                return (
                  <View key={p.id} layout={{ minHeight: 52, flexDirection: "row", alignItems: "center" }}>
                    <View layout={{ flex: 1, minWidth: 0 }}>
                      <SettingsRow
                        last
                        title={name}
                        detail={(p.active ? t("syncui.current") + " · " : "") + p.serverUrl}
                        disabled={p.active || connectionStatus === "connecting"}
                        onTap={() => switchDesktop(p.id)}
                        variant="subtitle"
                      />
                    </View>
                    {profiles.removeProfile ? (
                      <Tap
                        label={t("confirm.delete_title", { name })}
                        haptic="warning"
                        disabled={connectionStatus === "connecting"}
                        onTap={async () => {
                          const confirmed = await choose(
                            t("confirm.delete_title", { name }),
                            [t("common.delete")],
                            t("common.delete"),
                          );
                          if (!confirmed) return;
                          await profiles.removeProfile?.(p.id);
                          show(t("toast.deleted_item", { name }));
                        }}
                        layout={{ width: 44, height: 44, marginRight: 8, alignItems: "center", justifyContent: "center" }}
                      >
                        <SvgIcon name="xmark" size={16} color={palette.text3} />
                      </Tap>
                    ) : null}
                    {!isLast ? <View layout={{ position: "absolute", height: 1, left: 16, bottom: 0, right: 0 }} style={{ background: css(palette.hair) }} /> : null}
                  </View>
                );
              })}
            </SettingsGroup> : null}
            {store.hasDesktop && !store.needsAccessCode && (connectionStatus==="error" || store.pairingNotSaved) ? <StatusBanner /> : null}
            {store.indexStatus ? (
              <View layout={{ paddingHorizontal: 16, paddingTop: 8 }}>
                <Label role="meta" color={palette.text2}>{store.indexStatus}</Label>
              </View>
            ) : null}
            {waiting && (store.pendingPinFolderIds.length || pendingQueue.some(e=>e.type==="upload")) ? (
              <View layout={{ paddingHorizontal: 16, paddingTop: 8 }}>
                <Label role="body" color={palette.text2}>{t("sync.waiting_for_wifi")}</Label>
              </View>
            ) : null}
            {percent>=0 ? <View layout={{paddingHorizontal:16,paddingVertical:10}}>
              <Label role="body" color={palette.text}>{t("syncui.uploading")+" · "+percent+"%"}</Label>
              <ProgressBar value={percent/100}/>
            </View>:null}
            {demoMode && inbox.length ? <SettingsGroup>
              <SettingsRow last title={inboxTitle} detail={inboxDetail} disabled={!!importing} onTap={()=>void review()}/>
            </SettingsGroup>:null}
            {demoMode || open === "pair" || !store.hasDesktop ? (
              <PairingOptions show={show} cancel={store.hasDesktop ? () => setOpen(null) : undefined}/>
            ) : (
              <>
                <View layout={{ marginHorizontal: 16, marginTop: 8, padding: 16 }} style={{ cornerRadius: 16, cornerCurve: "continuous", background: css(palette.row) }}>
                  <View layout={{ flexDirection: "row", alignItems: "center" }}>
                    <Dot color={dot} size={8} />
                    <View layout={{ width: 6 }} />
                    <View layout={{ flex: 1, flexShrink: 1, marginRight: 8 }}>
                      <Label role="meta" weight={600} oneLine color={palette.text2}>
                        {live ? t("sync.connected") : connectionStatus==="offline" ? t("sync.offline") : summary.short}
                      </Label>
                    </View>
                  </View>
                  {inbox.length?<Tap label={inboxTitle + ", " + inboxDetail} disabled={!!importing} onTap={()=>void review()} layout={{minHeight:50,flexDirection:"row",alignItems:"center"}}>
                    <RowText title={inboxTitle} detail={inboxDetail}/>
                  </Tap>:null}
                  <View layout={{ marginTop: 10 }}>
                    <Label role="title" oneLine color={palette.text}>
                      {alias || libraryStats.name || "Suzaku Desktop"}
                    </Label>
                    <Label role="meta" color={palette.text2} marginTop={4}>{[alias ? libraryStats.name : "",store.serverUrl].filter(Boolean).join(" · ")}</Label>
                    <Label role="meta" oneLine color={palette.text3} marginTop={2}>
                      {lastSyncedAt>0 ? t("syncui.synced_time", { time: formatAgo(lastSyncedAt) }) : live ? t("syncui.preparing_search") : t("syncui.waiting_first_sync")}
                    </Label>
                  </View>
                  <View layout={{ height: 1, marginVertical: 12 }} style={{ background: css(palette.hair) }} />
                  <View layout={{ flexDirection: "row", flexWrap: contentWidth < 375 ? "wrap" : "nowrap" }}>
                    <InlineStat half={contentWidth < 375} label={t("common.files")} value={compact(Math.max(libraryStats.totalItems, items.length))} />
                    <InlineStat half={contentWidth < 375} label={t("nav.folders")} value={compact(Math.max(libraryStats.folderCount, folders.length))} />
                    {libraryStats.totalTags!==undefined?<InlineStat half={contentWidth < 375} label={t("filter.tags")} value={compact(libraryStats.totalTags)} />:null}
                    <InlineStat half={contentWidth < 375} label={t("settings.cache")} value={cacheBytes === null ? "…" : formatBytes(cacheBytes)} />
                  </View>
                {libraryStats.totalItems > store.indexedFiles && live ? <View layout={{gap:6,paddingTop:14}}>
                  <Label role="meta" color={palette.text2}>{t("syncui.offline_index")+" · "+t("count.of_total",{current:formatCount(store.indexedFiles),total:formatCount(libraryStats.totalItems)})}</Label>
                  <ProgressBar value={store.indexedFiles/libraryStats.totalItems}/>
                </View>:null}
                </View>

                <SectionTitle title={t("sync.connection")} />
                <SettingsGroup>
                <SettingsRow title={live?t("sync.sync_now"):t("sync.reconnect")} detail={t("count.pending",{count:pendingQueue.length})}
                  disabled={connectionStatus==="connecting"} onTap={()=>void (live?store.syncNow():store.connect())}/>
                <SettingsRow title={t("sync.desktop_name")} detail={alias||t("sync.automatic")} onTap={()=>{write(alias);setNaming(!naming);}}/>
                {naming?<View layout={{paddingHorizontal:16,paddingVertical:12,gap:10}}>
                  <Field value={draft} onChange={v=>write(v.slice(0,64))} placeholder={libraryStats.name||t("sync.desktop_name")} inset/>
                  <Label role="meta" color={palette.text2}>{t("syncui.desktop_name_hint")}</Label>
                  <GlassButton compact label={t("common.done")} onTap={()=>{
                    storage.set(aliasKey,draft.trim());rename(draft.trim());setNaming(false);void dismissKeyboard();
                  }}/>
                </View>:null}
                <SettingsRow title={t("sync.measure_performance")} variant="subtitle" onTap={() => void diagnostics().then(setProbe)}
                  detail={probe ? probe+"\n"+t("syncui.files_indexed", {count:formatCount(store.indexedFiles)}) : t("syncui.startup_and_memory")} />
                <SettingsRow title={t("sync.pair_another_desktop")} onTap={() => setOpen("pair")} />
                <SettingsRow last title={t("sync.switch_to_sample")} onTap={store.useDemo} />
                </SettingsGroup>
              </>
            )}
            </> : null}
            <Preferences match={match}/>
            {match("offline") ? <>
                <SectionTitle title={t("sync.offline_cache_transfers")} />
                <SettingsGroup>
                <SettingsRow title={t("sync.pinned_folders")} detail={pinned.length === 0 ? t("common.none") : `${pinned.length} · ${t("count.files",{count:formatCount(pinnedFiles)})}`}
                  onTap={() => toggle("pinned")} />
                {open === "pinned" ? (
                  <Expand id="pinned">
                    {pinned.length === 0 ? (
                      <Label role="body" lines={3} color={palette.text2}>
                        {t("syncui.no_pinned_folders_hint")}
                      </Label>
                    ) : pinned.map((entry) => (
                      <View key={entry.id} layout={{ flexDirection: "row", alignItems: "center", minHeight: 44 }}>
                        <View layout={{ flex: 1, marginRight: 8 }}>
                          <Label role="body" oneLine color={palette.text}>
                            {entry.name}
                          </Label>
                          <Label role="meta" color={palette.text2} oneLine>{store.pinProgress?.folderId===entry.id ?
                            t("count.of_total",{current:store.pinProgress.done,total:store.pinProgress.total})+" · "+formatBytes(store.pinProgress.bytes) :
                            (store.pendingPinFolderIds.includes(entry.id)?t("syncui.waiting"):t("count.files",{count:formatCount(entry.files)}))+" · "+formatBytes(store.pinnedBytes(entry.id))}</Label>
                          {store.pinProgress?.folderId===entry.id?<ProgressBar value={store.pinProgress.done/Math.max(1,store.pinProgress.total)}/>:null}
                        </View>
                        {(() => {
                          const activeDownload = store.pinProgress?.folderId === entry.id;
                          const busy = busyPinId === entry.id;
                          const actionText = busy ? (activeDownload ? t("syncui.cancelling") : t("syncui.removing")) : activeDownload ? t("common.cancel") : t("sync.unpin");
                          return (
                            <Tap label={activeDownload ? t("syncui.cancel_folder", { name: entry.name }) : t("syncui.unpin_folder", { name: entry.name })} disabled={busy} onTap={() => void removePin(entry, activeDownload)} layout={{ minHeight: 44, paddingHorizontal: 8, justifyContent: "center" }}>
                              <Label role="meta" weight={600} oneLine color={activeDownload ? palette.danger : palette.text2}>
                                {actionText}
                              </Label>
                            </Tap>
                          );
                        })()}
                      </View>
                    ))}
                  </Expand>
                ) : null}

                <SettingsRow title={t("sync.uploads_and_edits")} onTap={openQueue??(()=>toggle("queue"))}
                  detail={failures ? t("count.failed",{count:failures}) : pendingQueue.length === 0 ? (activity.summary ? t("syncui.review") : t("sync.all_synced")) : t("count.queued",{count:pendingQueue.length})} />
                <View layout={{paddingHorizontal:16,minHeight:52,flexDirection:"row",alignItems:"center"}}>
                  <View layout={{position:"absolute",height:1,left:16,bottom:0,right:0}} style={{background:css(palette.hair)}}/>
                  <View layout={{flex:1}}><Label role="body" color={palette.text}>{t("sync.wifi_only")}</Label></View>
                  <Toggle label={t("sync.wifi_only")} value={wifi} onChange={value=>{setWifi(value);wifiOnly(value);storage.set("cache/wifi",value?"yes":"no");}}/>
                </View>
                <Menu title={t("sync.offline_storage_limit")} choices={names} selected={names[sizes.indexOf(Math.round(budget*1024**3/1e9))]}
                  onPick={label=>{
                    const gb=sizes[names.indexOf(label)];
                    if(gb===undefined)return;
                    const next=gb*1e9/1024**3;
                    storage.set("cache/limitGiB",String(next));setBudget(next);
                  }} layout={{minHeight:64,flexDirection:"row",paddingHorizontal:16,alignItems:"center",gap:8}}>
                  <View layout={{flex:1}}>
                    <Label role="body" color={palette.text}>{t("sync.offline_storage_limit")}</Label>
                    {cacheBytes!==null?<Label role="meta" color={palette.text2}>{t("syncui.using_storage", {size:formatBytes(cacheBytes)})}</Label>:null}
                  </View>
                  <Label role="meta" color={palette.text2}>{budget?Math.round(budget*1024**3/1e9)+" GB":t("sync.unlimited")}</Label>
                  <SvgIcon name="chevron-down" size={14} color={palette.text2}/>
                  <View layout={{position:"absolute",height:1,left:16,bottom:0,right:0}} style={{background:css(palette.hair)}}/>
                </Menu>
                <SettingsRow last title={t("sync.clear_disk_cache")} variant="danger" onTap={() => void clear()} />
                </SettingsGroup>
            </> : null}
            {match("backup") ? (
              <CameraBackupSection
                key={store.backupDestination?.scope ?? store.serverUrl}
                show={show}
              />
            ) : null}
            {match("plugins") ? <>
              <SectionTitle title={t("settings.plugins")} />
              <PluginsGroup show={show} />
            </> : null}
            <View layout={{ height: 24 }} />
          </View>
        </ScrollViewContent>
      </ScrollView>
      {toast}
    </View>
  );
}

function failureReasonKey(reason: CameraBackupFailureReason): TranslationKey {
  switch (reason) {
    case "too_large": return "backup.reason_too_large";
    case "storage_full": return "backup.reason_storage_full";
    case "read_error": return "backup.reason_read_error";
    case "auth": return "backup.reason_auth";
    case "library_changed": return "backup.reason_library_changed";
    case "network": return "backup.reason_network";
    case "server_rejected": return "backup.reason_server_rejected";
    default: return "backup.reason_unknown";
  }
}

/** Camera-roll automatic background backup configuration and live counts. */
function CameraBackupSection({
  show,
}: {
  readonly show: (text: string) => void;
}) {
  const t = useT();
  const { palette } = useTheme();
  const store = usePhoenix();
  const destination = store.backupDestination;
  const paired = !!destination;
  const [offlineEnabled, setOfflineEnabled] = useState(() => !paired && !store.demoMode && savedCameraBackupEnabled(store.serverUrl));
  const [config, setConfig] = useState<CameraBackupConfig>(() => loadCameraBackupConfig(destination));
  const [permission, setPermission] = useState<CameraBackupPermissionStatus>("not_determined");
  const [albums, setAlbums] = useState<CameraBackupAlbum[]>([]);
  const [albumsOpen, setAlbumsOpen] = useState(false);
  const [tagsOpen, setTagsOpen] = useState(false);
  const [tagsDraft, setTagsDraft] = useState(() => config.tags.join(", "));
  const [scanning, setScanning] = useState(false);
  const [summary, setSummary] = useState<CameraBackupSummary>(emptySummary);
  const [pausedReason, setPausedReason] = useState<"wifi" | "charging" | null>(null);
  const [failureReasons, setFailureReasons] = useState<Readonly<Partial<Record<CameraBackupFailureReason, number>>>>({});
  const [recentFailures, setRecentFailures] = useState<readonly CameraBackupFailedItem[]>([]);
  const [lastError, setLastError] = useState<CameraBackupLastError | null>(null);
  const [diagnosticsOpen, setDiagnosticsOpen] = useState(false);
  const monitorRef = useRef<ReturnType<typeof startCameraBackupStatusMonitor> | null>(null);
  const manualRunsInFlightRef = useRef(0);
  const runSeqRef = useRef(0);

  const applyStatus = useCallback((status: CameraBackupStatus) => {
    setSummary(status.summary);
    setPausedReason(status.pausedReason);
    setScanning(status.running || manualRunsInFlightRef.current > 0);
    setFailureReasons(status.failureReasons);
    setRecentFailures(status.recentFailures);
    setLastError(status.lastError);
    if (status.summary.failed === 0 && status.recentFailures.length === 0 && status.lastError === null) {
      setDiagnosticsOpen(false);
    }
  }, []);

  const refreshPermissionAndAlbums = useCallback(async (request: boolean) => {
    const status = await cameraBackupPermission(request);
    setPermission(status);
    if (status === "authorized" || status === "limited") {
      setAlbums(await cameraBackupAlbums());
    }
    return status;
  }, []);

  useEffect(() => {
    if (config.enabled && permission === "not_determined") void refreshPermissionAndAlbums(false);
  }, [config.enabled, permission, refreshPermissionAndAlbums]);

  const persist = (next: CameraBackupConfig) => {
    if (!saveCameraBackupConfig(destination, next)) {
      show(t("backup.pair_required"));
      return false;
    }
    runSeqRef.current += 1;
    setConfig(next);
    return true;
  };

  useEffect(() => {
    if (!destination || !config.enabled) {
      monitorRef.current?.stop();
      monitorRef.current = null;
      return;
    }
    const monitor = startCameraBackupStatusMonitor(destination.scope, applyStatus, {
      isActive: () => manualRunsInFlightRef.current > 0,
    });
    monitorRef.current = monitor;
    return () => {
      monitor.stop();
      if (monitorRef.current === monitor) monitorRef.current = null;
    };
  }, [destination, config, applyStatus]);

  useEffect(() => () => { runSeqRef.current += 1; }, [destination]);

  useEffect(() => {
    if (!paired || (!config.enabled && permission !== "limited" && permission !== "denied")) return;
    let subscription: { remove(): void } | null = null;
    try {
      subscription = Application.addOnStateChangedListener((state) => {
        if (state !== "active") return;
        void refreshPermissionAndAlbums(false);
        if (destination && config.enabled) void monitorRef.current?.refresh();
      });
    } catch {
      // Application lifecycle events are only available in the native runtime.
    }
    return () => {
      subscription?.remove();
    };
  }, [paired, config.enabled, permission, destination, refreshPermissionAndAlbums]);

  const onOpenSettings = async () => {
    void triggerHaptic("selection");
    const opened = await openAppSettings();
    if (!opened) show(t("backup.open_settings_failed"));
  };

  const runPass = async (manual = false, effectiveConfig: CameraBackupConfig = config) => {
    if (!destination || !store.isCurrentSession() || !effectiveConfig.enabled || effectiveConfig.albumIds.length === 0) return;
    let perm = await refreshPermissionAndAlbums(false);
    if (perm === "not_determined" && manual) {
      perm = await refreshPermissionAndAlbums(true);
    }
    if (perm !== "authorized" && perm !== "limited") {
      if (manual) show(t("backup.permission_denied"));
      return;
    }
    if (!store.isCurrentSession()) return;
    const runId = ++runSeqRef.current;
    const runScope = destination.scope;
    manualRunsInFlightRef.current += 1;
    setScanning(true);
    monitorRef.current?.markActive();
    let ok = false;
    let threw = false;
    try {
      ok = await runCameraBackup(runScope);
    } catch {
      threw = true;
    } finally {
      manualRunsInFlightRef.current = Math.max(0, manualRunsInFlightRef.current - 1);
    }
    const status = await (monitorRef.current?.refresh() ?? readCameraBackupStatus(runScope)).catch(() => null);
    if (status) applyStatus(status);
    else setScanning(false);
    // Skip stale toasts if the user changed settings, disabled backup, or switched libraries mid-run.
    if (!manual || runSeqRef.current !== runId || !store.isCurrentSession()) return;
    if (threw || !status) {
      show(t("backup.run_failed"));
      return;
    }
    if (status.pausedReason === "wifi") {
      show(t("backup.paused_wifi"));
    } else if (status.pausedReason === "charging") {
      show(t("backup.paused_charging"));
    } else if (ok && status.summary.failed === 0) {
      show(t("backup.run_complete"));
    } else if (!ok && status.running) {
      // Another pass (e.g. background WorkManager/BGProcessing) already owns the scanner lock.
      return;
    } else if (status.summary.failed > 0) {
      setDiagnosticsOpen(true);
      show(t("backup.run_failed_count", { count: formatCount(status.summary.failed) }));
    } else if (status.lastError) {
      setDiagnosticsOpen(true);
      show(t(failureReasonKey(status.lastError.reason)));
    } else {
      show(t("backup.run_failed"));
    }
  };

  const onToggleEnabled = async (nextEnabled: boolean) => {
    void triggerHaptic("selection");
    if (!paired && !nextEnabled && offlineEnabled && store.isCurrentSession()) {
      disableCameraBackupOffline(store.serverUrl);
      setOfflineEnabled(false);
      return;
    }
    if (!paired) {
      show(t("backup.pair_required"));
      return;
    }
    if (!nextEnabled) {
      persist({ ...config, enabled: false });
      setPausedReason(null);
      return;
    }
    const status = await refreshPermissionAndAlbums(true);
    if (status !== "authorized" && status !== "limited") {
      persist({ ...config, enabled: false });
      show(t("backup.permission_denied"));
      return;
    }
    const nextConfig = { ...config, enabled: true };
    if (!store.isCurrentSession() || !persist(nextConfig)) return;
    if (nextConfig.albumIds.length === 0) {
      setAlbumsOpen(true);
    } else {
      void runPass(false, nextConfig);
    }
  };

  const toggleAlbum = (albumId: string) => {
    void triggerHaptic("selection");
    const exists = config.albumIds.includes(albumId);
    const nextIds = exists
      ? config.albumIds.filter((id) => id !== albumId)
      : [...config.albumIds, albumId];
    const nextConfig = { ...config, albumIds: nextIds };
    // Persist selection without immediately auto-starting backup before destination folder/tags are confirmed.
    persist(nextConfig);
  };

  const folderOptions = useMemo(() => {
    const rootLabel = t("backup.library_root");
    const { choices, byLabel } = disambiguateFolderLabels(store.folders, store.folders, new Set([rootLabel]));
    const names = [rootLabel, ...choices.map((entry) => entry.label)];
    const ids: Array<string | null> = [null, ...choices.map((entry) => entry.folder.id)];
    const idByLabel = new Map<string, string | null>([[rootLabel, null]]);
    for (const [label, folder] of byLabel) idByLabel.set(label, folder.id);
    const selectedIndex = Math.max(0, ids.indexOf(config.folderId));
    return { names, ids, idByLabel, selectedIndex };
  }, [store.folders, config.folderId, t]);

  const selectedAlbumNames = albums
    .filter((a) => config.albumIds.includes(a.id))
    .map((a) => a.title);
  const albumsDetail =
    config.albumIds.length === 0
      ? t("backup.no_albums_selected")
      : selectedAlbumNames.length > 0
        ? selectedAlbumNames.join(", ")
        : formatCount(config.albumIds.length);

  const groupedReasons = useMemo(() => {
    return (Object.entries(failureReasons) as Array<[CameraBackupFailureReason, number]>)
      .filter(([, count]) => count > 0)
      .sort((a, b) => b[1] - a[1]);
  }, [failureReasons]);
  const hasFailures = summary.failed > 0 || recentFailures.length > 0 || lastError !== null;
  const showDeniedWhileDisabled = paired && !config.enabled && permission === "denied";

  return (
    <>
      <SectionTitle title={t("backup.section_title")} />
      <SettingsGroup>
        <SettingToggle
          title={t("backup.enable")}
          value={paired ? config.enabled : offlineEnabled}
          change={(next) => void onToggleEnabled(next)}
          last={!paired || (!config.enabled && !showDeniedWhileDisabled)}
        />
        {showDeniedWhileDisabled ? (
          <View layout={{ paddingHorizontal: 16, paddingVertical: 12, gap: 10 }}>
            <Label role="meta" lines={3} color={palette.danger}>
              {t("backup.permission_denied")}
            </Label>
            <GlassButton compact label={t("backup.open_settings")} onTap={() => void onOpenSettings()} />
          </View>
        ) : null}
        {!paired || !config.enabled ? null : (
          <>
            {permission === "limited" ? (
              <Expand id="backup-limited">
                <View layout={{ gap: 10 }}>
                  <Label role="meta" lines={3} color={palette.warn}>
                    {t("backup.permission_limited")}
                  </Label>
                  <GlassButton compact label={t("backup.open_settings")} onTap={() => void onOpenSettings()} />
                </View>
              </Expand>
            ) : null}
            {permission === "denied" ? (
              <Expand id="backup-denied">
                <View layout={{ gap: 10 }}>
                  <Label role="meta" lines={3} color={palette.danger}>
                    {t("backup.permission_denied")}
                  </Label>
                  <GlassButton compact label={t("backup.open_settings")} onTap={() => void onOpenSettings()} />
                </View>
              </Expand>
            ) : null}
            {config.enabled && config.albumIds.length === 0 ? (
              <Expand id="backup-select-hint">
                <Label role="meta" lines={2} color={palette.text2}>
                  {t("backup.select_album_hint")}
                </Label>
              </Expand>
            ) : null}
            <SettingsRow
              title={t("backup.albums")}
              detail={albumsDetail}
              onTap={() => {
                void triggerHaptic("selection");
                if (!albumsOpen && (permission === "authorized" || permission === "limited")) {
                  void refreshPermissionAndAlbums(false);
                } else if (!albumsOpen && permission === "not_determined") {
                  void refreshPermissionAndAlbums(true);
                }
                setAlbumsOpen((open) => !open);
              }}
            />
            {albumsOpen ? (
              <Expand id="backup-albums">
                {albums.length === 0 ? (
                  <Label role="body" lines={2} color={palette.text2}>
                    {t("backup.no_albums_found")}
                  </Label>
                ) : (
                  albums.map((album) => {
                    const selected = config.albumIds.includes(album.id);
                    return (
                      <Tap
                        key={album.id}
                        label={`${album.title}, ${formatCount(album.count)}`}
                        onTap={() => toggleAlbum(album.id)}
                        layout={{ flexDirection: "row", alignItems: "center", minHeight: 44, gap: 10 }}
                      >
                        <View layout={{ flex: 1 }}>
                          <Label role="body" oneLine color={palette.text}>
                            {album.title}
                          </Label>
                          <Label role="meta" oneLine color={palette.text2}>
                            {t("count.files", { count: formatCount(album.count) })}
                          </Label>
                        </View>
                        <Toggle label={album.title} value={selected} onChange={() => toggleAlbum(album.id)} />
                      </Tap>
                    );
                  })
                )}
              </Expand>
            ) : null}
            <SettingToggle
              title={t("sync.wifi_only")}
              value={config.wifiOnly}
              change={(next) => {
                persist({ ...config, wifiOnly: next });
              }}
            />
            <SettingToggle
              title={t("backup.charging_only")}
              value={config.chargingOnly}
              change={(next) => {
                persist({ ...config, chargingOnly: next });
              }}
            />
            <Menu
              title={t("backup.destination_folder")}
              choices={folderOptions.names}
              selected={folderOptions.names[folderOptions.selectedIndex]}
              onPick={(label) => {
                if (!folderOptions.idByLabel.has(label)) return;
                const folderId = folderOptions.idByLabel.get(label) ?? null;
                persist({ ...config, folderId });
              }}
              layout={{ minHeight: 52, paddingHorizontal: 16, flexDirection: "row", alignItems: "center", gap: 6 }}
            >
              <View layout={{ flex: 1 }}>
                <Label role="body" color={palette.text}>{t("backup.destination_folder")}</Label>
              </View>
              <Label role="meta" weight={500} color={palette.text2}>
                {folderOptions.names[folderOptions.selectedIndex] ?? t("backup.library_root")}
              </Label>
              <SvgIcon name="chevron-down" size={13} color={palette.text3} />
              <View layout={{ position: "absolute", height: 1, left: 16, bottom: 0, right: 0 }} style={{ background: css(palette.hair) }} />
            </Menu>
            <SettingsRow
              title={t("backup.tags")}
              detail={config.tags.length > 0 ? config.tags.join(", ") : t("common.none")}
              onTap={() => {
                setTagsDraft(config.tags.join(", "));
                setTagsOpen((open) => !open);
              }}
            />
            {tagsOpen ? (
              <Expand id="backup-tags">
                <View layout={{ gap: 10 }}>
                  <Field
                    value={tagsDraft}
                    onChange={setTagsDraft}
                    placeholder={t("backup.tags_placeholder")}
                    inset
                  />
                  <Label role="meta" color={palette.text2}>
                    {t("backup.tags_hint")}
                  </Label>
                  <GlassButton
                    compact
                    label={t("common.done")}
                    onTap={() => {
                      persist({ ...config, tags: normalizeBackupTags(tagsDraft) });
                      setTagsOpen(false);
                      void dismissKeyboard();
                    }}
                  />
                </View>
              </Expand>
            ) : null}
            <View layout={{ paddingHorizontal: 16, paddingVertical: 12, gap: 8 }}>
              <View layout={{ flexDirection: "row", gap: 8 }}>
                <InlineStat label={t("backup.status_backed_up")} value={formatCount(summary.backedUp)} />
                <InlineStat label={t("backup.status_pending")} value={formatCount(summary.pending)} />
                <InlineStat label={t("backup.status_skipped")} value={formatCount(summary.skipped)} />
                {hasFailures ? (
                  <Tap
                    label={`${t("backup.status_failed")}, ${formatCount(summary.failed)}, ${t("backup.inspect_failed")}`}
                    haptic="selection"
                    onTap={() => setDiagnosticsOpen((open) => !open)}
                    layout={{ flex: 1 }}
                  >
                    <View layout={{ flexDirection: "row", alignItems: "center", gap: 4 }}>
                      <Label role="body" weight={600} oneLine color={palette.danger}>
                        {formatCount(summary.failed)}
                      </Label>
                      <SvgIcon name={diagnosticsOpen ? "chevron-down" : "chevron-right"} size={12} color={palette.danger} />
                    </View>
                    <Label role="meta" oneLine color={palette.danger} marginTop={1}>
                      {t("backup.status_failed")}
                    </Label>
                  </Tap>
                ) : (
                  <InlineStat label={t("backup.status_failed")} value={formatCount(summary.failed)} />
                )}
              </View>
              {pausedReason ? (
                <Label role="meta" color={palette.warn}>
                  {pausedReason === "wifi" ? t("backup.paused_wifi") : t("backup.paused_charging")}
                </Label>
              ) : null}
              <View layout={{ position: "absolute", height: 1, left: 16, bottom: 0, right: 0 }} style={{ background: css(palette.hair) }} />
            </View>
            {diagnosticsOpen && hasFailures ? (
              <Expand id="backup-diagnostics">
                <View layout={{ gap: 10 }}>
                  <Label role="meta" weight={600} color={palette.text}>
                    {t("backup.diagnostics_title")}
                  </Label>
                  {groupedReasons.length > 0 ? (
                    <View layout={{ gap: 6 }}>
                      {groupedReasons.map(([reason, count]) => (
                        <View key={reason} layout={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
                          <View layout={{ flex: 1 }}>
                            <Label role="meta" lines={2} color={palette.text2}>
                              {t(failureReasonKey(reason))}
                            </Label>
                          </View>
                          <Label role="meta" weight={600} oneLine color={palette.danger}>
                            {formatCount(count)}
                          </Label>
                        </View>
                      ))}
                    </View>
                  ) : lastError ? (
                    <Label role="meta" lines={2} color={palette.danger}>
                      {t(failureReasonKey(lastError.reason))}
                    </Label>
                  ) : null}
                  {recentFailures.length > 0 ? (
                    <View layout={{ gap: 6 }}>
                      <Label role="meta" weight={600} color={palette.text3}>
                        {t("backup.recent_failures")}
                      </Label>
                      {recentFailures.map((item) => (
                        <View key={item.id} layout={{ gap: 1 }}>
                          <Label role="body" oneLine color={palette.text}>
                            {item.label}
                          </Label>
                          <Label role="meta" oneLine color={palette.text2}>
                            {t(failureReasonKey(item.reason))}
                          </Label>
                        </View>
                      ))}
                    </View>
                  ) : null}
                  <GlassButton
                    compact
                    disabled={scanning || config.albumIds.length === 0}
                    label={scanning ? t("backup.scanning") : t("backup.retry_failed")}
                    onTap={() => void runPass(true)}
                  />
                </View>
              </Expand>
            ) : null}
            <SettingsRow
              last
              title={scanning ? t("backup.scanning") : t("backup.scan_now")}
              disabled={scanning || !config.enabled || config.albumIds.length === 0}
              onTap={() => void runPass(true)}
            />
          </>
        )}
      </SettingsGroup>
    </>
  );
}

/** A connection draft stays local until Connect. Typing cannot swap the library
 * under the sidebar or attach a saved access code to a discovered desktop. */
function PairingOptions({ show, cancel }: { show: (text: string) => void; cancel?: () => void }) {
  const t = useT();
  const { palette } = useTheme();
  const store = usePhoenix();
  const recovering = !store.demoMode && (!store.hasDesktop || store.needsAccessCode) && !!store.serverUrl;
  const [manual, setManual] = useState(recovering);
  const [address, setAddress] = useState(recovering ? store.serverUrl : "");
  const [code, setCode] = useState("");
  const [nearby, setNearby] = useState<Awaited<ReturnType<typeof scanDesktops>>>([]);
  const [searching, setSearching] = useState(false);
  const [searched, setSearched] = useState(false);
  const [discoveryError, setDiscoveryError] = useState("");
  const busy = useRef(false);
  const pairing = useRef(false);
  const connecting = store.connectionStatus === "connecting";
  const qr = useQrPairing(show, () => setManual(true));
  const scan = async () => {
    if (busy.current || connecting) return;
    busy.current = true;
    setSearching(true);
    setDiscoveryError("");
    try { setNearby(await scanDesktops()); }
    catch (error) {
      setNearby([]);
      setDiscoveryError(error instanceof Error ? error.message : tr("syncui.discovery_unavailable"));
    } finally { busy.current = false; setSearching(false); setSearched(true); }
  };
  const connect = async () => {
    if (connecting || pairing.current) return;
    const url = normalizeServerUrl(address);
    if (!url) { show(tr("syncui.enter_address_port")); return; }
    pairing.current = true;
    void dismissKeyboard();
    try { await store.applyPairing({ url, token: code.trim() }); }
    finally { pairing.current = false; }
  };
  const closeManual = () => {
    void dismissKeyboard();
    setCode("");
    setManual(false);
  };
  return <View layout={{paddingHorizontal:16,paddingTop:6}}>
    <View layout={{minHeight:44,flexDirection:"row",alignItems:"center",gap:8}}>
      <View layout={{flex:1}}>
        <Label role="title" weight={600} color={palette.text}>{manual ? t("settings.connect_manually") : t("settings.pair_a_desktop")}</Label>
      </View>
      {manual || cancel ? <Tap label={manual ? t("syncui.other_pairing_options") : t("common.cancel")} onTap={manual ? closeManual : () => cancel?.()}
        layout={{height:44,minWidth:52,alignItems:"flex-end",justifyContent:"center"}}>
        <Label role="meta" weight={600} color={palette.accent}>{manual ? t("syncui.other_options") : t("common.cancel")}</Label>
      </Tap> : null}
    </View>
    {store.connectionStatus === "error" && <Label role="meta" weight={600} color={palette.danger}>
      {store.needsAccessCode ? t("syncui.enter_code_to_resume") : store.connectionMessage}
    </Label>}
    {manual ? <>
      <Label role="body" color={palette.text2}>{t("syncui.manual_hint")}</Label>
      <View layout={{marginTop:20,gap:8}}>
        <Label role="meta" weight={600} color={palette.text2}>{t("syncui.desktop_address")}</Label>
        <Field address inset value={address} onChange={value => {
          if (code && address && address.trim() !== value.trim()) setCode("");
          setAddress(value);
        }} placeholder={t("syncui.address_and_port")}/>
        <Label role="meta" weight={600} color={palette.text2} marginTop={6}>
          {code ? t("syncui.access_code") + " · " + t("syncui.characters", { count: code.trim().length }) : t("syncui.access_code")}
        </Label>
        <SecretField value={code} onChange={setCode} placeholder={store.needsAccessCode ? t("syncui.access_code") : t("syncui.optional")}/>
        <View layout={{marginTop:8}}>
          <GlassButton primary disabled={connecting || !address.trim()} label={connecting ? t("sync.connecting") : t("common.connect")} onTap={() => void connect()}/>
        </View>
      </View>
    </> : <>
      <Label role="body" color={palette.text2}>{t("syncui.scan_hint")}</Label>
      <View layout={{marginTop:18,marginBottom:8}}>
        <Tap label={t("settings.scan_qr_code")} haptic="selection" onTap={() => { if (!connecting) void qr.scan(); }}
          layout={{minHeight:52,flexDirection:"row",alignItems:"center",justifyContent:"center",gap:9,paddingHorizontal:16}}
          style={{cornerRadius:26,cornerCurve:"continuous",background:css(palette.accentFill),opacity:connecting || qr.scanning ? 0.6 : 1}}>
          <SvgIcon name="qrcode" color={palette.onAccent} size={23}/>
          <Label role="body" weight={600} oneLine color={palette.onAccent}>{connecting ? t("sync.connecting") : qr.scanning ? t("syncui.opening_scanner") : t("settings.scan_qr_code")}</Label>
        </Tap>
      </View>
      <PasteLink onLink={link => {
        if (!connecting && !store.submitPairingUri(link.trim())) show(tr("syncui.enter_valid_link"));
      }}/>
      <View layout={{marginTop:16,overflow:"hidden"}} style={{cornerRadius:16,cornerCurve:"continuous",background:css(palette.row)}}>
        <Tap label={t("settings.nearby_desktops")} onTap={() => void scan()}
          layout={{minHeight:60,paddingHorizontal:16,flexDirection:"row",alignItems:"center",gap:12}}>
          <SvgIcon name="search" size={20} color={palette.text2}/>
          <View layout={{flex:1}}><Label role="body" weight={500} color={palette.text}>{t("settings.nearby_desktops")}</Label></View>
          <Label role="meta" weight={600} color={palette.accent}>{searching ? t("syncui.looking") : searched ? t("common.refresh") : t("common.find")}</Label>
        </Tap>
        {searched && !searching && !nearby.length ? <View layout={{paddingHorizontal:16,paddingBottom:14}}>
          <Label role="meta" color={palette.text2}>{discoveryError || t("syncui.no_desktops_found")}</Label>
        </View> : null}
        {nearby.map(d => <Tap key={d.url} onTap={() => {
          setAddress(d.url); setCode(""); setManual(true);
        }} layout={{minHeight:60,paddingLeft:48,paddingRight:16,justifyContent:"center"}}>
          <Label role="body" color={palette.text}>{storage.getString("desktop/name/"+d.url) || d.name}</Label>
          <Label role="meta" color={palette.text2}>{d.url}</Label>
        </Tap>)}
        <View layout={{marginLeft:48,height:1}} style={{background:css(palette.hair)}}/>
        <Tap label={t("settings.connect_manually")} onTap={() => setManual(true)}
          layout={{minHeight:68,paddingHorizontal:16,flexDirection:"row",alignItems:"center",gap:12}}>
          <SvgIcon name="server" size={20} color={palette.text2}/>
          <View layout={{flex:1,gap:3}}>
            <Label role="body" weight={500} color={palette.text}>{t("settings.connect_manually")}</Label>
            <Label role="meta" color={palette.text3}>{t("syncui.address_and_code")}</Label>
          </View>
          <SvgIcon name="chevron-right" size={15} color={palette.text3}/>
        </Tap>
      </View>
    </>}
    {recovering && !connecting ? <Tap label={t("sync.switch_to_sample")} onTap={store.useDemo} layout={{minHeight:48,justifyContent:"center",alignItems:"center"}}>
      <Label role="meta" weight={500} color={palette.accent}>{t("sync.switch_to_sample")}</Label>
    </Tap> : null}
  </View>;
}

function PasteLink({onLink}:{onLink:(text:string)=>void}) {
  const t = useT();
  const { locale } = useLocale();
  const ref=useRef<import("nitro-ui-renderer").ViewRef>(null);
  const listener=useRef(onLink);
  listener.current=onLink;
  const {palette}=useTheme();
  useLayoutEffect(()=>{
    const host=ref.current;
    if(!host)return;
    configurePaste(host,value=>listener.current(value));
    return ()=>configurePaste(host);
  },[locale]);
  return <View layout={{height:48,flexDirection:"row",alignItems:"center"}}>
    <View layout={{flex:1}}><Label role="body" color={palette.text}>{t("settings.pairing_link")}</Label></View>
    {/* The native button draws its own label, which is longer in most other languages. */}
    <View ref={ref} layout={{width:locale==="en"?130:168,height:44}}/>
  </View>;
}
