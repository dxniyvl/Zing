import React, { useMemo, useState } from "react";
import { motion } from "motion/react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  ArrowLeft,
  ArrowRight,
  Check,
  Clock,
  FileText,
  Film,
  Filter,
  FolderOpen,
  Globe,
  Image as ImageIcon,
  Play,
  Save,
  ShieldCheck,
  Sliders,
  X,
} from "lucide-react";
import type {
  DomainScope,
  GrabberProject,
  GrabberTemplate,
  SyncFrequency,
} from "@zing/protocol";
import { isTauriRuntime } from "../lib/ipc";
import { useI18n, type TranslationKey } from "../i18n";
import { useZingMotion } from "../lib/motion";

interface GrabberWizardModalProps {
  initialProject?: GrabberProject | null;
  defaultSaveDir: string;
  reducedMotion: string;
  onClose: () => void;
  onSaveProject: (project: GrabberProject, runImmediately: boolean) => Promise<void>;
}

const TEMPLATE_PRESETS: Record<
  GrabberTemplate,
  {
    titleKey: TranslationKey;
    descKey: TranslationKey;
    Icon: React.ComponentType<{ className?: string; strokeWidth?: number }>;
    includeExt: string[];
    includeMime: string[];
    rewriteOffline: boolean;
    defaultDepth: number;
  }
> = {
  all_images: {
    titleKey: "grabber.tplImages",
    descKey: "grabber.tplImagesDesc",
    Icon: ImageIcon,
    includeExt: ["jpg", "jpeg", "png", "gif", "webp", "svg", "avif"],
    includeMime: ["image/*"],
    rewriteOffline: false,
    defaultDepth: 2,
  },
  all_media: {
    titleKey: "grabber.tplMedia",
    descKey: "grabber.tplMediaDesc",
    Icon: Film,
    includeExt: ["mp4", "mkv", "webm", "mov", "mp3", "flac", "wav", "ogg", "m4a"],
    includeMime: ["video/*", "audio/*"],
    rewriteOffline: false,
    defaultDepth: 2,
  },
  all_documents: {
    titleKey: "grabber.tplDocuments",
    descKey: "grabber.tplDocumentsDesc",
    Icon: FileText,
    includeExt: ["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "csv", "epub"],
    includeMime: ["application/pdf", "text/plain", "application/vnd.*"],
    rewriteOffline: false,
    defaultDepth: 2,
  },
  offline_mirror: {
    titleKey: "grabber.tplOffline",
    descKey: "grabber.tplOfflineDesc",
    Icon: Globe,
    includeExt: [],
    includeMime: [],
    rewriteOffline: true,
    defaultDepth: 2,
  },
  custom: {
    titleKey: "grabber.tplCustom",
    descKey: "grabber.tplCustomDesc",
    Icon: Sliders,
    includeExt: [],
    includeMime: [],
    rewriteOffline: false,
    defaultDepth: 2,
  },
};

function parseCsvList(raw: string): string[] {
  return raw
    .split(/[\s,;]+/)
    .map((s) => s.trim())
    .filter(Boolean);
}

export const GrabberWizardModal: React.FC<GrabberWizardModalProps> = ({
  initialProject,
  defaultSaveDir,
  reducedMotion,
  onClose,
  onSaveProject,
}) => {
  const { t } = useI18n();
  const { silk, snappy, exit, reduced } = useZingMotion(reducedMotion);

  const [step, setStep] = useState<0 | 1 | 2 | 3>(0);
  const [template, setTemplate] = useState<GrabberTemplate>(
    initialProject?.template ?? "all_images"
  );
  const [name, setName] = useState(initialProject?.name ?? "");
  const [startUrl, setStartUrl] = useState(initialProject?.start_url ?? "https://");
  const [saveDir, setSaveDir] = useState(
    initialProject?.save_dir ?? (defaultSaveDir ? `${defaultSaveDir}\\Grabber` : "")
  );

  // Step 2: Scope & politeness
  const [maxDepth, setMaxDepth] = useState(initialProject?.max_depth ?? 2);
  const [domainScope, setDomainScope] = useState<DomainScope>(
    initialProject?.domain_scope ?? "same_domain"
  );
  const [externalMaxDepth, setExternalMaxDepth] = useState(
    initialProject?.external_max_depth ?? 1
  );
  const [respectRobots, setRespectRobots] = useState(initialProject?.respect_robots_txt ?? true);
  const [concurrency, setConcurrency] = useState(initialProject?.concurrency ?? 4);
  const [requestDelayMs, setRequestDelayMs] = useState(initialProject?.request_delay_ms ?? 150);
  const [maxFiles, setMaxFiles] = useState(initialProject?.max_files ?? 500);
  const [rewriteOffline, setRewriteOffline] = useState(
    initialProject?.rewrite_links_offline ?? false
  );

  // Step 3: Filters
  const initPreset = TEMPLATE_PRESETS[initialProject?.template ?? "all_images"];
  const [includeExtText, setIncludeExtText] = useState(
    (initialProject ? initialProject.include_extensions : initPreset.includeExt).join(", ")
  );
  const [excludeExtText, setExcludeExtText] = useState(
    (initialProject?.exclude_extensions ?? []).join(", ")
  );
  const [includeMimeText, setIncludeMimeText] = useState(
    (initialProject ? initialProject.include_mime_patterns : initPreset.includeMime).join(", ")
  );
  const [excludeMimeText, setExcludeMimeText] = useState(
    (initialProject?.exclude_mime_patterns ?? []).join(", ")
  );
  const [minKb, setMinKb] = useState(
    initialProject?.min_file_bytes != null
      ? String(Math.round(initialProject.min_file_bytes / 1024))
      : ""
  );
  const [maxMb, setMaxMb] = useState(
    initialProject?.max_file_bytes != null
      ? String(Math.round(initialProject.max_file_bytes / (1024 * 1024)))
      : ""
  );

  // Step 4: Periodic Sync
  const [syncEnabled, setSyncEnabled] = useState(initialProject?.sync?.enabled ?? false);
  const [syncFrequency, setSyncFrequency] = useState<SyncFrequency>(
    initialProject?.sync?.frequency ?? "daily"
  );

  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const selectTemplate = (tpl: GrabberTemplate) => {
    setTemplate(tpl);
    const p = TEMPLATE_PRESETS[tpl];
    if (tpl !== "custom") {
      setIncludeExtText(p.includeExt.join(", "));
      setIncludeMimeText(p.includeMime.join(", "));
      setRewriteOffline(p.rewriteOffline);
      setMaxDepth(p.defaultDepth);
    }
  };

  const handleBrowse = async () => {
    if (!isTauriRuntime()) return;
    try {
      const picked = await openDialog({ directory: true, multiple: false });
      if (typeof picked === "string") setSaveDir(picked);
    } catch (err) {
      setError(String(err));
    }
  };

  const steps: Array<{ label: string; Icon: React.ComponentType<{ className?: string }> }> =
    useMemo(
      () => [
        { label: t("grabber.stepTarget"), Icon: Globe },
        { label: t("grabber.stepScope"), Icon: ShieldCheck },
        { label: t("grabber.stepFilters"), Icon: Filter },
        { label: t("grabber.stepSync"), Icon: Clock },
      ],
      [t]
    );

  const validateStep0 = (): boolean => {
    const trimmed = startUrl.trim();
    if (!/^https?:\/\/[^/\s]+/i.test(trimmed)) {
      setError("Please enter a valid http:// or https:// website URL.");
      return false;
    }
    setError(null);
    return true;
  };

  const buildProject = (): GrabberProject => {
    const parsedMin = Number(minKb);
    const parsedMax = Number(maxMb);
    const derivedName =
      name.trim() ||
      (() => {
        try {
          return `Grab ${new URL(startUrl.trim()).hostname}`;
        } catch {
          return "Site Grabber Project";
        }
      })();

    return {
      id: initialProject?.id ?? "",
      name: derivedName,
      start_url: startUrl.trim(),
      save_dir: saveDir.trim(),
      template,
      max_depth: Math.max(0, Math.min(10, Math.round(maxDepth))),
      domain_scope: domainScope,
      external_max_depth: Math.max(0, Math.min(5, Math.round(externalMaxDepth))),
      include_extensions: parseCsvList(includeExtText),
      exclude_extensions: parseCsvList(excludeExtText),
      include_mime_patterns: parseCsvList(includeMimeText),
      exclude_mime_patterns: parseCsvList(excludeMimeText),
      min_file_bytes:
        minKb.trim() && Number.isFinite(parsedMin) && parsedMin > 0
          ? Math.round(parsedMin * 1024)
          : null,
      max_file_bytes:
        maxMb.trim() && Number.isFinite(parsedMax) && parsedMax > 0
          ? Math.round(parsedMax * 1024 * 1024)
          : null,
      respect_robots_txt: respectRobots,
      concurrency: Math.max(1, Math.min(16, Math.round(concurrency))),
      request_delay_ms: Math.max(0, Math.round(requestDelayMs)),
      max_files: Math.max(1, Math.min(10000, Math.round(maxFiles))),
      rewrite_links_offline: rewriteOffline || template === "offline_mirror",
      sync: {
        enabled: syncEnabled,
        frequency: syncEnabled ? (syncFrequency === "manual" ? "daily" : syncFrequency) : "manual",
        last_sync_ms: initialProject?.sync?.last_sync_ms ?? null,
        next_sync_ms: null,
      },
      state: initialProject?.state ?? "idle",
      pages_crawled: initialProject?.pages_crawled ?? 0,
      assets_matched: initialProject?.assets_matched ?? 0,
      assets_downloaded: initialProject?.assets_downloaded ?? 0,
      assets_skipped_unchanged: initialProject?.assets_skipped_unchanged ?? 0,
      last_error: null,
      created_at_ms: initialProject?.created_at_ms ?? Date.now(),
      last_run_at_ms: initialProject?.last_run_at_ms ?? null,
    };
  };

  const handleSubmit = async (runImmediately: boolean) => {
    if (!validateStep0()) {
      setStep(0);
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await onSaveProject(buildProject(), runImmediately);
      onClose();
    } catch (err) {
      setError(
        typeof err === "object" && err && "message" in err
          ? String((err as { message: string }).message)
          : String(err)
      );
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="zing-modal-overlay fixed inset-0 z-50 flex items-center justify-center p-4">
      <motion.div
        role="dialog"
        aria-modal="true"
        aria-label={t("grabber.wizardTitle")}
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 8 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: 6, transition: exit }}
        transition={silk}
        className="zing-modal flex max-h-[86vh] w-full max-w-[700px] flex-col overflow-hidden rounded-2xl"
      >
        {/* Header */}
        <div className="flex items-center justify-between border-b border-[var(--border-subtle)] px-5 py-3.5">
          <div className="flex items-center gap-2">
            <Globe className="h-4 w-4 text-[var(--accent)]" strokeWidth={1.6} />
            <h2 className="text-[15px] font-semibold text-[var(--text-primary)]">
              {t("grabber.wizardTitle")}
            </h2>
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label={t("common.close")}
            className="rounded-md p-1 text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {/* Stepper Bar */}
        <div className="grid grid-cols-4 gap-1.5 border-b border-[var(--border-subtle)] bg-[var(--surface-sidebar)] px-5 py-2.5">
          {steps.map(({ label, Icon }, idx) => {
            const active = step === idx;
            const completed = step > idx;
            return (
              <button
                key={label}
                type="button"
                onClick={() => {
                  if (idx > 0 && !validateStep0()) return;
                  setStep(idx as 0 | 1 | 2 | 3);
                }}
                className={`relative flex items-center justify-center gap-1.5 rounded-lg px-2 py-1.5 text-[11.5px] font-medium transition-colors ${
                  active
                    ? "text-[var(--text-primary)]"
                    : completed
                    ? "text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)]"
                    : "text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)]"
                }`}
              >
                {active && (
                  <motion.span
                    layoutId={reduced ? undefined : "grabber-wizard-step-pill"}
                    transition={snappy}
                    className="pointer-events-none absolute inset-0 rounded-lg border border-[var(--border-strong)] bg-[var(--accent-soft)]"
                  />
                )}
                <span className="relative z-10 flex items-center gap-1.5 truncate">
                  {completed ? (
                    <Check className="h-3.5 w-3.5 shrink-0 text-[var(--state-completed)]" />
                  ) : (
                    <Icon
                      className={`h-3.5 w-3.5 shrink-0 ${
                        active ? "text-[var(--accent)]" : "text-[var(--text-muted)]"
                      }`}
                    />
                  )}
                  <span className="truncate">{label}</span>
                </span>
              </button>
            );
          })}
        </div>

        {/* Body */}
        <div className="flex-1 space-y-4 overflow-y-auto px-5 py-4 text-[12px]">
          {step === 0 && (
            <>
              <div className="grid grid-cols-2 gap-3">
                <div className="col-span-2">
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("grabber.startUrl")}
                  </label>
                  <input
                    type="url"
                    value={startUrl}
                    onChange={(e) => setStartUrl(e.target.value)}
                    placeholder="https://example.com/gallery/"
                    className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-2 text-[12px] text-[var(--text-primary)]"
                  />
                </div>
                <div>
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("grabber.projectName")}
                  </label>
                  <input
                    type="text"
                    value={name}
                    onChange={(e) => setName(e.target.value)}
                    placeholder="Docs Offline Mirror"
                    className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-2 text-[12px] text-[var(--text-primary)]"
                  />
                </div>
                <div>
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("addModal.saveDir")}
                  </label>
                  <div className="flex items-center gap-1.5">
                    <input
                      type="text"
                      value={saveDir}
                      onChange={(e) => setSaveDir(e.target.value)}
                      placeholder="C:\Users\...\Downloads\Grabber"
                      className="font-telemetry flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-2 text-[11.5px] text-[var(--text-primary)]"
                    />
                    <button
                      type="button"
                      onClick={handleBrowse}
                      className="flex h-[34px] items-center gap-1 rounded-lg border border-[var(--border-strong)] px-2.5 text-[11.5px] text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
                    >
                      <FolderOpen className="h-3.5 w-3.5" />
                    </button>
                  </div>
                </div>
              </div>

              <div>
                <div className="mb-2 font-medium text-[var(--text-secondary)]">
                  {t("grabber.templateLabel")}
                </div>
                <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                  {(Object.keys(TEMPLATE_PRESETS) as GrabberTemplate[]).map((tpl) => {
                    const preset = TEMPLATE_PRESETS[tpl];
                    const Icon = preset.Icon;
                    const selected = template === tpl;
                    return (
                      <button
                        key={tpl}
                        type="button"
                        onClick={() => selectTemplate(tpl)}
                        className={`flex items-start gap-2.5 rounded-xl border p-3 text-left transition-colors ${
                          selected
                            ? "border-[var(--accent)] bg-[var(--accent-soft)]"
                            : "border-[var(--border-subtle)] bg-[var(--surface-card)] hover:border-[var(--border-strong)]"
                        }`}
                      >
                        <div className="mt-0.5 flex h-7 w-7 shrink-0 items-center justify-center rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-main)]">
                          <Icon
                            className={`h-4 w-4 ${
                              selected ? "text-[var(--accent)]" : "text-[var(--text-secondary)]"
                            }`}
                            strokeWidth={1.6}
                          />
                        </div>
                        <div className="min-w-0">
                          <div className="font-semibold text-[var(--text-primary)]">
                            {t(preset.titleKey)}
                          </div>
                          <div className="mt-0.5 text-[11px] leading-snug text-[var(--text-muted)]">
                            {t(preset.descKey)}
                          </div>
                        </div>
                      </button>
                    );
                  })}
                </div>
              </div>
            </>
          )}

          {step === 1 && (
            <div className="space-y-4">
              <div>
                <div className="mb-1.5 font-medium text-[var(--text-secondary)]">
                  {t("grabber.domainScope")}
                </div>
                <div className="grid grid-cols-3 gap-2">
                  {(
                    [
                      ["same_domain", t("grabber.scopeSameDomain")],
                      ["allow_subdomains", t("grabber.scopeSubdomains")],
                      ["external_limited", t("grabber.scopeExternal")],
                    ] as Array<[DomainScope, string]>
                  ).map(([val, lbl]) => (
                    <button
                      key={val}
                      type="button"
                      onClick={() => setDomainScope(val)}
                      className={`rounded-xl border px-3 py-2.5 text-left text-[11.5px] font-medium transition-colors ${
                        domainScope === val
                          ? "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--text-primary)]"
                          : "border-[var(--border-subtle)] bg-[var(--surface-card)] text-[var(--text-secondary)] hover:border-[var(--border-strong)]"
                      }`}
                    >
                      {lbl}
                    </button>
                  ))}
                </div>
              </div>

              <div className="grid grid-cols-2 gap-3">
                <div>
                  <label className="mb-1 flex items-center justify-between font-medium text-[var(--text-secondary)]">
                    <span>{t("grabber.maxDepth")}</span>
                    <span className="font-telemetry text-[var(--text-primary)]">{maxDepth}</span>
                  </label>
                  <input
                    type="range"
                    min={0}
                    max={10}
                    value={maxDepth}
                    onChange={(e) => setMaxDepth(Number(e.target.value))}
                    className="w-full accent-[var(--accent)]"
                  />
                </div>
                <div>
                  <label className="mb-1 flex items-center justify-between font-medium text-[var(--text-secondary)]">
                    <span>{t("grabber.externalDepth")}</span>
                    <span className="font-telemetry text-[var(--text-primary)]">
                      {domainScope === "external_limited" ? externalMaxDepth : 0}
                    </span>
                  </label>
                  <input
                    type="range"
                    min={1}
                    max={5}
                    disabled={domainScope !== "external_limited"}
                    value={externalMaxDepth}
                    onChange={(e) => setExternalMaxDepth(Number(e.target.value))}
                    className="w-full accent-[var(--accent)] disabled:opacity-40"
                  />
                </div>
                <div>
                  <label className="mb-1 flex items-center justify-between font-medium text-[var(--text-secondary)]">
                    <span>{t("grabber.concurrency")}</span>
                    <span className="font-telemetry text-[var(--text-primary)]">{concurrency}</span>
                  </label>
                  <input
                    type="range"
                    min={1}
                    max={16}
                    value={concurrency}
                    onChange={(e) => setConcurrency(Number(e.target.value))}
                    className="w-full accent-[var(--accent)]"
                  />
                </div>
                <div>
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("grabber.requestDelay")}
                  </label>
                  <input
                    type="number"
                    min={0}
                    max={10000}
                    step={50}
                    value={requestDelayMs}
                    onChange={(e) => setRequestDelayMs(Number(e.target.value))}
                    className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[12px] text-[var(--text-primary)]"
                  />
                </div>
                <div>
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("grabber.maxFiles")}
                  </label>
                  <input
                    type="number"
                    min={1}
                    max={10000}
                    value={maxFiles}
                    onChange={(e) => setMaxFiles(Number(e.target.value))}
                    className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[12px] text-[var(--text-primary)]"
                  />
                </div>
              </div>

              <div className="space-y-2 rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3">
                <label className="flex cursor-pointer items-center justify-between gap-3">
                  <span className="text-[var(--text-primary)]">{t("grabber.respectRobots")}</span>
                  <input
                    type="checkbox"
                    checked={respectRobots}
                    onChange={(e) => setRespectRobots(e.target.checked)}
                    className="h-4 w-4 accent-[var(--accent)]"
                  />
                </label>
                <label className="flex cursor-pointer items-center justify-between gap-3">
                  <span className="text-[var(--text-primary)]">{t("grabber.rewriteOffline")}</span>
                  <input
                    type="checkbox"
                    checked={rewriteOffline || template === "offline_mirror"}
                    onChange={(e) => setRewriteOffline(e.target.checked)}
                    className="h-4 w-4 accent-[var(--accent)]"
                  />
                </label>
              </div>
            </div>
          )}

          {step === 2 && (
            <div className="space-y-3">
              <div className="grid grid-cols-2 gap-3">
                <div>
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("grabber.includeExt")}
                  </label>
                  <input
                    type="text"
                    value={includeExtText}
                    onChange={(e) => setIncludeExtText(e.target.value)}
                    placeholder="jpg, png, pdf (blank = all)"
                    className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-2 text-[11.5px] text-[var(--text-primary)]"
                  />
                </div>
                <div>
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("grabber.excludeExt")}
                  </label>
                  <input
                    type="text"
                    value={excludeExtText}
                    onChange={(e) => setExcludeExtText(e.target.value)}
                    placeholder="exe, bat, tmp"
                    className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-2 text-[11.5px] text-[var(--text-primary)]"
                  />
                </div>
                <div>
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("grabber.includeMime")}
                  </label>
                  <input
                    type="text"
                    value={includeMimeText}
                    onChange={(e) => setIncludeMimeText(e.target.value)}
                    placeholder="image/*, application/pdf"
                    className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-2 text-[11.5px] text-[var(--text-primary)]"
                  />
                </div>
                <div>
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("grabber.excludeMime")}
                  </label>
                  <input
                    type="text"
                    value={excludeMimeText}
                    onChange={(e) => setExcludeMimeText(e.target.value)}
                    placeholder="text/javascript, font/*"
                    className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-2 text-[11.5px] text-[var(--text-primary)]"
                  />
                </div>
                <div>
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("grabber.minSizeKb")}
                  </label>
                  <input
                    type="number"
                    min={0}
                    value={minKb}
                    onChange={(e) => setMinKb(e.target.value)}
                    placeholder="No minimum"
                    className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-2 text-[11.5px] text-[var(--text-primary)]"
                  />
                </div>
                <div>
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("grabber.maxSizeMb")}
                  </label>
                  <input
                    type="number"
                    min={0}
                    value={maxMb}
                    onChange={(e) => setMaxMb(e.target.value)}
                    placeholder="No maximum"
                    className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-2 text-[11.5px] text-[var(--text-primary)]"
                  />
                </div>
              </div>
            </div>
          )}

          {step === 3 && (
            <div className="space-y-4">
              <div className="rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-4">
                <label className="flex cursor-pointer items-center justify-between gap-3">
                  <div>
                    <div className="font-semibold text-[var(--text-primary)]">
                      {t("grabber.enablePeriodicSync")}
                    </div>
                    <div className="mt-0.5 text-[11px] text-[var(--text-muted)]">
                      {t("grabber.periodicSyncDesc")}
                    </div>
                  </div>
                  <input
                    type="checkbox"
                    checked={syncEnabled}
                    onChange={(e) => {
                      const checked = e.target.checked;
                      setSyncEnabled(checked);
                      if (checked && syncFrequency === "manual") {
                        setSyncFrequency("daily");
                      }
                    }}
                    className="h-4 w-4 accent-[var(--accent)]"
                  />
                </label>

                {syncEnabled && (
                  <div className="mt-3 grid grid-cols-3 gap-2">
                    {(
                      [
                        ["hourly", t("sync.hourly")],
                        ["daily", t("sync.daily")],
                        ["weekly", t("sync.weekly")],
                      ] as Array<[SyncFrequency, string]>
                    ).map(([freq, lbl]) => (
                      <button
                        key={freq}
                        type="button"
                        onClick={() => setSyncFrequency(freq)}
                        className={`rounded-lg border px-3 py-2 text-center text-[11.5px] font-medium transition-colors ${
                          syncFrequency === freq
                            ? "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--text-primary)]"
                            : "border-[var(--border-subtle)] bg-[var(--surface-main)] text-[var(--text-secondary)]"
                        }`}
                      >
                        {lbl}
                      </button>
                    ))}
                  </div>
                )}
              </div>

              {/* Summary Preview */}
              <div className="rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3.5">
                <div className="mb-2 text-[11px] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                  {t("grabber.summary")}
                </div>
                <dl className="grid grid-cols-2 gap-x-4 gap-y-1.5 text-[11.5px]">
                  <dt className="text-[var(--text-muted)]">{t("grabber.startUrl")}</dt>
                  <dd className="font-telemetry truncate text-[var(--text-primary)]">{startUrl}</dd>
                  <dt className="text-[var(--text-muted)]">{t("grabber.templateLabel")}</dt>
                  <dd className="text-[var(--text-primary)]">
                    {t(TEMPLATE_PRESETS[template].titleKey)}
                  </dd>
                  <dt className="text-[var(--text-muted)]">{t("grabber.maxDepth")}</dt>
                  <dd className="font-telemetry text-[var(--text-primary)]">
                    {maxDepth} ({domainScope})
                  </dd>
                  <dt className="text-[var(--text-muted)]">{t("grabber.concurrency")}</dt>
                  <dd className="font-telemetry text-[var(--text-primary)]">
                    {concurrency} threads · {requestDelayMs} ms delay
                  </dd>
                  <dt className="text-[var(--text-muted)]">{t("grabber.respectRobots")}</dt>
                  <dd className="text-[var(--text-primary)]">{respectRobots ? "Yes" : "No"}</dd>
                  <dt className="text-[var(--text-muted)]">{t("grabber.rewriteOffline")}</dt>
                  <dd className="text-[var(--text-primary)]">
                    {rewriteOffline || template === "offline_mirror" ? "Enabled" : "Off"}
                  </dd>
                </dl>
              </div>
            </div>
          )}

          {error && (
            <div className="rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-2 text-[var(--state-error)]">
              {error}
            </div>
          )}
        </div>

        {/* Footer */}
        <div className="flex items-center justify-between border-t border-[var(--border-subtle)] px-5 py-3">
          <div>
            {step > 0 && (
              <button
                type="button"
                onClick={() => setStep((s) => Math.max(0, s - 1) as 0 | 1 | 2 | 3)}
                className="flex items-center gap-1 rounded-lg border border-[var(--border-strong)] px-3 py-1.5 text-[12px] text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
              >
                <ArrowLeft className="h-3.5 w-3.5" />
                <span>{t("grabber.back")}</span>
              </button>
            )}
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={onClose}
              className="rounded-lg border border-[var(--border-strong)] px-3 py-1.5 text-[12px] text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)]"
            >
              {t("common.cancel")}
            </button>
            {step < 3 ? (
              <button
                type="button"
                onClick={() => {
                  if (step === 0 && !validateStep0()) return;
                  setStep((s) => Math.min(3, s + 1) as 0 | 1 | 2 | 3);
                }}
                className="flex items-center gap-1 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90"
              >
                <span>{t("grabber.next")}</span>
                <ArrowRight className="h-3.5 w-3.5" />
              </button>
            ) : (
              <>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => handleSubmit(false)}
                  className="flex items-center gap-1.5 rounded-lg border border-[var(--border-strong)] px-3 py-1.5 text-[12px] font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)] disabled:opacity-50"
                >
                  <Save className="h-3.5 w-3.5" />
                  <span>{t("grabber.saveOnly")}</span>
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => handleSubmit(true)}
                  className="flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90 disabled:opacity-50"
                >
                  <Play className="h-3.5 w-3.5" />
                  <span>{t("grabber.saveAndRun")}</span>
                </button>
              </>
            )}
          </div>
        </div>
      </motion.div>
    </div>
  );
};
