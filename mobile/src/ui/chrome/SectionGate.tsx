// Registers the root navigator with the chrome so section switches can pop and then push through a
// navigator that outlives every screen. Rendered once inside the NavigationContainer, like PairingGate.

import { useEffect } from "react";
import { useNavigation } from "nitro-ui-navigation";
import { useChromePrefs } from "./ChromeContext.tsx";
import type { SectionNavigation } from "./sections.ts";
import { routeSignature } from "./transient.ts";

interface RootNavigation {
  getRootState(): { readonly routes: readonly { readonly name: string }[] };
  dispatch(action: { readonly type: string; readonly payload?: object }): void;
  addListener?(event: "state", callback: () => void): () => void;
}

export function SectionGate() {
  const root = useNavigation() as unknown as RootNavigation;
  const { navigation, dismissTransient } = useChromePrefs();
  useEffect(() => {
    const adapter: SectionNavigation = {
      getState: () => root.getRootState(),
      popToTop: () => root.dispatch({ type: "POP_TO_TOP" }),
      push: (name, params) => root.dispatch({ type: "PUSH", payload: params === undefined ? { name } : { name, params } }),
    };
    navigation.current = adapter;
    return () => { navigation.current = null; };
  }, [root, navigation]);
  // Every push, pop (including a finished back swipe) and reset of the root stack closes open
  // menus, sheets and pickers, so nothing stays up over a different screen.
  useEffect(() => {
    let last = routeSignature(root.getRootState());
    return root.addListener?.("state", () => {
      const next = routeSignature(root.getRootState());
      if (next === last) return;
      last = next;
      dismissTransient();
    });
  }, [root, dismissTransient]);
  return null;
}
