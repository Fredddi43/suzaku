// Dev-only overlay: prints the root frame and the four safe-area insets so the Duo strip can be
// measured per pose. OFF in every shipped build: flip DEBUG_INSETS to true only while measuring.

import { View } from "nitro-ui-renderer";
import { Label, useSafeFrame } from "../kit.tsx";
import { parseHex } from "../../theme.ts";

export const DEBUG_INSETS = false;

export function DebugInsets() {
  const f = useSafeFrame();
  if (!DEBUG_INSETS) return null;
  const line = `${f.width}x${f.height} T${f.insets.top} R${f.insets.right} B${f.insets.bottom} L${f.insets.left}`;
  return (
    <View layout={{ position: "absolute", left: f.insets.left + 6, bottom: f.insets.bottom + 4 }} style={{ background: "rgba(255,0,0,0.85)", cornerRadius: 4 }}>
      <View layout={{ padding: 4 }}>
        <Label role="meta" color={parseHex("#ffffff")}>{line}</Label>
      </View>
    </View>
  );
}
