// Texts of the funscript plugin. They have their own catalogs, apart from src/i18n/locales, because
// those ship in every build and the default build must not contain this plugin's strings
// (see mobile/scripts/funscript-gate.mjs).

import { formatMessage, getActiveLocale, type Locale, type TranslationParams } from "../../i18n/core.ts";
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

export type FunscriptTextKey = keyof typeof en;

export const FUNSCRIPT_CATALOGS: Readonly<Record<Locale, Readonly<Record<FunscriptTextKey, string>>>> = {
  de,
  en,
  es,
  fr,
  it,
  ja,
  ko,
  "pt-BR": ptBR,
  ru,
  "zh-Hans": zhHans,
  "zh-Hant": zhHant,
};

/** Translates one of the plugin's texts into the active UI language. Call it when the text is needed. */
export function ft(key: FunscriptTextKey, params?: TranslationParams): string {
  return formatMessage(FUNSCRIPT_CATALOGS[getActiveLocale()][key] ?? en[key], params);
}
