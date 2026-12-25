/**
 * Perceptual OKLab color math & palette similarity helpers for Suzaku Live Demo.
 */

export const CURATED_SWATCHES = [
  { id: 'vermilion', name: 'Vermilion', hex: '#f24c3d' },
  { id: 'crimson', name: 'Crimson', hex: '#be123c' },
  { id: 'amber', name: 'Amber', hex: '#e88d2c' },
  { id: 'gold', name: 'Warm Gold', hex: '#e5be48' },
  { id: 'emerald', name: 'Emerald', hex: '#10b981' },
  { id: 'teal', name: 'Teal', hex: '#0d9488' },
  { id: 'cerulean', name: 'Cerulean', hex: '#38bdf8' },
  { id: 'cobalt', name: 'Cobalt', hex: '#2563eb' },
  { id: 'indigo', name: 'Indigo', hex: '#6366f1' },
  { id: 'violet', name: 'Violet', hex: '#a855f7' },
  { id: 'rose', name: 'Blush Rose', hex: '#f472b6' },
  { id: 'obsidian', name: 'Obsidian', hex: '#27272f' },
];

export function normalizeHex(hex) {
  if (typeof hex !== 'string') return null;
  const cleaned = hex.trim().replace(/^#/, '');
  if (/^[0-9a-fA-F]{3}$/.test(cleaned)) {
    return (
      '#' +
      cleaned
        .split('')
        .map((c) => c + c)
        .join('')
        .toLowerCase()
    );
  }
  if (/^[0-9a-fA-F]{6}$/.test(cleaned)) {
    return '#' + cleaned.toLowerCase();
  }
  return null;
}

export function hexToRgb(hex) {
  const norm = normalizeHex(hex);
  if (!norm) return { r: 0, g: 0, b: 0 };
  const n = parseInt(norm.slice(1), 16);
  return {
    r: (n >> 16) & 255,
    g: (n >> 8) & 255,
    b: n & 255,
  };
}

function srgbToLinear(c) {
  const v = c / 255;
  return v <= 0.04045 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4);
}

/**
 * Convert 8-bit sRGB to Björn Ottosson's OKLab color space.
 */
export function rgbToOklab(r, g, b) {
  const lr = srgbToLinear(r);
  const lg = srgbToLinear(g);
  const lb = srgbToLinear(b);

  const l = 0.4122214708 * lr + 0.5363325363 * lg + 0.0514459929 * lb;
  const m = 0.2119034982 * lr + 0.6806995451 * lg + 0.1073969566 * lb;
  const s = 0.0883024619 * lr + 0.2817188376 * lg + 0.6299787005 * lb;

  const l_ = Math.cbrt(l);
  const m_ = Math.cbrt(m);
  const s_ = Math.cbrt(s);

  return {
    L: 0.2104542553 * l_ + 0.793617785 * m_ - 0.0040720468 * s_,
    a: 1.9779984951 * l_ - 2.428592205 * m_ + 0.4505937099 * s_,
    b: 0.0259040371 * l_ + 0.7827717662 * m_ - 0.808675766 * s_,
  };
}

const labCache = new Map();

export function hexToOklab(hex) {
  const norm = normalizeHex(hex);
  if (!norm) return { L: 0, a: 0, b: 0 };
  let cached = labCache.get(norm);
  if (!cached) {
    const { r, g, b } = hexToRgb(norm);
    cached = rgbToOklab(r, g, b);
    labCache.set(norm, cached);
  }
  return cached;
}

export function oklabDistance(hexA, hexB) {
  const A = hexToOklab(hexA);
  const B = hexToOklab(hexB);
  const dL = A.L - B.L;
  const da = A.a - B.a;
  const db = A.b - B.b;
  return Math.sqrt(dL * dL + da * da + db * db);
}

/**
 * Returns the closest perceptual distance from a target hex to an item's dominant palette.
 * Dominant (earlier) swatches receive a slight preference weight.
 */
export function paletteMinDistance(palette, targetHex) {
  if (!Array.isArray(palette) || palette.length === 0) return Infinity;
  const normTarget = normalizeHex(targetHex);
  if (!normTarget) return Infinity;
  let best = Infinity;
  for (let i = 0; i < palette.length; i++) {
    const raw = oklabDistance(palette[i], normTarget);
    const rankPenalty = i * 0.012;
    const score = raw + rankPenalty;
    if (score < best) best = score;
  }
  return best;
}

/**
 * Average perceptual similarity between two 5-color palettes (lower = closer).
 */
export function paletteToPaletteDistance(paletteA, paletteB) {
  if (!paletteA?.length || !paletteB?.length) return Infinity;
  let total = 0;
  for (const hex of paletteA.slice(0, 3)) {
    total += paletteMinDistance(paletteB, hex);
  }
  return total / Math.min(3, paletteA.length);
}

/**
 * Determines whether a hex color lies in the warm red/vermilion/orange/gold gamut.
 */
export function isWarmHex(hex) {
  const { L, a, b } = hexToOklab(hex);
  const chroma = Math.sqrt(a * a + b * b);
  if (chroma < 0.045 || L < 0.16) return false;
  // Warm hues sit in positive a (red/magenta) and positive b (yellow/orange)
  const angle = (Math.atan2(b, a) * 180) / Math.PI;
  return angle >= -18 && angle <= 98;
}

export function hasWarmDominantPalette(palette) {
  if (!Array.isArray(palette)) return false;
  let warmHits = 0;
  for (const hex of palette.slice(0, 4)) {
    if (isWarmHex(hex)) warmHits++;
  }
  return warmHits >= 2 || (palette[0] && isWarmHex(palette[0]));
}
