import { useRef } from "react";

import { ModalDialog } from "./ModalDialog";

export function LauncherElevationBanner({
  root,
  busy,
  onRestart,
  onChangeFolder,
}: {
  root: string;
  busy: boolean;
  onRestart: () => void;
  onChangeFolder: () => void;
}) {
  return (
    <div className="banner is-danger elevation-banner" role="alert">
      <div>
        <strong>
          Administrator permission is required to write to <code>{root}</code>.
        </strong>
        <p>Restart OpenWF-Launcher as Administrator to use this folder for runtime, downloads, and game launches.</p>
      </div>
      <div className="banner-actions">
        <button type="button" className="button primary" disabled={busy} onClick={onRestart}>
          {busy ? "Restarting…" : "Restart as administrator"}
        </button>
        <button type="button" className="button secondary" disabled={busy} onClick={onChangeFolder}>
          Change folder
        </button>
      </div>
    </div>
  );
}

export function ElevationConfirmDialog({
  path,
  busy,
  onCancel,
  onConfirm,
}: {
  path: string;
  busy: boolean;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const cancelRef = useRef<HTMLButtonElement>(null);

  return (
    <ModalDialog
      role="alertdialog"
      labelledBy="elevation-dialog-title"
      initialFocusRef={cancelRef}
      onClose={onCancel}
      closeDisabled={busy}
    >
      <h2 id="elevation-dialog-title">Use this folder as Administrator?</h2>
      <p>
        <code>{path}</code> requires Administrator permission on Windows.
      </p>
      <p>
        Restarting OpenWF-Launcher as Administrator will grant write access for runtime, downloads, and game
        launches.
      </p>
      <div className="dialog-actions">
        <button ref={cancelRef} type="button" className="button secondary" disabled={busy} onClick={onCancel}>
          Cancel
        </button>
        <button type="button" className="button primary" disabled={busy} onClick={onConfirm}>
          {busy ? "Restarting…" : "Use folder & restart as administrator"}
        </button>
      </div>
    </ModalDialog>
  );
}
