import { describe, expect, it } from "vitest";
import {
  LOCALE_PACKS,
  normalizeLocale,
  SUPPORTED_LOCALES,
  translate,
  type LocaleCode,
  type TranslationKey,
} from "../i18n";
import { formatPostQueueActionLabel } from "../components/Overlays";

function extractPlaceholders(s: string): string[] {
  return Array.from(s.matchAll(/\{([a-zA-Z0-9_]+)\}/g), (m) => m[1]).sort();
}

describe("i18n Locale Packs", () => {
  const enKeys = Object.keys(LOCALE_PACKS.en).sort() as TranslationKey[];

  it("maintains 100% key parity and non-empty values across en, es, fr, and ur", () => {
    expect(SUPPORTED_LOCALES.length).toBeGreaterThanOrEqual(3);
    for (const loc of SUPPORTED_LOCALES) {
      const pack = LOCALE_PACKS[loc.code];
      const keys = Object.keys(pack).sort();
      expect(keys, `key mismatch for locale ${loc.code}`).toEqual(enKeys);

      for (const k of enKeys) {
        expect(pack[k].trim().length, `empty string for ${loc.code}.${k}`).toBeGreaterThan(0);
        expect(
          extractPlaceholders(pack[k]),
          `placeholder mismatch for ${loc.code}.${k}`
        ).toEqual(extractPlaceholders(LOCALE_PACKS.en[k]));
      }
    }
  });

  it("interpolates variables and exposes RTL direction for Urdu", () => {
    expect(translate("en", "table.selectedCount", { count: 4 })).toBe("4 selected");
    expect(translate("es", "table.selectedCount", { count: 4 })).toBe("4 seleccionadas");
    expect(translate("ur", "table.selectedCount", { count: 4 })).toBe("4 منتخب");

    const ur = SUPPORTED_LOCALES.find((l) => l.code === ("ur" as LocaleCode));
    expect(ur?.dir).toBe("rtl");
    expect(normalizeLocale("unknown")).toBe("en");
    expect(normalizeLocale("fr")).toBe("fr");
  });

  it("provides short theme/backdrop labels and localized post-queue actions (AUD-061)", () => {
    expect(LOCALE_PACKS.en["settings.themeSystemShort"]).toBe("System");
    expect(LOCALE_PACKS.es["settings.themeSystemShort"]).toBe("Sistema");
    expect(LOCALE_PACKS.fr["settings.themeSystemShort"]).toBe("Système");
    expect(LOCALE_PACKS.ur["settings.themeSystemShort"]).toBe("سسٹم");

    expect(
      formatPostQueueActionLabel(
        { action: "disable_network_adapter", adapter_name: "Ethernet" },
        (k) => translate("en", k)
      )
    ).toBe("Disable Network Adapter");
    expect(
      formatPostQueueActionLabel(
        { action: "disable_network_adapter", adapter_name: "Ethernet" },
        (k) => translate("ur", k)
      )
    ).toBe("نیٹ ورک اڈاپٹر بند کریں");
  });
});
