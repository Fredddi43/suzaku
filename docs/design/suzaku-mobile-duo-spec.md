# Suzaku mobile: chrome rail and layout plan for iPhone Duo and standard iPhone

Status: **built; Milestone 0 measured, Milestones 1 and 2 implemented** in `mobile/src/ui/chrome/` and migrated screens. The
tables below keep the original plan text; where a measurement or build result replaced it, the section says so. Every number has a provenance tag (see §0.2). A worker builds from this plan in
the milestone order of §11 and stops at the end of Milestone 1 so Fred can look at one screen in
every pose before the rest is built.

---

## 0. Ground rules

### 0.1 Direction (what wins when sources disagree)

1. **Fred's saved feedback and D34 beat the Hive/moodboard framing.** Fred rejected three rounds,
   the third being "Muse-style masonry on black, floating glass… art project photography app,
   unusable". His library is category → creator → set ("creator - outfit", 30–100 items each),
   54k folders, browsed daily. So:
   - **Browse is set-first** (folder tree → creator's sets → one set's items), not a photo wall.
   - **Default display is a dense uniform grid** (2:3 frames, 4pt gutters, captions off). Justified,
     Masonry and List are options in Display Options, not the default.
   - **Chrome is docked** in a rail, a tab dock or a docked sidebar. Nothing floats over the middle
     of the grid.
2. **Hive** (App Store id6502647802, "Visual Reference Library", fetched 2026-12-09) is a reference for
   *features*, not looks. Adopted: multi-level folders, tags, ratings, colour search, instant filtering,
   masonry/grid modes, a zoom/column control in Display Options, and the viewer's "avoid controls"
   setting (fit the image between the chrome). Not adopted: infinite canvas, moodboards, widgets.
   Only the store listing was read; the app itself was not run.
3. **liquidglass.onemorethink.dev** turned out to be a React component library landing page with no
   material guidance. The only rule taken from it: *a glass surface must never render as a blank box*,
   so every glass surface has a solid fallback (§7.3). Material rules here come from Apple's
   Liquid Glass behaviour as exposed by `nitro-ui-glass` and from the `apple-design` skill.
4. **Phoenix is not an Eagle companion** (D38, memory note). No Eagle naming anywhere in the UI.

### 0.2 Provenance tags

| Tag | Meaning |
|---|---|
| **[M:axiom]** | Measured on the iOS 27.1 iPhone Duo simulator, from `~/.claude/skills/axiom-swiftui/skills/iphone-duo.md`. |
| **[B]** | Given in the task brief (Fred's window sizes). |
| **[D]** | Derived arithmetically from tagged values. |
| **[A]** | Assumed. Lives as a named constant in `src/ui/chrome/geometry.ts`, rounded toward the safe side, and must be replaced by a Milestone 0 measurement. |
| **[C]** | Read from this repo (with `file:line`). |

### 0.3 Deviations from the brief

| Brief | This plan | Why |
|---|---|---|
| `insets.top > 40` marks a top rail | No top rail. Top-cutout poses (standard portrait, Duo open portrait) use horizontal bars | A standard iPhone in portrait also has a top inset above 40; Apple keeps horizontal bars on the inner display in portrait [M:axiom]. §3.2. |
| Separate "Browse" and "Folders" | One **Folders** section, set-first | Fred's library is category → creator → set; two entry points to the same tree is redundant chrome. |
| "Pro File List" | Display mode named **List** (68 pt detail rows) | Plain label; "Pro" is decoration (unslop U9). |
| Hive as visual inspiration | Hive used for features only | Fred's rejected round 3 was a photo-wall look (memory note); D34 sets dense, docked. |
| Docked sidebar in open portrait and open landscape | Docked in both by default, hideable; hiding it moves sections to the tab dock (portrait) or the rail (landscape) | Navigation is always visible in exactly one place. |
| Search icon in the rail on every screen | Everywhere except the Viewer | Full-attention screen; §9.6. |

### 0.4 Skill rules not applied, and why

| Skill | Rule | Why not |
|---|---|---|
| high-end-visual-design | Banned fonts, `py-24` macro whitespace, double-bezel cards, scroll-entry fade-ups, magnetic hover | Web marketing rules. A dense daily browser needs density, not whitespace; hover does not exist on touch; entry animations on grid cells violate the frequency gate. Geist stays (D34). |
| mobile-native | `100dvh`, tap highlight, `viewport-fit`, input zoom | Web/CSS fixes. NitroUI renders native UIKit views; the only carried-over rules are "safe areas are part of the design" and "verify on real hardware/simulator". |
| apple-design | CSS `backdrop-filter` recipes | Replaced by `LiquidGlassView`, which renders the real system material. The principles (respond on press-in, springs from the live value, no glass on glass, scroll-edge fade instead of hairlines) are applied. |
| appllama | Expo Router, Reanimated, FlashList, `expo-image` SF Symbols | Not in this stack. Equivalents: `nitro-ui-navigation` stack, NitroUI `List` with explicit row heights, bundled SVG icons tinted with `Image` `tintColor`. |
| unslop-ui | — | Applied to all copy in §9: no eyebrows, no status-string chains, no decorative badges, no "Pro" label. |

---

## 1. Preconditions and the one architectural decision

### 1.1 The build links the iOS 27.2 SDK

- The TestFlight build runs on the macOS CI runner (`.github/workflows/ios-testflight.yml:36`,
  `scripts/deploy_testflight.sh:174`). On 2026-12-09 the macOS CI runner reported **Xcode 27.2 (27B52), iphoneos
  SDK 27.2** [C].
- Per [M:axiom], an app built against 27.1+ runs **edge to edge** on Duo, with the cutout strip
  reported as a **safe-area inset** on that side. A pre-27 build is instead placed beside the strip
  and would never see `insets.right > 40`. **Precondition: keep building with Xcode ≥ 27.1.** If the
  build ever drops below 27.1, rail mode silently never triggers and the app falls back to the
  horizontal layouts of §4, which still never overlap the system UI (the system keeps the app out of
  the strip itself).
- `IPHONEOS_DEPLOYMENT_TARGET = 16.0` (`mobile/ios/NitroUI.xcodeproj/project.pbxproj:295`) [C]. Glass
  needs iOS 26; below that the solid fallback of §7.3 renders.
- `Info.plist` sets no `UISupportedInterfaceOrientations` and no `UIRequiresFullScreen`
  (`mobile/ios/NitroUI/Info.plist`) [C], so every rotation is possible. Leave it that way: Apple asks
  Duo apps to support landscape on the outer display.

### 1.2 Decision: all-custom chrome, no system bars anywhere

`nitro-ui-navigation` 0.4.0 exposes no toolbar-item API: `StackNavigationOptions` has `headerShown`,
`title`, `headerTintColor`, `presentation` and sheet detents, nothing for bar items
(`node_modules/nitro-ui-navigation/src/StackNavigationOptions.ts`) [C]. Its tab navigator is a real
`UITabBarController` (`Sources/NitroUINavigation/HybridNavigationTabs.swift:14`) [C], which a 27.1+
build moves into Duo's vertical bar on its own [M:axiom].

Mixing them would put a system tab bar and a hand-built Back/Share/More cluster in the **same strip**,
each laid out without knowing about the other. That is exactly the overlap Fred is asking to remove.
So:

- **No `createBottomTabNavigator`.** Sections are routes on the one root stack (as today,
  `mobile/src/App.tsx:19`).
- **`headerShown: false` on every route, modal sheets included** (today: `App.tsx:22`, `:44-48`, `:50-55`).
  A visible native navigation bar on a 27.1 build would join the vertical bar and collide with the rail.
- **No `createSplitNavigator`** for now: its sidebar column would be a second system-managed region
  sharing the strip, and its detail column gets a system vertical bar we cannot populate. The docked
  sidebar is a JS view (§5). Revisit if NitroUI gains toolbar items.
- Consequence we accept: system fold avoidance, overflow menus and bar sizing are ours to implement.
  §3 implements them as a pure, tested function.

### 1.3 Persistent rail vs per-screen frame

`NativeStackHost` is an ordinary flex view; the `UINavigationController`'s view is added as its subview
(`Sources/NitroUINavigation/HybridNavigationStack.swift:40-42`, `src/createStackNavigator.tsx:78`) [C].
A sibling JS view placed after the navigator *should* layer above it, but nothing proves it.

- **Baseline (build this):** every screen renders inside one shared `<AppFrame>` (§10) that draws the
  chrome for that screen. On push the rail moves with the screen; that is acceptable.
- **Upgrade (spike, Milestone 1, time-boxed to half a day):** render `<ChromeOverlay>` as a sibling of
  `<Root.Navigator>` in `App.tsx`, absolutely positioned, reading the focused route from the navigation
  container. Keep it only if (a) it renders above the stack, (b) it passes touches through outside its
  own buttons, (c) modal sheets cover it, (d) the iOS edge-swipe back still works. Otherwise keep the
  baseline. Either way screens declare chrome the same way (`useScreenChrome`, §10), so the switch is
  local to `AppFrame`/`ChromeOverlay`.

---

## 2. Geometry

### 2.1 Window sizes and insets

The worker fills the "Measured" columns in Milestone 0 (§11) and replaces every [A] constant.

**Measured 2026-12-09 on the iPhone Duo simulator (iOS 27.1, app built against the 27.2 SDK, every route
`headerShown: false`), read by the `DebugInsets` overlay (`mobile/src/ui/chrome/DebugInsets.tsx`).**
`[M]` = measured, `[S]` = synthetic: not reproducible on the simulator, covered in the tests with the same
insets-only rules.

| Pose | Window (pt) | Insets T / R / B / L | What sits in the strip | Status |
|---|---|---|---|---|
| Standard iPhone portrait | 390×844 | 47 / 0 / 34 / 0 | Dynamic Island, top | [S] no standard iPhone was leased |
| Standard iPhone landscape | 844×390 | 0 / 47 / 21 / 47 | Island on one side | [S] |
| Duo closed portrait | 466×678 | **0 / 84 / 34 / 0** | Right strip. Camera ring y 27–67 (faint), clock y 87–105, Wi-Fi ring and dots to **y 151** | [M] |
| Duo closed landscape, `landscape-left` | 678×466 | **0 / 0 / 34 / 84** | **Left** strip. Nothing drawn (status bar hidden in landscape, camera not drawn by the simulator) | [M] |
| Duo closed landscape, `landscape-right` | 678×466 | **0 / 84 / 34 / 0** | **Right** strip. Nothing drawn (same) | [M] |
| Duo open landscape (orientation `landscape-left`, `landscape-right`, `portrait-upside-down`; also `portrait` right after the first `fold open`) | **951×669** | **0 / 84 / 34 / 0** | Right strip. Clock y 33–47, Wi-Fi ring and dots to **y 99** | [M] |
| Duo open portrait | **669×951** | ≈ **83 / 0 / 34 / 0** (read off the final layout: top bar and sidebar start at y 83, sidebar ends 34 above the bottom, no side strip) | Status cluster top right, y 40–68; no side strip | [M] reached with `agent-device orientation portrait` after `fold open` (the window is landscape or portrait depending on the orientation sequence, `landscape-left` / `landscape-right` / `portrait-upside-down` give 951×669). Insets inferred from layout, not read by the overlay |
| Duo open, strip on the left | 951×669 | 0 / 0 / 34 / 84 | — | [S] mirror of the measured open pose |
| Duo open, Split View halves | ≈475×669 | strip on the outer edge | — | [S] |

What the measurements changed:

- `insets.top` is **0 in every Duo pose with a side strip** (open portrait has a top inset instead): the status zone is not in the insets, so it is a constant
  (`STATUS_ZONE_PORTRAIT = 152`, `STATUS_ZONE_OPEN = 104`, both rounded up to 8).
- The status zone is **not one height**: 152 on the outer display in portrait, 104 on the inner display.
- In closed landscape the strip is **empty** (no clock, no Wi-Fi). Which end the hardware camera
  occupies in each rotation could not be measured (the simulator draws no camera). The skill note reports
  camera top-left with the bar leading and camera bottom-right with the bar trailing, which matches the
  measured edges, but it is reported, not measured, so closed landscape keeps `CAMERA_ZONE = 80` clear at
  **both** ends (`statusZones` in `geometry.ts`).
- `landscape-left` puts the strip on the **left**, `landscape-right` on the **right**. The resolver
  reads the larger inset, never the rotation name.
- The bottom inset is 34 in every pose, landscape included.

Other measured facts [M:axiom]:

- The system vertical bar is **48.6–49.0 pt** wide on the closed Duo, and does not follow item size.
- Vertical bars appear in **every pose except inner-display portrait**, on the edge shared with the
  status bar, Dynamic Island and Live Activities. Under RTL the bar **stays on the hardware side**.
- In Split View the bar follows the app's **outer** edge, so the larger side inset switches sides.
- The system draws symbols in the bar about **1.27×** larger than elsewhere; an explicitly framed shape
  keeps its size.

Not derivable from NitroUI and therefore [A] until measured:

- **Height of the status zone inside the strip** (camera + time + Wi-Fi stacked at the top of the strip
  in the reference image). From the reference: roughly 150 pt of a 678 pt-tall display.
- **Which end of the side edge the camera sits at in each landscape rotation.** The closed display's
  camera is in a corner; after rotation it may be at the top of one side edge or the bottom of the other.

### 2.2 Constants (`src/ui/chrome/geometry.ts`)

| Constant | Value | Tag | Meaning |
|---|---|---|---|
| `RAIL_DETECT_MIN_INSET` | 40 | [B] | A side inset above this can hold a rail. |
| `RAIL_ASYMMETRY_MIN` | 24 | [A] | Left/right must differ by this much for a rail (standard landscape is symmetric). |
| `STATUS_ZONE_PORTRAIT` | **152** | [M] | Closed portrait: rail keeps out of `[0, 152]` at the top. Measured to y 151. |
| `STATUS_ZONE_OPEN` | **104** | [M] | Open inner display: keeps out of `[0, 104]` at the top. Measured to y 99. |
| `CAMERA_ZONE` | **80** | [M+A] | Closed landscape: kept clear at the top AND the bottom end. Camera ring measured y 27–67 in portrait; its end in landscape is reported, not measured. |
| `RAIL_BUTTON` | 44 | [C] `MIN_TOUCH_TARGET_PT` (`src/theme.ts:178`) | Hit target and visual size of every rail button. |
| `RAIL_CAPSULE_W` | 48 | [D] from 49 pt system bar | Glass capsule width; 2 pt padding around 44 pt buttons. |
| `RAIL_CAPSULE_PAD` | 2 | [D] | Capsule padding at each end. |
| `RAIL_DROPLET` | 48 | [D] | Standalone circular buttons (Back, Search). |
| `RAIL_GAP_CLUSTER` | 12 | — | Between Back and the action capsule; between nav capsule and Search uses 10. |
| `RAIL_GAP_GROUPS_MIN` | 16 | — | Minimum free space between the top group and the bottom group. |
| `RAIL_EDGE_MARGIN` | 8 | — | Rail content keeps this far from the bottom inset line. |
| `SIDEBAR_W` | 280 | — | Docked sidebar width (open poses). |
| `SIDEBAR_MIN_CONTENT_W` | 360 | [A] | Dock the sidebar only if the content beside it (after the sidebar and its 8pt margins) keeps a phone-width, 3-column layout. Open portrait leaves 373. |
| `RAIL_MIN_STRIP` | 56 | [D] 48 capsule + 2×4 | A strip narrower than this cannot hold the capsules. |
| `WIDE_MIN_SAFE_W` / `WIDE_MIN_H` | 600 / 600 | — | A horizontal-mode window counts as wide (open portrait, iPad) only if it is at least this wide AND this tall, so a standard iPhone in landscape (844×390) stays compact. |

### 2.3 Fail-safe placement rules

A wrong [A] must fail toward "less room", never toward "overlap":

1. **Bottom group anchors from the far end up**: `bottomY = H − max(insets.bottom, statusBottom, 8) − RAIL_EDGE_MARGIN`
   (`railBounds`). `statusBottom` is 0 except in closed landscape, where the camera zone (80) is reserved
   at the bottom end too.
2. **Top group starts at `max(insets.top, statusTop) + RAIL_GAP_CLUSTER`** (`railBounds`), where
   `statusTop` is `STATUS_ZONE_PORTRAIT` (152), `STATUS_ZONE_OPEN` (104) or `CAMERA_ZONE` (80) by pose
   (`statusZones`). The end that holds the camera in each landscape rotation was not measurable, so both
   ends are reserved there instead of guessing.
3. If the remaining height cannot fit even the minimum plan (§3.3), the resolver drops to the
   horizontal compact layout (§4.1) instead of squeezing.
4. The rail lives **entirely inside the side inset strip**. Content already pads by that inset, so the
   rail can never cover content, whatever the rail's internal layout does.
5. If Milestone 0 shows the closed-portrait right inset **below 40**, stop and report to the owner
   session. Do not guess a rail position from the window size.
6. A strip between 40 and `RAIL_MIN_STRIP` (56) pt is too narrow for the capsules: the resolver uses
   the horizontal compact layout and pads content by the strip, so the strip stays empty.

---

## 3. Chrome resolver (pure function)

### 3.1 Input and output

```ts
// src/ui/chrome/geometry.ts — no nitro imports, so node --test can load it
export interface FrameInput {
  width: number; height: number;
  insets: { top: number; right: number; bottom: number; left: number };
  statusEnd?: "top" | "bottom";      // from the M0 table; default "top"
}
export type ChromeMode =
  | { kind: "rail"; edge: "left" | "right"; stripWidth: number; sidebar: "docked" | "none" }
  | { kind: "horizontal"; width: "compact" | "wide"; sidebar: "docked" | "none" };

export function resolveChrome(f: FrameInput, prefs: { sidebarOpen: boolean }): ChromeMode;
export function planRail(input: RailInput): RailPlan;   // §3.3
// rect: where content lays out (excludes side insets, the rail strip and a docked sidebar; extends
//       under the top bar and tab dock). scrollInsets: what scroll views pad so the first and last
//       rows clear the floating top bar / tab dock.
export function contentRect(f: FrameInput, mode: ChromeMode): {
  rect: { x: number; y: number; w: number; h: number };
  scrollInsets: { top: number; bottom: number };
};
```

### 3.2 Rules, in order

Key on insets and width only. Never on the literal device sizes, the device model or the
orientation, so Split View halves, iPad and future devices work.

1. `l = insets.left`, `r = insets.right`, `big = max(l, r)`.
2. **Rail** if `big > RAIL_DETECT_MIN_INSET` **and** `|l − r| ≥ RAIL_ASYMMETRY_MIN`.
   `edge` = the side with the larger inset (physical side; unchanged under RTL). `stripWidth = big`.
   - Only if `big ≥ RAIL_MIN_STRIP`; otherwise go to rule 4 (§2.3 rule 6).
   - `sidebar = "docked"` if `prefs.sidebarOpen` and `width − l − r − SIDEBAR_W ≥ SIDEBAR_MIN_CONTENT_W`.
     (Open landscape: 951 − 84 − 280 = 587 ✓ [D; the 84 is the outer display's strip, the inner one
     is measured in M0, and the margin is 207 pt so the result does not hinge on it]. Closed
     landscape 678 − 84 − 280 = 314 ✗. Split View halves ✗.)
   - If `planRail` returns `null` (does not fit), fall through to rule 4.
3. **Horizontal wide** if `width − l − r ≥ WIDE_MIN_SAFE_W` (open portrait 669 ✓, iPad).
   `sidebar = "docked"` if `prefs.sidebarOpen` and the content keeps ≥ `SIDEBAR_MIN_CONTENT_W`
   (open portrait: 669 − 280 = 389 ✓). So **open portrait docks the sidebar by default**, leaving a
   phone-width, 3-column content area; the toggle hides it for a 4-column full-width grid.
4. **Horizontal compact** otherwise (standard portrait, standard landscape, fallback).

Why not the brief's literal `insets.top > 40` → "top rail": a standard iPhone in portrait has a
47–59 pt top inset too, and standard landscape has both side insets above 40. The asymmetry test and
the width test separate these cases without knowing the device.

### 3.3 Rail slot budget and overflow

```ts
interface RailInput {
  height: number; topStart: number; bottomEnd: number;   // from §2.3
  hasBack: boolean;
  actions: RailAction[];       // screen-declared, in priority order; [0] may be `prominent`
  sections: Section[];         // 0 when the docked sidebar holds navigation
  showSidebarToggle: boolean;
  showSearch: boolean;         // false only on the Viewer (§9.6)
}
interface RailPlan {
  top: Array<"back" | RailAction | "more">;
  bottom: Array<"sidebarToggle" | Section | "sectionMenu" | "search">;
  level: 0 | 1 | 2 | 3;
}
```

Heights (all [D] from §2.2): droplet 48; capsule of n buttons `4 + 44n`; gaps as in §2.2.

| Level | Top group | Bottom group | Applies when |
|---|---|---|---|
| 0 | Back · all actions in one capsule | nav capsule (toggle + sections) · Search | fits |
| 1 | Back · capsule [prominent, More] | nav capsule · Search | level 0 does not fit |
| 2 | Back · capsule [prominent, More] | capsule [current-section menu] · Search | level 1 does not fit |
| 3 | Back · [More] (prominent folds into More) | capsule [current-section menu] · Search | level 2 does not fit |
| null | — | — | level 3 does not fit → horizontal compact |

Collapse **into a menu, never hide**: "More" opens a menu listing every folded action with title and
icon; "current-section" shows the active section's icon and opens a menu of all sections plus Library.
Back and Search never fold. Search is absent only on the Viewer (§9.6), which is a stated exception:
a full-attention screen with no section controls and no Search.

Worked budgets with the measured constants, 3 sections, 3 actions [D] (the tests in `tests/suzaku-duo-chrome.test.mjs` assert these):

| Pose | Available height | Level |
|---|---|---|
| Closed portrait | (678 − 42) − (152 + 12) = **472** | 0 needs 48+12+136+16+136+10+48 = **406** → level 0 |
| Closed landscape | (466 − 88) − (80 + 12) = **286** (camera zone 80 at both ends) | L1 362, L2 274 → **level 2**: [prominent, More] + section menu + Search |
| Open landscape, sidebar docked | (669 − 42) − (104 + 12) = **511** | sections live in the sidebar → bottom = [toggle] · Search → level 0 |
| Split View half | same height as open | level 0 or 1 |

Closed landscape is the tight case: M0 showed it needs only the camera zone (the status bar is hidden
there), which gives level 2 on the simulator.

### 3.4 Tests (`tests/suzaku-duo-chrome.test.mjs`)

- Each row of §2.1 (with the M0 values) maps to the expected mode, edge and sidebar state.
- Standard portrait and standard landscape never produce a rail.
- Mirrored insets (Split View left/right halves, open landscape-left/right) mirror the edge.
- `planRail`: levels 0→3 chosen by height; Back (when `hasBack`) and Search (when `showSearch`) present
  at every level; every action is present either in the capsule or in More; `null` below the level-3
  minimum. Viewer input (no sections, no Search, 5 actions) gives level 0 in closed portrait and
  level 1 in closed landscape.
- `contentRect(...).rect` never intersects the rail strip or the docked sidebar in any pose; in compact
  horizontal mode `scrollInsets.bottom ≥ dock height + dock bottom offset`, and `scrollInsets.top ≥
  insets.top + 44` wherever a top bar is drawn.
- A 48 pt strip (between 40 and 56) gives horizontal compact, not a rail.

---

## 4. Layout per pose

Diagrams are to scale in spirit, not in pixels. `▒` is the system strip, `◉` the camera.

### 4.1 Standard iPhone portrait (horizontal compact)

```
┌────────────────────────────── 390 ─┐
│ 9:41      ▬ island ▬        ▮▮▮ 🔋 │ ← system, insets.top
│ (‹)  Creator – Outfit    ( ⚙ ⛉ ⋯ ) │ ← top bar 44, glass droplet + glass action capsule
│ ┌──┬──┬──┐                          │
│ │  │  │  │  grid (solid, scrolls     │
│ ├──┼──┼──┤  under both bars,        │
│ │  │  │  │  scroll-edge fade)       │
│ ...                                  │
│ ( ▦ Folders  ▤ All Files  ✦ Assistant )  (⌕) │ ← tab dock 58 + Search droplet 58
└──────────────────────────────── 34 ─┘
```

- Top bar sits at `insets.top`; nothing is placed in the status row, so the top-right corner is clear.
- Tab dock: existing tokens `LIQUID_GLASS.dock` (`src/theme.ts:198-208`) [C]: height 58, side inset 16,
  bottom offset 34, Search diameter 58, gap 10. Three sections plus Search, as D33 and
  `tests/core.test.mjs:250` already require.
- Root screens show a 28 pt title in the content instead of Back.

### 4.2 Duo closed portrait 466×678 (rail right, level 0)

```
┌──────────────────────── 382 ───────────┬── 84 ──┐
│ Creator – Outfit              48 items │   ◉    │ ┐
│ ┌───┬───┬───┐                          │ 09:41  │ │ status zone, 0…160 [A]
│ │   │   │   │                          │  Wi-Fi │ ┘
│ ├───┼───┼───┤                          │  (‹)   │ ← Back droplet, y = 172
│ │   │   │   │   grid bleeds to the top │ ┌────┐ │
│ ├───┼───┼───┤   and bottom edges;      │ │ ⚙  │ │ ← action capsule
│ │   │   │   │   last row pads by       │ │ ⛉  │ │
│ ├───┼───┼───┤   insets.bottom + 8      │ │ ⋯  │ │
│ │   │   │   │                          │ └────┘ │
│ │   │   │   │                          │        │ flexible gap ≥ 16
│ │   │   │   │                          │ ┌────┐ │
│ │   │   │   │                          │ │ ▦  │ │ ← nav capsule
│ │   │   │   │                          │ │ ▤  │ │
│ │   │   │   │                          │ │ ✦  │ │
│ │   │   │   │                          │ └────┘ │
│ │   │   │   │                          │  (⌕)   │ ← Search droplet
└──────────────────────────────────────────┴── 34 ──┘
```

- Capsules are centred on the strip's centre line (`x = W − stripWidth/2`).
- The content region has **no** top bar: the title row is the first row of the scroll view, so it
  scrolls away, exactly like the reference image.
- No bottom tab dock: navigation is in the rail. Content gets the full height.

### 4.3 Duo closed landscape 678×466 (rail on the strip side, level 3)

```
┌────────────────────────────── 594 ──────────────┬── 84 ──┐
│ Creator – Outfit                       48 items  │   ◉    │
│ ┌───┬───┬───┬───┐                               │ 09:41  │ status zone [A]
│ │   │   │   │   │  4 columns (responsiveColumns │  Wi-Fi │
│ ├───┼───┼───┼───┤  on content width 594)        │  (‹)   │
│ │   │   │   │   │                               │  (⋯)   │ ← More: display, filter, share…
│ ├───┼───┼───┼───┤                               │        │
│ │   │   │   │   │                               │  (▦▾)  │ ← current-section menu
│ │   │   │   │   │                               │  (⌕)   │
└──────────────────────────────────────────────────┴────────┘
```

- Rotation B mirrors to the left edge. If M0 shows the status zone at the **bottom** of the edge in
  one rotation, the top/bottom groups swap ends for that pose (§2.3 rule 2); order inside each group
  stays the same so people do not relearn positions.
- Nothing floats over the grid in this pose. The current code floats chrome over the full-bleed wall
  on compact landscape (`src/ui/screens/FoldersScreen.tsx:527`) [C]; that goes.

### 4.4 Duo open portrait 669×951 (horizontal wide, top cutout)

Apple keeps horizontal bars on the inner display in portrait [M:axiom]. The sidebar **docks** by
default: 669 − 280 leaves 389 pt, a phone-width 3-column content area.

```
sidebar shown (default)
┌──── 280 ─────┬────────────── 389 ──────────────┐
│              │          ◉ inner camera          │ ← insets.top (both columns start below it)
│ (☰)(⌕)   (…) │ (‹) Creator – Outfit  ( ⚙ ⛉ ⋯ ) │ ← sidebar header | top bar 44
│ ▦ Folders    │ ┌───┬───┬───┐                    │
│ ▤ All Files  │ │   │   │   │  3 columns         │
│ ✦ Assistant  │ ├───┼───┼───┤                    │
│ Pinned / tree│ ...                              │
│ Library  ●   │                                  │
└──────────────┴──────────────────────────────────┘

sidebar hidden
┌─────────────────────────── 669 ────────────────────┐
│                     ◉ inner camera                  │
│ (☰)(‹)  Creator – Outfit               ( ⚙ ⛉ ⋯ )   │ ← top bar 44
│ ┌───┬───┬───┬───┐   4 columns                       │
│ ...                                                 │
│        ( ▦ Folders  ▤ All Files  ✦ Assistant )  (⌕) │ ← tab dock returns while the sidebar is hidden
└─────────────────────────────────────────────────────┘
```

- `☰` = sidebar toggle (`sidebar` icon), `⌕` = Search. Sidebar shown: both sit in the sidebar header.
  Sidebar hidden: ☰ moves to the top bar's leading edge and sections plus Search move to the tab dock,
  the same rule as the rail in §4.5 (navigation is always visible in exactly one place).
- Show/hide animates the sidebar's position; the content re-lays out without animation (§11).

### 4.5 Duo open landscape 951×669 (rail on strip side + docked sidebar)

```
landscape-left (strip right)
┌──── 280 ─────┬─────────────── ≈587 ───────────────┬── 84 ──┐
│ (☰)      (…) │ Creator – Outfit          48 items  │   ◉    │
│ ▦ Folders    │ ┌───┬───┬───┬───┐                   │ 09:41  │
│ ▤ All Files  │ │   │   │   │   │  4 columns        │  Wi-Fi │
│ ✦ Assistant  │ ├───┼───┼───┼───┤                   │  (‹)   │
│ ─────────    │ │   │   │   │   │                   │ ┌────┐ │
│ Pinned       │ ...                                 │ │ ⚙⛉⋯│ │
│  › Cosplay   │                                     │ └────┘ │
│    › Creator │                                     │        │
│      Set A 48│                                     │  (☰)   │ ← sidebar toggle (when docked
│      Set B 62│                                     │  (⌕)   │    the nav capsule holds only this)
│ Library  ●   │                                     │        │
└──────────────┴─────────────────────────────────────┴────────┘
landscape-right mirrors: rail strip on the left, sidebar immediately inside it, content on the right.
```

- With the sidebar docked, the rail carries **no section buttons** (no duplication). Collapse the
  sidebar and the rail's nav capsule grows to `[☰, ▦, ▤, ✦]`.
- The sidebar header shows no toggle while the rail has one; the `(…)` slot in the header is the
  folder-tree sort/filter menu.

### 4.6 Split View halves (compact width, rail on the outer edge)

Same as §4.2 with the strip on whichever side the system reports. Rule 2 of §3.2 handles it with no
special case. The sidebar never docks (content too narrow).

### 4.7 Standard iPhone landscape 844×390

Symmetric side insets → horizontal compact (§4.1) with content padded by both side insets. The tab
dock stays at the bottom, centred in the safe width.

---

## 5. Navigation architecture

### 5.1 Destinations

| Destination | Route | What it is |
|---|---|---|
| Folders | `Home` | Section root: pinned sets, recent sets, folder tree (category → creator). |
| Folder / set | `FolderDetail` | A creator's sets (set cards) or a set's items (grid). Push. |
| All Files | `Wall` | Section root: every item, presets (Videos, Favourites, Trash). |
| Tags | `Wall` with `preset: "tags"` + Tag Filter panel | Reached from Folders' "Tags" row and from the filter action on any grid. |
| Assistant | `Assistant` | Section root (D33). |
| Library | `LibraryHub` | Connection, sync, cache, pairing. Push. |
| Search | `Search` | Push; the Search control is visible on every screen except the Viewer (§9.6). |

Routes stay as declared in `src/ui/routes.ts:14-24` [C], plus one new modal route `DisplayOptions` (§9.4).

### 5.2 Where each destination lives, per pose

| Pose | Folders / All Files / Assistant | Library | Search | Back + screen actions | Sidebar |
|---|---|---|---|---|---|
| Standard portrait | tab dock | Folders root: Library button in action capsule | droplet beside dock | top bar | — |
| Standard landscape | tab dock | same | droplet beside dock | top bar | — |
| Closed portrait | rail nav capsule | Folders root action capsule | rail bottom | rail top | — |
| Closed landscape | rail section menu | in section menu | rail bottom | rail top (More) | — |
| Open portrait, sidebar docked | sidebar | sidebar footer | sidebar header | top bar | docked |
| Open portrait, sidebar hidden | tab dock | Folders root action | droplet beside dock | top bar | — |
| Open landscape, sidebar docked | sidebar | sidebar footer | rail bottom | rail top | docked |
| Open landscape, sidebar hidden | rail nav capsule | Folders root action | rail bottom | rail top | — |
| Split View half | rail nav capsule | Folders root action | rail bottom | rail top | — |

Every row has each destination in exactly one place.

### 5.3 Section switching

- Sections are peers in the UI. **`navigation.reset(...)` is not used: on the Duo simulator it blanked the
  screen** (React deletes the old root first, so the native `UINavigationController` is told to animate to
  an empty and then a replaced stack mid-transition). Folders (`Home`) is the permanent root of the one
  stack; Files and Assistant are pushed on top of it. From the root a section tap is one push. From
  anywhere deeper it is `popToTop`, then the push after 800 ms so two transitions never overlap
  (`goToSection`, `src/ui/chrome/sections.ts`). Re-tapping the active section does nothing; Folders pops
  to the root. Consequence: the iOS edge swipe on Files or Assistant returns to Folders.
- Back pops within the stack (and the iOS edge swipe keeps working).
- The Viewer is full-attention, the one stated exception: no section controls and no Search; Back and
  item actions stay (§9.6).

### 5.4 Sidebar content (open poses)

One `LiquidGlassView` (`effect="regular"`, corner radius 26, inset 8 pt from the top/bottom safe edges
and from the content side):

1. Header row (44): toggle (only when the rail has none), Search (only in open portrait), tree menu `…`.
2. Sections: Folders, All Files, Assistant: 44 pt rows, icon 20 + label 15/400. Selected row: solid
   `palette.ctlStrong` fill, radius 12 (no glass inside glass).
3. "Pinned" label (13/600, `text3`) and the pinned sets.
4. Folder tree: category → creator → set, 44 pt rows, 16 pt indent per level, count trailing
   (13/400 tabular), unseen dot only when the set has unseen items. Type-to-jump through Search.
5. Footer row: Library, with the live connection state (`useConnectionSummary`, `src/ui/kit.tsx:1271`) [C].

---

## 6. Rail anatomy

- Group order top → bottom follows Apple's vertical bar [M:axiom]: **Back, then the prominent action,
  then the rest; spacer; sections; Search at the far end.**
- Back: `GlassIconDroplet` 48, `chevron-left` icon. Hidden on section roots (its slot collapses, so the
  action capsule moves up).
- Action capsule: `GlassCluster` (one `LiquidGlassContainerView`, spacing 10) holding one
  `LiquidGlassView` capsule, width 48, buttons 44×44 stacked with no gaps.
- Nav capsule: same capsule. Active section: solid accent-tinted disc (`accentFill` at 0.18 alpha
  light / 0.28 dark) behind the icon, icon in `accent`. Inactive icons in `glass.textPrimary`.
- Search: `GlassIconDroplet` 48, magnifier icon only, never the word. Active (on the Search screen):
  `tintColor = accentFill`, icon `onAccent`.
- Icons 22 pt inside 44 pt targets in the rail (the system bar draws symbols ~1.27× larger, so 22 here
  matches the system's look of a ~17 pt symbol) [D from M:axiom]. 20 pt everywhere else.
- **Planned (blocked on NitroUI renderer accessibility-label bridge):** every rail button will carry
  an accessibility label equal to its menu title ("Back", "Display options", "Filter", "More",
  "Folders", "All Files", "Assistant", "Search") once `nitro-ui-renderer` exposes `accessibilityLabel`
  on `View`. Currently NitroUI 0.4.0's `View` has no accessibility-label prop.
- The rail draws no background of its own: the strip shows the content's background colour (or the
  viewer's black), just like the reference image. Only the capsules and droplets are glass.

---

## 7. Materials

### 7.1 Rules

1. **Glass is for chrome only**: things that float over content and control it. Content (grid cells,
   set cards, list rows, cards in sheets) is always solid.
2. **No glass on glass.** Nothing glass sits inside a glass surface. Inside the sidebar or a glass panel,
   selection and controls use solid fills.
3. **Native sheets are already glass** on iOS 26 (UIKit page sheets). Their content is solid grouped
   cards; never wrap sheet content in `GlassSheetCard`.
4. Group neighbouring glass in one `LiquidGlassContainerView` so shapes merge and morph.
5. Viewer chrome uses `colorScheme="dark"` and `effect="clear"` over photos.
6. Scroll-edge: content that scrolls under the top bar or tab dock gets the existing fade scrims
   (`TopFadeScrim`, `BottomFadeScrim`, `src/ui/kit.tsx:759`, `:778`) [C]; no hairlines under bars.

### 7.2 Inventory

| Surface | Component | Material |
|---|---|---|
| Rail Back / Search droplets | `GlassIconDroplet` | glass regular, interactive |
| Rail action / nav capsules | `GlassCluster` > `LiquidGlassView` | glass regular, interactive |
| Top bar Back + action capsule (horizontal modes) | `GlassIconDroplet`, `GlassCluster` | glass regular |
| Tab dock + Search droplet | `GlassCluster` (dock pill + droplet merge) | glass regular |
| Docked sidebar | one `LiquidGlassView` | glass regular; rows solid |
| Tag Filter panel | one `GlassSheetCard` | glass regular; list solid inside |
| Search field | one `LiquidGlassView` capsule | glass regular |
| Viewer chrome | droplets / capsules | glass clear, dark |
| Info, Display Options, Pair | native modal sheets | system sheet glass; content solid |
| Grid cells, set cards, rows, Library Hub cards, Assistant bubbles and proposal cards | `View` | **solid** (`palette.panel` / `cell`) |

### 7.3 Fallback

When `isLiquidGlassSupported` is false (iOS < 26 or `UIDesignRequiresCompatibility`), every glass
surface renders an opaque-enough `glass.fill` (dark: the darker fallback) with a 1 pt hairline border
(`glassStyle`, `src/ui/kit.tsx:618`; tokens `src/theme.ts:338-366`) [C]. `GlassSurface` and `GlassIconDroplet`
(`src/ui/chrome/ChromeGlass.tsx`) already route through it [C]; the new rail capsule and sidebar must reuse
`glassStyle`, not add a new path. No surface may ever render transparent
with no fill.

---

## 8. Type, colour, shape, icons

- **Type**: the existing four sizes only (`MOBILE_TYPE_SIZES_PX = [13, 15, 17, 28]`,
  `src/theme.ts:145`) [C], Geist. 28 for section-root titles, 17/600 for screen titles in the top bar,
  15 body and rows, 13 meta and counts with tabular numerals. The 11 pt `MICRO` role
  (`src/ui/kit.tsx:230`) is not used in any new surface (D34: no micro-text).
- **Colour**: one accent (`accent` #2563eb light / #5294ff dark, `src/theme.ts:304`, `:328`) [C], spent
  on active section, active Search, selection and primary buttons. One cool grey family. Star and heart
  colours only on rating and favourite.
- **Shape scale** (stated rule): buttons and capsules are full pills; cells radius 6; set cards 12;
  sheet cards and sidebar rows 12; sidebar 26; glass panel 24. Continuous corners on all.
- **Icons**: bundled SVGs through `SvgIcon` (`src/ui/icons.tsx:54`) [C], outline style, tinted.
  New SVGs needed: `chevron-left`, `chevron-right`, `share`, `ellipsis`, `info`, `star`, `sort`,
  `xmark`. `library.svg` and `server.svg` already exist in `src/assets/icons/` [C] but are not wired
  into `IconName` yet. No emoji or text glyphs as icons (the `GLYPH` map, `src/ui/kit.tsx:602`, is not
  used in new chrome).

---

## 9. Screens

All screens: content region from `contentRect` (§3.1); light and dark from `useTheme`. Copy follows
unslop: no eyebrows, no status chains, labels ≤ 5 words.

### 9.1 Folders (Home, section root)

Purpose: get to a set in two taps.

- Title row: "Folders" (28/600), trailing item count of the library only if it is real data.
- **Pinned**: horizontal strip of set cards (cover 2:3 at 96 pt wide, name 13/600 two lines, count).
- **Recent sets**: same strip, from viewing history.
- **Files**: rows for All Files, Videos, Favourites, Tags, Trash (44 pt, icon 20, label, count).
- **Folder tree**: categories as rows (cover thumb 44, name 15, count, unseen dot when real, chevron);
  tapping pushes `FolderDetail`.
- Actions (rail / top bar): Library (connection state), Import (`plus`), More (sort tree, show hidden).
- Wide poses with the sidebar docked: the tree lives in the sidebar, and the content area shows
  Pinned + Recent as larger set-card grids instead of duplicating the tree.

### 9.2 Folder detail (creator → sets, or set → items)

- **Creator** (folder whose children are sets): grid of set cards (cover 2:3, name, "48 · 3 Dec").
  Columns: 2 compact, 3 at ≥ 560 content width, 4 at ≥ 760.
- **Set** (leaf): the item grid in the user's display mode. Default uniform, 2:3, gap 4, outer padding 8,
  captions off, badges on (video duration, rating ≥ 1).
- End of a set: a solid "Next set" card ("Next: Creator – Outfit · 62") that pushes-replaces the next
  sibling set; the same and "Previous set" are in More. This is the mobile form of D34's `[`/`]`.
- Actions: Display options (`sliders`, opens the `DisplayOptions` sheet), Filter (`tag`, opens the Tag
  Filter panel), More (Select, Sort, Previous/Next set, Pin offline, Share).
- Subfolder strip (existing preference) shows child folders above the grid when present.

### 9.3 All Files (Wall, section root)

Same grid and actions as a set, with a preset filter row (All, Photos, Videos, GIFs; solid chips in the
content, not glass) and the title from the preset ("All Files", "Videos", "Favourites", "Trash").

### 9.4 Display Options (new modal route)

Native sheet, `presentation: "modal"`, `sheetAllowedDetents: [0.6, 0.95]`, grabber, `headerShown: false`.
It reads and writes the persisted prefs through the store, so it needs no props (today it is an
in-screen overlay with props, `src/ui/screens/LibraryScreen.tsx:106`) [C].

Content, solid grouped cards:

1. **View**: segmented Uniform · Justified · Masonry · List.
2. **Columns**: stepper 2–5 with the live result ("3 here") because the count is scaled by content
   width (`responsiveColumns`, `src/ui/gridLayout.ts:29`) [C]. Pass the **content** width, never the
   window width.
3. **Thumbnail**: 2:3 · 1:1 · 4:5 · Fit (adds 2:3; hidden for Justified/Masonry/List).
4. **Show on cards**: Filename & extension · Resolution & size · Rating & format badges (toggles).
5. **Subfolder strip** toggle.
6. **Sort**: Name · Newest · Oldest · Rating · Size · Random.
7. Top row: title "Display" (17/600) and Done.

List mode ("List") is the file view: 68 pt rows (`LIST_ROW_HEIGHT`, `src/ui/gridLayout.ts:18`) [C] with
thumb 52, filename 15 one line, then "JPG · 40 MP · 48.2 MB" in 13 tabular, rating trailing.

### 9.5 Tag Filter panel (stays in-screen)

It filters the screen's own state live, so it stays an in-screen panel, but only inside the content
region (never under the rail or sidebar). Compact: bottom panel up to 70% height. Content width ≥ 560:
trailing panel 320 wide, full content height. One `GlassSheetCard`; two solid columns inside (tags with
counts, formats), Include/Exclude, Match all/any, Clear, Done.

### 9.6 Viewer

- **Stated exception to §3.3 and §5.2:** a full-attention screen, so no section controls and no Search
  (`useScreenChrome({ tone: "dark", sections: false, search: false })`). Rail (or top bar) switches to
  dark clear glass.
- Actions in priority order: Info (prominent), Favourite, Rate, Share, More (Save to Photos, Open in
  folder). Rate (`star` icon) opens a horizontal 5-star popover anchored to the button; rating also stays
  in the Info sheet. No separate rating capsule, so the Viewer fits the same `planRail`: 5 actions
  → level 0 in closed portrait (48+12+224 = 284 of 464), level 1 [Info, More] in closed landscape
  (284 > 265) [D].
- Tap toggles chrome; the status UI stays (it is the system's). Default: **avoid controls** on (fit the
  image inside the content rect) with a Display setting to fill the screen instead.
- Paging by swipe, zoom toggle 1×/2×/3× as today (`src/ui/screens/ViewerScreen.tsx:1-3`) [C].

### 9.7 Info (modal sheet)

Native page sheet `[0.9]` as today (`src/App.tsx:44-48`) [C]. Content pads by the sheet controller's own
safe area (on the closed outer display the sheet may receive the side inset). Solid sections in D34's
order: preview, palette strip, name and format, identity rows, tags by group, notes, source URL,
properties. Top row: Close, star rating, Trash.

### 9.8 Search

- Field at the top of the content region: one glass capsule, magnifier icon, `TextInput` with
  placeholder "Sets, creators, tags". In rail modes the rail Search droplet shows active; tapping it
  again focuses the field.
- Results: matching **sets and creators first** (folder rows, jump straight in), then items in the
  current display mode. Filter chips (Tags, Rating, Color, Type) as solid chips under the field.
- Keyboard: results list bottom inset follows `useKeyboardInset`.

### 9.9 Assistant (section root)

Conversation in the content region; composer pinned to the content bottom, above the tab dock in
compact horizontal mode and directly on the bottom inset in rail modes; rides the keyboard via
`useKeyboardInset`. Proposal cards solid with Apply / Undo (unchanged behaviour,
`src/ui/screens/AssistantScreen.tsx:1-3`) [C].

### 9.10 Library Hub

Pushed screen, solid grouped cards: Connection (host, state, Switch), Offline & sync (queue, Sync now),
Disk cache (size, Clear), Pinned offline sets, Pair new host. Copy stays as in
`src/ui/screens/ServerScreen.tsx` minus status chains.

### 9.11 States

Every grid screen designs loading (skeleton cells at final size), empty (one sentence + one action:
"No items in this set." / "Clear filters"), offline (cached content + `StatusBanner`), error (what failed
+ Retry).

---

## 10. Implementation plan, file by file

New directory `src/ui/chrome/`:

| File | Contents |
|---|---|
| `geometry.ts` | All §2.2 constants with provenance comments; `resolveChrome`, `planRail`, `contentRect`. Pure, no nitro imports. |
| `ChromeContext.tsx` | `ChromeProvider` and `useScreenChrome({ title?, back?: boolean, actions: RailAction[], tone?: "light" \| "dark", hidden?: boolean, sections?: boolean, search?: boolean })` (`sections`/`search` default true; only the Viewer sets them false). Screens declare chrome; they never draw it. |
| `AppFrame.tsx` | Per-screen frame (baseline of §1.3): reads `useSafeFrame` (`src/ui/kit.tsx:147`), calls `resolveChrome`, lays out content rect + `Rail` or `TopBar`/`TabDock` + `Sidebar`. |
| `Rail.tsx` | Renders a `RailPlan` on the given edge: droplets, capsules, More and section menus (reuse `PlusMenu` `src/ui/kit.tsx:799`, anchored to the triggering button). |
| `TopBar.tsx` | Horizontal-mode top bar (Back, title, action capsule; ☰ and ⌕ in open portrait). |
| `TabDock.tsx` | Compact horizontal dock + Search droplet, from `LIQUID_GLASS.dock`; replaces `GlassSegmentedDock` use on Home. |
| `Sidebar.tsx` | Docked sidebar (§5.4); shown/hidden state persisted per mode in storage. |
| `sections.ts` | Section list (id, label, icon, route) and `goToSection(navigation, id)` (§5.3). |
| `DebugInsets.tsx` | Dev-only overlay printing width, height, the four insets, mode, rail level; outlines the strip and content rect. Enabled by a storage flag. |
| `ChromeOverlay.tsx` | Only if the §1.3 spike passes. |

Changes to existing files:

| File | Change |
|---|---|
| `src/App.tsx` | Wrap in `ChromeProvider`; add `DisplayOptions` modal route (`headerShown: false`, detents `[0.6, 0.95]`, grabber). Keep one `createStackNavigator` and `FULL_BLEED`. |
| `src/ui/routes.ts` | Add `DisplayOptions: undefined`. |
| `src/ui/icons.tsx` + `src/assets/icons/*.svg` | Add the icons of §8; wire `library` and `server`. |
| `src/ui/kit.tsx` | Keep `GlassCluster`, `glassStyle` and the fallback paths (the retired `GlassDroplet` / `GlassPill` were removed; the chrome uses `GlassIconDroplet` / `GlassSurface`). Add `RailCapsule` (vertical capsule of 44 pt buttons). (The old `Screen` wrapper was removed: it had no callers.) |
| `src/theme.ts` | Add `RAIL` tokens mirroring `geometry.ts` sizes for drawing (geometry stays the source of truth). Dock tokens unchanged. |
| `src/ui/logic.ts` | `ThumbnailAspect` gains `"tall"` (2:3, label "2:3"); defaults: `thumbnailAspect: "tall"`, `showFilenames: false`, `showMetadata: false`. |
| `src/ui/gridLayout.ts` | Dense uniform constants: `UNIFORM_PAD = 8`, `UNIFORM_GAP = 4`, `UNIFORM_ROW_GAP = 4`; `uniformThumbHeight` handles `"tall"` (×1.5). |
| `src/ui/screens/FoldersScreen.tsx` | Rewrite: Home (§9.1) and FolderDetail (§9.2) inside `AppFrame`; delete the floating top chrome, slide-over drawer, `SplitHomeWorkspace` and the compact-landscape overlay. |
| `src/ui/screens/LibraryScreen.tsx`, `SearchScreen.tsx`, `AssistantScreen.tsx`, `ServerScreen.tsx`, `ViewerScreen.tsx` | Move into `AppFrame`; declare chrome with `useScreenChrome`; remove per-screen floating chrome. |
| `src/ui/screens/WallChrome.tsx` | Keep `FilterStrip` and `SubfolderStrip` as content rows; delete `FloatingTopChrome`, `WallTopBar`, `WallBottomBar`. |
| `src/ui/screens/DisplayOptionsSheet.tsx` | Becomes the `DisplayOptions` route screen; solid cards; drop `GlassSheetCard`. |
| `src/ui/screens/TagFilterSheet.tsx` | Positioned inside the content rect; trailing panel at ≥ 560. |
| `src/ui/screens/InfoScreen.tsx` | Pad by the sheet's own insets; no other layout change in this plan. |

Data flow: `AppFrame` is the only consumer of `resolveChrome`. Screens get `contentRect` from context
for column math (`responsiveColumns(columns, rect.w)`) and `scrollInsets` for their scroll padding.

---

## 11. Milestones

**M0: measure (blocking).** Lease an iPhone Duo simulator on iOS ≥ 27.1 (`simlock catalog --platform
ios`; on 2026-12-09 the catalog listed no iOS platform, so ask the owner session if it is still empty).
Build with `DebugInsets` on and every route at `headerShown: false` (the app's real configuration; the
84/34 figures were read inside a system navigation container and may differ). For every row of §2.1 (both closed landscape rotations, both open landscape
rotations, both Split View halves, plus a standard iPhone portrait and landscape): record the four
insets and a screenshot showing where the status items sit. Fill the table, set `STATUS_ZONE_*` and `CAMERA_ZONE`
(round up to the next 8), and commit the measurements as comments next to the
constants with date and simulator name.

**M1: shell + one screen, then show Fred.** `geometry.ts` + tests, `ChromeContext`, `AppFrame`, `Rail`,
`TopBar`, `TabDock`, `Sidebar`, `sections.ts`; Folders and FolderDetail (set grid) rebuilt. Run the
overlay spike (§1.3). Deliver light and dark screenshots of a set grid in all poses of §2.1 to the
owner session. **Stop here until Fred approves.**

**M2: remaining screens.** All Files, Search, Assistant, Library Hub, Viewer chrome, Display Options
route, Tag Filter panel.

**M3: states, motion, cleanup.** Loading/empty/offline/error states; delete dead chrome code; full-motion
recording per flow (rotate and open/close mid-task: state and scroll position must survive); update tests;
independent review.

Motion vocabulary (one set, app-wide):

- Press: scale 0.97 on droplets/capsule buttons, background highlight on rows, 120 ms ease-out, on press-in.
- Rail level change and mode change (rotation, open/close): cross-fade the chrome 200 ms; content
  re-lays out without animation.
- Sidebar show/hide: spring, damping 1.0, response 0.35, from the live position; swipe to
  close inherits velocity.
- Menus grow from their trigger button. Section switches do not animate.

---

## 12. Test delta

Existing assertions this design changes (all in `mobile/tests/suzaku-v3.test.mjs` unless noted):

| Line | Assertion | Change |
|---|---|---|
| 34-40 | Defaults: uniform, 3 columns, `"square"`, filenames on | `"tall"`, filenames off, metadata off. Mode and columns unchanged. |
| 121-137 | Uniform cell math with `UNIFORM_PAD`/`UNIFORM_GAP`; title says "airy gallery cards" | Same formulas, new constants; rename the test; add a `"tall"` (×1.5) case. |
| 139-146 | `responsiveColumns(3, 951) === 5` etc. | Keep the function; add a test that screens pass content width (e.g. open landscape docked: 587 → 4). |
| 254-269 | One root stack, all routes full-bleed, Info/Pair modal | Still holds; add `DisplayOptions` modal with `headerShown: false`. Add: no `createBottomTabNavigator`, no `createSplitNavigator`, no `headerShown: true` anywhere. |
| 271-279 | Viewer source contains `insets.top + 8` | Replace with: Viewer declares chrome via `useScreenChrome` with `tone: "dark"`. |
| 281-295 | Screens contain `GlassCluster`; `DisplayOptionsSheet` and `TagFilterSheet` use `GlassSheetCard` | `GlassCluster` moves to `chrome/Rail.tsx`, `TopBar.tsx`, `TabDock.tsx`. Display Options must **not** use `GlassSheetCard` (glass on glass); Tag Filter still does. |
| 297-312 | kit layout invariants, explicit Thumb heights, no `aspectRatio` | Keep; extend the scan to `src/ui/chrome/`. |
| 315-330 | `GlassSegmentedDock` and `SplitHomeWorkspace` on Home; `label: "Browse"`; Search droplet `size={50}`; Home strings "Videos & Reels", "All Tags" | Replace with: Home renders inside `AppFrame`; sections are Folders / All Files / Assistant; Search control has no text label and an accessibility label "Search"; Home rows "All Files", "Videos", "Favourites", "Tags", "Trash". |
| `core.test.mjs:250` | Dock has three tabs plus Search | Still holds. |
| `core.test.mjs:182` | Dock tokens | Unchanged. |

New file `tests/suzaku-duo-chrome.test.mjs` covers §3.4.

---

## 13. Open questions (owner or M0 decides)

1. Status-zone height and its end in each landscape rotation (M0).
2. Whether NitroUI's `reset` animates (M1, §5.3).
3. Whether the persistent overlay works (M1 spike, §1.3).
4. Section labels: this plan uses "Folders / All Files / Assistant". D33 says "Folders and Library"; the
   Library destination here is the server/sync hub. Owner confirms the names.
5. Partially folded (book/tabletop) poses: the 27.1 reserved-region API is not exposed by NitroUI, so
   the grid cannot widen its gutter at the fold. Scrolling grids need no displacement [M:axiom]; the
   rail and sidebar are at the edges, away from the fold. Accept for v1.

---

## 14. As built (M1 + M2), deviations from the plan above

Verified on the iPhone Duo simulator in light and dark in closed portrait, closed landscape (both rotations),
open landscape and open portrait. Not verified: a standard iPhone and Split View (no device leased).

- **Files**: `mobile/src/ui/chrome/` has `geometry.ts`, `sections.ts`, `ChromeContext.tsx`, `ChromeGlass.tsx`,
  `ChromeMenu.tsx`, `Rail.tsx`, `TopBar.tsx`, `TabDock.tsx`, `Sidebar.tsx`, `CoverStrip.tsx`, `SectionGate.tsx`,
  `AppFrame.tsx`, `DebugInsets.tsx` (off by default). `ChromeOverlay.tsx` (the §1.3 spike) was not built: every
  screen renders inside `AppFrame`.
- **Section switching**: see §5.3 (`reset` blanks the native stack; pop then push after 800 ms through a navigator
  registered by `SectionGate`).
- **List headers**: NitroUI lays List-mode rows out at the average height of the header items above them, so every
  header entry in `ItemGrid.headerRows` is its own List item of exactly the row height (68).
- **Search field** is a solid field (not a glass capsule) at the top of the content; the filter chips are a fixed
  44pt row of solid chips (Colour and Type cycle on tap) instead of the earlier inline swatch row.
- **Info and Pair sheets** pad by the side insets; a system sheet spans the Duo strip, so unpadded controls sat
  under the status cluster.
- **Accessibility labels**: the NitroUI view API has no accessibility-label prop, so rail buttons carry a `label`
  (used for menu titles) but VoiceOver names are not set. Needs a native bridge.
- **Select** and the Tag Filter live in the More / Filter actions; the multi-select bar still floats inside the
  content while selecting (the dock steps aside), it was not moved into the rail.
