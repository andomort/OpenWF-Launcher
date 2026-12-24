import { useState, type FormEvent } from "react";

import {
  type CommandError,
  type LauncherLocationView,
  completeInitialSetup,
  normalizeError,
  pickLauncherFolder,
  restartAsAdministrator,
} from "../api";
import { BrandMark } from "./BrandMark";
import { ElevationConfirmDialog } from "./LauncherElevation";

function FolderIcon() {
  return (
    <svg viewBox="0 0 24 24" aria-hidden="true">
      <path
        d="M3.5 7.5a2 2 0 0 1 2-2h3.8l2 2h7.2a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2Z"
        fill="none"
        stroke="currentColor"
        strokeLinecap="round"
        strokeLinejoin="round"
        strokeWidth="1.8"
      />
    </svg>
  );
}

export function FirstRunSetup({
  location,
  onCompleted,
}: {
  location: LauncherLocationView;
  onCompleted: (location: LauncherLocationView) => void;
}) {
  const [folderPath, setFolderPath] = useState(location.currentRoot);
  const [busy, setBusy] = useState(false);
  const [picking, setPicking] = useState(false);
  const [error, setError] = useState<CommandError | null>(null);
  const [elevationPath, setElevationPath] = useState<string | null>(null);
  const working = busy || picking;

  async function browseFolder() {
    if (working) return;
    setPicking(true);
    setError(null);
    try {
      const selected = await pickLauncherFolder(folderPath.trim() || location.currentRoot);
      if (selected !== null) setFolderPath(selected);
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setPicking(false);
    }
  }

  async function useFolder(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (busy) return;
    const target = folderPath.trim();
    setBusy(true);
    setError(null);
    try {
      const updated = await completeInitialSetup(target, false);
      if (updated.needsSetup) {
        setElevationPath(target);
      } else {
        onCompleted(updated);
      }
    } catch (caught) {
      const normalized = normalizeError(caught);
      if (normalized.requiresElevation || normalized.code === "launcher_location_requires_elevation") {
        setElevationPath(target);
      } else {
        setError(normalized);
      }
    } finally {
      setBusy(false);
    }
  }

  async function confirmElevation() {
    if (!elevationPath || busy) return;
    const target = elevationPath;
    setBusy(true);
    setError(null);
    try {
      const updated = await completeInitialSetup(target, true);
      setElevationPath(null);
      if (!updated.needsSetup) {
        onCompleted(updated);
        return;
      }
      await restartAsAdministrator();
    } catch (caught) {
      setElevationPath(null);
      setError(normalizeError(caught));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="center-screen setup-screen">
      <section className="setup-card" aria-labelledby="first-run-title">
        <BrandMark />
        <h1 id="first-run-title">Choose your OpenWF folder</h1>
        <p className="setup-intro">
          Pick where OpenWF keeps games, runtime, and server data. Nothing is created until you
          continue.
        </p>
        <p className="setup-disk-note">
          ~100 GB+ free recommended for modern builds.
        </p>

        {location.configurationError ? (
          <div className="banner is-error setup-banner" role="alert">
            <div>
              <strong>Saved launcher folder unavailable</strong>
              <p>{location.configurationError}</p>
            </div>
          </div>
        ) : null}
        {error ? (
          <div className="banner is-error setup-banner" role="alert">
            <div>
              <strong>
                {error.code.startsWith("administrator_")
                  ? "Couldn’t restart as administrator"
                  : "Couldn’t use this folder"}
              </strong>
              <p>{error.message}</p>
              {error.detail ? (
                <details className="technical">
                  <summary>Details</summary>
                  <code>{error.detail}</code>
                </details>
              ) : null}
            </div>
          </div>
        ) : null}

        <form className="location-form setup-form" onSubmit={(event) => void useFolder(event)}>
          <label htmlFor="first-run-folder-input">Folder</label>
          <div className="location-controls">
            <input
              id="first-run-folder-input"
              type="text"
              value={folderPath}
              spellCheck={false}
              autoComplete="off"
              autoFocus
              placeholder="C:\Games\OpenWF"
              disabled={working}
              onChange={(event) => setFolderPath(event.target.value)}
            />
            <button
              type="button"
              className="button secondary folder-picker"
              aria-label="Browse for folder"
              title="Browse for folder"
              disabled={working}
              onClick={() => void browseFolder()}
            >
              <FolderIcon />
            </button>
            <button
              type="submit"
              className="button primary setup-submit"
              disabled={working || !folderPath.trim()}
            >
              {busy ? "Using folder…" : "Use this folder"}
            </button>
          </div>
        </form>
      </section>

      {elevationPath ? (
        <ElevationConfirmDialog
          path={elevationPath}
          busy={busy}
          onCancel={() => {
            if (!busy) setElevationPath(null);
          }}
          onConfirm={() => void confirmElevation()}
        />
      ) : null}
    </div>
  );
}
