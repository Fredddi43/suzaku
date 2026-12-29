import { useEffect, useRef, useState } from "react";
import { ScrollView, ScrollViewContent, View, useSafeAreaInsets } from "nitro-ui-renderer";
import { useNavigation, type StackNavigationProp } from "nitro-ui-navigation";
import { useT } from "../../i18n/index.ts";
import { errorText, showText } from "../errorText.ts";
import { GlassButton, Label, Pill, css, useTheme } from "../kit.tsx";
import { triggerHaptic } from "../nativeBridge.ts";
import type { RootRoutes } from "../routes.ts";
import { usePhoenix } from "../store.tsx";
import { useChromePrefs } from "../chrome/ChromeContext.tsx";

export function hostOf(url: string): string {
  const match = /^[a-z][a-z0-9+.-]*:\/\/(?:\[([^\]]+)\]|([^/:?#]+))/i.exec(url);
  return match?.[1] ?? match?.[2] ?? url;
}

function Row({ label, value }: { readonly label: string; readonly value: string }) {
  const { palette } = useTheme();
  return (
    <View layout={{ flexDirection: "row", justifyContent: "space-between", paddingVertical: 8 }}>
      <Label role="body" oneLine color={palette.text2}>
        {label}
      </Label>
      <View layout={{ flex: 1, alignItems: "flex-end", marginLeft: 16 }}>
        <Label role="body" lines={2} align="end" color={palette.text}>
          {value}
        </Label>
      </View>
    </View>
  );
}

/**
 * Confirmation sheet for a `suzaku://pair` link. Nothing is applied until Connect and pair: the
 * link only sets `pendingPairing`. Dismissing the sheet any other way cancels the pairing.
 */
export function PairSheet() {
  const t = useT();
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const { palette } = useTheme();
  const store = usePhoenix();
  const { openWorkspaceLibrary } = useChromePrefs();
  const ticket = store.pendingPairing;
  const insets = useSafeAreaInsets();
  const [connecting, setConnecting] = useState(false);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const closing = useRef(false);
  const cancel = useRef(store.cancelPairing);
  cancel.current = store.cancelPairing;
  useEffect(() => () => {
    mountedRef.current = false;
    cancel.current();
  }, []);
  useEffect(() => {
    if (ticket === null && !closing.current && navigation.canGoBack()) navigation.goBack();
  }, [ticket, navigation]);

  if (ticket === null) return <View layout={{ flex: 1 }} style={{ background: css(palette.bg) }} />;
  const protectedLink = ticket.token !== undefined && ticket.token !== "";

  const handleConfirm = async () => {
    if (connecting) return;
    setConnecting(true);
    setErrorMessage(null);
    void triggerHaptic("light");
    try {
      await store.confirmPairing();
      if (!mountedRef.current) return;
      closing.current = true;
      openWorkspaceLibrary();
      if (navigation.canGoBack()) navigation.goBack();
    } catch (error) {
      if (!mountedRef.current) return;
      setConnecting(false);
      const text = showText(errorText(error)).trim();
      setErrorMessage(text || t("syncui.could_not_connect"));
    }
  };

  return (
    <ScrollView layout={{ flex: 1 }} style={{ background: css(palette.bg) }}>
      <ScrollViewContent layout={{ padding: 16, paddingLeft: 16 + insets.left, paddingRight: 16 + insets.right, paddingBottom: 16 + insets.bottom }}>
      <Label role="title" color={palette.text}>
        {t("syncui.pair_with_desktop_title")}
      </Label>
      <View layout={{ marginTop: 12 }}>
        {ticket.name ? <Row label={t("syncui.desktop")} value={ticket.name} /> : null}
        <Row label={t("syncui.host")} value={hostOf(ticket.url)} />
        <Row label={t("syncui.address")} value={ticket.url} />
        <View layout={{ flexDirection: "row", justifyContent: "space-between", alignItems: "center", paddingVertical: 8 }}>
          <Label role="body" oneLine color={palette.text2}>
            {t("syncui.access")}
          </Label>
          <Pill tone={protectedLink ? "success" : "warn"} label={protectedLink ? t("syncui.access_code_included") : t("syncui.no_access_code")} />
        </View>
      </View>
      <Label role="meta" lines={4} color={palette.text3} marginTop={12}>
        {protectedLink
          ? t("syncui.pairing_replaces")
          : t("syncui.pairing_removes_code")}
      </Label>
      {errorMessage ? (
        <View
          layout={{ marginTop: 12, paddingHorizontal: 12, paddingVertical: 10 }}
          style={{ cornerRadius: 12, background: css(palette.ctl) }}
        >
          <Label role="meta" lines={4} color={palette.danger}>
            {errorMessage}
          </Label>
        </View>
      ) : null}
      <View layout={{ height: 18 }} />
      <View layout={{ flexDirection: "row" }}>
        <GlassButton
          flex={1}
          label={t("common.cancel")}
          onTap={() => {
            closing.current = true;
            store.cancelPairing();
            navigation.goBack();
          }}
        />
        <View layout={{ width: 8 }} />
        <GlassButton
          primary
          flex={1.4}
          disabled={connecting}
          label={connecting ? t("sync.connecting") : t("syncui.connect_and_pair")}
          onTap={() => {
            void handleConfirm();
          }}
        />
      </View>
      </ScrollViewContent>
    </ScrollView>
  );
}
