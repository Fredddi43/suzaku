import { useCallback, useSyncExternalStore } from "react";
import { useNavigation, type StackNavigationProp } from "nitro-ui-navigation";
import type { RootRoutes } from "../routes.ts";

// A pushed viewer leaves its source mounted. Stop expensive hidden queries while
// swiping, then refresh the same page on return without losing its scroll position.
export function useRouteFocused() {
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const subscribe = useCallback((notify: () => void) => {
    const focus = navigation.addListener("focus", notify);
    const blur = navigation.addListener("blur", notify);
    return () => { focus(); blur(); };
  }, [navigation]);
  return useSyncExternalStore(subscribe, navigation.isFocused);
}
