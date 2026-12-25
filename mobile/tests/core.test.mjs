import assert from "node:assert/strict";
import test from "node:test";

import {
  ASSISTANT_COMPOSER_BOTTOM_PT,
  BLACK,
  BOTTOM_SAFE_AREA_PT,
  LIQUID_GLASS,
  MIN_TOUCH_TARGET_PT,
  MOBILE_THEME_NAMES,
  MOBILE_THEMES,
  MOBILE_TYPE_SCALE,
  MOBILE_TYPE_SIZES_PX,
  TRANSPARENT,
  WCAG_AA_NORMAL_TEXT,
  WHITE,
  assertContrastAA,
  assertLayoutContract,
  assertThemeContrast,
  compositeOver,
  contrastRatio,
  glassSurfaceOver,
  glassTextContrast,
  parseHex,
  rgba,
  themeFor,
  toCss,
} from "../src/theme.ts";

/* ---------------------------------------------------------------------------------------
 * Theme: type scale, layout contract, contrast
 * ------------------------------------------------------------------------------------- */

test("mobile type scale keeps four distinct reading and navigation roles", () => {
  assert.deepEqual([...MOBILE_TYPE_SIZES_PX], [13, 16, 17, 32]);
  assert.deepEqual(
    [
      MOBILE_TYPE_SCALE.meta.sizePx,
      MOBILE_TYPE_SCALE.body.sizePx,
      MOBILE_TYPE_SCALE.title.sizePx,
      MOBILE_TYPE_SCALE.hero.sizePx,
    ],
    [13, 16, 17, 32],
  );
  for (const token of Object.values(MOBILE_TYPE_SCALE)) {
    assert.ok(token.sizePx >= 13, "nothing smaller than 13px ships");
    assert.ok(token.lineHeight > 1 && token.lineHeight < 1.5);
  }
  assert.equal(MOBILE_TYPE_SCALE.hero.weight, 700);
  assert.equal(MOBILE_TYPE_SCALE.body.weight, 400);
  assert.doesNotThrow(() => assertLayoutContract());
});

test("layout constants match the mobile spec", () => {
  assert.equal(MIN_TOUCH_TARGET_PT, 44);
  assert.equal(BOTTOM_SAFE_AREA_PT, 34);
  assert.equal(ASSISTANT_COMPOSER_BOTTOM_PT, 104);
  assert.equal(LIQUID_GLASS.backdropBlur, 20);
  assert.equal(LIQUID_GLASS.dock.bottomOffsetPt, 34);
  assert.equal(LIQUID_GLASS.dock.heightPt, 58);
  assert.equal(LIQUID_GLASS.dock.searchDiameterPt, 58);
});

test("both palettes clear WCAG AA over white and black thumbnails", () => {
  assert.equal(MOBILE_THEME_NAMES.length, 2);
  assert.deepEqual([...MOBILE_THEME_NAMES], ["light", "dark"]);

  for (const name of MOBILE_THEME_NAMES) {
    const theme = themeFor(name);
    assert.equal(theme.mode, name);
    assert.doesNotThrow(() => assertThemeContrast(theme), `${name} theme contrast`);

    for (const [backdropName, backdrop] of [
      ["white", WHITE],
      ["black", BLACK],
    ]) {
      const primary = glassTextContrast(theme, backdrop, "primary");
      const secondary = glassTextContrast(theme, backdrop, "secondary");
      assert.ok(
        primary >= WCAG_AA_NORMAL_TEXT,
        `${name} glass primary over ${backdropName}: ${primary.toFixed(2)}:1`,
      );
      assert.ok(
        secondary >= WCAG_AA_NORMAL_TEXT,
        `${name} glass secondary over ${backdropName}: ${secondary.toFixed(2)}:1`,
      );

      const surface = glassSurfaceOver(theme, backdrop);
      assert.equal(surface.a, 1, "glass resolves to an opaque surface over a thumbnail");
      assert.ok(
        contrastRatio(theme.palette.text, surface) >= WCAG_AA_NORMAL_TEXT,
        `${name} body ink over glass on ${backdropName}`,
      );
    }
  }
});

test("contrast and compositing helpers follow WCAG 2.1", () => {
  assert.ok(Math.abs(contrastRatio(WHITE, BLACK) - 21) < 1e-9);
  assert.ok(Math.abs(contrastRatio(BLACK, WHITE) - 21) < 1e-9);
  assert.ok(Math.abs(contrastRatio(WHITE, WHITE) - 1) < 1e-9);

  const halfWhite = compositeOver(rgba(255, 255, 255, 0.5), BLACK);
  assert.ok(Math.abs(halfWhite.r - 127.5) < 1e-9);
  assert.equal(halfWhite.a, 1);

  assert.deepEqual(compositeOver(parseHex("#112233"), WHITE), parseHex("#112233"));
  assert.deepEqual(compositeOver(TRANSPARENT, WHITE), WHITE);
  assert.equal(parseHex("#0000").a, 0);
  assert.equal(toCss(rgba(1, 2, 3, 0.5)), "rgba(1, 2, 3, 0.5)");
  assert.throws(() => parseHex("not-a-colour"), /invalid hex colour/);
  assert.throws(() => assertContrastAA(parseHex("#999999"), WHITE, "low", 4.5), /contrast/);
  assert.doesNotThrow(() => assertContrastAA(BLACK, WHITE, "high"));
  assert.ok(MOBILE_THEMES.light !== MOBILE_THEMES.dark);
});
