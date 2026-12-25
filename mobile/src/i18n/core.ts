import de from "./locales/de.json" with { type: "json" };
import en from "./locales/en.json" with { type: "json" };
import es from "./locales/es.json" with { type: "json" };
import fr from "./locales/fr.json" with { type: "json" };
import it from "./locales/it.json" with { type: "json" };
import ja from "./locales/ja.json" with { type: "json" };
import ko from "./locales/ko.json" with { type: "json" };
import ptBR from "./locales/pt-BR.json" with { type: "json" };
import ru from "./locales/ru.json" with { type: "json" };
import zhHans from "./locales/zh-Hans.json" with { type: "json" };
import zhHant from "./locales/zh-Hant.json" with { type: "json" };

export type Locale =
  | "en"
  | "zh-Hans"
  | "zh-Hant"
  | "ja"
  | "ko"
  | "es"
  | "de"
  | "fr"
  | "pt-BR"
  | "ru"
  | "it";

export type LocalePreference = "system" | Locale;

export type TranslationKey = keyof typeof en;

export type TranslationParams = Readonly<Record<string, string | number>>;

export type TranslateFn = (key: TranslationKey, params?: TranslationParams) => string;

export interface LanguageKeyValueStore {
  getString(key: string): string | undefined;
  set(key: string, value: string): void;
  remove?(key: string): unknown;
}

export const LANGUAGE_STORAGE_KEY = "prefs/language/1";

export const SUPPORTED_LOCALES: readonly Locale[] = [
  "en",
  "zh-Hans",
  "zh-Hant",
  "ja",
  "ko",
  "es",
  "de",
  "fr",
  "pt-BR",
  "ru",
  "it",
] as const;

export const LOCALE_PREFERENCES: readonly LocalePreference[] = [
  "system",
  ...SUPPORTED_LOCALES,
] as const;

export const LOCALE_NATIVE_NAMES: Readonly<Record<Locale, string>> = {
  en: "English",
  "zh-Hans": "简体中文",
  "zh-Hant": "繁體中文",
  ja: "日本語",
  ko: "한국어",
  es: "Español",
  de: "Deutsch",
  fr: "Français",
  "pt-BR": "Português (Brasil)",
  ru: "Русский",
  it: "Italiano",
};

export const CATALOGS: Readonly<Record<Locale, Readonly<Record<TranslationKey, string>>>> = {
  en,
  "zh-Hans": zhHans,
  "zh-Hant": zhHant,
  ja,
  ko,
  es,
  de,
  fr,
  "pt-BR": ptBR,
  ru,
  it,
};

const LOCALE_SET = new Set<string>(SUPPORTED_LOCALES);

/**
 * Detects the runtime's default BCP-47 locale tag when no explicit tag is provided.
 */
export function detectRuntimeLocaleTag(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().locale ?? "en";
  } catch {
    return "en";
  }
}

/**
 * Resolves a BCP-47 or POSIX locale tag (e.g. `zh-CN`, `zh-TW`, `pt-PT`, `ja-JP`, `de_DE.UTF-8`)
 * to one of the 11 supported concrete locales, defaulting to `"en"`.
 */
export function resolveSystemLocale(tag?: string | null): Locale {
  const raw = (tag ?? detectRuntimeLocaleTag()).trim();
  const cleaned = raw.split(".")[0]?.split("@")[0]?.trim() ?? "";
  if (!cleaned || /^c$/i.test(cleaned) || /^posix$/i.test(cleaned)) {
    return "en";
  }
  const normalized = cleaned.replace(/_/g, "-").toLowerCase();
  const [lang, ...rest] = normalized.split("-").filter(Boolean);
  switch (lang) {
    case "en":
      return "en";
    case "zh":
      if (
        rest.includes("hant") ||
        rest.includes("tw") ||
        rest.includes("hk") ||
        rest.includes("mo")
      ) {
        return "zh-Hant";
      }
      return "zh-Hans";
    case "ja":
      return "ja";
    case "ko":
      return "ko";
    case "es":
      return "es";
    case "de":
      return "de";
    case "fr":
      return "fr";
    case "pt":
      return "pt-BR";
    case "ru":
      return "ru";
    case "it":
      return "it";
    default:
      return "en";
  }
}

/**
 * Normalizes a persisted preference string into a valid {@link LocalePreference}.
 */
export function normalizeLocalePreference(raw?: string | null): LocalePreference {
  if (!raw) return "system";
  const trimmed = raw.trim();
  if (!trimmed || trimmed.toLowerCase() === "system") return "system";
  if (LOCALE_SET.has(trimmed)) return trimmed as Locale;
  const lower = trimmed.replace(/_/g, "-").toLowerCase();
  for (const locale of SUPPORTED_LOCALES) {
    if (locale.toLowerCase() === lower) return locale;
  }
  return "system";
}

/**
 * Resolves a user preference (`"system"` or explicit {@link Locale}) into a concrete locale.
 */
export function resolveEffectiveLocale(
  preference: LocalePreference,
  systemTag?: string | null,
): Locale {
  return preference === "system" ? resolveSystemLocale(systemTag) : preference;
}

/**
 * Replaces `{name}` placeholders in `template` using `params`.
 */
export function formatMessage(template: string, params?: TranslationParams): string {
  if (!params) return template;
  return template.replace(/\{([a-zA-Z0-9_]+)\}/g, (match, name: string) => {
    const value = params[name];
    return value === undefined ? match : String(value);
  });
}

/** Separates the plural forms of one catalog message, e.g. `"{count} item || {count} items"`. */
export const PLURAL_SEPARATOR = " || ";

/** Number of plural forms each locale's catalog messages carry, in the order {@link pluralIndex} returns. */
export const PLURAL_FORMS: Readonly<Record<Locale, number>> = {
  en: 2,
  "zh-Hans": 1,
  "zh-Hant": 1,
  ja: 1,
  ko: 1,
  es: 2,
  de: 2,
  fr: 2,
  "pt-BR": 2,
  ru: 3,
  it: 2,
};

const PLAIN_INTEGER = /^\d+$/;
const GROUPED_INTEGER = /^[1-9]\d{0,2}([,. \u00a0\u202f])\d{3}(?:\1\d{3})*$/;

/** Reads a whole-number count (`"1,204"`, `"-1"`); decimals (`"1.5"`) and abbreviations (`"1.2K"`) give null. */
function countValue(count: string | number | undefined): number | null {
  if (typeof count === "number") return Number.isInteger(count) ? Math.abs(count) : null;
  if (count === undefined) return null;
  const unsigned = count.startsWith("-") || count.startsWith("\u2212") ? count.slice(1) : count;
  if (PLAIN_INTEGER.test(unsigned)) return Number(unsigned);
  if (GROUPED_INTEGER.test(unsigned)) return Number(unsigned.replace(/\D/g, ""));
  return null;
}

/**
 * Index of the plural form for `count`: one/other for European languages (French and Brazilian
 * Portuguese treat 0 as singular), one/few/many for Russian, a single form for Chinese, Japanese
 * and Korean. Counts that are not whole numbers use the last form.
 */
export function pluralIndex(locale: Locale, count: string | number | undefined): number {
  const last = PLURAL_FORMS[locale] - 1;
  const n = countValue(count);
  if (n === null || last === 0) return last;
  if (locale === "ru") {
    const mod10 = n % 10;
    const mod100 = n % 100;
    if (mod10 === 1 && mod100 !== 11) return 0;
    return mod10 >= 2 && mod10 <= 4 && (mod100 < 12 || mod100 > 14) ? 1 : 2;
  }
  if (locale === "fr" || locale === "pt-BR") return n <= 1 ? 0 : 1;
  return n === 1 ? 0 : 1;
}

/**
 * Translates `key` in `locale`, choosing the plural form from `params.count`, falling back to English if missing, and interpolates `params`.
 */
export function translate(
  locale: Locale,
  key: TranslationKey,
  params?: TranslationParams,
): string {
  const own = CATALOGS[locale]?.[key];
  const template = own ?? CATALOGS.en[key] ?? key;
  if (!template.includes(PLURAL_SEPARATOR)) return formatMessage(template, params);
  const forms = template.split(PLURAL_SEPARATOR);
  const index = pluralIndex(own === undefined ? "en" : locale, params?.count);
  return formatMessage(forms[index] ?? forms[forms.length - 1] ?? template, params);
}

let activeLocale: Locale = "en";

/** Sets the locale used by {@link tr}. `I18nProvider` keeps it in step with the UI language. */
export function setActiveLocale(locale: Locale): void {
  activeLocale = locale;
}

export function getActiveLocale(): Locale {
  return activeLocale;
}

/**
 * Translates `key` in the active UI language for code outside React (stores, API errors, pure
 * label helpers). Components use `useT()`, which also re-renders them when the language changes.
 * Call it when the text is needed, never at module load.
 */
export function tr(key: TranslationKey, params?: TranslationParams): string {
  return translate(activeLocale, key, params);
}

/**
 * Loads the persisted language preference from `kv` (defaulting to `"system"`).
 */
export function loadLanguagePreference(kv: Pick<LanguageKeyValueStore, "getString">): LocalePreference {
  return normalizeLocalePreference(kv.getString(LANGUAGE_STORAGE_KEY));
}

/**
 * Persists `preference` to `kv` under {@link LANGUAGE_STORAGE_KEY}.
 */
export function saveLanguagePreference(
  preference: LocalePreference,
  kv: Pick<LanguageKeyValueStore, "set">,
): void {
  kv.set(LANGUAGE_STORAGE_KEY, preference);
}
