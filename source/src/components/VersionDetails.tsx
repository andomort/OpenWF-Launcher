import { useEffect, useState, type ReactNode } from "react";

import type { CatalogEntry, ReadinessEntry } from "../api";
import {
  archiveNoteLinksFor,
  blockerReason,
  formatBuildGraphicsDrivers,
  formatBuildLanguages,
  knownIssuesFor,
  type KnownIssues,
  type VersionInstallAction,
} from "../catalogDisplay";
import { KindBadge } from "./KindBadge";

export type { VersionInstallAction } from "../catalogDisplay";

async function copyText(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Fall back to a temporary selection below when WebView clipboard access is denied.
  }
  const area = document.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.style.position = "fixed";
  area.style.opacity = "0";
  document.body.appendChild(area);
  area.select();
  try {
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    document.body.removeChild(area);
  }
}

function InfoRow({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="info-row">
      <dt>{label}</dt>
      <dd>{children}</dd>
    </div>
  );
}

function sourceLabels(entry: CatalogEntry): string[] {
  const sources: string[] = [];
  if (entry.steamManifestId) {
    sources.push("Steam depot");
  }
  if (entry.baseManifestId) {
    sources.push("Steam base required");
  }
  if (entry.megaUrl) {
    sources.push("Mega");
  }
  if (entry.magnetUri) {
    sources.push("BitTorrent");
  }
  if (entry.catLabelsMagnet) {
    sources.push("Optional label pack");
  }
  return sources;
}

export function VersionDetails({
  entry,
  readiness,
  knownIssues,
  installAction,
  installBusy,
  magnetBusy,
  importBusy,
  toolsInputBusy,
  runtimeReady,
  optionalPatchLabel,
  optionalPatchApplied,
  optionalPatchBusy,
  onInstall,
  onInstallOptionalPatch,
  onOpenMagnet,
  onImportFolder,
  onProvideToolsArchive,
  onProvideToolsFolder,
}: {
  entry: CatalogEntry | null;
  readiness: ReadinessEntry | null;
  knownIssues?: KnownIssues | null;
  installAction: VersionInstallAction | null;
  installBusy: boolean;
  magnetBusy: boolean;
  importBusy: boolean;
  toolsInputBusy: "archive" | "folder" | null;
  runtimeReady: boolean;
  optionalPatchLabel: string | null;
  optionalPatchApplied: boolean;
  optionalPatchBusy: boolean;
  onInstall: () => void;
  onInstallOptionalPatch: () => void;
  onOpenMagnet: () => void;
  onImportFolder: () => void;
  onProvideToolsArchive: () => void;
  onProvideToolsFolder: () => void;
}) {
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");
  useEffect(() => {
    setCopyState("idle");
  }, [entry?.stableId, entry?.magnetUri]);

  if (!entry) {
    return (
      <aside className="details-panel details-empty">
        <h2>Version details</h2>
        <p>Select a version to see its details.</p>
      </aside>
    );
  }

  const sources = sourceLabels(entry);
  const resolvedKnownIssues = knownIssues ?? knownIssuesFor(entry, readiness);
  const archiveNoteLinks = archiveNoteLinksFor(entry, readiness);
  async function copyMagnet() {
    if (!entry?.magnetUri) return;
    setCopyState((await copyText(entry.magnetUri)) ? "copied" : "failed");
  }

  return (
    <aside className="details-panel" aria-label="Selected version details">
      <div className="details-heading">
        <h2>{entry.versionText || entry.archiveId}</h2>
        <KindBadge kind={entry.kind} />
      </div>
      <p className="details-title">{entry.title}</p>

      {resolvedKnownIssues.hasIssues ? (
        <section className="detail-section details-known-issues" aria-label="Known issues">
          <h3>
            <span aria-hidden="true">⚠</span> Known issues
          </h3>
          <ul>
            {resolvedKnownIssues.languageRestriction ? (
              <li>{resolvedKnownIssues.languageRestriction}.</li>
            ) : null}
            {resolvedKnownIssues.issues.map((issue) => (
              <li key={issue}>{issue}</li>
            ))}
          </ul>
        </section>
      ) : null}

      {installAction ? (
        <section
          className={`detail-section details-install details-install-${
            installAction === "installed" ? "note" : installAction === "userImport" ? "import" : "action"
          }`}
          aria-label="Installation"
        >
          {installAction === "installed" ? (
            <>
              <p>Installed. Play or manage it from Play.</p>
              {optionalPatchLabel ? (
                optionalPatchApplied ? (
                  <span className="optional-patch-status">English patch installed</span>
                ) : (
                  <button
                    type="button"
                    className="button secondary compact optional-patch-action"
                    disabled={optionalPatchBusy}
                    title={`Install ${optionalPatchLabel}`}
                    onClick={onInstallOptionalPatch}
                  >
                    {optionalPatchBusy ? "Installing English patch…" : "Install English patch"}
                  </button>
                )
              ) : null}
            </>
          ) : installAction === "userImport" ? (
            <div className="user-import">
              <div>
                <h3>BitTorrent download</h3>
                <p>
                  Download with your own torrent client, then import the completed folder. Your
                  original files stay untouched.
                </p>
              </div>
              <div className="user-import-actions">
                <button
                  type="button"
                  className="button secondary compact"
                  disabled={installBusy || magnetBusy || importBusy}
                  onClick={onOpenMagnet}
                >
              {magnetBusy ? "Opening…" : "1. Open magnet link"}
                </button>
                <button
                  type="button"
                  className="button secondary compact"
                  disabled={!entry.magnetUri}
                  onClick={() => void copyMagnet()}
                >
                  {copyState === "copied" ? "Copied" : "Copy magnet link"}
                </button>
                <button
                  type="button"
                  className="button primary compact"
                  disabled={installBusy || magnetBusy || importBusy || !runtimeReady}
                  title={!runtimeReady ? "Finish setting up OpenWF first" : undefined}
                  onClick={onImportFolder}
                >
              {importBusy ? "Starting…" : "2. Import downloaded folder"}
                </button>
              </div>
              {!runtimeReady ? (
                <p className="user-import-hint">Install the OpenWF runtime in Settings first.</p>
              ) : null}
              {copyState === "copied" ? (
                <p className="user-import-hint" role="status">Magnet link copied to the clipboard.</p>
              ) : null}
              {copyState === "failed" ? (
                <p className="user-import-hint is-error" role="status">Couldn’t copy automatically. Open the link instead or select the address manually.</p>
              ) : null}
            </div>
          ) : (
            <>
              <div>
                <h3>{installAction === "prepared" ? "Ready to install" : "Available to download"}</h3>
                <p>
                  {installAction === "prepared"
                    ? "The files are already on this PC."
                    : !runtimeReady
                      ? "Install the OpenWF runtime in Settings first."
                      : "OpenWF downloads, verifies, and installs this version."}
                </p>
              </div>
              <button
                type="button"
                className="button primary"
                disabled={installBusy || magnetBusy || importBusy || !runtimeReady}
                title={!runtimeReady ? "Finish setting up OpenWF first" : undefined}
                onClick={onInstall}
              >
                {installBusy ? "Starting…" : "Install"}
              </button>
            </>
          )}
        </section>
      ) : null}
      {!installAction && readiness?.status === "blocked" ? (
        <section className="detail-section details-install details-unsupported" aria-label="Installation">
          <div>
            <h3>{entry.kind === "userInstallation" || entry.kind === "cafeRelease" ? "Unsupported" : "Not yet supported"}</h3>
            <p>{blockerReason(readiness)}</p>
          </div>
        </section>
      ) : null}

      {readiness?.hasBuiltInFix || readiness?.requiresToolsBundle ? (
        <section className="detail-section detail-note compatibility-fixes" aria-label="Built-in compatibility fixes">
          <h3>Built-in fixes</h3>
          {readiness.legacyFixSummary ? (
              <p>{readiness.legacyFixSummary.replace(/\.+$/, "")}.</p>
          ) : readiness.requiresToolsBundle ? (
            <p>OpenWF downloads and applies the legacy Tools bundle automatically during installation.</p>
          ) : null}
          {readiness.requiresToolsBundle && !readiness.toolsBundleReady ? (
            <details className="compatibility-fix-fallback">
              <summary>Manual fallback: select a local Tools archive or folder</summary>
              <p>
                OpenWF downloads this bundle automatically from Mega when you install. Use a local
                copy only if Mega rate-limits you or you already have the archive or extracted
                folder. It is verified once and reused for all 11 builds.
              </p>
              <div className="compatibility-fix-actions">
                <button
                  type="button"
                  className="button secondary compact"
                  disabled={toolsInputBusy !== null}
                  onClick={onProvideToolsArchive}
                >
                  {toolsInputBusy === "archive" ? "Adding archive…" : "Provide Tools archive (.7z/.zip)…"}
                </button>
                <button
                  type="button"
                  className="button secondary compact"
                  disabled={toolsInputBusy !== null}
                  onClick={onProvideToolsFolder}
                >
                  {toolsInputBusy === "folder" ? "Adding folder…" : "Provide Tools folder…"}
                </button>
              </div>
            </details>
          ) : null}
        </section>
      ) : null}

      <section className="detail-section detail-metadata" aria-label="Archive metadata">
        <h3>Archive details</h3>
        <dl className="info-list">
          <InfoRow label="Build label">
            <span className="mono-value">{entry.buildLabel ?? "Not listed"}</span>
          </InfoRow>
          <InfoRow label={entry.kind === "steamRelease" ? "Manifest ID" : "Archive ID"}>
            <span className="mono-value">{entry.archiveId}</span>
          </InfoRow>
          {entry.baseManifestId ? (
            <InfoRow label="Base manifest">
              <span className="mono-value">{entry.baseManifestId}</span>
            </InfoRow>
          ) : null}
          {entry.languages.length > 0 ? (
            <InfoRow label="Languages">
              {entry.kind === "userInstallation" ? (
                <span>{formatBuildLanguages(entry.languages)}</span>
              ) : (
                <span className="chip-row">
                  {entry.languages.map((language) => (
                    <span className="config-chip" key={language}>
                      {language}
                    </span>
                  ))}
                </span>
              )}
            </InfoRow>
          ) : null}
          {entry.graphicsDrivers.length > 0 ? (
            <InfoRow label="Graphics drivers">
              {entry.kind === "userInstallation" ? (
                <span>{formatBuildGraphicsDrivers(entry.graphicsDrivers)}</span>
              ) : (
                <span className="chip-row">
                  {entry.graphicsDrivers.map((driver) => (
                    <span className="config-chip" key={driver}>
                      {driver}
                    </span>
                  ))}
                </span>
              )}
            </InfoRow>
          ) : null}
          <InfoRow label="Archive delivery">
            <span className="chip-row">
              {sources.map((source) => (
                <span className="source-chip" key={source}>
                  {source}
                </span>
              ))}
            </span>
          </InfoRow>
        </dl>
      </section>

      {archiveNoteLinks.length > 0 ? (
        <section className="detail-section detail-note archive-note" aria-label="Archive note">
          <h3>Archive note</h3>
          {archiveNoteLinks.map((link) => (
            <div className="note-link" key={link.href}>
              <span>{link.text}</span>
              <code>{link.href}</code>
            </div>
          ))}
        </section>
      ) : null}

      {entry.discoveryWarnings.length > 0 ? (
        <section className="detail-section detail-warning">
          <h3>Detected issues</h3>
          <ul>
            {entry.discoveryWarnings.map((warning) => (
              <li key={warning}>{warning}</li>
            ))}
          </ul>
        </section>
      ) : null}

    </aside>
  );
}
