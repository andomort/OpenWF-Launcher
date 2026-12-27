import { type FormEvent, useRef, useState } from "react";

import type {
  CommandError,
  ExistingDatabaseCandidate,
  SavedPlayerData,
  SizeUnit,
} from "../api";
import { formatByteSize } from "../units";
import { ModalDialog } from "./ModalDialog";

function formatCreated(value: number): string {
  return new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" }).format(value);
}

interface CancelActionProps {
  busy: boolean;
  actionBusy: boolean;
  error: CommandError | null;
  onCancel: () => void;
}

function PlayerDataDialogError({ error }: { error: CommandError | null }) {
  if (!error) return null;
  return (
    <div className="mods-dialog-error" role="alert">
      <strong>Couldn’t complete the player-data action</strong>
      <p>{error.message}</p>
      {error.detail ? (
        <details className="technical">
          <summary>Details</summary>
          <code>{error.detail}</code>
        </details>
      ) : null}
    </div>
  );
}

export function BackupNameDialog({
  defaultName,
  busy,
  actionBusy,
  error,
  onCancel,
  onSubmit,
}: CancelActionProps & {
  defaultName: string;
  onSubmit: (name: string | null) => void;
}) {
  const [name, setName] = useState("");
  const inputRef = useRef<HTMLInputElement>(null);

  function submit(event: FormEvent) {
    event.preventDefault();
    onSubmit(name.trim() || null);
  }

  return (
    <ModalDialog
      labelledBy="backup-dialog-title"
      initialFocusRef={inputRef}
      onClose={onCancel}
      closeDisabled={busy}
    >
      <form onSubmit={submit}>
        <h2 id="backup-dialog-title">Back up player data</h2>
        <p>Give this backup a name, or leave it blank to use the default. Its game version and creation time are saved automatically.</p>
        <PlayerDataDialogError error={error} />
        <label className="dialog-field">
          <span>Backup name</span>
          <input
            ref={inputRef}
            type="text"
            value={name}
            maxLength={96}
            disabled={actionBusy}
            placeholder={defaultName}
            onChange={(event) => setName(event.target.value)}
          />
        </label>
        <div className="dialog-actions">
          <button type="button" className="button secondary" disabled={busy} onClick={onCancel}>
            Cancel
          </button>
          <button type="submit" className="button primary" disabled={actionBusy}>
            {actionBusy ? "Backing up…" : "Back up"}
          </button>
        </div>
      </form>
    </ModalDialog>
  );
}

export function RestoreDataDialog({
  snapshot,
  busy,
  actionBusy,
  error,
  onCancel,
  onConfirm,
}: CancelActionProps & {
  snapshot: SavedPlayerData;
  onConfirm: () => void;
}) {
  const cancelRef = useRef<HTMLButtonElement>(null);
  return (
    <ModalDialog
      role="alertdialog"
      labelledBy="restore-dialog-title"
      initialFocusRef={cancelRef}
      onClose={onCancel}
      closeDisabled={busy}
    >
      <h2 id="restore-dialog-title">Restore “{snapshot.name}”?</h2>
      <p>
        Version <strong>{snapshot.newestVersion ?? "Not used yet"}</strong> · Created {formatCreated(snapshot.createdAtMs)}
      </p>
      <p>
        Your current player data will be saved first, then this backup will become the active player data. The saved backup stays available.
      </p>
      <PlayerDataDialogError error={error} />
      <div className="dialog-actions">
        <button ref={cancelRef} type="button" className="button secondary" disabled={busy} onClick={onCancel}>
          Cancel
        </button>
        <button type="button" className="button primary" disabled={actionBusy} onClick={onConfirm}>
          {actionBusy ? "Restoring…" : "Restore backup"}
        </button>
      </div>
    </ModalDialog>
  );
}

export function FreshDataDialog({
  busy,
  actionBusy,
  error,
  onCancel,
  onConfirm,
}: CancelActionProps & { onConfirm: () => void }) {
  const cancelRef = useRef<HTMLButtonElement>(null);
  return (
    <ModalDialog
      role="alertdialog"
      labelledBy="fresh-dialog-title"
      initialFocusRef={cancelRef}
      onClose={onCancel}
      closeDisabled={busy}
    >
      <h2 id="fresh-dialog-title">Start fresh player data?</h2>
      <p>Your current player data will be saved first. The next launch will create a new, empty database.</p>
      <PlayerDataDialogError error={error} />
      <div className="dialog-actions">
        <button ref={cancelRef} type="button" className="button secondary" disabled={busy} onClick={onCancel}>
          Cancel
        </button>
        <button type="button" className="button primary" disabled={actionBusy} onClick={onConfirm}>
          {actionBusy ? "Preparing…" : "Start fresh"}
        </button>
      </div>
    </ModalDialog>
  );
}

export function DeleteBackupDialog({
  snapshot,
  busy,
  actionBusy,
  error,
  onCancel,
  onConfirm,
}: CancelActionProps & {
  snapshot: SavedPlayerData;
  onConfirm: () => void;
}) {
  const cancelRef = useRef<HTMLButtonElement>(null);
  return (
    <ModalDialog
      role="alertdialog"
      labelledBy="delete-backup-title"
      initialFocusRef={cancelRef}
      onClose={onCancel}
      closeDisabled={busy}
    >
      <h2 id="delete-backup-title">Permanently delete “{snapshot.name}”?</h2>
      <p>
        This saved backup contains {snapshot.files} {snapshot.files === 1 ? "file" : "files"}.
        Permanently deletes that backup from the launcher&apos;s backups folder. This cannot be
        undone.
      </p>
      <p>Your active player data and other saved backups stay unchanged.</p>
      <PlayerDataDialogError error={error} />
      <div className="dialog-actions">
        <button ref={cancelRef} type="button" className="button secondary" disabled={busy} onClick={onCancel}>
          Cancel
        </button>
        <button type="button" className="button danger" disabled={actionBusy} onClick={onConfirm}>
          {actionBusy ? "Deleting…" : "Permanently delete"}
        </button>
      </div>
    </ModalDialog>
  );
}

export function ImportDatabaseDialog({
  candidates,
  selectedIndex,
  sizeUnit,
  busy,
  actionBusy,
  error,
  onCancel,
  onSelect,
  onConfirm,
}: CancelActionProps & {
  candidates: ExistingDatabaseCandidate[];
  selectedIndex: number;
  sizeUnit: SizeUnit;
  onSelect: (index: number) => void;
  onConfirm: () => void;
}) {
  const cancelRef = useRef<HTMLButtonElement>(null);
  const selected = candidates[selectedIndex] ?? candidates[0];
  return (
    <ModalDialog
      role="alertdialog"
      labelledBy="import-database-dialog-title"
      initialFocusRef={cancelRef}
      onClose={onCancel}
      closeDisabled={busy}
    >
      <h2 id="import-database-dialog-title">Import existing SpaceNinjaServer database?</h2>
      <p>
        Your current active player data will be backed up automatically first, and the selected
        MongoDB database will become the active player database.
      </p>
      {candidates.length > 1 ? (
        <label className="dialog-field" htmlFor="import-database-choice">
          <span>MongoDB database folder</span>
          <select
            id="import-database-choice"
            value={selectedIndex}
            disabled={actionBusy}
            onChange={(event) => onSelect(Number(event.target.value))}
          >
            {candidates.map((candidate, index) => (
              <option key={candidate.sourceDir} value={index}>
                {candidate.relativeLabel} · {formatByteSize(candidate.sizeBytes, sizeUnit)} ·
                Modified {formatCreated(candidate.modifiedAtMs)}
              </option>
            ))}
          </select>
        </label>
      ) : null}
      {selected ? (
        <div className="dialog-note">
          <p>
            <strong>{selected.relativeLabel === "." ? "Selected folder" : "Found in"}</strong>:{" "}
            <code>{selected.sourceDir}</code>
          </p>
          <p>
            {formatByteSize(selected.sizeBytes, sizeUnit)} · Modified{" "}
            {formatCreated(selected.modifiedAtMs)}
          </p>
        </div>
      ) : null}
      <p className="dialog-note">
        The original database folder is copied and will not be modified or deleted.
      </p>
      <PlayerDataDialogError error={error} />
      <div className="dialog-actions">
        <button
          ref={cancelRef}
          type="button"
          className="button secondary"
          disabled={busy}
          onClick={onCancel}
        >
          Cancel
        </button>
        <button
          type="button"
          className="button primary"
          disabled={actionBusy || !selected}
          onClick={onConfirm}
        >
          {actionBusy ? "Importing database…" : "Import database"}
        </button>
      </div>
    </ModalDialog>
  );
}
