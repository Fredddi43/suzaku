import { ReadOnlyNotice } from "./ui/chrome/ReadOnlyNotice.tsx";
import { I18nProvider, useT } from "./i18n/index.ts";
import { useToast, useViewportHeight, useViewportWidth } from "./ui/kit.tsx";
import { StudioProvider } from "./ui/workspace/preferences.tsx";
import { followAccessibility, followTextSize } from "./ui/accessibility.ts";
import { diagnostics } from "./ui/nativeBridge.ts";
import { useEffect } from "react";
import {
  NavigationContainer,
  createStackNavigator,
  useNavigation,
  type StackNavigationProp,
} from "nitro-ui-navigation";
import type { RootRoutes } from "./ui/routes.ts";
import { SuzakuProvider, usePhoenixCore } from "./ui/store.tsx";
import { AssistantScreen } from "./ui/screens/AssistantScreen.tsx";
import { FolderDetailScreen } from "./ui/screens/FoldersScreen.tsx";
import { DisplayOptionsScreen } from "./ui/screens/DisplayOptionsSheet.tsx";
import { InfoScreen } from "./ui/screens/InfoScreen.tsx";
import { LibraryScreen } from "./ui/screens/LibraryScreen.tsx";
import { PairSheet } from "./ui/screens/PairSheet.tsx";
import { SearchScreen } from "./ui/screens/SearchScreen.tsx";
import { ServerScreen } from "./ui/screens/ServerScreen.tsx";
import { TagFilterModalScreen } from "./ui/screens/TagFilterSheet.tsx";
import { WorkspaceScreen } from "./ui/screens/WorkspaceScreen.tsx";
import { TagFilterProvider } from "./ui/screens/wallFilters.tsx";
import { FrameUndoProvider } from "./ui/chrome/AppFrame.tsx";
import { ChromeProvider } from "./ui/chrome/ChromeContext.tsx";
import { SheetProvider } from "./ui/chrome/ContentSheet.tsx";
import { SectionGate } from "./ui/chrome/SectionGate.tsx";
import { DebugInsets } from "./ui/chrome/DebugInsets.tsx";
import { ViewerScreen } from "./ui/screens/ViewerScreen.tsx";
import { CompareScreen } from "./ui/screens/CompareScreen.tsx";

import { QuickJump } from "./ui/screens/QuickJump.tsx";
import { RefinePanel } from "./ui/screens/RefinePanel.tsx";
import { SelectionTools } from "./ui/screens/ActionDrawer.tsx";
import { Editor } from "./ui/screens/ImageTools.tsx";

const Root = createStackNavigator<RootRoutes>();

/**
 * No system header anywhere (modals included): on a 27.1 build a visible navigation bar would join
 * the Duo's vertical system bar and collide with the rail. Every screen declares chrome to AppFrame.
 */
const FULL_BLEED = { headerShown: false } as const;

/** Opens the pairing confirmation sheet or shows a notice for incoming `suzaku://` links. */
function PairingGate() {
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const { pendingPairing, linkNotice, dismissLinkNotice } = usePhoenixCore();
  const { toast, show } = useToast();
  const t = useT();
  useEffect(() => {
    if (pendingPairing !== null) navigation.navigate("Pair");
  }, [pendingPairing, navigation]);
  useEffect(() => {
    if (linkNotice === null) return;
    show(t(linkNotice.key));
    dismissLinkNotice();
  }, [linkNotice, show, t, dismissLinkNotice]);
  return toast;
}

function Screens() {
  // On iPad UIKit resolves detent fractions against the floating sheet,
  // whose available height is shorter than the phone's full-screen sheet.
  const floating = useViewportWidth() >= 744;
  // A fraction of a short window (closed Duo in landscape is 466pt tall) would cut these sheets
  // off, so each one asks for at least the height its content needs.
  const windowHeight = useViewportHeight();
  const detent = (fraction: number, minPoints: number) => Math.min(0.94, Math.max(fraction, minPoints / windowHeight));
  return (
    <>
      <Root.Navigator initialRouteName="Home">
        <Root.Screen name="Home" component={WorkspaceScreen} options={FULL_BLEED} />
        <Root.Screen name="Wall" component={LibraryScreen} options={FULL_BLEED} />
        <Root.Screen name="FolderDetail" component={FolderDetailScreen} options={FULL_BLEED} />
        <Root.Screen name="Search" component={SearchScreen} options={FULL_BLEED} />
        <Root.Screen name="Assistant" component={AssistantScreen} options={FULL_BLEED} />
        <Root.Screen name="Editor" component={Editor} options={FULL_BLEED} />
        <Root.Screen name="Refine" component={RefinePanel} options={{headerShown:false,presentation:"modal",sheetAllowedDetents:[0.94],sheetGrabberVisible:true}} />
        <Root.Screen name="Jump" component={QuickJump} options={{headerShown:false,presentation:"modal",sheetAllowedDetents:[0.72,0.95],sheetGrabberVisible:true}} />
        <Root.Screen name="RateFiles" component={SelectionTools} options={{headerShown:false,presentation:"modal",sheetAllowedDetents:[detent(floating ? 0.42 : 0.32, 300),0.94],sheetGrabberVisible:true}} />
        <Root.Screen name="FileActions" component={SelectionTools} options={{headerShown:false,presentation:"modal",sheetAllowedDetents:[detent(floating ? 0.54 : 0.41, 360),0.94],sheetGrabberVisible:true}} />
        <Root.Screen name="Selection" component={SelectionTools} options={{headerShown:false,presentation:"modal",sheetAllowedDetents:[detent(0.54, 380),0.94],sheetGrabberVisible:true}} />
        <Root.Screen name="Viewer" component={ViewerScreen} options={FULL_BLEED} />
        <Root.Screen name="Compare" component={CompareScreen} options={FULL_BLEED} />
        <Root.Screen
          name="Info"
          component={InfoScreen}
          options={{ headerShown: false, presentation: "modal", sheetAllowedDetents: [0.9], sheetGrabberVisible: true }}
        />
        <Root.Screen
          name="DisplayOptions"
          component={DisplayOptionsScreen}
          options={{ headerShown: false, presentation: "modal", sheetAllowedDetents: [0.6, 0.95], sheetGrabberVisible: true }}
        />
        <Root.Screen
          name="TagFilter"
          component={TagFilterModalScreen}
          options={{ headerShown: false, presentation: "modal", sheetAllowedDetents: [0.6, 0.95], sheetGrabberVisible: true }}
        />
        <Root.Screen name="LibraryHub" component={ServerScreen} options={FULL_BLEED} />
        <Root.Screen
          name="Pair"
          component={PairSheet}
          options={{ headerShown: false, presentation: "modal", sheetAllowedDetents: [detent(floating ? 0.6 : 0.43, 340),0.9], sheetGrabberVisible: true }}
        />
      </Root.Navigator>
      <PairingGate />
      <SectionGate />
      <ReadOnlyNotice />
      <DebugInsets />
    </>
  );
}

export function App() {
  useEffect(() => { void diagnostics(); }, []);
  useEffect(followTextSize, []);
  useEffect(followAccessibility, []);
  return (
    <I18nProvider>
      <SuzakuProvider>
        <StudioProvider>
          <TagFilterProvider>
            <SheetProvider>
              <ChromeProvider>
                <FrameUndoProvider>
                  <NavigationContainer>
                    <Screens />
                  </NavigationContainer>
                </FrameUndoProvider>
              </ChromeProvider>
            </SheetProvider>
          </TagFilterProvider>
        </StudioProvider>
      </SuzakuProvider>
    </I18nProvider>
  );
}
