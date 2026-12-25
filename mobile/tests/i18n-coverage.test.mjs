import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const src = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../src");

/** Product names, format badges and typed examples read the same in every language. */
const SAME_EVERYWHERE = new Set(["Suzaku", "Suzaku Desktop", "GIF", "RAW", "https://…", "jpg, png"]);

function componentFiles(dir) {
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const file = path.join(dir, entry.name);
    if (entry.isDirectory()) return componentFiles(file);
    return entry.name.endsWith(".tsx") ? [file] : [];
  });
}

/** Text written straight into JSX or into a prop people read, instead of going through `t()`. */
function hardcodedText(source) {
  const code = source.replace(/\/\*[\s\S]*?\*\//g, (c) => c.replace(/[^\n]/g, " ")).replace(/(^|\s)\/\/[^\n]*/g, "$1");
  const patterns = [
    /<(?:Label|Text)\b[^<>{}]*(?:\{[^{}]*\}[^<>{}]*)*>\s*([A-Z][A-Za-z][^<>{}\n]*?)\s*</g,
    /\b(?:label|title|subtitle|placeholder|detail|hint|message|emptyText|accessibilityLabel|accessibilityHint)=(?:\{\s*)?["`]([^"`\n]*[A-Za-z]{2}[^"`\n]*)["`]/g,
    /\b(?:show|setMessage|toast)\(\s*["`]([A-Z][^"`\n]*)["`]/g,
  ];
  return patterns.flatMap((pattern) =>
    [...code.matchAll(pattern)]
      .map((match) => ({ text: match[1].trim(), line: code.slice(0, match.index).split("\n").length }))
      .filter(({ text }) => /[A-Za-z]{2}/.test(text.replace(/\$\{[^}]*\}/g, "")) && !SAME_EVERYWHERE.has(text)),
  );
}

test("components show no English that skips the translation catalogs", () => {
  const found = componentFiles(src).flatMap((file) =>
    hardcodedText(fs.readFileSync(file, "utf8")).map(({ text, line }) => `${path.relative(src, file)}:${line}: ${text}`),
  );
  assert.deepEqual(found, [], "use t(\"…\") and add the text to src/i18n/locales");
});

test("the English check notices the usual ways to hard-code text", () => {
  assert.equal(hardcodedText('<Label role="body">Delete folder</Label>').length, 1);
  assert.equal(hardcodedText('<Label color={c}>\n  Delete folder\n</Label>').length, 1);
  assert.equal(hardcodedText('<Tap label="Close" />').length, 1);
  assert.equal(hardcodedText("<Tap label={`Open ${name}`} />").length, 1);
  assert.equal(hardcodedText('undo.show("Moved to Trash")').length, 1);
  assert.equal(hardcodedText('<Tap label={t("common.close")}><Label>{t("common.close")}</Label></Tap>').length, 0);
});
