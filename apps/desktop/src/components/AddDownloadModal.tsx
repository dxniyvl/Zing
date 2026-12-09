import React, { useEffect, useState } from "react";
import { motion } from "motion/react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  Archive,
  CheckCircle2,
  Clock,
  Film,
  FolderOpen,
  HardDrive,
  ListVideo,
  Loader2,
  Magnet,
  Music,
  Play,
  RotateCcw,
  Scissors,
  Search,
  Subtitles,
  X,
} from "lucide-react";
import type {
  AddDownloadParams,
  AddDownloadPromptPayload,
  CategoryKind,
  ConflictPolicy,
  MediaManifestSummary,
  MediaPlaylistSummary,
  MediaSelection,
  MediaVideoVariant,
  ProbeResult,
  QueueConfig,
} from "@zing/protocol";
import {
  estimateClipBytes,
  formatClipFilenameSuffix,
  formatSecondsToTimestamp,
  validateClipSelection,
} from "../lib/clipRange";
import { formatBytes, isTorrentUrlOrMagnet } from "../lib/format";
import { api, isTauriRuntime } from "../lib/ipc";
import { looksLikeMediaManifestUrl, looksLikePlaylistUrl } from "../lib/mediaUrl";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";
import type { TorrentPromptRequest } from "./TorrentPreviewModal";
import { ZingSelect } from "./ZingSelect";

interface AddDownloadModalProps {
  initialUrl?: string;
  initialPrompt?: AddDownloadPromptPayload | null;
  defaultSaveDir: string;
  defaultConnections: number;
  queues: QueueConfig[];
  reducedMotion: string;
  onClose: () => void;
  onSubmitted: (params: AddDownloadParams) => Promise<void>;
  onSubmittedBatch?: (
    items: AddDownloadParams[],
    queueId?: string,
    startImmediately?: boolean
  ) => Promise<void>;
  onOpenZipPreview: (url: string) => void;
  onOpenTorrentPreview: (req: TorrentPromptRequest) => void;
}

const CATEGORY_OPTIONS: CategoryKind[] = [
  "general",
  "compressed",
  "documents",
  "music",
  "programs",
  "video",
];

type MediaContainer = "mp4" | "mkv" | "m4a" | "mp3";

function sanitizeMediaFilename(title: string, ext: string, clipSuffix?: string | null): string {
  const clean = title
    .replace(/[<>:"/\\|?*]+/g, "_")
    .replace(/\s+/g, " ")
    .trim()
    .replace(/[. ]+$/, "")
    .slice(0, clipSuffix ? 96 : 120)
    .replace(/[. ]+$/, "");
  const stem = clean || "video";
  return clipSuffix ? `${stem} ${clipSuffix}.${ext}` : `${stem}.${ext}`;
}

function formatDuration(secs?: number | null): string {
  if (secs == null || !Number.isFinite(secs) || secs <= 0) return "--:--";
  const total = Math.round(secs);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  if (h > 0) {
    return `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
  }
  return `${m}:${String(s).padStart(2, "0")}`;
}

function formatVariantOption(v: MediaVideoVariant): string {
  const highFps = v.fps != null && v.fps >= 50 ? `${Math.round(v.fps)}` : "";
  const res =
    v.height >= 2160
      ? `4K${highFps}`
      : v.height > 0
        ? `${v.height}p${highFps}`
        : v.bandwidth_bps > 0
          ? `${Math.round(v.bandwidth_bps / 1000)}k`
          : "Best";
  const codec = v.vcodec && v.vcodec !== "none" ? ` · ${v.vcodec.split(".")[0]}` : "";
  const size = v.estimated_bytes != null ? ` (${formatBytes(v.estimated_bytes)})` : "";
  return `${res}${codec}${size}`;
}

export const AddDownloadModal: React.FC<AddDownloadModalProps> = ({
  initialUrl = "",
  initialPrompt = null,
  defaultSaveDir,
  defaultConnections,
  queues,
  reducedMotion,
  onClose,
  onSubmitted,
  onSubmittedBatch,
  onOpenZipPreview,
  onOpenTorrentPreview,
}) => {
  const { t } = useI18n();
  const { silk, exit, reduced } = useZingMotion(reducedMotion);

  const effectiveInitialUrl = initialPrompt?.url ?? initialUrl;
  const [url, setUrl] = useState(effectiveInitialUrl);
  const [filename, setFilename] = useState("");
  const [filenameManuallyEdited, setFilenameManuallyEdited] = useState(false);
  const [saveDir, setSaveDir] = useState(defaultSaveDir);
  const [category, setCategory] = useState<CategoryKind>("general");
  const [queueId, setQueueId] = useState(queues[0]?.id ?? "main");
  const [connections, setConnections] = useState(defaultConnections);
  const [conflictPolicy, setConflictPolicy] = useState<ConflictPolicy>("auto_rename");
  const [checksumAlgo, setChecksumAlgo] = useState<"sha256" | "md5">("sha256");
  const [checksumHex, setChecksumHex] = useState("");
  const [probing, setProbing] = useState(false);
  const [probe, setProbe] = useState<ProbeResult | null>(null);
  const [mediaManifest, setMediaManifest] = useState<MediaManifestSummary | null>(null);
  const [playlist, setPlaylist] = useState<MediaPlaylistSummary | null>(null);
  const [selectedPlaylistIndices, setSelectedPlaylistIndices] = useState<Set<number>>(new Set());
  const [selectedVariantId, setSelectedVariantId] = useState<string>("");
  const [selectedAudioId, setSelectedAudioId] = useState<string>("");
  const [selectedSubtitles, setSelectedSubtitles] = useState<string[]>([]);
  const [mediaContainer, setMediaContainer] = useState<MediaContainer>("mp4");
  const [trimEnabled, setTrimEnabled] = useState<boolean>(Boolean(initialPrompt?.focus_trim));
  const [trimStartInput, setTrimStartInput] = useState<string>("0:00");
  const [trimEndInput, setTrimEndInput] = useState<string>("");
  const [exactCut, setExactCut] = useState<boolean>(true);
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);

  const isAudioOnly = mediaContainer === "mp3" || mediaContainer === "m4a";
  const canTrimMedia =
    mediaManifest != null &&
    mediaManifest.stream_type === "extractor" &&
    !mediaManifest.is_live &&
    !mediaManifest.drm_protected;

  const clipValidation = React.useMemo(() => {
    if (!canTrimMedia || !trimEnabled) return null;
    return validateClipSelection(trimStartInput, trimEndInput, mediaManifest?.duration_seconds);
  }, [canTrimMedia, trimEnabled, trimStartInput, trimEndInput, mediaManifest?.duration_seconds]);

  const activeClipSuffix = React.useMemo(() => {
    if (!clipValidation || !clipValidation.valid || !clipValidation.isPartial) return null;
    return formatClipFilenameSuffix(clipValidation.startSecs ?? 0, clipValidation.endSecs);
  }, [clipValidation]);

  const selectedVariant = React.useMemo(
    () => mediaManifest?.video_variants.find((v) => v.variant_id === selectedVariantId) ?? null,
    [mediaManifest, selectedVariantId]
  );

  const estimatedClipBytes = React.useMemo(() => {
    if (!clipValidation || !clipValidation.valid || !clipValidation.clipDurationSecs) return null;
    const baseBytes = isAudioOnly
      ? (() => {
          const track = mediaManifest?.audio_tracks.find((a) => a.track_id === selectedAudioId);
          const dur = mediaManifest?.duration_seconds;
          return track && dur && track.bandwidth_bps > 0
            ? Math.round((dur * track.bandwidth_bps) / 8)
            : null;
        })()
      : selectedVariant?.estimated_bytes;
    return estimateClipBytes(
      baseBytes,
      clipValidation.clipDurationSecs,
      mediaManifest?.duration_seconds
    );
  }, [
    clipValidation,
    isAudioOnly,
    mediaManifest,
    selectedAudioId,
    selectedVariant,
  ]);

  const applyManifest = (manifest: MediaManifestSummary, expandTrim: boolean) => {
    setMediaManifest(manifest);
    const defaultContainer: MediaContainer =
      manifest.video_variants.length > 0 ? "mp4" : "m4a";
    setMediaContainer(defaultContainer);
    setSelectedVariantId(manifest.video_variants[0]?.variant_id ?? "");
    setSelectedAudioId(manifest.audio_tracks[0]?.track_id ?? "");
    setSelectedSubtitles([]);
    setFilenameManuallyEdited(false);
    setFilename(sanitizeMediaFilename(manifest.title, defaultContainer));
    setCategory(defaultContainer === "m4a" ? "music" : "video");
    const allowTrim =
      manifest.stream_type === "extractor" && !manifest.is_live && !manifest.drm_protected;
    setTrimEnabled(allowTrim && expandTrim);
    setTrimStartInput("0:00");
    setTrimEndInput(
      manifest.duration_seconds != null && manifest.duration_seconds > 0
        ? formatSecondsToTimestamp(manifest.duration_seconds)
        : ""
    );
    setExactCut(true);
  };

  useEffect(() => {
    if (!mediaManifest || filenameManuallyEdited) return;
    setFilename(sanitizeMediaFilename(mediaManifest.title, mediaContainer, activeClipSuffix));
  }, [mediaManifest, mediaContainer, activeClipSuffix, filenameManuallyEdited]);

  const handleContainerChange = (next: MediaContainer) => {
    setMediaContainer(next);
    const audioOnly = next === "mp3" || next === "m4a";
    setCategory(audioOnly ? "music" : "video");
    if (mediaManifest && !filenameManuallyEdited) {
      setFilename(sanitizeMediaFilename(mediaManifest.title, next, activeClipSuffix));
    }
  };

  const toggleSubtitle = (trackId: string) => {
    setSelectedSubtitles((prev) =>
      prev.includes(trackId) ? prev.filter((id) => id !== trackId) : [...prev, trackId]
    );
  };

  const probeSeqRef = React.useRef(0);

  const isEphemeral = Boolean(initialPrompt?.ephemeral_session);

  const runProbe = async (
    targetUrl: string,
    opts?: { focusTrim?: boolean; sessionToken?: string | null }
  ) => {
    const trimmed = targetUrl.trim();
    if (!trimmed) return;
    if (isTorrentUrlOrMagnet(trimmed)) {
      onClose();
      onOpenTorrentPreview({ input: trimmed, ephemeral_session: isEphemeral });
      return;
    }
    const seq = ++probeSeqRef.current;
    setProbing(true);
    setError(null);
    setProbe(null);
    setMediaManifest(null);
    setPlaylist(null);
    setSelectedPlaylistIndices(new Set());
    try {
      if (looksLikePlaylistUrl(trimmed)) {
        const pl = await api.probeMediaPlaylist(trimmed, isEphemeral);
        if (seq !== probeSeqRef.current) return;
        setPlaylist(pl);
        setSelectedPlaylistIndices(new Set(pl.entries.map((e) => e.index)));
        setCategory("video");
      } else if (looksLikeMediaManifestUrl(trimmed)) {
        const effectiveToken =
          opts?.sessionToken !== undefined
            ? opts.sessionToken
            : initialPrompt?.url && trimmed === initialPrompt.url.trim()
              ? (initialPrompt.session_token ?? null)
              : null;
        const manifest = await api.probeMediaManifest(
          trimmed,
          undefined,
          effectiveToken,
          isEphemeral
        );
        if (seq !== probeSeqRef.current) return;
        applyManifest(manifest, Boolean(opts?.focusTrim));
      } else {
        const res = await api.probeDownload(trimmed);
        if (seq !== probeSeqRef.current) return;
        setProbe(res);
        setFilenameManuallyEdited(false);
        if (res.filename) setFilename(res.filename);
        setCategory(res.category);
      }
    } catch (err) {
      if (seq !== probeSeqRef.current) return;
      setError(
        typeof err === "object" && err && "message" in err
          ? String((err as { message: string }).message)
          : String(err)
      );
    } finally {
      if (seq === probeSeqRef.current) {
        setProbing(false);
      }
    }
  };

  useEffect(() => {
    const target = initialPrompt?.url ?? initialUrl;
    setUrl(target);
    const preManifest = initialPrompt?.manifest ?? null;
    if (
      preManifest &&
      preManifest.manifest_url &&
      (preManifest.video_variants.some((v) => v.variant_id !== "") ||
        preManifest.audio_tracks.length > 0)
    ) {
      applyManifest(preManifest, Boolean(initialPrompt?.focus_trim));
      return;
    }
    if (target.trim()) {
      runProbe(target, {
        focusTrim: Boolean(initialPrompt?.focus_trim),
        sessionToken: initialPrompt?.session_token ?? null,
      });
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [initialUrl, initialPrompt]);

  const browseFolder = async () => {
    if (!isTauriRuntime()) return;
    try {
      const picked = await openDialog({
        directory: true,
        multiple: false,
        defaultPath: saveDir || undefined,
      });
      if (typeof picked === "string" && picked.trim()) {
        setSaveDir(picked);
      }
    } catch (err) {
      setError(String(err));
    }
  };

  const handleSubmit = async (startMode: "now" | "queue") => {
    const trimmed = url.trim();
    if (!trimmed) {
      setError("Please enter a valid download URL.");
      return;
    }
    if (isTorrentUrlOrMagnet(trimmed)) {
      onClose();
      onOpenTorrentPreview({ input: trimmed, ephemeral_session: isEphemeral });
      return;
    }
    if (mediaManifest?.drm_protected) {
      setError("[DRM Protected - Unsupported]");
      return;
    }
    if (canTrimMedia && trimEnabled && clipValidation && !clipValidation.valid) {
      setError(clipValidation.error ?? "Invalid start/end time range.");
      return;
    }

    setSubmitting(true);
    setError(null);
    try {
      if (playlist && playlist.entries.length > 0) {
        const chosen = playlist.entries.filter((e) => selectedPlaylistIndices.has(e.index));
        if (chosen.length === 0) {
          setError(t("addModal.playlistSelectOne"));
          setSubmitting(false);
          return;
        }
        const batchItems: AddDownloadParams[] = chosen.map((entry) => ({
          url: entry.url,
          filename_override: sanitizeMediaFilename(entry.title, mediaContainer),
          save_dir_override:
            saveDir.trim() && saveDir.trim() !== defaultSaveDir.trim() ? saveDir.trim() : null,
          category_override: isAudioOnly ? "music" : "video",
          queue_id: queueId,
          start_mode: "queue",
          max_connections: connections,
          conflict_policy: conflictPolicy,
          ephemeral_session: isEphemeral,
          ...(initialPrompt?.session_token ? { session_token: initialPrompt.session_token } : {}),
          media_selection: {
            stream_key: entry.id,
            video_variant_id: null,
            audio_track_id: null,
            subtitle_track_ids: [],
            container: mediaContainer,
          },
        }));
        if (onSubmittedBatch) {
          await onSubmittedBatch(batchItems, queueId, startMode === "now");
        } else {
          if (startMode === "now") {
            for (const item of batchItems) {
              item.start_mode = "now";
            }
          }
          for (const item of batchItems) {
            await onSubmitted(item);
          }
        }
        onClose();
        return;
      }

      const shouldApplyClip =
        canTrimMedia &&
        trimEnabled &&
        clipValidation != null &&
        clipValidation.valid &&
        clipValidation.isPartial;

      const mediaSelection: MediaSelection | null = mediaManifest
        ? {
            stream_key: mediaManifest.stream_key,
            video_variant_id: isAudioOnly ? null : selectedVariantId || null,
            audio_track_id: selectedAudioId || null,
            subtitle_track_ids: isAudioOnly ? [] : selectedSubtitles,
            container: mediaContainer,
            ...(shouldApplyClip
              ? {
                  clip_start_secs: clipValidation.startSecs,
                  clip_end_secs: clipValidation.endSecs,
                  force_keyframes_at_cuts: exactCut,
                }
              : {}),
          }
        : null;

      const matchesInitialPrompt =
        initialPrompt != null && trimmed === initialPrompt.url.trim();

      const params: AddDownloadParams = {
        url: trimmed,
        source_page_url: matchesInitialPrompt ? (initialPrompt.source_page_url ?? null) : null,
        filename_override: filename.trim() || null,
        save_dir_override:
          saveDir.trim() && saveDir.trim() !== defaultSaveDir.trim() ? saveDir.trim() : null,
        category_override: category !== "general" ? category : null,
        queue_id: queueId,
        start_mode: startMode,
        max_connections: connections,
        conflict_policy: conflictPolicy,
        expected_checksum: checksumHex.trim()
          ? { algo: checksumAlgo, hex: checksumHex.trim() }
          : null,
        media_selection: mediaSelection,
        ephemeral_session: matchesInitialPrompt ? Boolean(initialPrompt.ephemeral_session) : false,
        session_token: matchesInitialPrompt ? (initialPrompt.session_token ?? null) : null,
      };
      await onSubmitted(params);
      onClose();
    } catch (err) {
      setError(
        typeof err === "object" && err && "message" in err
          ? String((err as { message: string }).message)
          : String(err)
      );
    } finally {
      setSubmitting(false);
    }
  };

  const looksLikeZip =
    url.toLowerCase().includes(".zip") ||
    probe?.content_type?.toLowerCase().includes("zip") ||
    filename.toLowerCase().endsWith(".zip");

  const submitDisabled =
    submitting ||
    !url.trim() ||
    Boolean(mediaManifest?.drm_protected) ||
    Boolean(canTrimMedia && trimEnabled && clipValidation && !clipValidation.valid) ||
    (playlist != null && selectedPlaylistIndices.size === 0);

  return (
    <div className="zing-modal-overlay fixed inset-0 z-50 flex items-center justify-center p-4">
      <motion.div
        role="dialog"
        aria-modal="true"
        aria-label={t("addModal.title")}
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 8 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: 6, transition: exit }}
        transition={silk}
        className="zing-modal flex max-h-[88vh] w-full max-w-[600px] flex-col overflow-hidden rounded-2xl"
      >
        {/* Header */}
        <div className="flex items-center justify-between border-b border-[var(--border-subtle)] px-5 py-3.5">
          <h2 className="text-[15px] font-semibold tracking-[-0.015em] text-[var(--text-primary)]">
            {t("addModal.title")}
          </h2>
          <button
            type="button"
            onClick={onClose}
            aria-label={t("common.close")}
            className="rounded-md p-1 text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
          >
            <X className="h-4 w-4" strokeWidth={1.5} />
          </button>
        </div>

        {/* Body */}
        <div className="flex-1 space-y-3.5 overflow-y-auto px-5 py-4 text-[12px]">
          {/* URL + Probe */}
          <div>
            <label className="mb-1 block font-medium text-[var(--text-secondary)]">
              {t("addModal.urlLabel")}
            </label>
            <div className="flex items-center gap-2">
              <input
                type="url"
                autoFocus
                value={url}
                onChange={(e) => setUrl(e.target.value)}
                onPaste={(e) => {
                  const pasted = e.clipboardData.getData("text").trim();
                  if (pasted && (isTorrentUrlOrMagnet(pasted) || /^https?:|^ftps?:/i.test(pasted))) {
                    const token =
                      initialPrompt?.url && pasted === initialPrompt.url.trim()
                        ? (initialPrompt.session_token ?? null)
                        : null;
                    setTimeout(() => runProbe(pasted, { sessionToken: token }), 30);
                  }
                }}
                placeholder={t("addModal.urlPlaceholder")}
                className="font-telemetry flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-2 text-[12px] text-[var(--text-primary)]"
              />
              <button
                type="button"
                disabled={probing || !url.trim()}
                onClick={() =>
                  runProbe(url, {
                    sessionToken:
                      initialPrompt?.url && url.trim() === initialPrompt.url.trim()
                        ? (initialPrompt.session_token ?? null)
                        : null,
                  })
                }
                className="flex h-[34px] items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-card)] px-3 font-medium text-[var(--text-primary)] hover:bg-[var(--accent-soft)] disabled:opacity-45"
              >
                {probing ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <Search className="h-3.5 w-3.5" strokeWidth={1.5} />
                )}
                <span>{probing ? t("addModal.probing") : t("addModal.probe")}</span>
              </button>
              {isTauriRuntime() && (
                <button
                  type="button"
                  title={t("addModal.openTorrentFile")}
                  onClick={async () => {
                    try {
                      const picked = await api.pickAndReadTorrentFile();
                      if (picked) {
                        onClose();
                        onOpenTorrentPreview({
                          torrent_base64: picked.base64,
                          filename: picked.filename,
                        });
                      }
                    } catch (err) {
                      setError(String(err));
                    }
                  }}
                  className="flex h-[34px] shrink-0 items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-card)] px-2.5 font-medium text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
                >
                  <Magnet className="h-3.5 w-3.5 text-[var(--accent)]" strokeWidth={1.5} />
                  <span>{t("addModal.openTorrentFile")}</span>
                </button>
              )}
            </div>
          </div>

          {/* Live HTTP/FTP Probe Summary Card */}
          {probe && (
            <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] px-3.5 py-2.5">
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-telemetry text-[13px] font-semibold text-[var(--text-primary)]">
                  {probe.total_bytes != null ? formatBytes(probe.total_bytes) : "Unknown size"}
                </span>
                <span
                  className={`inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[10.5px] font-medium ${
                    probe.resumable
                      ? "bg-[var(--state-completed)]/15 text-[var(--state-completed)]"
                      : "bg-[var(--border-subtle)] text-[var(--text-muted)]"
                  }`}
                >
                  <CheckCircle2 className="h-3 w-3" />
                  {probe.resumable ? t("addModal.resumable") : t("addModal.singleStream")}
                </span>
                <span className="rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[10.5px] font-medium text-[var(--accent)]">
                  {t(`category.${probe.category}` as const)}
                </span>
              </div>
              {probe.disk_free_bytes != null && (
                <span className="font-telemetry flex items-center gap-1 text-[11px] text-[var(--text-muted)]">
                  <HardDrive className="h-3 w-3" />
                  {t("addModal.freeSpace", { size: formatBytes(probe.disk_free_bytes) })}
                </span>
              )}
              {probe.duplicate_of_id && (
                <div className="flex w-full items-center gap-1.5 text-[11px] text-[var(--state-warning)]">
                  <AlertTriangle className="h-3.5 w-3.5" />
                  <span>{t("addModal.duplicateWarning")}</span>
                </div>
              )}
            </div>
          )}

          {/* Media Variant / Audio / Subtitle / Container Picker */}
          {mediaManifest && (
            <div className="space-y-3 rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3.5">
              <div className="flex items-start justify-between gap-2">
                <div className="min-w-0">
                  <div className="flex items-center gap-1.5">
                    {isAudioOnly ? (
                      <Music className="h-3.5 w-3.5 shrink-0 text-[var(--accent)]" />
                    ) : (
                      <Film className="h-3.5 w-3.5 shrink-0 text-[var(--accent)]" />
                    )}
                    <span className="truncate font-semibold text-[var(--text-primary)]">
                      {mediaManifest.title}
                    </span>
                  </div>
                  <div className="mt-1 flex flex-wrap items-center gap-2 text-[11px] text-[var(--text-muted)]">
                    <span className="rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[10px] font-semibold uppercase text-[var(--accent)]">
                      {mediaManifest.stream_type === "extractor"
                        ? "YT-DLP"
                        : mediaManifest.stream_type}
                    </span>
                    {mediaManifest.is_live ? (
                      <span className="rounded-full bg-[var(--state-error)]/15 px-2 py-0.5 text-[10px] font-semibold text-[var(--state-error)]">
                        LIVE
                      </span>
                    ) : (
                      mediaManifest.duration_seconds != null && (
                        <span className="font-telemetry">
                          {formatDuration(mediaManifest.duration_seconds)}
                        </span>
                      )
                    )}
                    <span className="font-telemetry">
                      {mediaManifest.video_variants.length} {t("addModal.mediaQualities")}
                    </span>
                  </div>
                </div>
              </div>

              {mediaManifest.drm_protected ? (
                <div className="flex items-center gap-2 rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-2 text-[11.5px] font-medium text-[var(--state-error)]">
                  <AlertTriangle className="h-4 w-4 shrink-0" />
                  <span>
                    [DRM Protected - Unsupported]
                    {mediaManifest.drm_system ? ` (${mediaManifest.drm_system})` : ""}
                  </span>
                </div>
              ) : (
                <>
                  <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
                    <div>
                      <label className="mb-1 block text-[11px] font-medium text-[var(--text-secondary)]">
                        {t("addModal.mediaContainer")}
                      </label>
                      <ZingSelect
                        value={mediaContainer}
                        onChange={(e) => handleContainerChange(e.target.value as MediaContainer)}
                        className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
                      >
                        <option value="mp4">MP4 (Video)</option>
                        <option value="mkv">MKV (Video)</option>
                        <option value="m4a">M4A (Audio Only)</option>
                        <option value="mp3">MP3 (Audio Only)</option>
                      </ZingSelect>
                    </div>

                    {!isAudioOnly && mediaManifest.video_variants.length > 0 && (
                      <div>
                        <label className="mb-1 block text-[11px] font-medium text-[var(--text-secondary)]">
                          {t("addModal.mediaQuality")}
                        </label>
                        <ZingSelect
                          value={selectedVariantId}
                          onChange={(e) => setSelectedVariantId(e.target.value)}
                          className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
                        >
                          {mediaManifest.video_variants.map((v) => (
                            <option key={v.variant_id} value={v.variant_id}>
                              {formatVariantOption(v)}
                            </option>
                          ))}
                        </ZingSelect>
                      </div>
                    )}
                  </div>

                  {mediaManifest.audio_tracks.length > 0 && (
                    <div>
                      <label className="mb-1 block text-[11px] font-medium text-[var(--text-secondary)]">
                        {t("addModal.mediaAudio")}
                      </label>
                      <ZingSelect
                        value={selectedAudioId}
                        onChange={(e) => setSelectedAudioId(e.target.value)}
                        className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
                      >
                        {mediaManifest.audio_tracks.map((a) => (
                          <option key={a.track_id} value={a.track_id}>
                            {a.label}
                            {a.language ? ` [${a.language}]` : ""}
                            {a.bandwidth_bps > 0 ? ` · ${Math.round(a.bandwidth_bps / 1000)}k` : ""}
                            {a.acodec ? ` (${a.acodec})` : ""}
                          </option>
                        ))}
                      </ZingSelect>
                    </div>
                  )}

                  {!isAudioOnly && mediaManifest.subtitle_tracks.length > 0 && (
                    <div>
                      <label className="mb-1 flex items-center gap-1 text-[11px] font-medium text-[var(--text-secondary)]">
                        <Subtitles className="h-3.5 w-3.5" />
                        <span>{t("addModal.mediaSubtitles")}</span>
                      </label>
                      <div className="flex flex-wrap gap-1.5">
                        {mediaManifest.subtitle_tracks.slice(0, 12).map((sub) => {
                          const active = selectedSubtitles.includes(sub.track_id);
                          return (
                            <button
                              key={sub.track_id}
                              type="button"
                              onClick={() => toggleSubtitle(sub.track_id)}
                              className={`rounded-md border px-2 py-0.5 text-[11px] font-medium transition-colors ${
                                active
                                  ? "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--text-primary)]"
                                  : "border-[var(--border-subtle)] bg-[var(--surface-input)] text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
                              }`}
                            >
                              {sub.label || sub.language}
                            </button>
                          );
                        })}
                      </div>
                    </div>
                  )}

                  {canTrimMedia && (
                    <div className="space-y-2.5 border-t border-[var(--border-subtle)] pt-3">
                      <div className="flex items-center justify-between gap-2">
                        <label className="flex cursor-pointer items-center gap-2 text-[11.5px] font-medium text-[var(--text-primary)]">
                          <input
                            type="checkbox"
                            checked={trimEnabled}
                            onChange={(e) => setTrimEnabled(e.target.checked)}
                            className="h-3.5 w-3.5 accent-[var(--accent)]"
                          />
                          <Scissors className="h-3.5 w-3.5 text-[var(--accent)]" strokeWidth={1.6} />
                          <span>{t("addModal.trimToggle")}</span>
                        </label>
                        {trimEnabled && (
                          <div className="flex items-center gap-2">
                            {clipValidation?.valid && clipValidation.clipDurationSecs != null && (
                              <span className="font-telemetry rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[10.5px] font-medium text-[var(--accent)]">
                                {t("addModal.trimDuration", {
                                  duration: formatSecondsToTimestamp(clipValidation.clipDurationSecs),
                                })}
                                {estimatedClipBytes != null
                                  ? ` · ~${formatBytes(estimatedClipBytes)}`
                                  : ""}
                              </span>
                            )}
                            <button
                              type="button"
                              onClick={() => {
                                setTrimStartInput("0:00");
                                setTrimEndInput(
                                  mediaManifest.duration_seconds != null &&
                                    mediaManifest.duration_seconds > 0
                                    ? formatSecondsToTimestamp(mediaManifest.duration_seconds)
                                    : ""
                                );
                              }}
                              className="inline-flex items-center gap-1 text-[10.5px] text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                            >
                              <RotateCcw className="h-3 w-3" />
                              <span>{t("addModal.trimReset")}</span>
                            </button>
                          </div>
                        )}
                      </div>

                      {trimEnabled && (
                        <div className="space-y-2.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)]/60 p-2.5">
                          {mediaManifest.duration_seconds != null &&
                            mediaManifest.duration_seconds > 0 && (() => {
                              const totalDur = Math.max(1, Math.round(mediaManifest.duration_seconds));
                              const curStart = Math.min(
                                totalDur - 1,
                                Math.max(0, Math.round(clipValidation?.startSecs ?? 0))
                              );
                              const curEnd = Math.min(
                                totalDur,
                                Math.max(
                                  curStart + 1,
                                  Math.round(clipValidation?.endSecs ?? totalDur)
                                )
                              );
                              const leftPct = (curStart / totalDur) * 100;
                              const rightPct = (curEnd / totalDur) * 100;
                              return (
                                <div dir="ltr" className="px-0.5 pt-1">
                                  <div className="relative h-5 flex items-center">
                                    <div className="h-1.5 w-full rounded-full bg-[var(--border-strong)]" />
                                    <div
                                      className="absolute h-1.5 rounded-full bg-[var(--accent)]"
                                      style={{
                                        left: `${leftPct}%`,
                                        width: `${Math.max(0, rightPct - leftPct)}%`,
                                      }}
                                    />
                                    <input
                                      type="range"
                                      aria-label={t("addModal.trimStart")}
                                      min={0}
                                      max={totalDur}
                                      step={1}
                                      value={curStart}
                                      onChange={(e) => {
                                        const next = Math.min(Number(e.target.value), curEnd - 1);
                                        setTrimStartInput(
                                          formatSecondsToTimestamp(Math.max(0, next), totalDur >= 3600)
                                        );
                                      }}
                                      className="zing-trim-range absolute inset-0 w-full"
                                    />
                                    <input
                                      type="range"
                                      aria-label={t("addModal.trimEnd")}
                                      min={0}
                                      max={totalDur}
                                      step={1}
                                      value={curEnd}
                                      onChange={(e) => {
                                        const next = Math.max(Number(e.target.value), curStart + 1);
                                        setTrimEndInput(
                                          formatSecondsToTimestamp(Math.min(totalDur, next), totalDur >= 3600)
                                        );
                                      }}
                                      className="zing-trim-range absolute inset-0 w-full"
                                    />
                                  </div>
                                </div>
                              );
                            })()}

                          <div className="grid grid-cols-2 gap-2.5">
                            <div>
                              <label className="mb-1 block text-[10.5px] font-medium text-[var(--text-secondary)]">
                                {t("addModal.trimStart")}
                              </label>
                              <input
                                type="text"
                                value={trimStartInput}
                                onChange={(e) => setTrimStartInput(e.target.value)}
                                onBlur={() => {
                                  if (clipValidation?.startSecs != null) {
                                    const showHrs =
                                      (mediaManifest.duration_seconds ?? 0) >= 3600 ||
                                      clipValidation.startSecs >= 3600;
                                    setTrimStartInput(
                                      formatSecondsToTimestamp(clipValidation.startSecs, showHrs)
                                    );
                                  }
                                }}
                                placeholder="0:00"
                                className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1 text-[12px] text-[var(--text-primary)]"
                              />
                            </div>
                            <div>
                              <label className="mb-1 block text-[10.5px] font-medium text-[var(--text-secondary)]">
                                {t("addModal.trimEnd")}
                              </label>
                              <input
                                type="text"
                                value={trimEndInput}
                                onChange={(e) => setTrimEndInput(e.target.value)}
                                onBlur={() => {
                                  if (trimEndInput.trim() && clipValidation?.endSecs != null) {
                                    const showHrs =
                                      (mediaManifest.duration_seconds ?? 0) >= 3600 ||
                                      clipValidation.endSecs >= 3600;
                                    setTrimEndInput(
                                      formatSecondsToTimestamp(clipValidation.endSecs, showHrs)
                                    );
                                  }
                                }}
                                placeholder={
                                  mediaManifest.duration_seconds != null
                                    ? formatSecondsToTimestamp(mediaManifest.duration_seconds)
                                    : "End of video"
                                }
                                className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1 text-[12px] text-[var(--text-primary)]"
                              />
                            </div>
                          </div>

                          <label className="flex cursor-pointer items-center gap-2 text-[11px] text-[var(--text-secondary)]">
                            <input
                              type="checkbox"
                              checked={exactCut}
                              onChange={(e) => setExactCut(e.target.checked)}
                              className="h-3.5 w-3.5 accent-[var(--accent)]"
                            />
                            <span>{t("addModal.trimExactCut")}</span>
                          </label>

                          {clipValidation && !clipValidation.valid && clipValidation.error && (
                            <div className="text-[11px] text-[var(--state-error)]">
                              {clipValidation.error}
                            </div>
                          )}
                        </div>
                      )}
                    </div>
                  )}
                </>
              )}
            </div>
          )}

          {/* Playlist Checklist Card */}
          {playlist && (
            <div className="space-y-2.5 rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3.5">
              <div className="flex items-center justify-between gap-2">
                <div className="flex min-w-0 items-center gap-1.5">
                  <ListVideo className="h-4 w-4 shrink-0 text-[var(--accent)]" />
                  <span className="truncate font-semibold text-[var(--text-primary)]">
                    {playlist.title}
                  </span>
                </div>
                <div className="flex shrink-0 items-center gap-2 text-[11px]">
                  <span className="font-telemetry text-[var(--text-muted)]">
                    {selectedPlaylistIndices.size}/{playlist.entries.length}
                  </span>
                  <button
                    type="button"
                    onClick={() =>
                      setSelectedPlaylistIndices(new Set(playlist.entries.map((e) => e.index)))
                    }
                    className="text-[var(--accent)] hover:underline"
                  >
                    {t("zip.selectAll")}
                  </button>
                  <button
                    type="button"
                    onClick={() => setSelectedPlaylistIndices(new Set())}
                    className="text-[var(--text-muted)] hover:underline"
                  >
                    {t("zip.selectNone")}
                  </button>
                </div>
              </div>

              <div className="flex items-center gap-2">
                <label className="text-[11px] font-medium text-[var(--text-secondary)]">
                  {t("addModal.mediaContainer")}:
                </label>
                <ZingSelect
                  value={mediaContainer}
                  onChange={(e) => handleContainerChange(e.target.value as MediaContainer)}
                  className="rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1 text-[11.5px] text-[var(--text-primary)]"
                >
                  <option value="mp4">MP4 (Best Video)</option>
                  <option value="mkv">MKV (Best Video)</option>
                  <option value="m4a">M4A (Audio Only)</option>
                  <option value="mp3">MP3 (Audio Only)</option>
                </ZingSelect>
              </div>

              <div className="max-h-[190px] space-y-1 overflow-y-auto rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] p-1.5">
                {playlist.entries.map((entry) => {
                  const checked = selectedPlaylistIndices.has(entry.index);
                  return (
                    <label
                      key={`${entry.index}-${entry.id}`}
                      className="flex cursor-pointer items-center justify-between gap-2 rounded-md px-2 py-1 hover:bg-[var(--surface-row-hover)]"
                    >
                      <div className="flex min-w-0 items-center gap-2">
                        <input
                          type="checkbox"
                          checked={checked}
                          onChange={(e) => {
                            setSelectedPlaylistIndices((prev) => {
                              const next = new Set(prev);
                              if (e.target.checked) next.add(entry.index);
                              else next.delete(entry.index);
                              return next;
                            });
                          }}
                          className="h-3.5 w-3.5 accent-[var(--accent)]"
                        />
                        <span className="font-telemetry text-[10.5px] text-[var(--text-muted)]">
                          {entry.index}.
                        </span>
                        <span className="truncate text-[11.5px] text-[var(--text-primary)]">
                          {entry.title}
                        </span>
                      </div>
                      <span className="font-telemetry shrink-0 text-[10.5px] text-[var(--text-muted)]">
                        {formatDuration(entry.duration_seconds)}
                      </span>
                    </label>
                  );
                })}
              </div>
            </div>
          )}

          {/* Save Dir + Filename */}
          {!playlist && (
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div>
                <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                  {t("addModal.filename")}
                </label>
                <input
                  type="text"
                  value={filename}
                  onChange={(e) => {
                    setFilename(e.target.value);
                    setFilenameManuallyEdited(true);
                  }}
                  placeholder="Auto-detected"
                  className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[12px] text-[var(--text-primary)]"
                />
              </div>
              <div>
                <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                  {t("addModal.category")}
                </label>
                <ZingSelect
                  value={category}
                  onChange={(e) => setCategory(e.target.value as CategoryKind)}
                  className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[12px] text-[var(--text-primary)]"
                >
                  {CATEGORY_OPTIONS.map((c) => (
                    <option key={c} value={c}>
                      {t(`category.${c}` as const)}
                    </option>
                  ))}
                </ZingSelect>
              </div>
            </div>
          )}

          <div>
            <label className="mb-1 block font-medium text-[var(--text-secondary)]">
              {t("addModal.saveDir")}
            </label>
            <div className="flex items-center gap-2">
              <input
                type="text"
                value={saveDir}
                onChange={(e) => setSaveDir(e.target.value)}
                className="font-telemetry flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[12px] text-[var(--text-primary)]"
              />
              <button
                type="button"
                onClick={browseFolder}
                className="flex h-[32px] items-center gap-1.5 rounded-lg border border-[var(--border-strong)] px-3 text-[12px] text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
              >
                <FolderOpen className="h-3.5 w-3.5" strokeWidth={1.5} />
                <span>{t("addModal.browse")}</span>
              </button>
            </div>
          </div>

          {/* Queue, Connections, Conflict Policy */}
          <div className="grid grid-cols-3 gap-3">
            <div>
              <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                {t("addModal.queue")}
              </label>
              <ZingSelect
                value={queueId}
                onChange={(e) => setQueueId(e.target.value)}
                className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
              >
                {queues.map((q) => (
                  <option key={q.id} value={q.id}>
                    {q.name}
                  </option>
                ))}
              </ZingSelect>
            </div>

            <div>
              <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                {t("addModal.connections")} ({connections})
              </label>
              <input
                type="range"
                min={1}
                max={32}
                value={connections}
                onChange={(e) => setConnections(Number(e.target.value))}
                className="mt-2 w-full accent-[var(--accent)]"
              />
            </div>

            <div>
              <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                {t("addModal.conflict")}
              </label>
              <ZingSelect
                value={conflictPolicy}
                onChange={(e) => setConflictPolicy(e.target.value as ConflictPolicy)}
                className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
              >
                <option value="auto_rename">{t("addModal.conflictAutoRename")}</option>
                <option value="overwrite">{t("addModal.conflictOverwrite")}</option>
                <option value="resume_existing">{t("addModal.conflictResume")}</option>
              </ZingSelect>
            </div>
          </div>

          {/* Optional Checksum (for direct file downloads) */}
          {!mediaManifest && !playlist && (
            <div>
              <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                {t("addModal.checksum")}
              </label>
              <div className="flex items-center gap-2">
                <ZingSelect
                  value={checksumAlgo}
                  onChange={(e) => setChecksumAlgo(e.target.value as "sha256" | "md5")}
                  className="rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2 py-1.5 text-[12px] text-[var(--text-primary)]"
                >
                  <option value="sha256">SHA-256</option>
                  <option value="md5">MD5</option>
                </ZingSelect>
                <input
                  type="text"
                  value={checksumHex}
                  onChange={(e) => setChecksumHex(e.target.value)}
                  placeholder="Optional hex digest..."
                  className="font-telemetry flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[11.5px] text-[var(--text-primary)]"
                />
              </div>
            </div>
          )}

          {error && (
            <div className="rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-2 text-[11.5px] text-[var(--state-error)]">
              {error}
            </div>
          )}
        </div>

        {/* Footer */}
        <div className="flex items-center justify-between border-t border-[var(--border-subtle)] px-5 py-3">
          <div>
            {looksLikeZip && url.trim() && !mediaManifest && !playlist && (
              <button
                type="button"
                onClick={() => {
                  onClose();
                  onOpenZipPreview(url.trim());
                }}
                className="flex items-center gap-1.5 rounded-lg border border-[var(--border-strong)] px-3 py-1.5 text-[12px] font-medium text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
              >
                <Archive className="h-3.5 w-3.5 text-[var(--accent)]" strokeWidth={1.5} />
                <span>{t("addModal.zipPreview")}</span>
              </button>
            )}
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={onClose}
              className="rounded-lg px-3 py-1.5 text-[12px] font-medium text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
            >
              {t("addModal.cancel")}
            </button>
            <button
              type="button"
              disabled={submitDisabled}
              onClick={() => handleSubmit("queue")}
              className="flex items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-card)] px-3.5 py-1.5 text-[12px] font-medium text-[var(--text-primary)] hover:bg-[var(--accent-soft)] disabled:opacity-45"
            >
              <Clock className="h-3.5 w-3.5" strokeWidth={1.5} />
              <span>{t("addModal.downloadLater")}</span>
            </button>
            <button
              type="button"
              disabled={submitDisabled}
              onClick={() => handleSubmit("now")}
              className="flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-4 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90 disabled:opacity-45"
            >
              <Play className="h-3.5 w-3.5" strokeWidth={1.8} />
              <span>
                {playlist
                  ? t("batch.addAll", { count: String(selectedPlaylistIndices.size) })
                  : t("addModal.startDownload")}
              </span>
            </button>
          </div>
        </div>
      </motion.div>
    </div>
  );
};
