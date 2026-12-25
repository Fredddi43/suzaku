import { useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { View, type ViewRef, useRootContext } from "nitro-ui-renderer";
import { geometry, type ItemEdit } from "./imageEdit.ts";

// Only edited cells need measurement. Keep the source loader (and offline pin)
// untouched. Clip in source coordinates before the two orientation transforms.
export function EditedFrame({
  edit,
  width,
  height,
  contain,
  children,
}: {
  edit: ItemEdit;
  width: number;
  height: number;
  contain: boolean;
  children: ReactNode;
}) {
  const ref = useRef<ViewRef>(null);
  const [size, setSize] = useState({ width: 0, height: 0 });
  const root = useRootContext();
  useLayoutEffect(() => {
    const measure = () => {
      const f = ref.current?.getFrame();
      if (f?.width && f.height && (f.width !== size.width || f.height !== size.height))
        setSize({ width: f.width, height: f.height });
    };
    const timer = setTimeout(measure, 0);
    const listener = root.addOnSizeChangedListener(measure);
    return () => {
      listener.remove();
      clearTimeout(timer);
    };
  });
  const g = geometry(edit, width, height, size.width, size.height, contain);
  return (
    <View
      ref={ref}
      layout={{
        position: "absolute",
        left: 0,
        right: 0,
        top: 0,
        bottom: 0,
        overflow: "hidden",
        justifyContent: "center",
        alignItems: "center",
      }}
      style={{ scaleX: edit.flip_h ? -1 : 1 }}
    >
      {size.width ? (
        <View
          layout={{ width: g.w, height: g.h, flexShrink: 0, overflow: "hidden" }}
          style={{ rotate: edit.turns * 90 }}
        >
          <View layout={{ position: "absolute", top: g.top, left: g.left, width: g.width, height: g.height }}>
            {children}
          </View>
        </View>
      ) : null}
    </View>
  );
}
