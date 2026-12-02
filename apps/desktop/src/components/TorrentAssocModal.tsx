import React from "react";
import { Magnet } from "lucide-react";
import type { TorrentAssociationStatus } from "@zing/protocol";
import { useI18n } from "../i18n";
import { StartupConnectDialog } from "./StartupConnectDialog";

export const TORRENT_ASSOC_PROMPT_OPT_OUT_KEY = "zing.torrentAssocPromptOptOut";

/**
 * Returns `true` only when the user has not permanently opted out, torrent association status
 * was inspected, and either `.torrent` files or `magnet:` links are not yet registered to Zing.
 */
export function shouldPromptTorrentAssociations(
  status: TorrentAssociationStatus | null | undefined,
  optOutFlag: boolean
): boolean {
  if (optOutFlag || status == null) return false;
  return !(status.torrent_registered && status.magnet_registered);
}

export interface TorrentAssocModalProps {
  status: TorrentAssociationStatus | null;
  reducedMotion: string;
  installing: boolean;
  error: string | null;
  onConfirm: () => void;
  onRemindLater: () => void;
  onOptOut: () => void;
}

export const TorrentAssocModal: React.FC<TorrentAssocModalProps> = ({
  status,
  reducedMotion,
  installing,
  error,
  onConfirm,
  onRemindLater,
  onOptOut,
}) => {
  const { t } = useI18n();

  const chips = [
    {
      key: "torrent",
      label: t("settings.torrentExtStatus"),
      active: Boolean(status?.torrent_registered),
    },
    {
      key: "magnet",
      label: t("settings.torrentMagnetStatus"),
      active: Boolean(status?.magnet_registered),
    },
  ];

  return (
    <StartupConnectDialog
      icon={<Magnet className="h-4 w-4 shrink-0 text-[var(--accent)]" strokeWidth={1.5} />}
      title={t("torrentPrompt.title")}
      description={t("torrentPrompt.description")}
      repairHint={t("torrentPrompt.repairHint")}
      chips={chips}
      chipColumnsClass="grid-cols-2"
      warning={status?.is_portable ? t("settings.torrentPortableWarning") : null}
      yesLabel={t("torrentPrompt.yes")}
      busyLabel={t("torrentPrompt.connecting")}
      remindLaterLabel={t("torrentPrompt.remindLater")}
      noLabel={t("torrentPrompt.no")}
      reducedMotion={reducedMotion}
      installing={installing}
      error={error}
      onConfirm={onConfirm}
      onRemindLater={onRemindLater}
      onOptOut={onOptOut}
    />
  );
};
