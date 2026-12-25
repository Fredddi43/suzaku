# Cutting-edge UI and design skills, and a redesign blueprint for Suzaku

Researched 2026-12-10. Scope: (1) the design/UI/motion agent skills worth using, (2) what top products and design engineers do that makes people stop scrolling, (3) a ranked 10-point blueprint for Suzaku desktop (Rune) and mobile (NitroUI).

Every number below carries a source URL, or is tagged **[repo]** (read from this repo or the pinned Rune checkout) or **[mine]** (my proposal, not a quoted rule).

---

## 0. Read this first

### 0.1 The brief conflicts with a saved rejection

`phoenix-ui-direction` (memory) and `docs/design/suzaku-mobile-duo-spec.md` §0.1 record that Fred **rejected round 3: "Muse-style masonry on black, floating glass… art project photography app, unusable"**. His library is category → creator → set (30–100 items per set), 54k folders, browsed daily. The brief's headline ideas (full-bleed gallery, floating glass islands instead of header bars) are very close to what he rejected.

So this blueprint does **not** dissolve the layout. It keeps the **dense uniform grid, docked sidebar, set-first navigation and jump search**, and gets the "whoa" from material, light, shared-element motion, set-card craft and one morphing glass island. The truly radical variant is in §6 as a **labelled option**, not the default.

### 0.2 Two counter-signals from the people we are copying

- Rauno Freiberg (Vercel), 2026-11-25, 196k views: *"I will not overwhelm your attention. I will not design without thought. **I will not use progressive blur.** I will not cause layout shift. **I will not make glass liquid.** … I will not make it boring."* https://x.com/raunofreiberg/status/2125641835003654572 (project: gobacktobasics.com, per https://agihunt.info/en/p/1a214d35e909483b8d850077ad3 — secondary).
- Rauno, 2026-12-10: *"If you thought the work was done at 'I love it', then I recommend pushing until you reach 'I hate it'. Then it's really done."* https://x.com/raunofreiberg/status/2130824490049323391
- Apple itself retreated at WWDC 2026: iOS/macOS 27 reduce default transparency, add a transparency slider, a darkened edge and brighter specular highlights (secondary sources: https://www.urdesignmag.com/ios-27-liquid-glass-slider-apple-design-wwdc26/, https://gadgetbond.com/apple-liquid-glass-transparency-slider-wwdc-2026/; Wikipedia summary https://en.wikipedia.org/wiki/Liquid_Glass). I did not find Apple's own page for these changes.

**Consequence:** glass is a seasoning, used on a few small floating things. It is not the base material. Most of the app is opaque, tonal, and precisely aligned.

### 0.3 Your current screenshots are a weak baseline

`/tmp/opencode/snap_final/set.png`, `viewer.png`, `assistant.png`, `set_light.png` show **placeholder red gradients, no photos**, and the Kyoto demo set, not the real library. Several "flat" impressions come from that (huge empty gradient tiles, no image edges, a dead inspector preview). The screen Fred actually lives in is shown in `docs/design/browse-sets.png`, but that is a **committed mock** (rendered from `docs/design/browse.html`, commit `d0e2293`), not a screenshot of the running app. Built vs mock, checked in code:

| Element in the mock | Status |
|---|---|
| Floating prev/next creator pill | **Built**: `creator-nav` in `grid.rs` (test at `grid.rs:4179`). D34 (`docs/decisions.md:79`) already specifies "Only that pill floats over the grid" and "restrained Liquid Glass floating chrome". |
| Hover scrub with progress bar | **Built for videos only** (`grid.rs:1751`, 120 ms dwell). Scrubbing a *set card* through its items is **planned**. |
| Ambient colour behind the viewer image | **Built**: `viewer.rs:732` ("cinema darkroom ambient color bleed from the active image's dominant swatch"); inspector aura at `inspector.rs:996`. |
| Stacked/peeking set cards, set-level ambient wash, masthead | **Not built.** |

What I can say from the screenshots without overreaching:

| Observation | Where | Why it reads flat |
|---|---|---|
| Three docked columns of near-identical charcoal (`#111114` / `#16161a` / `#101013`) | `set.png` | Tonal steps are too small to carry hierarchy; no lit focal area. |
| Tile content is a flat gradient with a `★n` pill | `set.png` | No edge definition, no depth: tiles are rectangles on a rectangle. (Placeholder artefact; real photos fix half of this.) |
| Inspector shows a 360×530 empty matte with a "JPG" glyph | `set.png` | Dead area at the most valuable spot. |
| Viewer is pure black with a plain image and a bare translucent strip | `viewer.png` | No ambient light; the image does not "sit" anywhere. |
| Press scales in code are 0.91, 0.92, 0.93, 0.94, 0.95, 0.96, 0.97, 0.98 | **[repo]** `header.rs`, `viewer.rs`, `sidebar.rs` | Inconsistent tactile feel. Sources agree on one value (0.96–0.97), see §1.3. |
| `backdrop_blur(12.0)` on **per-tile** badges: `set-video-*`, `set-count-*`, `item-badge-*`, `item-pill-*` (`grid.rs:1434, 1459, 1921, 2283`), each over `theme.scrim` | **[repo]**, read | Confirmed per tile. With 60–100 visible tiles that is up to a few hundred blur passes (each a render-target copy in Rune). Not profiled, so unmeasured, but this is the first thing to fix (§7). A 6–16 px badge over a photo gains nothing visible from blur. |

### 0.4 Evidence tiers

- **Primary, fetched this session:** emilkowalski/skills SKILL.md; Jakub Krehel's article and skill files (raw GitHub); Vercel Web Interface Guidelines; WWDC25 sessions 219 and 356; Linear's redesign post; benji.org/family-values; rauno.me interaction-design essay; Muse's own page; Rune source at rev `fa6790b` (`~/.cargo/git/checkouts/rune-c9b805e9ed8a3730/fa6790b`); `nitro-ui-glass` source in `mobile/node_modules`.
- **Secondary (search summaries / mirrors):** star and install counts, iOS 27 changes, Alcove details, Raycast design analyses, progressive-blur recipes.
- **Not verified, see §8:** most X/Twitter content. The X tool worked for one handle and then paused itself after an error, so I only have Rauno's posts.

---

## 1. Part 1: skills

### 1.1 What is already installed here (use these, don't add more)

Your skill list already contains the highest-signal ones. Counts below are from search mirrors, not GitHub: treat as rough.

| Skill (installed name) | Upstream | What it encodes that matters for Suzaku |
|---|---|---|
| `emil-design-eng`, `animate`, `apple-design`, `animation-performance`, `choreograph`, `gestures`, `improve-animations` (all in the session skill list); `review-animations` is also on disk under `~/.claude/skills/` | https://github.com/emilkowalski/skills (Emil Kowalski; `npx skills@latest add emilkowalski/skills`) | A **decision order for motion** (frequency → purpose → easing → duration), custom curves, spring rules, interruptibility, gesture velocity thresholds. Details in §1.2. |
| `better-ui`, `better-motion`, `better-typography`, `better-layout`, `better-interface` | https://github.com/jakubkrehel/make-interfaces-feel-better and https://github.com/jakubkrehel/skills (Jakub Krehel) | Concentric radii, shadow-as-border stacks, image outlines, `0.96` press scale, 44/40px hit areas, tabular numbers. Details in §1.3. |
| `web-design-guidelines` | https://github.com/vercel-labs/agent-skills (Vercel Web Interface Guidelines) | Review checklist: interruptible motion, no `transition: all`, virtualize big lists, skeleton show-delay 150–300ms and min-visible 300–500ms. |
| `gridlines` | Karri Saarinen–style "margin exercise" | One set of vertical edges across sidebar, toolbar, panels. Direct fit for Rune's three-pane shell. |
| `appllama-app-design-skill`, `axiom-swiftui`, `mobile-native` | various | Mobile: Apple HIG fidelity, glass rules, "no glass on glass". Already applied in `suzaku-mobile-duo-spec.md` §0.4. |
| `frontend-design` | https://github.com/anthropics/skills (listing: https://www.skills.sh/anthropics/skills/frontend-design) | Generic anti-template aesthetic direction. Web-oriented; low marginal value for native Rust UI. |
| `high-end-visual-design`, `design-sweep` | third-party | Web marketing rules (macro whitespace, double-bezel cards). Already judged not applicable in `suzaku-mobile-duo-spec.md` §0.4. |

### 1.2 Emil Kowalski's rules (from the fetched SKILL.md)

Source: https://github.com/emilkowalski/skills/blob/main/skills/emil-design-eng/SKILL.md

- **Frequency decides everything.** 100+/day (keyboard shortcuts, command palette): **no animation**. Tens/day (hover, list navigation): remove or heavily reduce. Occasional (modals, drawers): standard. Rare: delight allowed. "Never animate keyboard-initiated actions."
- **Easing:** ease-out for enter/exit; ease-in-out for on-screen movement; never ease-in in UI. Custom curves: `cubic-bezier(0.23, 1, 0.32, 1)`, `cubic-bezier(0.77, 0, 0.175, 1)`, drawer `cubic-bezier(0.32, 0.72, 0, 1)`.
- **Duration:** press 100–160ms; tooltips 125–200ms; dropdowns 150–250ms; modals/drawers 200–500ms; UI stays under 300ms.
- **Springs** for drag, interruptible gestures and alive elements; bounce 0.1–0.3 and mostly avoid it; springs keep velocity when interrupted.
- **Press:** `scale(0.97)` (range 0.95–0.98). **Entrances** never from `scale(0)`: start at 0.95 with opacity 0. Exits faster than enters.
- **Stagger** 30–80ms between items, non-uniform, never blocking interaction.
- **Gestures:** dismiss on velocity above **0.11** (distance ÷ time) even if the distance threshold is not met; damping past boundaries.
- **Perf:** animate transform and opacity only; blur under 20px (expensive in Safari).
- Raycast has no open/close animation (https://emilkowal.ski/ui/you-dont-need-animations, summarised by search; Rauno's essay says the same about macOS context menus and the app switcher).

### 1.3 Jakub Krehel's rules (from the fetched skill files)

Sources: https://raw.githubusercontent.com/jakubkrehel/make-interfaces-feel-better/main/skills/make-interfaces-feel-better/SKILL.md, `.../surfaces.md`, `.../animations.md`, and https://jakub.kr/writing/details-that-make-interfaces-feel-better

- **Concentric radius:** `outer = inner + padding`. If padding is above 24px, treat as separate surfaces. (Apple says the same: capsule = half height; concentric = parent radius minus padding, WWDC25 356 https://developer.apple.com/videos/play/wwdc2025/356/.)
- **Shadow as border**, light: `0 0 0 1px oklch(0 0 0 / .06), 0 1px 2px -1px oklch(0 0 0 / .06), 0 2px 4px 0 oklch(0 0 0 / .04)`; hover `.08/.08/.06`. Dark: one ring `0 0 0 1px oklch(1 0 0 / .08)`, hover `.13`.
- **Image outline:** `1px` at 10% pure black (light) or pure white (dark), offset −1px. Never a tinted neutral ("reads as dirt on the image edge").
- **Press:** always `0.96`, never below 0.95. **Icon swap:** scale 0.25→1, opacity 0→1, blur 4→0px, spring `duration .3, bounce 0`.
- **Hit area:** 44px touch, at least 40px dense desktop. Optical alignment: icon-side padding = text-side padding − 2px; play triangle `+2px` right.
- **Type:** `tabular-nums` for changing numbers, `antialiased` on macOS, `text-wrap: balance`/`pretty` (web only).
- **Motion restraint:** no custom animation on high-frequency interactions; motion is never the only feedback channel.
- Review method worth copying: replay motion at **10% speed** and walk every state.

### 1.4 Impeccable, Taste-skill: judged, not installed

| Repo | What it is | Verdict for Suzaku |
|---|---|---|
| https://github.com/pbakaus/impeccable (Paul Bakaus, Apache-2.0; site impeccable.style) | One `/impeccable` skill with ~24 commands (`critique`, `audit`, `polish`, `bolder`, `quieter`, `distill`, `typeset`, `layout`, `animate`, `overdrive`, `live`, `document`), plus a deterministic detector with 62 rules and `PRODUCT.md`/`DESIGN.md`. Names `ios`/`android` modes using HIG/Material. (Fetched the repo landing page only; I did not read the skill files.) | **Optional.** Useful for `critique` and `polish` passes on the HTML mocks in `docs/design/*.html`, and `document` to write a `DESIGN.md`. Its anti-pattern list (Inter-for-everything, purple→blue gradients, cards in cards, grey text on colour) is web. The detector scans web pages and JSX, not Rune. |
| https://github.com/Leonxlnx/taste-skill (MIT, tasteskill.dev) | Anti-slop **web marketing-site** framework with three dials (design variance, motion intensity, visual density), a gate script and copy lint. | **Skip.** Steal the idea of explicit dials, and its motion numbers: card hover lift `2px`, image zoom `1.02–1.03` inside its frame, nothing moving past 5s without a pause, no fade-in on scroll. |

Net recommendation: **no new installs.** If you want one, Impeccable for `critique`/`polish` on mocks. Every skill above is web-first; none of them knows Rune springs, so the values in §5 are translated by me.

### 1.5 Techniques to adopt immediately (cheap, high value)

1. One press scale everywhere: `0.96` (Jakub) / `0.97` (Emil); Rune's own doc comment says "0.96 to 0.97" **[repo]** `el/visuals/interaction.rs`.
2. Image edge ring: 1px white 10% inside the tile edge (dark theme), black 10% (light).
3. Concentric radii audit across tile → badge → capsule.
4. Tabular figures on every count (the theme already has `TYPE_MICRO_TABULAR`, so use it consistently).
5. Zero animation on keyboard navigation (arrow keys, prev/next set, palette open).
6. Review motion at 10% speed.

---

## 2. Part 2: what the benchmark products actually do

### 2.1 Visual-library products

| Product | Verified detail | What to take |
|---|---|---|
| **Muse** (https://www.theodorehq.com/muse, fetched) | Native Mac app built around three small ambient surfaces: a radial **capture dial** at the cursor (hold Control while dragging), a global **recall launcher** with ⌘1–⌘4 per result, a screen-edge **Shelf**. **Opening an image tints the backdrop to its colours.** Hovering a card shows colour dots; clicking copies the colour. Moodboard / Cards / List plus a freeform canvas. | Ambient tint from the item palette. Colour dots on hover. Not the masonry look: that is what Fred rejected. |
| **Apple Photos, iOS 26** (https://www.macrumors.com/guide/ios-26-photos-app/, https://www.macstories.net/stories/ios-and-ipados-26-the-macstories-review/16/) | Two-button floating glass bar over a full-bleed library; scrolling morphs it into Years/Months/All glass segments plus a search button; Select makes buttons bounce and morph. MacStories: Photos is one of their favourite Liquid Glass uses *because the content under the controls is so varied*. | One glass control group that **morphs** between states instead of multiple fixed bars. |
| **Cosmos** (https://www.cosmos.so/, text only) | Image-first, restrained chrome, sentence-case quiet copy, interactive feature demos (search by colour, find similar). I could not read CSS, fonts or colours. | Restraint; colour search as a visible feature. |
| **mymind** (https://mymind.com/, text only) | "Folders are dead", no tags or social features; presentation adapts to content type; calm resurfacing. | Philosophy only. Fred's workload is folders, so not applicable. |
| **Eagle** (https://en.eagle.cool/) | Hover or Space previews media; layouts Waterfall/Justified/Grid/List; colour filter. | Already matched. Our difference is scale. |
| Savee, Are.na, Kive, Fabric, Kinopio, Pinterest | Only comparison blog pages (e.g. https://fabric.so/comparison/best-visual-inspiration-library), which are biased and have no UI detail. | **Not researched.** No claims made. |

### 2.2 Desktop and spatial-craft products

| Product | Verified detail | What to take |
|---|---|---|
| **Linear refresh** (https://linear.app/now/how-we-redesigned-the-linear-ui, fetched) | Theme generation moved from HSL to **LCH** (perceptually uniform); each theme went from **98 variables to 3**: base colour, accent, contrast. Chrome colour deliberately limited so it stays neutral. Inter Display for headings, Inter for the rest. Alignment of icons/labels across sidebar and tabs "felt after a few minutes, not noticed right away". | Generate all surface tones from base+accent+contrast in OKLab/LCH instead of hand-picked hexes. Use `gridlines`. |
| **Family wallet** (https://benji.org/family-values, fetched; no numeric values given) | "We fly instead of teleport": directional transitions; persistent elements **travel** between screens instead of being redrawn; trays vary in height, one job each, can grow out of the button that opened them and morph to full screen; button labels morph with shared letters (Continue→Confirm); commas slide as digits are typed; "Delight-Impact Curve": the more rarely a thing is used, the more delight it gets, so the frequent flow stays quiet. | Shared-element open (tile→viewer), morphing island, rolling numbers. |
| **Rauno's interaction essay** (https://rauno.me/craft/interaction-design, fetched) | Interruptibility; momentum retained when dismissing; destructive gestures only trigger on **release**; spatial consistency (things open from where they live); Fitts's law corners; frequency vs novelty; macOS context menus appear instantly. | Same rules as Emil, from a second source. |
| **Alcove / notch islands** (https://www.theodorehq.com/macdept/app/alcove, https://github.com/samidun26/dynamic-island-mac) | Alcove is closed source; the clone's tricks are: rest state exactly the size of the notch and black; state and geometry derived then committed in **one spring transaction**; reversing mid-animation never snaps. | One state machine → one spring transaction for the island. |
| **Raycast** | No open/close animation (Emil essay above). Third-party design analyses say near-black, 1px hairlines, 6–16px card radii, Inter with `ss03` (https://github.com/VoltAgent/awesome-design-md/blob/main/design-md/raycast/DESIGN.md, reverse-engineered, not official). | Instant keyboard UIs. |
| **Arc / Dia** | Dia's own post says "Tuesday morning familiarity": start from what users know (https://browsercompany.substack.com/p/the-strategy-behind-dias-design). Arc's Peek is a large preview layer floating over the window. | Familiar layout, craft on top: exactly this blueprint's stance. |
| **Apple Liquid Glass** (https://developer.apple.com/videos/play/wwdc2025/219/ and /356/, fetched) | See §2.3. | Rules for when glass is allowed. |
| Zed, Things 3, Craft, Amie, Paco Coursey | **Not researched.** Benji names Things as the inspiration for token drag-reorder. | No claims. |

### 2.3 Liquid Glass rules that matter (Apple primary sources)

From WWDC25 219 and 356:

- Glass is **only the navigation layer floating above content**. "Don't use glass everywhere" (a table view must not be glass). **Never glass on glass.** **Never mix Regular and Clear.**
- **Regular** (default): adaptive, legible over anything. **Clear** only if all three hold: over media-rich content, content tolerates a dimming layer, and the content above the glass is bold and bright.
- **Tint** only the primary action; solid fills break the material.
- Small glass flips light/dark with its background; large glass (sidebars, menus) **does not flip**.
- Shadows get stronger over text and weaker over solid light backgrounds.
- **Scroll edge effect:** a blur and fade that replaces hard dividers under floating UI, **one per view**, never stacked. **Soft** style on iOS/iPadOS, **hard** style mostly on macOS (and where pinned headers/column labels exist). Not decorative: use only where floating UI actually overlaps scrolling content.
- Concentricity: capsule radius = half height; nested radius = parent minus padding; phones: "a capsule with extra margin" near screen edges.
- Sheets should visibly spring from the control that opened them.
- Accessibility adaptations (Reduce Transparency, Increase Contrast, Reduce Motion) are expected to be honoured.

### 2.4 Why traditional three-column dark apps feel flat, and what changes it

| Cause | Fix used in this blueprint |
|---|---|
| Near-equal surface tones, no light source | Subtle top-lit ambient wash from the active set's palette (§5 item 5); border ring with a top-to-bottom gradient (item 1). |
| Rectangles with no edge definition | 1px image ring + concentric radii + stacked-card edge for sets (items 1, 2). |
| Teleporting navigation | Pointer-opened shared-element flights tile→viewer (item 4), morphing island (item 3). |
| Static chrome bars with hairline dividers | Hard scroll-edge fade under a docked header deck (item 6, needs Fred's OK) instead of a divider. |
| Everything animates the same way, or nothing does | Frequency-classed motion constitution (item 8). |
| Numbers and titles are plain | Rolling tabular counts, a masthead title that docks into the toolbar (items 7, 10). |

What I could **not** back with a primary source: any claim that "edge-to-edge gallery with floating islands" is what makes designers stop scrolling. The evidence I found (Apple Photos, MacStories) supports floating glass over *varied photographic content*, and Rauno and Apple's iOS 27 changes point the other way on over-using it.

---

## 3. Rune and NitroUI: what exists (verified)

Rune rev `fa6790b`, path `~/.cargo/git/checkouts/rune-c9b805e9ed8a3730/fa6790b/crates/`. All of these are `pub fn` on `El` unless noted.

| Capability | Definition | Behaviour worth knowing |
|---|---|---|
| `backdrop_blur(sigma)` | `rune/src/el/backdrop.rs:149` | Blurs what is already drawn behind in the same window, then draws the fill as a tint. Same on every platform. Skipped when system Reduce Transparency is on. Stops growing past ~78pt at 2×. Copies the render target, so **each use costs a blur pass**. |
| `system_material(SystemMaterial::{Glass,Popover,Sidebar})` / `_with(MaterialParams)` | `el/backdrop.rs:93,118`, enum `system_material/mod.rs:47` | Real `NSGlassEffectView` on macOS 26+. Windows/Wayland get blur recipes. Per-window cap on native views (`MAX_NATIVE_MATERIALS`); extras draw a fallback. `Glass` forces `continuous_corners`. `MaterialParams` has `luminosity_opacity`, `tint_opacity`, `saturation` (≤4.0). |
| `WindowBackdrop::{None, Mica, MicaAlt, Acrylic, Blur…}` | `window/backdrop.rs:105` | Whole-window OS backdrop (Windows 11, Wayland). |
| `border_gradient(width, top, bottom)` | `el/visuals/paint.rs:169` | Gradient ring, top→bottom. |
| `radial_gradient(…)`, `linear_gradient(angle, stops)` | `paint.rs:234, 261` | Fills. |
| `box_shadow(Shadow{x,y,blur,spread,color,inset})` | `paint.rs:216`, struct `el/visuals/mod.rs:19` | Multi-layer shadows by repeated calls; `inset` supported. |
| `continuous_corners()` | `paint.rs:37` | Apple's squircle curve. |
| `matched(id)`, `matched_motion`, `matched_crop`, `matched_in_place` | `el/motion.rs:311–364` | Shared-element flight between two elements with the same id. Default spring `tok::motion::REFLOW`. Flies above the window inside the destination's clips; children keep final layout (a `SurfaceFit::Fill` picture zooms without distortion). Under Reduce Motion nothing flies. |
| `scroll_edge_fade(width)` | `el/scroll.rs:135` | Edge fade on a scroll view; has a test that it allocates nothing per frame. |
| `clip_fade(l,t,r,b)` / `clip_fade_linear` | `paint.rs:571,579` | Soft mask on any element. |
| `hover_group()`, `hover_group_shared(key)`, `hover_group_focus()`, `hover_group_pointer()` | `el/visuals/interaction.rs:149–174` | Children react to the group's hover. |
| `press_scale(s)` | `interaction.rs:116` | Springs back on release; layout and hit-test keep resting size; off under Reduce Motion. Doc says "0.96 to 0.97". |
| `motion(Spring)`, `transition_motion(enter, exit)`, `scale_motion`, `opacity_motion`, `raise()` | `el/tx.rs:484`, `el/motion.rs:271,…` | |
| Spring tokens | `rune-motion/src/tokens.rs` | `Spring::new(duration, bounce)`: INSTANT 0.1/0, SNAP 0.25/0 (exit 0.2), SETTLE 0.3/0 (0.24), REFLOW 0.4/0 (0.32), GLIDE 0.32/0 (0.26), MORPH 0.3/0.16 (0.27/0.08), POP 0.25/0.15 (0.2/0.05), DRIFT 0.85/0. |
| Rolling numbers | `rune-kit/src/containers/rolling_text.rs` | Has `motion_blur(bool)`. I did not read its full API. |
| Reduced-transparency flag | `Cx::system_reduced_transparency` | Mentioned in `backdrop_blur` docs. |

Not verified: `.window_backdrop` as an `El` method (it is a window-level API, not an element method), and the exact signatures for `radial_gradient`. Read `paint.rs:234` before writing code.

NitroUI (mobile): `LiquidGlassView` props are `interactive`, `effect` (default `'regular'`), `animated`, `animationDuration`, `tintColor`, `colorScheme`; renders plain view below iOS 26 (`mobile/node_modules/nitro-ui-glass/src/LiquidGlassView.ts`). The repo's chrome lives in `mobile/src/ui/chrome/` and `docs/design/suzaku-mobile-duo-spec.md` already forbids floating chrome over the grid.

Current desktop colour tokens are linear-light `Color`s converted from sRGB bytes by `rgba()` (`theme.rs` header). Any spec below given as a hex must go through that helper.

---

## 4. Skills → rules → what we change (summary)

| Rule | Source | Suzaku change |
|---|---|---|
| Frequency classes | Emil, Rauno | §5 item 8; keyboard paths instant |
| One press scale 0.96 | Jakub, Emil, Rune doc | Normalise the 0.91–0.98 spread |
| Concentric radii | Jakub, Apple | Tile 10 → badge 4 (pad 6) → capsule |
| Image ring 1px 10% | Jakub | All tiles and viewer image |
| One scroll-edge per view | Apple | Header deck only (item 6); remove stacked `scroll_edge_fade` calls on the same edge |
| No glass on glass; Regular only | Apple | Island over the grid never overlaps another glass layer |
| Tint only primary | Apple | One accent action per island |
| Persistent elements travel | Family | `matched` flights |
| One state machine → one spring | Alcove clone | Island |
| 3-variable theme | Linear | Tonal ramp from base+accent+contrast |

---

## 5. Part 3: the 10-point blueprint

Ranked by **wow per unit of risk to Fred's workload**, after correcting for how he browses: thousands of images a day, `[`/`]` for set and Shift+`[`/`]` for creator (D34), so **set change and viewer open/close are high-frequency**, not occasional. By Emil's and Rauno's rule that means **keyboard paths get no animation, and the flights below are pointer-initiated only.** Each item says what is **built**, **planned**, or **needs a D34 change**.

Each item: what, exact spec, frequency class, perf note, mobile counterpart. Values tagged **[mine]** are proposals to tune by eye; the rule behind them has a source.

### 1. Material, lighting and tile craft, and kill the per-tile blurs

- **What:** Three written tiers: **canvas** (opaque), **chrome** (opaque tonal), **glass** (creator-nav pill, viewer transport, popovers, command palette only). Tiles get an image edge, concentric radii and consistent press feel. This is the biggest visible gain and the cheapest, and it fixes a real perf risk.
- **Spec [mine]:**
  - Surfaces generated from base + accent + contrast in OKLab/LCH (Linear: 98 variables → 3), with ΔL ≈ 3–4 between canvas / chrome / elevated so the three panes separate.
  - Tile: ring `box_shadow 0 0 0 1px white 8%` (hover 13%) in dark; three-layer black stack in light (Jakub). **Image ring** 1px 10% white (dark) / black (light), inside the edge.
  - Radii: tile 10, badge 4–8 (padding 6), pill capsule (half height), panels 12, all `continuous_corners`.
  - Badges (`set-count`, `set-video`, `item-badge`, `item-pill`): **delete `backdrop_blur(12.0)`**, keep the `theme.scrim` fill (raise alpha to ~60%). Blur stays on ≤4 surfaces total.
  - Glass (pill, transport): `border_gradient(1, white 18%, white 4%)`, shadow `0 8px 24px black 35%` + `0 0 0 1px black 40%`.
  - One `press_scale(0.96)` everywhere (today 0.91–0.98).
  - Default tile shows image + count/duration badge + unseen dot; stars and name on hover or selection. Selected = 2px accent ring + 6% accent wash. Colour dots on hover, click copies hex (Muse).
- **Frequency:** static, except hover ring ≤150ms.
- **Perf:** removes up to hundreds of blur passes per frame (measure before/after).
- **Mobile:** same tiers; glass only on the nav layer, tint only the primary action (Apple 219); same flat badges; 44pt hit areas; captions off (spec §0.1).

### 2. Set cards that read as sets: stacked edge, then item scrub

- **What:** Set tiles show two peeking back cards so "N items" reads before the count. Hover scrubs through the set's items by pointer X.
- **Status:** stack = **planned**. Set-card scrub = **planned** (the built scrub is video-only, `grid.rs:1751`; the mock shows a dot row).
- **Spec [mine]:** back card 1: `y +4`, scale 0.96, palette colour 2 at 55%; back card 2: `y +8`, scale 0.92, 30%. Hover: cover `scale(1.02)` inside its clip (Taste-skill: 1.02–1.03), ring brightens. Scrub swaps the image with no animation (pointer-driven). Reuse the 120 ms dwell the video scrub uses.
- **Frequency:** hover = tens per day: ring/scale only, ≤150ms.
- **Perf:** back cards are flat tinted slabs, **no extra image loads**. Sets with one item draw none. The palette for a set cover is a single item's `item_palettes` row, so no aggregation needed for this.
- **Mobile:** same stack; long-press callout with a 6-image strip (the spec already has long-press callouts); drag across the card while held to scrub.

### 3. One morphing glass island (creator pill ⇄ selection bar)

- **Status:** the pill is **built and already in D34** ("Only that pill floats over the grid"). The **morph into a selection bar is planned** and is consistent with D34 (still one floating thing).
- **What:** `‹ minaduki rei | mira tanaka 6/609 | momo lune ›` becomes `n selected · ★ rate · tag · move · delete` when something is selected, via `matched("island")` and one spring (Family's button→tray morph; the Alcove clone's single transaction).
- **Spec [mine]:** height 40, radius 20; bottom offset 16; macOS `system_material_with(Glass, luminosity_opacity 0.65, tint_opacity 0.08, saturation 1.4)` (cap-limited), Windows/Linux `backdrop_blur(20)` + `#1c1c21` at 62%; 1px `border_gradient` 18%→4%. One accent-tinted button only. Morph `tok::motion::MORPH` (0.3s, bounce 0.16, inside Emil's 0.1–0.3).
- **Frequency:** selection toggles are frequent, but only the island morphs. **`[`/`]` must not animate the pill content** (instant text swap).
- **Perf:** exactly one blur or native material over the grid. Never glass over glass.
- **Mobile:** `LiquidGlassView` (`effect: 'regular'`, `interactive: true`) for the selection bar in the bottom edge zone, above the TabDock. The mobile spec forbids floating chrome over the grid centre, so keep it in the dock zone. Keep the spec §7.3 solid fallback for Reduce Transparency and iOS 27's slider.

### 4. Pointer-only shared-element open to the viewer, plus a stronger darkroom

- **Status:** the viewer ambient colour bleed is **built** (`viewer.rs:732`). The `matched` flight is **planned**.
- **What:** **Double-click or Space-click on a tile** flies the thumbnail into the viewer image with `matched("item-{id}")` on both. **Enter/arrow-key open is instant**, as are next/prev inside the viewer (≤100ms crossfade at most). Close with Esc is instant; click-to-close flies back.
- **Spec [mine]:** `tok::motion::REFLOW` (0.4s, no bounce); image `SurfaceFit::Fill` (Rune zooms it without distortion). Strengthen the existing bleed to a `radial_gradient` at 14–18% palette alpha over `#050507`. Chrome fades in 160ms after the flight. Image keeps its 1px 10% white ring.
- **Frequency:** high (100+/day). That is why keyboard stays instant and the flight is an opt-in by pointer.
- **Perf:** one gradient quad. **Untested:** `matched` across a virtualized scroll viewport with 1.5M items (the target tile must exist during the flight).
- **Mobile (planned, not checked against NitroUI):** hero transition from tile; pull-down dismiss with velocity threshold 0.11 and rubber-banding (Emil). The repo already has haptic ticks and rubber-band edge stretch in `TabDock.tsx` and haptic on `Tap` (`kit.tsx:284`), so the primitives exist; matched geometry through the nav stack is unverified.

### 5. Set-level ambient wash

- **Status:** **planned, needs a set-level palette.** Palettes exist per item only (`item_palettes`, `fast_catalog.rs:354`), not per set. Options: use the cover item's palette (free), or precompute a set palette at index time (new column) so it works for sets that are not loaded.
- **What:** faint top-lit tint from the set's dominant colour under the grid (Muse tints its backdrop; Apple sidebars pick up ambient light).
- **Spec [mine]:** one `radial_gradient` ellipse from top-centre, colour 1 at **7%** alpha (dark) / **5%** (light), to 0 at 55% of canvas height, under the tiles. Chroma-clamp so neon sets cannot saturate the room. **Instant swap on `[`/`]`** (high-frequency); a 300ms crossfade only when navigating by pointer.
- **Perf:** one element, no blur.
- **Mobile:** same wash at the top of the Set screen behind the TopBar, not over the grid.

### 6. Header deck with hard scroll-edge, grid scrolls under it

- **Status:** **planned, and a D34 deviation.** D34 and the mobile spec keep chrome docked. This only changes *how the docked top bar ends*: the grid runs under it with a hard fade instead of a hairline. Needs Fred's OK.
- **What:** merge toolbar (42) + filter bar (34) into one deck; Apple's hard style is for macOS and pinned headers.
- **Spec [mine]:** fill `bg` at 78% + `backdrop_blur(14)`, height 76, grid top padding 76, `scroll_edge_fade(20)` top only. **Single-layer blur, not stacked "progressive blur"** (Rauno rejects it; stacked recipes multiply backdrop passes, https://detail.design/detail/progressive-blur-edge). One edge effect per view.
- **Perf:** one 76px blur strip; **measure** on the 8-up grid, fall back to opaque bars if the frame budget slips. Remove the existing stacked `scroll_edge_fade` calls on the same edge.
- **Mobile:** TopBar over a scroll view with a soft fade; one edge effect per screen.

### 7. Rolling numbers, tabular everywhere

- **What:** header counts roll (`138 sets · 5,214 items`) when a filter changes; sidebar counts stay static (hundreds of rows). Family slides commas as digits change.
- **Spec [mine]:** `rune-kit` rolling text (`motion_blur` available; full API not read) for header counts only; `TYPE_MICRO_TABULAR` on every count and dimension. Add 20/600 and 28/600 display steps for titles with `-0.01em` tracking (D34 says a strict compact scale, so check this with Fred); Linear pairs Inter Display with Inter.
- **Frequency:** count changes by filter are occasional; **not on `[`/`]`.**
- **Perf:** a few glyph runs. **Mobile:** same, tabular figures.

### 8. A motion constitution, enforced in review

| Class | Examples | Rule |
|---|---|---|
| **Instant (0ms)** | Arrow keys, `[` `]` and Shift+`[` `]`, palette open/close, selection moves, viewer next/prev, Enter-to-open | No animation. |
| **Feedback (≤150ms)** | Hover ring, press | `press_scale(0.96)`; hover: colour/ring only. |
| **Surface (SNAP/SETTLE)** | Popovers, menus, tooltips | Transform + opacity, origin at trigger; first tooltip delayed, next instant (Emil). |
| **Spatial (REFLOW 0.4s / MORPH 0.3s)** | Pointer-opened viewer, island morph, panel open | `matched` or `transition_motion`; one thing moves at a time. |
| **Delight (rare)** | Backup done, first import, tagging finished | Celebration allowed only here (Family's Delight-Impact Curve). |

Also: enters start at scale ≥0.95 + opacity (never 0); exits faster than enters; stagger 30–80ms non-uniform, first load only; never animate during fast scroll or for offscreen tiles; honour Reduce Motion and Reduce Transparency. **Mobile:** same classes; velocity 0.11 for sheets; haptic ticks as built.

### 9. Creator masthead (optional, creator level only)

- **Status:** **planned and optional.** Reason: a 168px masthead on every set pushes the grid down on the screen he visits thousands of times a day.
- **What:** only when entering a **creator** (the list of sets, not a set): cover collage, name 28/600, counts, Newest/Unseen. Scrolling collapses it into the toolbar and the title flies into the breadcrumb via `matched("title")`. **Never on a set's item grid, All, Recent, or search results.**
- **Spec [mine]:** 168 → 76 at scroll offset 120, scroll-linked (tracks the wheel/finger, no spring). Three cached thumbs, no blur.
- **Mobile:** large title collapsing into the TopBar, the standard iOS idiom.

### 10. Mobile polish pass on the existing rail/dock

- **What:** apply items 1, 2, 3, 5, 8 to NitroUI without breaking the Duo rail geometry (`suzaku-mobile-duo-spec.md`). Glass lens + rubber-band + haptic ticks already exist in `TabDock.tsx`/`ChromeGlass.tsx`.
- **Gaps to close [mine]:** stacked set cards; set-level wash behind the TopBar; image edge ring (`Image` outline 1px 10%); concentric radii; a selection island in the dock zone; Reduce Transparency solid fallback verified against the iOS 27 slider.
- **Perf:** flat quads only; `LiquidGlassView` only on nav-layer elements, never per tile.

---

## 6. Option B (not recommended as default): the radical variant

Full-bleed grid under **two floating glass islands** (top command island, bottom nav island), no docked toolbar, sidebar as an inset glass pane over the grid (Apple's macOS Tahoe pattern: "sidebars are inset and built with Liquid Glass, allowing content to flow behind them", WWDC25 356).

Why this is risky here: it is the round-3 rejection plus the item Rauno and Apple are retreating from. It also costs 2–3 simultaneous blur surfaces (Rune pays a render-target copy for each) and loses density. If you want to see it, build it behind a Display Option and let Fred A/B it on `browse-sets`; do not make it the default.

---

## 7. Execution order and verification

1. **Profile first:** frame time of the 8-up set grid with 60–100 visible tiles, then again with the four per-tile `backdrop_blur(12.0)` badge sites (`grid.rs:1434, 1459, 1921, 2283`) replaced by flat fills.
2. Item 1 (material, tile craft, one press scale) and item 8 (motion rules).
3. Item 3 (island morph), item 2 (stacked sets), item 4 (pointer-only flight).
4. Item 5 (needs a set-level palette decision), item 7; item 6 only after Fred agrees to the D34 tweak; item 9 only if he wants it.
5. Verification loop: screenshots from the **running app with real covers** (not gradients, not the mock) in dark and light at 2×; review motion at 10% speed (Jakub); run `gridlines` on the three panes; check Reduce Motion and Reduce Transparency; fast double-press on the viewer open (interruptibility); confirm `[`/`]` and arrow keys have zero animation. Rauno's "push until you hate it" is a fair stopping rule.
6. Your docs rule: **nothing here is built.** §3 capabilities are verified at rev `fa6790b`; numeric specs marked [mine] need tuning by eye.

---

## 8. Not verified / gaps

- **X/Twitter:** only Rauno's recent posts were fetched (via the read-only reach tool). The tool paused after a failed handle lookup (`@emilkowalski_` did not resolve) and I did not retry. **No posts were read from** Emil Kowalski, Paco Coursey, Benji Taylor, Jakub Krehel, Gavin Nelson, Mariana Castilho, Karri Saarinen, Janum Trivedi. I cite no status URL I did not fetch, except Benji's Honk post link which came from search results (https://x.com/benjitaylor/status/1925990357671559511) and is not read.
- Cosmos, mymind: landing-page text only. Savee, Are.na, Kive, Fabric, Kinopio, Pinterest, Zed, Things 3, Craft, Amie, Paco Coursey's work: not researched.
- Impeccable's actual skill files and Benji's morphing-icon values were not read; the 14×14 grid / 300ms `cubic-bezier(0.32, 0.72, 0, 1)` claim is from a third-party PR (https://github.com/Sma-Das/skills/pull/6).
- Skill star/install counts (Impeccable ~119k, Taste ~84k, Emil ~54k, frontend-design 531k–1.19M, web-design-guidelines ~965k) come from mirror sites and disagree between snapshots. Do not quote them.
- iOS 27 Liquid Glass changes are from secondary sources; confirm on Apple's pages before setting mobile material values.
- `matched` through the NitroUI navigation stack, `matched` across a virtualized 1.5M-item scroll viewport, and the cost of the per-tile `backdrop_blur` in Rune, were not tested.
- Whether D34's compact type scale allows the 20/28 display steps is a question for Fred.
- No code was changed and nothing was built or run for this report.

---

## 9. Sources

Primary / first-party:
- https://github.com/emilkowalski/skills/blob/main/skills/emil-design-eng/SKILL.md
- https://github.com/jakubkrehel/make-interfaces-feel-better (raw `SKILL.md`, `surfaces.md`, `animations.md` under `/main/skills/make-interfaces-feel-better/`)
- https://jakub.kr/writing/details-that-make-interfaces-feel-better
- https://github.com/vercel-labs/web-interface-guidelines
- https://github.com/Leonxlnx/taste-skill/blob/main/skills/taste-skill/SKILL.md
- https://github.com/pbakaus/impeccable
- https://developer.apple.com/videos/play/wwdc2025/219/ (Meet Liquid Glass)
- https://developer.apple.com/videos/play/wwdc2025/356/ (Get to know the new design system)
- https://linear.app/now/how-we-redesigned-the-linear-ui
- https://linear.app/now/design-for-the-ai-age
- https://benji.org/family-values
- https://rauno.me/craft/interaction-design
- https://www.theodorehq.com/muse
- https://www.cosmos.so/ and https://mymind.com/ (text only)
- https://x.com/raunofreiberg/status/2125641835003654572 and https://x.com/raunofreiberg/status/2130824490049323391
- https://browsercompany.substack.com/p/the-strategy-behind-dias-design
- https://emilkowal.ski/ui/you-dont-need-animations

Secondary:
- https://www.skills.sh/vercel-labs/agent-skills, https://www.skills.sh/jakubkrehel/skills/make-interfaces-feel-better, https://www.bitdoze.com/best-ai-skills-for-web-design/
- https://www.macrumors.com/guide/ios-26-photos-app/, https://www.macstories.net/stories/ios-and-ipados-26-the-macstories-review/16/
- https://en.wikipedia.org/wiki/Liquid_Glass, https://www.urdesignmag.com/ios-27-liquid-glass-slider-apple-design-wwdc26/, https://gadgetbond.com/apple-liquid-glass-transparency-slider-wwdc-2026/
- https://detail.design/detail/progressive-blur-edge, https://kennethnym.com/blog/progressive-blur-in-css/
- https://github.com/nordify/css-liquid-glass (web refraction technique; Chromium-only, not relevant to Rune)
- https://github.com/samidun26/dynamic-island-mac, https://www.theodorehq.com/macdept/app/alcove
- https://github.com/VoltAgent/awesome-design-md/blob/main/design-md/raycast/DESIGN.md
- https://benji.org/morphing-icons-with-claude, https://github.com/Sma-Das/skills/pull/6
- https://agihunt.info/en/p/1a214d35e909483b8d850077ad3 (Rauno "Back to Basics" description)
- https://en.eagle.cool/, https://fabric.so/comparison/best-visual-inspiration-library

Repo:
- `docs/design/browse-sets.png`, `docs/design/suzaku-mobile-duo-spec.md`, `crates/phoenix-desktop/src/{theme,grid,header,viewer,sidebar}.rs`
- Rune rev `fa6790b`: `crates/rune/src/el/{backdrop,motion,scroll}.rs`, `el/visuals/{paint,interaction,mod}.rs`, `window/backdrop.rs`, `system_material/mod.rs`; `crates/rune-motion/src/tokens.rs`; `crates/rune-kit/src/containers/rolling_text.rs`
- `mobile/node_modules/nitro-ui-glass/src/LiquidGlassView.ts`
