export type ExtensionTarget = "chrome" | "firefox";

export declare const FIREFOX_ADDON_ID: string;
export declare const CHROMIUM_MANIFEST_KEY: string;
export declare const CHROMIUM_EXTENSION_ID: string;
export declare function buildExtensionManifest(
  target: ExtensionTarget
): Record<string, unknown>;
