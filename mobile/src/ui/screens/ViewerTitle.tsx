import { View } from "nitro-ui-renderer";
import { useT } from "../../i18n/index.ts";
import { rgba } from "../../theme.ts";
import { useTextSize } from "../accessibility.ts";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { SvgIcon } from "../icons.tsx";
import { Label, Tap } from "../kit.tsx";

const secondary = rgba(255, 255, 255, 0.8);

/** The rail and horizontal bar share the same title, disclosure and touch target. */
export function ViewerTitle({ name, ordinal, maxWidth, compact, strip, onToggle }: {
  name: string;
  ordinal?: string;
  maxWidth: number;
  compact: boolean;
  strip?: boolean;
  onToggle?: () => void;
}) {
  const t = useT();
  const nameSize = useTextSize(16, true);
  const singleLine = compact || nameSize > 19;
  const height = ordinal && !singleLine ? 48 : 44;
  const content = (
    <View layout={{
      maxWidth: "100%", height, justifyContent: "center",
      flexDirection: singleLine ? "row" : "column", alignItems: "center", gap: singleLine ? 8 : 0,
    }}>
      <View layout={{ flexShrink: 1, maxWidth: "100%" }}>
        <Label role="body" weight={600} oneLine align="center" color={rgba(255, 255, 255)}>{name}</Label>
      </View>
      {ordinal ? (
        <View layout={{ flexDirection: "row", alignItems: "center", gap: 4, maxWidth: singleLine ? "60%" : "100%" }}>
          <View layout={{ flexShrink: 1 }}>
            <Label role="meta" weight={500} oneLine align="center" color={secondary}>{ordinal}</Label>
          </View>
          {onToggle ? <SvgIcon name={strip ? "chevron-up" : "chevron-down"} size={12} color={secondary} /> : null}
        </View>
      ) : null}
    </View>
  );
  return (
    <GlassSurface dark radius={24} interactive={!!onToggle} tint={rgba(12, 12, 16, 0.42)}
      layout={{ height, maxWidth, paddingHorizontal: 14, justifyContent: "center", alignItems: "center" }}>
      {onToggle ? (
        <Tap label={[name, ordinal, t(strip ? "viewerui.hide_filmstrip" : "viewerui.show_filmstrip")].filter(Boolean).join(", ")}
          onTap={onToggle} layout={{ height, maxWidth: "100%", justifyContent: "center", alignItems: "center" }}>
          {content}
        </Tap>
      ) : content}
    </GlassSurface>
  );
}
