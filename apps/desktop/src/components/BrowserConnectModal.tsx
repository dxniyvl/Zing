import React from "react";
import { Puzzle } from "lucide-react";
import type { BrowserIntegrationStatus, BrowserTarget } from "@zing/protocol";
import { useI18n } from "../i18n";
import { StartupConnectDialog } from "./StartupConnectDialog";

export const BROWSER_PROMPT_OPT_OUT_KEY = "zing.browserPromptOptOut";

const DEFAULT_BROWSER_TARGETS: BrowserTarget[] = ["chrome", "edge", "brave", "firefox"];

const BROWSER_LABELS: Record<BrowserTarget, string> = {
  chrome: "Chrome",
  edge: "Edge",
  brave: "Brave",
  firefox: "Firefox",
};

/**
 * Returns `true` only when the user has not permanently opted out, browser integration status
 * was inspected, and no browser currently has a valid Native Messaging registration.
 */
export function shouldPromptBrowserConnect(
  status: BrowserIntegrationStatus | null | undefined,
  optOutFlag: boolean
): boolean {
  if (optOutFlag || status == null) return false;
  return !status.browsers.some((b) => b.installed);
}

export interface BrowserConnectModalProps {
  status: BrowserIntegrationStatus | null;
  reducedMotion: string;
  installing: boolean;
  error: string | null;
  onConfirm: () => void;
  onRemindLater: () => void;
  onOptOut: () => void;
}

export const BrowserConnectModal: React.FC<BrowserConnectModalProps> = ({
  status,
  reducedMotion,
  installing,
  error,
  onConfirm,
  onRemindLater,
  onOptOut,
}) => {
  const { t } = useI18n();

  const chips =
    status && status.browsers.length > 0
      ? status.browsers.map((b) => ({
          key: b.browser,
          label: BROWSER_LABELS[b.browser] ?? b.browser,
          active: b.installed,
        }))
      : DEFAULT_BROWSER_TARGETS.map((browser) => ({
          key: browser,
          label: BROWSER_LABELS[browser],
          active: false,
        }));

  return (
    <StartupConnectDialog
      icon={<Puzzle className="h-4 w-4 shrink-0 text-[var(--accent)]" strokeWidth={1.5} />}
      title={t("browserPrompt.title")}
      description={t("browserPrompt.description")}
      repairHint={t("browserPrompt.repairHint")}
      chips={chips}
      yesLabel={t("browserPrompt.yes")}
      busyLabel={t("browserPrompt.connecting")}
      remindLaterLabel={t("browserPrompt.remindLater")}
      noLabel={t("browserPrompt.no")}
      reducedMotion={reducedMotion}
      installing={installing}
      error={error}
      onConfirm={onConfirm}
      onRemindLater={onRemindLater}
      onOptOut={onOptOut}
    />
  );
};
