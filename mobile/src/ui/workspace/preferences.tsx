import { createContext, useContext, useMemo, useState, type ReactNode } from "react";
import { storage } from "../storage.ts";
import { usePhoenixCore, type PhoenixCoreStore } from "../store.tsx";
import type { StudioPreferences, ThemeChoice } from "../studioContracts.ts";

export type PreferenceStore = {
  studioPrefs?: StudioPreferences;
  setStudioPrefs?: (patch: Partial<StudioPreferences>) => void;
};

const SchemeContext = createContext<ThemeChoice>("system");
export const useThemeChoice = () => useContext(SchemeContext);
const ChangeContext = createContext<(choice: ThemeChoice) => void>(() => {});
export const useSetThemeChoice = () => useContext(ChangeContext);

export function StudioProvider({ children }: { children: ReactNode }) {
  const store = usePhoenixCore() as PhoenixCoreStore & PreferenceStore;
  const [local, setLocal] = useState<ThemeChoice>(() => {
    const saved = storage.getString("studio/scheme");
    return saved === "light" || saved === "dark" ? saved : "system";
  });
  const update = useMemo(
    () => (choice: ThemeChoice) => {
      setLocal(choice);
      storage.set("studio/scheme", choice);
      store.setStudioPrefs?.({ scheme: choice });
    },
    [store.setStudioPrefs],
  );
  return (
    <SchemeContext value={store.studioPrefs?.scheme ?? local}>
      <ChangeContext value={update}>{children}</ChangeContext>
    </SchemeContext>
  );
}
