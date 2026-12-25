// Mobile plugin framework. Plugins are compiled into the app: App Store guideline 2.5.2 forbids
// downloading executable code, so nothing here loads code from a server. The manifest is plain
// data (id, version, capabilities, settings schema) so the desktop could one day mirror which
// plugins are enabled (`exportState` / `importState`), but only the enable flag and the settings
// values would travel, never code.
//
// This file has no UI and no native imports; it runs under Node for the tests.

import { tr } from "../i18n/core.ts";

export type PluginCapability = "player-overlay" | "item-actions" | "settings-panel" | "background-service";

export const CAPABILITIES: readonly PluginCapability[] = ["player-overlay", "item-actions", "settings-panel", "background-service"];

interface FieldBase {
  /** Storage key inside the plugin. Letters, digits, `.`/`_`/`-`. */
  readonly key: string;
  readonly label: string;
  readonly help?: string;
}
export type SettingField =
  | (FieldBase & { readonly kind: "toggle"; readonly default: boolean })
  | (FieldBase & { readonly kind: "number"; readonly default: number; readonly min: number; readonly max: number; readonly step: number; readonly unit?: string })
  | (FieldBase & { readonly kind: "choice"; readonly default: string; readonly options: readonly { readonly value: string; readonly label: string }[] })
  | (FieldBase & { readonly kind: "text"; readonly default: string; readonly placeholder?: string })
  /** Kept in the Keychain / Keystore-backed secret store, never in the key-value store, never logged. */
  | (FieldBase & { readonly kind: "secret"; readonly placeholder?: string });

export type SettingValue = boolean | number | string;
export type SettingsValues = Readonly<Record<string, SettingValue>>;

export interface PluginManifest {
  /** Stable id, lower-case letters, digits and dashes. */
  readonly id: string;
  readonly name: string;
  readonly description: string;
  /** Semver `major.minor.patch`. */
  readonly version: string;
  readonly capabilities: readonly PluginCapability[];
  readonly settings: readonly SettingField[];
  /** Whether the plugin starts enabled on a fresh install. Defaults to false (opt-in). */
  readonly defaultEnabled?: boolean;
}

/** What a plugin knows about an item when the app asks for its actions or starts a player. */
export interface ItemRef {
  readonly id: string;
  readonly name: string;
  readonly kind: string;
  readonly folderIds?: readonly string[];
}

export interface PluginAction {
  readonly id: string;
  readonly label: string;
  readonly icon?: string;
  /** May resolve a short result message that the app shows as a toast. */
  run(): void | string | Promise<void | string>;
}

/** Position and state reported by the native player. */
export interface PlayerEvent {
  readonly type: "state" | "tick" | "closed";
  readonly state: "playing" | "paused" | "buffering" | "ended";
  readonly positionMs: number;
  readonly rate: number;
  readonly durationMs: number;
  /** Wall clock (epoch ms) when the position was sampled. */
  readonly wall: number;
}

/** A line of text and chips the native player draws over the video, above its own controls. */
export interface PlayerHud {
  /** Heatmap buckets 0..1, drawn along the seek bar. Empty hides it. */
  readonly heat: readonly number[];
  readonly status: string;
  readonly chips: readonly { readonly id: string; readonly label: string; readonly on?: boolean }[];
}

export interface PlayerContext {
  readonly inline?: boolean;
  readonly item: ItemRef;
  /** The video being played is stored on this phone (a pinned original). */
  readonly offline: boolean;
  /** Pushes a new HUD to the native player. */
  setHud(hud: PlayerHud): void;
  /** Short message the app shows when the player closes (or as a toast). */
  notify(message: string): void;
}

/** One plugin's running piece for one video. Created when the player opens, stopped when it closes. */
export interface PlayerSession {
  onEvent(event: PlayerEvent): void;
  onHudAction(id: string): void;
  /** The app resigned active (background, app switcher, Control Centre). */
  onBackground?(): void;
  /** Called on every end: `closed` (left the viewer), `background` (app resigned active), `replaced`. */
  stop(reason: "closed" | "background" | "replaced" | "disabled"): Promise<void> | void;
}

export interface Plugin {
  readonly manifest: PluginManifest;
  /** Extra context menu / action rows for an item. */
  itemActions?(item: ItemRef, settings: SettingsValues, secrets: SecretReader): readonly PluginAction[];
  /** Starts a session for a video about to be played, or returns null when this plugin has nothing to do for it. */
  startPlayer?(ctx: PlayerContext, settings: SettingsValues, secrets: SecretReader): Promise<PlayerSession | null>;
  /** Buttons shown in the plugin's settings panel (for example "Test connection"). */
  settingsActions?(settings: SettingsValues, secrets: SecretReader): readonly PluginAction[];
  /** One status line for the settings panel. */
  settingsStatus?(): string;
  /** A video was saved on this phone (pinned folder); lets a plugin keep its sidecar data offline. */
  onItemPinned?(item: ItemRef, settings: SettingsValues): Promise<void>;
}

export interface SecretReader {
  get(key: string): Promise<string>;
}

export interface KeyValue {
  getString(key: string): string | undefined;
  set(key: string, value: string): void;
  remove(key: string): unknown;
}

export interface SecretStore {
  getSecret(key: string): Promise<string>;
  setSecret(key: string, value: string): Promise<boolean>;
  deleteSecret(key: string): Promise<boolean>;
}

const ID_PATTERN = /^[a-z][a-z0-9-]{1,39}$/;
const KEY_PATTERN = /^[A-Za-z][A-Za-z0-9._-]{0,39}$/;
const VERSION_PATTERN = /^\d+\.\d+\.\d+$/;

/** Throws a readable error when the manifest is malformed. Run at registration, so a bad built-in fails in tests. */
export function validateManifest(m: PluginManifest): void {
  const bad = (why: string): never => { throw new Error(`Plugin "${m.id}": ${why}`); };
  if (!ID_PATTERN.test(m.id)) bad("id must be lower-case letters, digits and dashes");
  if (!m.name.trim()) bad("name is empty");
  if (!m.description.trim()) bad("description is empty");
  if (!VERSION_PATTERN.test(m.version)) bad("version must look like 1.0.0");
  for (const c of m.capabilities) if (!CAPABILITIES.includes(c)) bad(`unknown capability ${c}`);
  if (new Set(m.capabilities).size !== m.capabilities.length) bad("duplicate capability");
  const keys = new Set<string>();
  for (const f of m.settings) {
    if (!KEY_PATTERN.test(f.key)) bad(`setting key "${f.key}" is not valid`);
    if (keys.has(f.key)) bad(`duplicate setting key ${f.key}`);
    keys.add(f.key);
    if (!f.label.trim()) bad(`setting ${f.key} has no label`);
    if (f.kind === "number") {
      if (!(f.min <= f.max) || !(f.step > 0)) bad(`setting ${f.key} has a bad range`);
      if (f.default < f.min || f.default > f.max) bad(`setting ${f.key} default is out of range`);
    }
    if (f.kind === "choice") {
      if (f.options.length === 0) bad(`setting ${f.key} has no options`);
      if (!f.options.some(o => o.value === f.default)) bad(`setting ${f.key} default is not an option`);
    }
  }
}

/** Coerces a stored value to the field's type and range; anything unusable falls back to the default. */
export function coerceSetting(field: SettingField, raw: unknown): SettingValue {
  switch (field.kind) {
    case "toggle": return typeof raw === "boolean" ? raw : field.default;
    case "number": {
      if (typeof raw !== "number" || !Number.isFinite(raw)) return field.default;
      const snapped = field.min + Math.round((raw - field.min) / field.step) * field.step;
      return Math.min(field.max, Math.max(field.min, Math.round(snapped * 1e6) / 1e6));
    }
    case "choice": return typeof raw === "string" && field.options.some(o => o.value === raw) ? raw : field.default;
    case "text": return typeof raw === "string" ? raw : field.default;
    case "secret": return "";
  }
}

const STATE_KEY = "plugins/state";
const settingsKey = (id: string) => `plugins/${id}/settings`;
const secretKey = (id: string, key: string) => `plugin.${id}.${key}`;

export interface MirrorState {
  readonly version: 1;
  readonly plugins: Readonly<Record<string, { readonly enabled: boolean; readonly version: string }>>;
}

type Listener = () => void;

export class PluginRegistry {
  private readonly plugins = new Map<string, Plugin>();
  private readonly listeners = new Set<Listener>();

  private readonly kv: KeyValue;
  private readonly secrets: SecretStore;

  constructor(kv: KeyValue, secrets: SecretStore) {
    this.kv = kv;
    this.secrets = secrets;
  }

  register(plugin: Plugin): void {
    validateManifest(plugin.manifest);
    if (this.plugins.has(plugin.manifest.id)) throw new Error(`Plugin "${plugin.manifest.id}" is already registered`);
    this.plugins.set(plugin.manifest.id, plugin);
    this.emit();
  }

  /** Registered plugins in registration order. */
  list(): readonly Plugin[] { return [...this.plugins.values()]; }

  get(id: string): Plugin | undefined { return this.plugins.get(id); }

  /** Enabled plugins that declare `capability`. */
  enabledWith(capability: PluginCapability): readonly Plugin[] {
    return this.list().filter(p => this.isEnabled(p.manifest.id) && p.manifest.capabilities.includes(capability));
  }

  private readEnabled(): Record<string, boolean> {
    try {
      const data: unknown = JSON.parse(this.kv.getString(STATE_KEY) ?? "{}");
      if (data && typeof data === "object") {
        const enabled = (data as { enabled?: unknown }).enabled;
        if (enabled && typeof enabled === "object") {
          return Object.fromEntries(Object.entries(enabled).filter(([, v]) => typeof v === "boolean")) as Record<string, boolean>;
        }
      }
    } catch { /* corrupt state falls back to defaults */ }
    return {};
  }

  isEnabled(id: string): boolean {
    const plugin = this.plugins.get(id);
    if (!plugin) return false;
    return this.readEnabled()[id] ?? plugin.manifest.defaultEnabled === true;
  }

  setEnabled(id: string, enabled: boolean): void {
    if (!this.plugins.has(id)) throw new Error(`Unknown plugin "${id}"`);
    if (this.isEnabled(id) === enabled) return;
    this.kv.set(STATE_KEY, JSON.stringify({ enabled: { ...this.readEnabled(), [id]: enabled } }));
    this.emit();
  }

  /** Stored values merged over defaults, coerced to each field's type. Secrets are never included. */
  settings(id: string): SettingsValues {
    const plugin = this.plugins.get(id);
    if (!plugin) return {};
    let stored: Record<string, unknown> = {};
    try {
      const data: unknown = JSON.parse(this.kv.getString(settingsKey(id)) ?? "{}");
      if (data && typeof data === "object" && !Array.isArray(data)) stored = data as Record<string, unknown>;
    } catch { /* ignore a corrupt blob */ }
    const out: Record<string, SettingValue> = {};
    for (const f of plugin.manifest.settings) if (f.kind !== "secret") out[f.key] = coerceSetting(f, stored[f.key]);
    return out;
  }

  setSetting(id: string, key: string, value: SettingValue): void {
    const field = this.plugins.get(id)?.manifest.settings.find(f => f.key === key);
    if (!field) throw new Error(`Unknown setting "${key}" for plugin "${id}"`);
    if (field.kind === "secret") throw new Error(`Setting "${key}" is a secret: use setSecret`);
    const next = { ...this.settings(id), [key]: coerceSetting(field, value) };
    this.kv.set(settingsKey(id), JSON.stringify(next));
    this.emit();
  }

  /** Secrets live in the Keychain / Keystore only. The caller must not log the value. */
  async setSecret(id: string, key: string, value: string): Promise<void> {
    this.requireSecret(id, key);
    const name = secretKey(id, key);
    if (value === "") {
      await this.secrets.deleteSecret(name);
    } else if (!await this.secrets.setSecret(name, value)) {
      throw new Error(tr("plugin.secure_storage_unavailable"));
    }
    this.emit();
  }

  secretReader(id: string): SecretReader {
    return { get: key => { this.requireSecret(id, key); return this.secrets.getSecret(secretKey(id, key)); } };
  }

  async hasSecret(id: string, key: string): Promise<boolean> {
    this.requireSecret(id, key);
    return (await this.secrets.getSecret(secretKey(id, key))) !== "";
  }

  private requireSecret(id: string, key: string): void {
    const field = this.plugins.get(id)?.manifest.settings.find(f => f.key === key);
    if (!field || field.kind !== "secret") throw new Error(`"${key}" is not a secret setting of plugin "${id}"`);
  }

  /** The enable flags and versions, for mirroring on another device. No settings, no secrets. */
  exportState(): MirrorState {
    return { version: 1, plugins: Object.fromEntries(this.list().map(p => [p.manifest.id, { enabled: this.isEnabled(p.manifest.id), version: p.manifest.version }])) };
  }

  /** Applies enable flags from `exportState`. Unknown plugins are ignored. */
  importState(state: unknown): void {
    if (!state || typeof state !== "object" || (state as { version?: unknown }).version !== 1) return;
    const plugins = (state as { plugins?: unknown }).plugins;
    if (!plugins || typeof plugins !== "object") return;
    for (const [id, entry] of Object.entries(plugins)) {
      const enabled = (entry as { enabled?: unknown } | null)?.enabled;
      if (typeof enabled === "boolean" && this.plugins.has(id)) this.setEnabled(id, enabled);
    }
  }

  subscribe(listener: Listener): () => void {
    this.listeners.add(listener);
    return () => { this.listeners.delete(listener); };
  }

  private emit(): void { for (const l of [...this.listeners]) l(); }
}
