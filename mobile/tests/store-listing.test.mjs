// Checks the Fastlane listing in fastlane/metadata/android/ that IzzyOnDroid and F-Droid clients read.
// It runs with the mobile tests because the versionCode it has to match lives in mobile/android/.
import assert from "node:assert/strict";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { test } from "node:test";

const METADATA = new URL("../../fastlane/metadata/android/", import.meta.url);
const GRADLE = new URL("../android/app/build.gradle.kts", import.meta.url);
const LOCALES = readdirSync(METADATA, { withFileTypes: true })
  .filter((entry) => entry.isDirectory())
  .map((entry) => entry.name);

/** Limits count characters, not UTF-16 units or bytes. */
const length = (text) => [...text].length;
const read = (locale, file) => readFileSync(new URL(`${locale}/${file}`, METADATA), "utf8").trim();

function versionCode() {
  const match = /^\s*versionCode\s*=\s*(\d+)\s*$/m.exec(readFileSync(GRADLE, "utf8"));
  assert.ok(match, "versionCode not found in mobile/android/app/build.gradle.kts");
  return match[1];
}

test("the default store listing locale exists", () => {
  assert.ok(LOCALES.includes("en-US"));
});

for (const locale of LOCALES) {
  test(`${locale}: title and descriptions fit the store limits`, () => {
    for (const [file, max] of [
      ["title.txt", 50],
      ["short_description.txt", 80],
      ["full_description.txt", 4000],
    ]) {
      const text = read(locale, file);
      assert.ok(text.length > 0, `${file} is empty`);
      assert.ok(length(text) <= max, `${file} has ${length(text)} characters, the limit is ${max}`);
    }
    for (const file of ["title.txt", "short_description.txt"]) {
      assert.doesNotMatch(read(locale, file), /[\r\n]/, `${file} must be one line`);
    }
    assert.doesNotMatch(read(locale, "short_description.txt"), /[.。]$/, "no trailing period");
    assert.match(read(locale, "full_description.txt"), /Suzaku Desktop/, "must name the desktop app it needs");
  });
}

test("the current versionCode has an en-US changelog, and every changelog fits", () => {
  const current = `en-US/changelogs/${versionCode()}.txt`;
  assert.ok(existsSync(new URL(current, METADATA)), `add fastlane/metadata/android/${current}`);
  for (const locale of LOCALES) {
    const directory = new URL(`${locale}/changelogs/`, METADATA);
    if (!existsSync(directory)) continue;
    for (const file of readdirSync(directory)) {
      assert.match(file, /^\d+\.txt$/, `${locale}/changelogs/${file} must be named <versionCode>.txt`);
      const text = read(locale, `changelogs/${file}`);
      assert.ok(text.length > 0, `${locale}/changelogs/${file} is empty`);
      assert.ok(length(text) <= 500, `${locale}/changelogs/${file} has ${length(text)} characters, the limit is 500`);
    }
  }
});

test("the listing icon is an opaque 512x512 PNG", () => {
  const png = readFileSync(new URL("en-US/images/icon.png", METADATA));
  assert.equal(png.subarray(1, 4).toString("ascii"), "PNG");
  assert.equal(png.subarray(12, 16).toString("ascii"), "IHDR");
  assert.deepEqual([png.readUInt32BE(16), png.readUInt32BE(20)], [512, 512]);
  assert.equal(png[25], 2, "expected RGB without an alpha channel");
});
