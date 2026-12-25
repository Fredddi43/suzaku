import { useMemo, useRef, useState } from "react";
import { GestureRecognizerState, PanGestureRecognizer, View } from "nitro-ui-renderer";
import { useT } from "../../i18n/index.ts";
import { rgba } from "../../theme.ts";
import { Tap, useTheme } from "../kit.tsx";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { SvgIcon } from "../icons.tsx";
import { triggerHaptic } from "../nativeBridge.ts";
const actionSize = { height: 48, alignItems: "center", justifyContent: "center" } as const;

export function RatingScrubber({
  rating,
  onRate,
  dark = false,
  flat = false,
}: {
  rating: number;
  onRate: (rating: number) => void;
  dark?: boolean;
  flat?: boolean;
}) {
  const t = useT();
  const { palette } = useTheme();
  const ink = dark ? rgba(255, 255, 255, 0.68) : palette.text2;
  const clear = dark ? rgba(255, 255, 255, 0.62) : palette.text3;
  const gold = dark ? rgba(255, 214, 10) : palette.star;
  const [hover, setHover] = useState<number | null>(null);
  const live = useRef(onRate);
  live.current = onRate;
  const gestures = useMemo(
    () =>
      Array.from({ length: 6 }, (_, origin) => {
        let last = -1;
        let activated = false;
        const pan = new PanGestureRecognizer();
        pan.maximumNumberOfTouches = 1;
        // Only activate horizontal scrub drags so vertical scrolling in Info never accidentally commits a rating.
        pan.gestureRecognizerShouldBegin = (g, v) => {
          const vel = g.velocity(v);
          const tr = g.translation(v);
          return Math.abs(vel.x) > Math.abs(vel.y) * 1.2 || Math.abs(tr.x) >= Math.abs(tr.y) * 1.2 + 6;
        };
        pan.onPan = (g, v) => {
          if (g.state === GestureRecognizerState.Cancelled || g.state === GestureRecognizerState.Failed) {
            last = -1;
            activated = false;
            setHover(null);
            return;
          }
          const tr = g.translation(v);
          if (g.state === GestureRecognizerState.Began) {
            activated = true;
          }
          if (!activated) return;
          const next = Math.max(0, Math.min(5, origin + Math.round(tr.x / 44)));
          if (next !== last) {
            void triggerHaptic("selection");
            last = next;
            setHover(next);
          }
          if (g.state === GestureRecognizerState.Ended) {
            const committed = Math.abs(tr.x) >= 8 || last !== -1;
            last = -1;
            activated = false;
            setHover(null);
            if (committed) live.current(next);
          }
        };
        return [pan];
      }),
    [],
  );
  const stars = (
      <View layout={{ width: 264, flexDirection: "row" }}>
        <View gestureRecognizers={gestures[0]}>
          <Tap label={t("viewerui.clear_rating")} onTap={() => onRate(0)} layout={{ ...actionSize, width: 44 }}>
            <SvgIcon name="xmark" color={clear} size={16} />
          </Tap>
        </View>
        {[1, 2, 3, 4, 5].map((star) => (
          <View key={star} gestureRecognizers={gestures[star]}>
            <Tap
              label={t(rating === star ? "viewerui.star_of_five_selected" : "viewerui.star_of_five", { rating: star })}
              onTap={() => onRate(rating === star ? 0 : star)}
              layout={{ ...actionSize, width: 44 }}
            >
              <SvgIcon
                name={star <= (hover ?? rating) ? "star-filled" : "star"}
                color={star <= (hover ?? rating) ? gold : ink}
                size={22}
              />
            </Tap>
          </View>
        ))}
      </View>
  );
  return flat ? stars : (
    <GlassSurface dark={dark} radius={24}
      layout={{height:48,width:272,alignItems:"center",justifyContent:"center"}}>
      {stars}
    </GlassSurface>
  );
}
