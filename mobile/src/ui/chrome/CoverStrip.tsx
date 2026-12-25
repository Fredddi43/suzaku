// Compact list covers and gallery previews.
import { View } from "nitro-ui-renderer";
import { type PhoenixItem } from "../protocol.ts";
import { FolderIcon, Thumb, css, useTheme } from "../kit.tsx";

export function CoverStrip({
  cover,
  covers,
  size,
  stacked = false,
}: {
  readonly cover: PhoenixItem | undefined;
  readonly covers?: readonly PhoenixItem[];
  readonly size: number;
  readonly stacked?: boolean;
}) {
  const { mode, palette } = useTheme();
  const radius = Math.round(size * 0.24);
  const items = covers && covers.length >= 2 ? covers.slice(0, 4) : null;
  const ring = mode === "dark" ? "rgba(255, 255, 255, 0.11)" : "rgba(0, 0, 0, 0.09)";
  const stackPad = stacked && size >= 44 ? 6 : 0;
  const faceSize = size - stackPad;

  const face = items !== null && faceSize >= 38 ? (() => {
    const gap = 1.5;
    const cell = (faceSize - gap) / 2;
    const innerR = Math.max(2, Math.round(radius * 0.35));
    return (
      <View
        layout={{ width: faceSize, height: faceSize, overflow: "hidden", flexShrink: 0, borderWidth: 1 }}
        style={{ cornerRadius: radius, cornerCurve: "continuous", background: css(palette.ctlStrong), borderColor: ring }}
      >
        <View layout={{ flexDirection: "row", width: faceSize, height: cell }}>
          <View layout={{ width: cell, height: cell, marginRight: gap }}>
            <Thumb item={items[0]!} height={cell} cornerRadius={innerR} badges={false} />
          </View>
          <View layout={{ width: cell, height: cell }}>
            <Thumb item={items[1]!} height={cell} cornerRadius={innerR} badges={false} />
          </View>
        </View>
        <View layout={{ flexDirection: "row", width: faceSize, height: cell, marginTop: gap }}>
          <View layout={{ width: cell, height: cell, marginRight: gap }}>
            <Thumb item={items[2] ?? items[1]!} height={cell} cornerRadius={innerR} badges={false} />
          </View>
          <View layout={{ width: cell, height: cell }}>
            <Thumb item={items[3] ?? items[0]!} height={cell} cornerRadius={innerR} badges={false} />
          </View>
        </View>
      </View>
    );
  })() : (
    <View
      layout={{ width: faceSize, height: faceSize, justifyContent: "center", alignItems: "center", overflow: "hidden", flexShrink: 0, borderWidth: 1 }}
      style={{ cornerRadius: radius, cornerCurve: "continuous", background: css(palette.ctlStrong), borderColor: ring }}
    >
      {cover === undefined ? <FolderIcon color={palette.text3} size={Math.round(faceSize * 0.55)} /> : <Thumb item={cover} height={faceSize} cornerRadius={radius} badges={false} />}
    </View>
  );

  if (stackPad === 0) return face;

  const farBg = mode === "dark" ? "rgba(255, 255, 255, 0.08)" : "rgba(15, 23, 42, 0.07)";
  const nearBg = mode === "dark" ? "rgba(255, 255, 255, 0.14)" : "rgba(15, 23, 42, 0.12)";
  return (
    <View layout={{ width: size, height: size, paddingTop: stackPad, alignItems: "center", flexShrink: 0 }}>
      <View
        layout={{ position: "absolute", top: 0, left: 8, right: 8, height: 10, borderWidth: 0.5 }}
        style={{ cornerRadius: Math.max(3, radius - 3), cornerCurve: "continuous", background: farBg, borderColor: ring }}
      />
      <View
        layout={{ position: "absolute", top: 3, left: 4, right: 4, height: 10, borderWidth: 0.5 }}
        style={{ cornerRadius: Math.max(4, radius - 1), cornerCurve: "continuous", background: nearBg, borderColor: ring }}
      />
      {face}
    </View>
  );
}
