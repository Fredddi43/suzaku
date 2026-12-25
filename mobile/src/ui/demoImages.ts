// Bundled demo photographs for the built-in Suzaku demo library.
// Kept in a UI-only module (never imported by `demo.ts` or `node --test` unit tests)
// because NitroUI compiles static `.jpg` imports into native `ImageLoader` instances.

import type { ImageLoader } from "nitro-ui-renderer/hybrids";
import study0 from "../assets/demo/study-0.jpg";
import study1 from "../assets/demo/study-1.jpg";
import study2 from "../assets/demo/study-2.jpg";
import study3 from "../assets/demo/study-3.jpg";
import study4 from "../assets/demo/study-4.jpg";
import study5 from "../assets/demo/study-5.jpg";
import alpineMist from "../assets/demo/alpine_mist.jpg";
import archLight from "../assets/demo/arch_light.jpg";
import cedarForest from "../assets/demo/cedar_forest.jpg";
import ceramicStudio from "../assets/demo/ceramic_studio.jpg";
import coastDusk from "../assets/demo/coast_dusk.jpg";
import copperWave from "../assets/demo/copper_wave.jpg";
import desertDune from "../assets/demo/desert_dune.jpg";
import editorialDoc from "../assets/demo/editorial_doc.jpg";
import neonRain from "../assets/demo/neon_rain.jpg";
import oceanRocks from "../assets/demo/ocean_rocks.jpg";
import prismGlass from "../assets/demo/prism_glass.jpg";
import uiStudy from "../assets/demo/ui_study.jpg";

import { SAMPLE_ART } from "./sample.ts";
import { DEMO_ART } from "./demoArt.ts";

const images: Record<typeof DEMO_ART[number], ImageLoader> = {
  study0, study1, study2, study3, study4, study5, alpineMist, archLight, cedarForest, ceramicStudio, coastDusk, copperWave, desertDune, editorialDoc, neonRain, oceanRocks, prismGlass, uiStudy
};

export function demoImageFor(id: string): ImageLoader | undefined {
  const key = SAMPLE_ART.get(id);
  return key ? images[key] : undefined;
}
