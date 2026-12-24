import { useEffect, useState } from "react";

import type { JobView } from "../api";
import { useDisplayUnits } from "../useDisplayUnits";
import { formatByteSize, formatEta, formatTransferSpeed } from "../units";

function titleFor(job: JobView): string {
  if (job.kind === "launcherUpdate") return "OpenWF-Launcher update";
  if (job.kind === "runtime") return "OpenWF setup";
  if (job.kind === "service") return job.version === "hub" ? "Optional Hub server" : "Optional Chat server";
  if (job.kind === "strippedAssets") return "Stripped assets";
  if (job.kind === "userImport") return `Importing ${job.version}`;
  if (job.kind === "install") return `Installing ${job.version}`;
  if (job.kind === "prepare") {
    switch (job.phase) {
      case "verifying_base":
        return `Verifying ${job.version}`;
      case "unpacking_base":
        return `Unpacking ${job.version}`;
      case "inspecting_archive":
        return `Preparing ${job.version}`;
    }
  }
  return `Downloading ${job.version}`;
}

const PROCESSING_PHASES: Record<string, ReadonlySet<string>> = {
  prepare: new Set([
    "starting",
    "verifying_base",
    "unpacking_base",
    "inspecting_archive",
    "inspecting_steam_base",
    "writing_plan",
  ]),
  install: new Set([
    "starting",
    "validating",
    "inspecting",
    "extracting",
    "applying_fixes",
    "sideloadifying",
    "installing_bootstrapper",
    "verifying",
    "recording_integrity",
    "hashing_output",
    "committing",
    "cleaning",
  ]),
};

function isProcessingPhase(job: JobView): boolean {
  return job.status === "running" && (PROCESSING_PHASES[job.kind]?.has(job.phase) ?? false);
}

function hasUnpackByteProgress(job: JobView): boolean {
  return (
    job.kind === "prepare" &&
    job.phase === "unpacking_base" &&
    job.status === "running" &&
    job.bytesDone !== null &&
    job.bytesTotal !== null &&
    job.bytesTotal > 0
  );
}

function elapsedFor(startedAt: string, now: number): string | null {
  const started = Date.parse(startedAt);
  if (!Number.isFinite(started)) return null;
  const seconds = Math.max(0, Math.floor((now - started) / 1000));
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  const remainder = seconds % 60;
  return hours > 0
    ? `${hours}:${String(minutes).padStart(2, "0")}:${String(remainder).padStart(2, "0")}`
    : `${minutes}:${String(remainder).padStart(2, "0")}`;
}

function useClock(active: boolean): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!active) return;
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 500);
    return () => window.clearInterval(timer);
  }, [active]);
  return now;
}

function activityFor(job: JobView): string {
  if (job.status === "running") {
    if (job.phase === "pausing") return "Pausing…";
    if (job.phase === "cancelling") return "Stopping…";
    if (job.kind === "prepare") {
      switch (job.phase) {
        case "acquiring_base":
          return "Downloading base game";
        case "verifying_base":
          return "Verifying base game";
        case "unpacking_base":
          return "Unpacking base game";
        case "acquiring_patch":
          return "Downloading update patch";
        case "acquiring_tools":
          return "Preparing setup tools";
        case "acquiring_fixes":
          return "Preparing compatibility fixes";
        case "inspecting_archive":
          return "Inspecting update patch";
        case "inspecting_steam_base":
          return "Inspecting base game";
        case "writing_plan":
          return "Finalizing download";
        default:
          return job.message;
      }
    }
    if (job.kind === "install") {
      switch (job.phase) {
        case "installing":
        case "extracting":
        case "applying_fixes":
        case "sideloadifying":
        case "installing_bootstrapper":
          return "Installing game files";
        case "verifying":
        case "hashing_output":
        case "recording_integrity":
          return "Verifying installed files";
        case "committing":
          return "Finishing installation";
        case "cleaning":
          return job.message;
        default:
          return "Preparing installation";
      }
    }
    if (
      job.kind === "runtime" ||
      job.kind === "service" ||
      job.kind === "strippedAssets" ||
      job.kind === "launcherUpdate"
    ) {
      return job.message;
    }
    if (job.kind === "userImport") return "Importing game files";
    return job.message;
  }
  if (job.status === "paused") return "Paused";
  if (job.status === "cancelled") return "Stopped";
  if (job.status === "failed") return "Couldn’t finish";
  if (job.kind === "launcherUpdate") return "Downloaded and verified";
  if (job.kind === "runtime") return "Ready";
  if (job.kind === "service" || job.kind === "strippedAssets") return "Installed";
  if (job.kind === "install" || job.kind === "userImport") return "Installed";
  return "Downloaded";
}

interface JobProgressProps {
  job: JobView;
  onPause: () => void;
  onResume?: () => void;
  onCancel?: () => void;
  onDismiss: () => void;
}

export function JobProgress({ job, onPause, onResume, onCancel, onDismiss }: JobProgressProps) {
  const displayUnits = useDisplayUnits();
  const running = job.status === "running";
  const paused = job.status === "paused";
  const succeeded = job.status === "succeeded";
  const failed = job.status === "failed";
  const cancelled = job.status === "cancelled";
  const hostRestartsFromZero = job.kind === "strippedAssets";
  const userImport = job.kind === "userImport";
  const canResume =
    !userImport && onResume !== undefined && (paused || cancelled || (failed && job.error?.retryable === true));
  // Native single-pass unpacking reports real logical-byte progress. Mango's
  // fallback path reports no byte telemetry for this phase and stays on the
  // elapsed-time-only treatment below.
  const processing = isProcessingPhase(job) && !hasUnpackByteProgress(job);
  const now = useClock(processing);
  const elapsed = processing ? elapsedFor(job.phaseStartedAt, now) : null;
  const percent = succeeded ? 100 : processing ? null : job.percent;
  const knownTotal =
    !processing && job.bytesTotal !== null && job.bytesTotal > 0 && job.bytesDone !== null;
  const activeTransfer = (running || paused) && knownTotal;
  const boundedPercent = percent === null ? null : Math.min(100, Math.max(0, percent));
  const percentLabel =
    boundedPercent === null
      ? null
      : `${boundedPercent.toFixed(boundedPercent > 0 && boundedPercent < 10 ? 1 : 0)}%`;
  const primaryAction =
    running && job.canPause ? "pause" : !running && canResume ? "resume" : null;
  const barClass = [
    "progress-fill",
    percent === null && running ? "is-indeterminate" : "",
    succeeded ? "is-success" : "",
    failed ? "is-danger" : "",
    cancelled ? "is-muted" : "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <section className={`job-card is-${job.status}`} aria-label={titleFor(job)}>
      <div className="job-heading">
        <strong>{titleFor(job)}</strong>
        <span className="job-activity" role="status">
          {activityFor(job)}
        </span>
      </div>
      <div
        className="progress-track"
        role="progressbar"
        aria-label={titleFor(job)}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={boundedPercent ?? undefined}
      >
        <div className={barClass} style={{ width: percent === null ? undefined : `${Math.min(100, Math.max(0, percent))}%` }} />
      </div>
      <div className="job-footer">
        <div className="job-summary">
          {processing ? (
            <div className="job-metrics job-processing">
              {elapsed !== null ? <span className="job-percent">Elapsed {elapsed}</span> : null}
              {job.message.trim() ? <span>{job.message}</span> : null}
            </div>
          ) : activeTransfer ? (
            <div className="job-metrics">
              <span className="job-percent">{percentLabel}</span>
              <span>
                {formatByteSize(job.bytesDone ?? 0, displayUnits.sizeUnit)} /{" "}
                {formatByteSize(job.bytesTotal ?? 0, displayUnits.sizeUnit)}
              </span>
              {running && job.bytesPerSecond !== null ? (
                <span>
                  {formatTransferSpeed(
                    job.bytesPerSecond,
                    displayUnits.sizeUnit,
                    displayUnits.speedUnit,
                  )}
                </span>
              ) : null}
              {running && job.etaSeconds !== null ? (
                <span>ETA {formatEta(job.etaSeconds)}</span>
              ) : null}
            </div>
          ) : (
            <span className="job-detail">
              {failed
                ? (job.error?.message ?? "The operation did not finish.")
                : cancelled
                  ? userImport
                    ? "Import cancelled. The original download folder was not changed."
                    : hostRestartsFromZero
                      ? "Stopped. GitHub’s archive host does not support byte ranges, so restarting begins this download again."
                      : "Progress was saved for the next attempt."
                  : paused
                    ? hostRestartsFromZero
                      ? "Paused. The archive host does not support byte ranges, so restarting begins this download again."
                      : "Incomplete files were kept for resume."
                    : ""}
            </span>
          )}
        </div>
        <div className="job-actions">
          {running &&
          (job.kind === "userImport" || job.kind === "launcherUpdate") &&
          job.canCancel &&
          onCancel ? (
            <button
              type="button"
              className="button secondary compact"
              onClick={onCancel}
            >
              {job.kind === "userImport" ? "Cancel import" : "Cancel update"}
            </button>
          ) : null}
          {!running ? (
            <button
              type="button"
              className="button quiet compact job-dismiss"
              onClick={onDismiss}
            >
              Dismiss
            </button>
          ) : null}
          {primaryAction ? (
            <div className="job-primary-slot">
              {primaryAction === "pause" ? (
                <button
                  type="button"
                  className="button secondary compact job-primary-action"
                  onClick={onPause}
                >
                  Pause
                </button>
              ) : (
                <button
                  type="button"
                  className="button primary compact job-primary-action"
                  onClick={onResume}
                >
                  {hostRestartsFromZero ? "Restart download" : "Resume"}
                </button>
              )}
            </div>
          ) : null}
        </div>
      </div>
      {failed && job.error?.detail ? (
        <details className="technical">
          <summary>Details</summary>
          <code>{job.error.detail}</code>
        </details>
      ) : null}
    </section>
  );
}
