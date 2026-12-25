import {
  createContext,
  createElement,
  useCallback,
  useContext,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import { setNativeLanguage } from "../ui/nativeBridge.ts";
import { storage } from "../ui/storage.ts";
import {
  LANGUAGE_STORAGE_KEY,
  LOCALE_NATIVE_NAMES,
  LOCALE_PREFERENCES,
  SUPPORTED_LOCALES,
  formatMessage,
  loadLanguagePreference,
  normalizeLocalePreference,
  resolveEffectiveLocale,
  resolveSystemLocale,
  saveLanguagePreference,
  setActiveLocale,
  translate,
  type Locale,
  type LocalePreference,
  type TranslateFn,
  type TranslationKey,
  type TranslationParams,
} from "./core.ts";

export {
  CATALOGS,
  LANGUAGE_STORAGE_KEY,
  LOCALE_NATIVE_NAMES,
  LOCALE_PREFERENCES,
  SUPPORTED_LOCALES,
  detectRuntimeLocaleTag,
  formatMessage,
  getActiveLocale,
  loadLanguagePreference,
  normalizeLocalePreference,
  resolveEffectiveLocale,
  resolveSystemLocale,
  saveLanguagePreference,
  setActiveLocale,
  tr,
  translate,
  type LanguageKeyValueStore,
  type Locale,
  type LocalePreference,
  type TranslateFn,
  type TranslationKey,
  type TranslationParams,
} from "./core.ts";

export interface I18nContextValue {
  readonly preference: LocalePreference;
  readonly locale: Locale;
  readonly setPreference: (next: LocalePreference) => void;
  readonly t: TranslateFn;
}

const defaultLocale = resolveEffectiveLocale("system");

const I18nContext = createContext<I18nContextValue>({
  preference: "system",
  locale: defaultLocale,
  setPreference: () => {},
  t: (key, params) => translate(defaultLocale, key, params),
});

export function I18nProvider({
  children,
  initialPreference,
}: {
  readonly children: ReactNode;
  readonly initialPreference?: LocalePreference;
}) {
  const [preference, setPreferenceState] = useState<LocalePreference>(() =>
    initialPreference !== undefined
      ? normalizeLocalePreference(initialPreference)
      : loadLanguagePreference(storage),
  );

  const locale = useMemo(() => resolveEffectiveLocale(preference), [preference]);
  // Set during render so children and event handlers that call `tr()` already see this language.
  setActiveLocale(locale);
  setNativeLanguage(locale);

  const setPreference = useCallback((next: LocalePreference) => {
    const normalized = normalizeLocalePreference(next);
    setPreferenceState(normalized);
    saveLanguagePreference(normalized, storage);
  }, []);

  const t = useCallback<TranslateFn>(
    (key: TranslationKey, params?: TranslationParams) => translate(locale, key, params),
    [locale],
  );

  const value = useMemo<I18nContextValue>(
    () => ({ preference, locale, setPreference, t }),
    [preference, locale, setPreference, t],
  );

  return createElement(I18nContext.Provider, { value }, children);
}

/** Returns the active translation function `t(key, params?)`. */
export function useT(): TranslateFn {
  return useContext(I18nContext).t;
}

/** Returns the active locale, persisted preference (`"system"` or locale tag), and live setter. */
export function useLocale(): {
  readonly preference: LocalePreference;
  readonly locale: Locale;
  readonly setPreference: (next: LocalePreference) => void;
} {
  const { preference, locale, setPreference } = useContext(I18nContext);
  return { preference, locale, setPreference };
}

/** Returns the localized list of display labels matching {@link LOCALE_PREFERENCES} order. */
export function localeChoiceLabels(t: TranslateFn): string[] {
  return LOCALE_PREFERENCES.map((pref) =>
    pref === "system" ? t("settings.system") : LOCALE_NATIVE_NAMES[pref],
  );
}

export const __INTERNAL__ = {
  LANGUAGE_STORAGE_KEY,
  SUPPORTED_LOCALES,
  formatMessage,
  resolveSystemLocale,
};
