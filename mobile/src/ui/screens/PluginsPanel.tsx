// Settings → Plugins: every built-in plugin with an on/off switch, a status line and its own
// settings, drawn from the plugin's manifest. Plugins are compiled into the app (App Store
// guideline 2.5.2): this screen only switches them and edits their settings.

import { useCallback, useEffect, useState, type ReactNode } from "react";
import { View } from "nitro-ui-renderer";
import { plugins } from "../../plugins/index.ts";
import type { Plugin, SettingField, SettingValue } from "../../plugins/registry.ts";
import { dismissKeyboard } from "../nativeBridge.ts";
import { Field } from "../inputs.tsx";
import { GlassButton, Label, Tap, Toggle, css, useTheme } from "../kit.tsx";
import { SvgIcon } from "../icons.tsx";
import { AnimatedPresence } from "../motion.tsx";
import { Menu } from "./ToolSheet.tsx";
import { tr, useT } from "../../i18n/index.ts";

/** Re-renders when a plugin is enabled, disabled or edited. */
function usePluginRevision(): number {
  const [revision, setRevision] = useState(0);
  useEffect(() => plugins.subscribe(() => setRevision(n => n + 1)), []);
  return revision;
}

function Row({ children, last }: { readonly children: ReactNode; readonly last?: boolean }) {
  const { palette } = useTheme();
  const body = (
    <>
      {children}
      {!last ? <View layout={{ position: "absolute", height: 1, left: 16, bottom: 0, right: 0 }} style={{ background: css(palette.hair) }} /> : null}
    </>
  );
  const layout = { minHeight: 52, flexDirection: "row", alignItems: "center", paddingHorizontal: 16, paddingVertical: 6 } as const;
  return <View layout={layout}>{body}</View>;
}

function SecretRow({ plugin, field, show }: { readonly plugin: Plugin; readonly field: Extract<SettingField, { kind: "secret" }>; readonly show: (text: string) => void }) {
  const t = useT();
  const { palette } = useTheme();
  const id = plugin.manifest.id;
  const [saved, setSaved] = useState<boolean | null>(null);
  const [draft, setDraft] = useState("");
  const [editing, setEditing] = useState(false);
  useEffect(() => { void plugins.hasSecret(id, field.key).then(setSaved, () => setSaved(false)); }, [id, field.key]);
  const save = async (value: string, allowDelete = false) => {
    const trimmed = value.trim();
    if (!allowDelete && trimmed === "") return;
    try {
      await plugins.setSecret(id, field.key, trimmed);
      setSaved(trimmed !== "");
      setDraft("");
      setEditing(false);
      void dismissKeyboard();
    } catch (error) { show(error instanceof Error ? error.message : tr("plugin.could_not_save")); }
  };
  return (
    <View layout={{ paddingHorizontal: 16, paddingVertical: 10, gap: 8 }}>
      <Label role="body" color={palette.text}>{field.label}</Label>
      {saved && !editing ? (
        <View layout={{ flexDirection: "row", alignItems: "center", gap: 16 }}>
          <View layout={{ flex: 1 }}><Label role="meta" color={palette.text2}>{t("plugin.saved_on_device")}</Label></View>
          <Tap label={t("plugin.replace_named", { name: field.label })} onTap={() => setEditing(true)} layout={{ minHeight: 44, justifyContent: "center" }}><Label role="meta" weight={600} color={palette.accent}>{t("plugin.replace")}</Label></Tap>
          <Tap label={t("plugin.remove_named", { name: field.label })} onTap={() => void save("", true)} layout={{ minHeight: 44, justifyContent: "center" }}><Label role="meta" weight={600} color={palette.danger}>{t("plugin.remove")}</Label></Tap>
        </View>
      ) : (
        <>
          <Field value={draft} onChange={setDraft} placeholder={field.placeholder ?? field.label} secure inset onSubmit={() => void save(draft, false)} />
          <GlassButton compact label={t("common.save")} disabled={draft.trim() === ""} onTap={() => void save(draft, false)} />
        </>
      )}
      {field.help ? <Label role="meta" lines={4} color={palette.text2}>{field.help}</Label> : null}
    </View>
  );
}

function SettingRow({ plugin, field, value, show }: { readonly plugin: Plugin; readonly field: SettingField; readonly value: SettingValue | undefined; readonly show: (text: string) => void }) {
  const t = useT();
  const { palette } = useTheme();
  const id = plugin.manifest.id;
  const help = "help" in field && field.help ? <Label role="meta" lines={4} color={palette.text2}>{field.help}</Label> : null;
  if (field.kind === "secret") return <SecretRow plugin={plugin} field={field} show={show} />;
  if (field.kind === "toggle") {
    return (
      <View layout={{ paddingHorizontal: 16, paddingVertical: 10, gap: 6 }}>
        <View layout={{ flexDirection: "row", alignItems: "center" }}>
          <View layout={{ flex: 1, marginRight: 12 }}><Label role="body" lines={2} color={palette.text}>{field.label}</Label></View>
          <Toggle label={field.label} value={value === true} onChange={next => plugins.setSetting(id, field.key, next)} />
        </View>
        {help}
      </View>
    );
  }
  if (field.kind === "choice") {
    const labels = field.options.map(o => o.label);
    const current = field.options.find(o => o.value === value)?.label ?? labels[0]!;
    return (
      <Menu title={field.label} choices={labels} selected={current}
        onPick={label => { const option = field.options.find(o => o.label === label); if (option) plugins.setSetting(id, field.key, option.value); }}
        layout={{ minHeight: 52, flexDirection: "row", paddingHorizontal: 16, alignItems: "center", gap: 8 }}>
        <View layout={{ flex: 1 }}><Label role="body" color={palette.text}>{field.label}</Label></View>
        <Label role="meta" oneLine color={palette.text2}>{current}</Label>
        <SvgIcon name="chevron-down" size={14} color={palette.text2} />
      </Menu>
    );
  }
  if (field.kind === "number") {
    const n = typeof value === "number" ? value : field.default;
    const step = (direction: 1 | -1) => plugins.setSetting(id, field.key, n + direction * field.step);
    return (
      <View layout={{ paddingHorizontal: 16, minHeight: 52, flexDirection: "row", alignItems: "center", gap: 8 }}>
        <View layout={{ flex: 1 }}><Label role="body" color={palette.text}>{field.label}</Label></View>
        <Tap label={t("plugin.decrease_named", { name: field.label })} onTap={() => step(-1)} layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}><Label role="body" color={palette.accent}>−</Label></Tap>
        <Label role="body" oneLine color={palette.text}>{`${n}${field.unit ? " " + field.unit : ""}`}</Label>
        <Tap label={t("plugin.increase_named", { name: field.label })} onTap={() => step(1)} layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}><Label role="body" color={palette.accent}>+</Label></Tap>
      </View>
    );
  }
  return <TextRow plugin={plugin} field={field} value={typeof value === "string" ? value : field.default} />;
}

function TextRow({ plugin, field, value }: { readonly plugin: Plugin; readonly field: Extract<SettingField, { kind: "text" }>; readonly value: string }) {
  const { palette } = useTheme();
  const [draft, setDraft] = useState(value);
  useEffect(() => setDraft(value), [value]);
  return (
    <View layout={{ paddingHorizontal: 16, paddingVertical: 10, gap: 8 }}>
      <Label role="body" color={palette.text}>{field.label}</Label>
      <Field value={draft} onChange={text => { setDraft(text); plugins.setSetting(plugin.manifest.id, field.key, text.trim()); }} placeholder={field.placeholder ?? field.label} address inset onSubmit={() => void dismissKeyboard()} />
      {field.help ? <Label role="meta" lines={4} color={palette.text2}>{field.help}</Label> : null}
    </View>
  );
}

function PluginCard({ plugin, show, last }: { readonly plugin: Plugin; readonly show: (text: string) => void; readonly last: boolean }) {
  const t = useT();
  const { palette } = useTheme();
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  usePluginRevision();
  const id = plugin.manifest.id;
  const enabled = plugins.isEnabled(id);
  const settings = plugins.settings(id);
  const run = useCallback(async (actionId: string, work: () => void | string | Promise<void | string>) => {
    setBusy(actionId);
    try { const message = await work(); if (typeof message === "string" && message) show(message); }
    catch (error) { show(error instanceof Error ? error.message : tr("plugin.action_failed")); }
    finally { setBusy(null); }
  }, [show]);
  const actions = enabled ? plugin.settingsActions?.(settings, plugins.secretReader(id)) ?? [] : [];
  return (
    <>
      <Row last={last && !open}>
        <Tap label={t(open ? "plugin.collapse_settings" : "plugin.expand_settings", { name: plugin.manifest.name })}
          onTap={() => setOpen(!open)} layout={{ flex: 1, minHeight: 44, flexDirection: "row", alignItems: "center", gap: 8, paddingVertical: 6 }}>
          <View layout={{ flex: 1 }}>
            <Label role="body" oneLine color={palette.text}>{plugin.manifest.name}</Label>
            <Label role="meta" lines={2} color={palette.text2}>{enabled && plugin.settingsStatus?.() ? plugin.settingsStatus() : `${t("plugin.version", { version: plugin.manifest.version })} · ${enabled ? t("plugin.on") : t("plugin.off")}`}</Label>
          </View>
          <SvgIcon name={open ? "chevron-down" : "chevron-right"} size={14} color={palette.text3} />
        </Tap>
        <Toggle label={plugin.manifest.name} value={enabled} onChange={next => plugins.setEnabled(id, next)} />
      </Row>
      {open ? (
        <AnimatedPresence show from="down" key={id + "-open"}>
          <View layout={{ paddingBottom: 8 }}>
            <View layout={{ paddingHorizontal: 16, paddingBottom: 8 }}>
              <Label role="meta" lines={6} color={palette.text2}>{plugin.manifest.description}</Label>
            </View>
            {enabled ? plugin.manifest.settings.map(field => <SettingRow key={field.key} plugin={plugin} field={field} value={settings[field.key]} show={show} />) : (
              <View layout={{ paddingHorizontal: 16 }}><Label role="meta" color={palette.text2}>{t("plugin.turn_on_to_change")}</Label></View>
            )}
            {actions.map(action => (
              <View key={action.id} layout={{ paddingHorizontal: 16, paddingTop: 8 }}>
                <GlassButton compact label={busy === action.id ? t("plugin.working") : action.label} disabled={busy !== null} onTap={() => void run(action.id, action.run)} />
              </View>
            ))}
          </View>
        </AnimatedPresence>
      ) : null}
    </>
  );
}

/** The Plugins group for Settings. `show` raises a toast. */
export function PluginsGroup({ show }: { readonly show: (text: string) => void }) {
  const t = useT();
  const { palette } = useTheme();
  usePluginRevision();
  const list = plugins.list();
  return (
    <View layout={{ marginHorizontal: 16, overflow: "hidden" }} style={{ cornerRadius: 16, cornerCurve: "continuous", background: css(palette.row) }}>
      {list.length === 0 ? (
        <View layout={{ paddingHorizontal: 16, paddingVertical: 14, gap: 4 }}>
          <Label role="body" color={palette.text}>{t("plugin.none_built_in")}</Label>
          <Label role="meta" lines={3} color={palette.text2}>
            {t("plugin.none_built_in_detail")}
          </Label>
        </View>
      ) : (
        list.map((plugin, index) => <PluginCard key={plugin.manifest.id} plugin={plugin} show={show} last={index === list.length - 1} />)
      )}
    </View>
  );
}
