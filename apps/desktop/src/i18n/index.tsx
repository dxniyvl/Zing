import React, { createContext, useContext, useMemo } from "react";
import en from "./locales/en.json";
import es from "./locales/es.json";
import fr from "./locales/fr.json";
import ur from "./locales/ur.json";

export type LocaleCode = "en" | "es" | "fr" | "ur";
export type TranslationKey = keyof typeof en;

export interface LocaleInfo {
  code: LocaleCode;
  label: string;
  nativeLabel: string;
  dir: "ltr" | "rtl";
}

export const SUPPORTED_LOCALES: LocaleInfo[] = [
  { code: "en", label: "English", nativeLabel: "English", dir: "ltr" },
  { code: "es", label: "Spanish", nativeLabel: "Español", dir: "ltr" },
  { code: "fr", label: "French", nativeLabel: "Français", dir: "ltr" },
  { code: "ur", label: "Urdu", nativeLabel: "اردو", dir: "rtl" },
];

export const LOCALE_PACKS: Record<LocaleCode, Record<TranslationKey, string>> = {
  en,
  es,
  fr,
  ur,
};

export function normalizeLocale(code: string | undefined | null): LocaleCode {
  if (code === "es" || code === "fr" || code === "ur") return code;
  return "en";
}

export function translate(
  locale: LocaleCode,
  key: TranslationKey,
  vars?: Record<string, string | number>
): string {
  const pack = LOCALE_PACKS[locale] ?? LOCALE_PACKS.en;
  let text = pack[key] ?? LOCALE_PACKS.en[key] ?? key;
  if (vars) {
    for (const [k, v] of Object.entries(vars)) {
      text = text.replaceAll(`{${k}}`, String(v));
    }
  }
  return text;
}

interface I18nContextValue {
  locale: LocaleCode;
  dir: "ltr" | "rtl";
  t: (key: TranslationKey, vars?: Record<string, string | number>) => string;
}

const I18nContext = createContext<I18nContextValue>({
  locale: "en",
  dir: "ltr",
  t: (key, vars) => translate("en", key, vars),
});

export function I18nProvider({
  locale,
  children,
}: {
  locale: LocaleCode;
  children: React.ReactNode;
}) {
  const info = SUPPORTED_LOCALES.find((l) => l.code === locale) ?? SUPPORTED_LOCALES[0];
  const value = useMemo<I18nContextValue>(
    () => ({
      locale: info.code,
      dir: info.dir,
      t: (key, vars) => translate(info.code, key, vars),
    }),
    [info.code, info.dir]
  );

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>;
}

export function useI18n() {
  return useContext(I18nContext);
}
