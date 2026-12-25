import type { PaletteSwatch } from "./protocol.ts";

// Dominant sRGB colors and pixel counts sampled from each 40 × 40 poster.
const PALETTES = {
  study0: [[8, 40, 58, 914], [28, 91, 111, 497], [109, 163, 175, 189]],
  study1: [[128, 51, 87, 677], [69, 26, 62, 598], [208, 130, 123, 325]],
  study2: [[83, 80, 138, 689], [46, 45, 84, 675], [163, 147, 186, 236]],
  study3: [[46, 28, 41, 725], [106, 63, 49, 625], [174, 122, 84, 250]],
  study4: [[12, 55, 45, 777], [36, 100, 78, 545], [99, 164, 120, 278]],
  study5: [[56, 24, 18, 800], [129, 42, 23, 644], [180, 105, 75, 156]],
  alpineMist: [[30, 48, 65, 758], [70, 97, 119, 579], [146, 163, 177, 263]],
  archLight: [[34, 39, 44, 854], [221, 218, 210, 723], [129, 129, 126, 23]],
  cedarForest: [[16, 33, 25, 664], [41, 71, 57, 557], [67, 107, 87, 379]],
  ceramicStudio: [[229, 224, 213, 664], [211, 204, 191, 499], [188, 179, 165, 437]],
  coastDusk: [[39, 36, 51, 940], [122, 82, 79, 377], [229, 156, 111, 283]],
  copperWave: [[173, 97, 53, 612], [87, 48, 32, 534], [237, 167, 94, 454]],
  desertDune: [[200, 116, 65, 672], [97, 60, 58, 480], [117, 48, 20, 448]],
  editorialDoc: [[248, 249, 250, 882], [225, 224, 227, 416], [110, 70, 69, 302]],
  neonRain: [[30, 25, 43, 805], [68, 55, 84, 620], [108, 128, 173, 175]],
  oceanRocks: [[216, 233, 244, 767], [79, 100, 116, 434], [149, 172, 191, 399]],
  prismGlass: [[92, 116, 153, 597], [45, 66, 92, 566], [144, 165, 227, 437]],
  uiStudy: [[20, 25, 36, 797], [36, 44, 64, 557], [51, 110, 231, 246]],
} as const;

// Curated mapping for demo-1..demo-36 matching the 6 demo collections:
// Coast (1..6), Architecture (7..12), UI Design (13..18),
// 3D Studies (19..24), Motion Loops (25..30), Typography (31..36).
export const DEMO_ART = [
  // Photography / Coast
  "oceanRocks", "cedarForest", "coastDusk", "alpineMist", "desertDune", "prismGlass",
  // Architecture / Materials
  "archLight", "prismGlass", "ceramicStudio", "archLight", "editorialDoc", "cedarForest",
  // UI Design / Interaction
  "uiStudy", "prismGlass", "editorialDoc", "neonRain", "uiStudy", "copperWave",
  // 3D Art / Studies
  "ceramicStudio", "prismGlass", "copperWave", "archLight", "ceramicStudio", "desertDune",
  // Motion Clips / Loops
  "study0", "study1", "study2", "study3", "study4", "study5",
  // Typography / Specimens
  "editorialDoc", "uiStudy", "archLight", "neonRain", "ceramicStudio", "copperWave",
] as const;

export function posterPalette(index: number): PaletteSwatch[] {
  return PALETTES[DEMO_ART[index]!].map(([r, g, b, pixels]) => ({ color: [r, g, b], ratio: pixels / 1600 }));
}
