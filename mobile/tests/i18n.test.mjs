import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  CATALOGS,
  LANGUAGE_STORAGE_KEY,
  LOCALE_NATIVE_NAMES,
  LOCALE_PREFERENCES,
  PLURAL_FORMS,
  PLURAL_SEPARATOR,
  SUPPORTED_LOCALES,
  formatMessage,
  loadLanguagePreference,
  normalizeLocalePreference,
  resolveEffectiveLocale,
  resolveSystemLocale,
  saveLanguagePreference,
  setActiveLocale,
  tr,
  translate,
} from "../src/i18n/core.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const mobileLocalesDir = path.resolve(__dirname, "../src/i18n/locales");
const rustLocalesDir = path.resolve(__dirname, "../../crates/phoenix-core/locales");

function extractPlaceholders(template) {
  return [...template.matchAll(/\{([a-zA-Z0-9_]+)\}/g)].map((m) => m[1]).sort();
}

test("all 11 mobile locale catalogs have 100% key and placeholder parity with en", () => {
  assert.equal(SUPPORTED_LOCALES.length, 11);
  assert.equal(LOCALE_PREFERENCES.length, 12);

  const en = CATALOGS.en;
  const enKeys = Object.keys(en).sort();
  assert.ok(enKeys.length > 0, "English catalog must not be empty");

  for (const locale of SUPPORTED_LOCALES) {
    assert.ok(LOCALE_NATIVE_NAMES[locale].trim().length > 0, `native name for ${locale}`);
    const catalog = CATALOGS[locale];
    const keys = Object.keys(catalog).sort();
    assert.deepEqual(keys, enKeys, `key parity mismatch for locale ${locale}`);

    for (const key of enKeys) {
      const value = catalog[key];
      assert.equal(typeof value, "string", `${locale}.${key} must be a string`);
      assert.ok(value.trim().length > 0, `${locale}.${key} must not be empty`);
      const plural = en[key].includes(PLURAL_SEPARATOR);
      const forms = value.split(PLURAL_SEPARATOR);
      assert.equal(
        forms.length,
        plural ? PLURAL_FORMS[locale] : 1,
        `wrong number of plural forms for ${locale}.${key}: ${value}`,
      );
      const expected = extractPlaceholders(en[key].split(PLURAL_SEPARATOR).at(-1));
      if (plural) assert.ok(expected.includes("count"), `plural ${key} needs {count}`);
      for (const form of forms) {
        assert.ok(form.trim().length > 0, `empty plural form in ${locale}.${key}`);
        assert.deepEqual(
          extractPlaceholders(form),
          expected,
          `placeholder mismatch for ${locale}.${key}`,
        );
      }
      assert.ok(
        !key.toLowerCase().includes("eagle") && !value.toLowerCase().includes("eagle"),
        `locale ${locale} must not contain trademarked app name in ${key}: ${value}`,
      );
    }
  }
});

test("mobile locale JSON files stay in lockstep with crates/phoenix-core/locales", () => {
  for (const locale of SUPPORTED_LOCALES) {
    const mobileFile = path.join(mobileLocalesDir, `${locale}.json`);
    const rustFile = path.join(rustLocalesDir, `${locale}.json`);
    assert.equal(
      fs.readFileSync(mobileFile, "utf8"),
      fs.readFileSync(rustFile, "utf8"),
      `locale catalog ${locale}.json drifted between desktop and mobile`,
    );
  }
});

test("resolveSystemLocale maps BCP-47 and POSIX variants accurately", () => {
  assert.equal(resolveSystemLocale("zh-CN"), "zh-Hans");
  assert.equal(resolveSystemLocale("zh_CN.UTF-8"), "zh-Hans");
  assert.equal(resolveSystemLocale("zh-SG"), "zh-Hans");
  assert.equal(resolveSystemLocale("zh-Hans-CN"), "zh-Hans");
  assert.equal(resolveSystemLocale("zh"), "zh-Hans");

  assert.equal(resolveSystemLocale("zh-TW"), "zh-Hant");
  assert.equal(resolveSystemLocale("zh-HK"), "zh-Hant");
  assert.equal(resolveSystemLocale("zh-MO"), "zh-Hant");
  assert.equal(resolveSystemLocale("zh-Hant"), "zh-Hant");

  assert.equal(resolveSystemLocale("pt-BR"), "pt-BR");
  assert.equal(resolveSystemLocale("pt-PT"), "pt-BR");
  assert.equal(resolveSystemLocale("pt"), "pt-BR");

  assert.equal(resolveSystemLocale("ja-JP"), "ja");
  assert.equal(resolveSystemLocale("ko-KR"), "ko");
  assert.equal(resolveSystemLocale("es-MX"), "es");
  assert.equal(resolveSystemLocale("de_DE@euro"), "de");
  assert.equal(resolveSystemLocale("fr-CA"), "fr");
  assert.equal(resolveSystemLocale("ru-RU"), "ru");
  assert.equal(resolveSystemLocale("it-IT"), "it");
  assert.equal(resolveSystemLocale("en-GB"), "en");

  assert.equal(resolveSystemLocale(""), "en");
  assert.equal(resolveSystemLocale("C"), "en");
  assert.equal(resolveSystemLocale("POSIX"), "en");
  assert.equal(resolveSystemLocale("xx-UNKNOWN"), "en");
});

test("formatMessage and translate interpolate placeholders cleanly", () => {
  assert.equal(formatMessage("{count} items", { count: 12 }), "12 items");
  assert.equal(formatMessage("{current} of {total}", { current: 2, total: 9 }), "2 of 9");
  assert.equal(formatMessage("Keep {unknown} intact", { count: 1 }), "Keep {unknown} intact");
  assert.equal(
    formatMessage("{current} of {total}", { current: "{total}", total: 9 }),
    "{total} of 9",
  );
  assert.equal(
    translate("en", "count.of_total", { current: "{total}", total: 9 }),
    "{total} of 9",
  );

  assert.equal(translate("en", "nav.all_items"), "All Items");
  assert.equal(translate("en", "empty.no_pinned_folders"), "No pinned folders");
  assert.equal(translate("ja", "nav.all_items"), "すべての項目");
  assert.equal(translate("ja", "settings.open"), "開いた状態");
  assert.equal(translate("ja", "settings.closed"), "閉じた状態");
  assert.equal(translate("de", "layout.justified"), "Ausgerichtet");
  assert.equal(translate("zh-Hans", "settings.language"), "语言");
  assert.equal(translate("zh-Hant", "settings.language"), "語言");
  assert.equal(translate("de", "count.items", { count: 5 }), "5 Elemente");
  assert.equal(translate("fr", "count.of_total", { current: 1, total: 4 }), "1 sur 4");
});

test("plural messages pick the form each language needs", () => {
  assert.equal(translate("en", "count.items", { count: 1 }), "1 item");
  assert.equal(translate("en", "count.items", { count: 0 }), "0 items");
  assert.equal(translate("en", "count.items", { count: "1,000" }), "1,000 items");
  assert.equal(translate("en", "count.items", { count: "1,201" }), "1,201 items");
  assert.equal(translate("en", "count.items", { count: "1 000" }), "1 000 items");
  assert.equal(translate("en", "count.items", { count: "1.2K" }), "1.2K items");
  assert.equal(translate("de", "count.items", { count: 1 }), "1 Element");
  assert.equal(translate("fr", "count.items", { count: 0 }), "0 élément");
  assert.equal(translate("ru", "count.items", { count: 1 }), "1 элемент");
  assert.equal(translate("ru", "count.items", { count: 22 }), "22 элемента");
  assert.equal(translate("ru", "count.items", { count: 12 }), "12 элементов");
  assert.equal(translate("ru", "count.items", { count: 111 }), "111 элементов");
  assert.equal(translate("ru", "count.items", { count: "1 001" }), "1 001 элемент");
  assert.equal(translate("ru", "count.items", { count: "1,000" }), "1,000 элементов");
  assert.equal(translate("ja", "count.items", { count: 1 }), "1 件の項目");

  // Fractional strings always fall back to the "other" form, never collapsing to an integer.
  assert.equal(translate("en", "count.items", { count: "0.1" }), "0.1 items");
  assert.equal(translate("en", "count.items", { count: "1.0" }), "1.0 items");
  assert.equal(translate("en", "count.items", { count: "1.5" }), "1.5 items");
  assert.equal(translate("en", "count.items", { count: "0,1" }), "0,1 items");
  assert.equal(translate("en", "count.items", { count: "1,5" }), "1,5 items");
  assert.equal(translate("en", "count.items", { count: "0.001" }), "0.001 items");
  assert.equal(translate("ru", "count.items", { count: "0.1" }), "0.1 элементов");
  assert.equal(translate("ru", "count.items", { count: "2.1" }), "2.1 элементов");
  assert.equal(translate("ru", "count.items", { count: "1,234.567" }), "1,234.567 элементов");

  // Negative integer counts consistently follow CLDR n = |value| across numbers and strings.
  assert.equal(translate("en", "count.items", { count: -1 }), "-1 item");
  assert.equal(translate("en", "count.items", { count: "-1" }), "-1 item");
  assert.equal(translate("en", "count.items", { count: "\u22121" }), "\u22121 item");
  assert.equal(translate("en", "count.items", { count: -22 }), "-22 items");
  assert.equal(translate("en", "count.items", { count: "-22" }), "-22 items");
  assert.equal(translate("ru", "count.items", { count: -1 }), "-1 элемент");
  assert.equal(translate("ru", "count.items", { count: "-1" }), "-1 элемент");
  assert.equal(translate("ru", "count.items", { count: -22 }), "-22 элемента");
  assert.equal(translate("ru", "count.items", { count: "-22" }), "-22 элемента");
  assert.equal(translate("ru", "count.items", { count: "\u221222" }), "\u221222 элемента");
});

test("tr() follows the active language outside React", () => {
  assert.equal(tr("nav.trash"), "Trash");
  setActiveLocale("de");
  try {
    assert.equal(tr("nav.trash"), "Papierkorb");
  } finally {
    setActiveLocale("en");
  }
});

test("language preference persists under prefs/language/1 and defaults to system", () => {
  assert.equal(LANGUAGE_STORAGE_KEY, "prefs/language/1");
  const map = new Map();
  const kv = {
    getString: (key) => map.get(key),
    set: (key, value) => {
      map.set(key, value);
    },
  };

  assert.equal(loadLanguagePreference(kv), "system");
  assert.equal(resolveEffectiveLocale("system", "ja-JP"), "ja");

  saveLanguagePreference("ko", kv);
  assert.equal(map.get("prefs/language/1"), "ko");
  assert.equal(loadLanguagePreference(kv), "ko");
  assert.equal(resolveEffectiveLocale("ko", "en-US"), "ko");

  saveLanguagePreference("system", kv);
  assert.equal(loadLanguagePreference(kv), "system");

  assert.equal(normalizeLocalePreference("pt-br"), "pt-BR");
  assert.equal(normalizeLocalePreference("zh_hant"), "zh-Hant");
  assert.equal(normalizeLocalePreference("bogus"), "system");
});
