import {
  CATALOGS, tr,
  type TranslateFn, type TranslationKey, type TranslationParams,
} from "../i18n/core.ts";

/** A catalog message kept as its key, so it can be shown in whatever language is active later. */
export interface MessageText {
  readonly key: TranslationKey;
  readonly params?: TranslationParams;
}

const sources = new WeakMap<object, MessageText>();

/** An error whose `message` is `key` in the active language and that remembers `key` for {@link errorText}. */
export function localizedError(key: TranslationKey, params?: TranslationParams): Error;
export function localizedError<E extends Error>(
  key: TranslationKey, params: TranslationParams | undefined, make: (message: string) => E,
): E;
export function localizedError(
  key: TranslationKey, params?: TranslationParams, make: (message: string) => Error = message => new Error(message),
): Error {
  const error = make(tr(key, params));
  sources.set(error, params ? { key, params } : { key });
  return error;
}

/** The catalog message behind `error`, or its plain message (server and native errors). */
export function errorText(error: unknown): string | MessageText {
  if (!(error instanceof Error)) return String(error);
  return sources.get(error) ?? error.message;
}

export function showText(text: string | MessageText, t: TranslateFn = tr): string {
  return typeof text === "string" ? text : t(text.key, text.params);
}

export function sameText(a: string | MessageText, b: string | MessageText): boolean {
  if (typeof a === "string" || typeof b === "string") return a === b;
  return a.key === b.key && JSON.stringify(a.params) === JSON.stringify(b.params);
}

/** What a persisted failure stores: the text shown at the time, and its key for other languages. */
export interface StoredFailure {
  readonly error?: string;
  readonly errorText?: MessageText;
}

export function storeFailure(text: string | MessageText): StoredFailure {
  return typeof text === "string" ? { error: text } : { error: showText(text), errorText: text };
}

/** Entries written by another app version may hold no key, or one this version does not have. */
export function failureText(failure: StoredFailure, t: TranslateFn = tr): string {
  const text = failure.errorText;
  return text && text.key in CATALOGS.en ? showText(text, t) : failure.error ?? "";
}
