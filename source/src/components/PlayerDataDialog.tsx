import { useRef } from "react";

import type { PlayerDataCompatibility } from "../api";
import { ModalDialog } from "./ModalDialog";

interface PlayerDataDialogProps {
  compatibility: PlayerDataCompatibility;
  onCancel: () => void;
  onBackupAndContinue: () => void;
  onContinueWithoutBackup: () => void;
}

export function PlayerDataDialog({
  compatibility,
  onCancel,
  onBackupAndContinue,
  onContinueWithoutBackup,
}: PlayerDataDialogProps) {
  const cancelRef = useRef<HTMLButtonElement>(null);

  const newest = compatibility.newestVersion ?? compatibility.lastVersion ?? "a newer version";

  return (
    <ModalDialog
      role="alertdialog"
      labelledBy="downgrade-dialog-title"
      describedBy="downgrade-dialog-description"
      initialFocusRef={cancelRef}
      onClose={onCancel}
    >
      <h2 id="downgrade-dialog-title">Open {compatibility.version} with newer player data?</h2>
      <p id="downgrade-dialog-description">
        Your player data has already been used with version <strong>{newest}</strong>. Opening the older version{" "}
        {compatibility.version} may make that data unreadable or damaged, including lost items or progress.
      </p>
      <p className="dialog-note">You can back up player data before continuing, or continue without a backup.</p>
      <div className="dialog-actions">
        <button ref={cancelRef} type="button" className="button secondary" onClick={onCancel}>
          Cancel
        </button>
        <button type="button" className="button primary" onClick={onBackupAndContinue}>
          Continue with backup
        </button>
        <button type="button" className="button secondary" onClick={onContinueWithoutBackup}>
          Continue without backup
        </button>
      </div>
    </ModalDialog>
  );
}
