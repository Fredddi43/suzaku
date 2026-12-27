// Shared WCAG 2.2 Level AA semantic tokens for closed Shadow DOM overlays.
// Loaded as a synchronous classic content script ahead of content.js (no build step).
// Kept in exact parity with tokens.css (verified by tests/accessibility-tokens.test.mjs).

(() => {
  const DARK_TOKENS = Object.freeze({
    "--accent-fill": "#c94429",
    "--accent-fill-hover": "#b03820",
    "--accent-text": "#ff856b",
    "--accent-soft": "rgba(201, 68, 41, 0.16)",
    "--border-control": "#81899f",
    "--target-min": "24px",
  });

  const LIGHT_TOKENS = Object.freeze({
    "--accent-fill": "#c53e23",
    "--accent-fill-hover": "#a9321b",
    "--accent-text": "#b8361c",
    "--accent-soft": "rgba(197, 62, 35, 0.12)",
    "--border-control": "#72798b",
    "--target-min": "24px",
  });

  function formatDeclarations(tokens) {
    return Object.entries(tokens)
      .map(([name, value]) => `  ${name}: ${value};`)
      .join("\n");
  }

  function buildThemeCss(darkSelector = ".sz-root", lightSelector = '.sz-root[data-theme="light"]') {
    return [
      `${darkSelector} {`,
      formatDeclarations(DARK_TOKENS),
      "}",
      `${lightSelector} {`,
      formatDeclarations(LIGHT_TOKENS),
      "}",
    ].join("\n");
  }

  const shadowCss = buildThemeCss(".sz-root", '.sz-root[data-theme="light"]');

  globalThis.SUZAKU_THEME_TOKENS = Object.freeze({
    dark: DARK_TOKENS,
    light: LIGHT_TOKENS,
    buildThemeCss,
    shadowCss,
  });
})();
