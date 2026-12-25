import { useAccessibility, useTextSize } from "./accessibility.ts";
import { configureInput } from "./nativeBridge.ts";
import { createContext, useContext, useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { createTextMirror } from "./textMirror.ts";
import { isLiquidGlassSupported, LiquidGlassView } from "nitro-ui-glass";
import { TextInput, View, type TextInputRef } from "nitro-ui-renderer";
import { useT } from "../i18n/index.ts";
import { SvgIcon } from "./icons.tsx";
import { Label, Tap, css, useTheme } from "./kit.tsx";

export function useTextMirror(ref: RefObject<TextInputRef | null>, value: string, onChange: (text: string) => void) {
  const [mirror] = useState(createTextMirror);
  useLayoutEffect(() => mirror.committed(value, ref.current), [mirror, value, ref]);
  return (change: { text: string }) => {
    mirror.edited(change.text);
    onChange(change.text);
  };
}

export interface FieldProps {
  readonly value: string;
  readonly onChange: (text: string) => void;
  readonly placeholder?: string;
  readonly multiline?: boolean;
  readonly secure?: boolean;
  readonly address?: boolean;
  readonly minHeight?: number;
  /** Flat fill for fields that sit inside a card (the panel colour otherwise hides the fill). */
  readonly inset?: boolean;
  /**
   * Called when the caret lands in the field. NitroUI's TextInput has no focus event, so this rides
   * on selection changes (a caret placement is one); it can repeat while the user moves the caret.
   */
  readonly onFocus?: () => void;
  /** Runs when Return is pressed on a single-line field (the keyboard hides first). */
  readonly onSubmit?: () => void;
}

/**
 * A text field that mirrors a React value. NitroUI inputs own their text, so a change that
 * did not come from typing (an applied pairing link, a cleared draft) is pushed in with
 * `setText`. The app module sets placeholder contrast and secure entry on iOS.
 */
export function Field({ value, onChange, placeholder, secure = false, address = false, multiline = false, minHeight = 44, inset = false, onFocus, onSubmit }: FieldProps) {
  const { palette } = useTheme();
  const ref = useRef<TextInputRef>(null);
  const inputHeight=Math.max(44,useTextSize(17,true)+27);
  const submit = useRef(onSubmit);
  submit.current = onSubmit;
  const returns = onSubmit !== undefined;
  useLayoutEffect(
    () => configureInput(ref.current, placeholder, secure, address, returns ? () => submit.current?.() : undefined),
    [placeholder, secure, address, returns],
  );
  const changed = useTextMirror(ref, value, onChange);
  return (
    <TextInput
      ref={ref}
      defaultValue={value}
      placeholder={placeholder}
      multiline={multiline}
      onTextChanged={changed}
      onSelectionChanged={onFocus === undefined ? undefined : () => onFocus()}
      layout={{ minHeight:Math.max(minHeight,inputHeight), paddingHorizontal: 14, paddingVertical: 11 }}
      style={{ background: css(inset ? palette.ctl : palette.ctlStrong), cornerRadius: 16, cornerCurve: "continuous" }}
    />
  );
}

export const FocusSearch = createContext(false);

export interface SearchFieldProps {
  readonly summary?: string;
  readonly value: string;
  readonly onChange: (text: string) => void;
  readonly placeholder?: string;
  /** Set true when rendered inside an existing Liquid Glass panel (e.g. Sidebar) to avoid glass-on-glass. */
  readonly embedded?: boolean;
}

/** Liquid Glass capsule search box (or subtle translucent capsule when embedded inside a glass sidebar). */
export function SearchField({ value, onChange, placeholder, summary, embedded = false }: SearchFieldProps) {
  const { mode, palette } = useTheme();
  const t = useT();
  const { reduceTransparency } = useAccessibility();
  const useGlass = !embedded && isLiquidGlassSupported && !reduceTransparency;
  const inner = (
    <>
      <View layout={{ paddingLeft: 16, flexShrink: 0 }}>
        <SvgIcon name="search" color={palette.text3} size={18} />
      </View>
      <View layout={{ flex: 1 }}>
        <ExpandedInput value={value} onChange={onChange} placeholder={placeholder} summary={summary} />
      </View>
      {value === "" ? null : (
        <Tap label={t("toolbar.clear_search")} onTap={() => onChange("")} layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center", flexShrink: 0 }}>
          <SvgIcon name="xmark" color={palette.text3} size={16} />
        </Tap>
      )}
    </>
  );
  if (useGlass) {
    return (
      <LiquidGlassView
        animated={false}
        interactive
        effect="regular"
        colorScheme={mode}
        layout={{ flexDirection: "row", alignItems: "center", minHeight: 44 }}
        style={{ cornerRadius: 22 }}
      >
        {inner}
      </LiquidGlassView>
    );
  }
  const embeddedBg = mode === "dark" ? "rgba(255, 255, 255, 0.11)" : "rgba(0, 0, 0, 0.06)";
  return (
    <View
      layout={{ flexDirection: "row", alignItems: "center", minHeight: 44 }}
      style={{ cornerRadius: 22, background: embedded && isLiquidGlassSupported && !reduceTransparency ? embeddedBg : css(palette.ctlStrong) }}
    >
      {inner}
    </View>
  );
}

function ExpandedInput({ value, onChange, placeholder, summary }: SearchFieldProps) {
  const { palette } = useTheme();
  const t = useT();
  // The toolbar and sidebar Search buttons are explicit requests to edit.
  // Restoring a search or opening a saved query leaves the keyboard down.
  const editRequested = useContext(FocusSearch);
  const [editing, setEditing] = useState(editRequested);
  useEffect(() => {
    if (!summary) setEditing(false);
  }, [summary]);
  useEffect(() => {
    if (editing) ref.current?.focus();
  }, [editing]);
  const ref = useRef<TextInputRef>(null);
  const inputHeight=Math.max(44,useTextSize(17,true)+27);
  // `editing` re-runs this: tapping the summary mounts a brand-new TextInput that needs its own
  // Done bar, Return handling and placeholder colour before it takes focus.
  useLayoutEffect(() => configureInput(ref.current, placeholder), [placeholder, editing]);
  const changed = useTextMirror(ref, value, onChange);
  if (summary && !editing) return (
    <Tap label={t("chrome.edit_search", { summary })} onTap={() => setEditing(true)}
      layout={{ minHeight:44, justifyContent:"center", paddingHorizontal:8 }}>
      <Label role="body" oneLine color={palette.text}>{summary}</Label>
    </Tap>
  );
  return (
    <TextInput
      ref={ref}
      defaultValue={value}
      placeholder={placeholder}
      onTextChanged={changed}
      layout={{ minHeight: inputHeight, paddingHorizontal: 8, paddingVertical: 11 }}
    />
  );
}

export interface SecretFieldProps {
  readonly value: string;
  readonly onChange: (text: string) => void;
  readonly placeholder?: string;
}

/**
 * Keep saved tokens out of the input until the user explicitly edits one.
 */
export function SecretField({ value, onChange, placeholder }: SecretFieldProps) {
  const { palette } = useTheme();
  const t = useT();
  const [editing, setEditing] = useState(false);
  if (value !== "" && !editing) {
    return (
      <View layout={{ flexDirection: "row", alignItems: "center", minHeight: 44, paddingLeft: 14 }} style={{ cornerRadius: 12, background: css(palette.ctlStrong) }}>
        <View layout={{ flex: 1 }}>
          <Label role="body" oneLine color={palette.text2}>
            {`${"•".repeat(Math.min(12, value.length))}  ${t("chrome.characters", { count: value.length })}`}
          </Label>
        </View>
        <Tap onTap={() => setEditing(true)} layout={{ minHeight: 44, paddingHorizontal: 14, justifyContent: "center" }}>
          <Label role="meta" oneLine color={palette.accent}>
            {t("chrome.change")}
          </Label>
        </Tap>
      </View>
    );
  }
  return <Field secure value={value} onChange={text => { setEditing(true); onChange(text); }} placeholder={placeholder} />;
}
