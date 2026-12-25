import { useMemo } from "react";
import { View } from "nitro-ui-renderer";
import { useT } from "../../i18n/index.ts";
import { Label, useTheme } from "../kit.tsx";
import { SvgIcon } from "../icons.tsx";
import { Menu } from "./ToolSheet.tsx";

/** Only the month heading handles date jumps. Neither the media nor the scroll bar
 * has an invisible gesture area over it. Year groups keep a long archive navigable. */
export function Timeline({ dates, jump, month }: {
  dates: ReadonlyMap<string, string>;
  jump: (key: string) => void;
  month: string;
}) {
  const { palette } = useTheme();
  const t = useT();
  const { keys, choices, groups } = useMemo(() => {
    const keys = new Map<string, string>();
    const years = new Map<string, string[]>();
    for (const [key, name] of dates) {
      if (keys.has(name)) continue;
      keys.set(name, key);
      const year = name.match(/\d{4}/)?.[0];
      if (!year) continue;
      const months = years.get(year) ?? [];
      months.push(name);
      years.set(year, months);
    }
    const groups = keys.size > 18 ? Array.from(years, ([title, choices]) => ({ title, choices })) : undefined;
    return { keys, choices: [...keys.keys()], groups };
  }, [dates]);
  return (
    <Menu title={t("chrome.jump_to_month")} label={t("chrome.month_jump_label", { month })} choices={choices} groups={groups} selected={month}
      onPick={label => { const key = keys.get(label); if (key) jump(key); }}
      layout={{ height: 44, flexDirection: "row", alignItems: "center", gap: 6, paddingRight: 12 }}>
      <Label role="body" weight={600} oneLine color={palette.text}>{month}</Label>
      <View><SvgIcon name="chevron-down" size={14} color={palette.text3}/></View>
    </Menu>
  );
}
