import { useRef } from "react";

import { ModalDialog } from "./ModalDialog";

interface ChatServerDialogProps {
  version: string;
  message: string;
  onCancel: () => void;
  onOpenConfig: () => void;
  onContinueAnyway: () => void;
}

export function ChatServerDialog({
  version,
  message,
  onCancel,
  onOpenConfig,
  onContinueAnyway,
}: ChatServerDialogProps) {
  const cancelRef = useRef<HTMLButtonElement>(null);

  return (
    <ModalDialog
      role="alertdialog"
      labelledBy="chat-server-dialog-title"
      describedBy="chat-server-dialog-description"
      initialFocusRef={cancelRef}
      onClose={onCancel}
    >
      <h2 id="chat-server-dialog-title">Chat server recommended for Warframe {version}</h2>
      <p id="chat-server-dialog-description">{message}</p>
      <p className="dialog-note">
        In Config, install the optional Chat server and enable “Start chat server with SpaceNinjaServer”.
        You can also continue without it and accept the risk of random crashes.
      </p>
      <div className="dialog-actions">
        <button ref={cancelRef} type="button" className="button secondary" onClick={onCancel}>
          Cancel
        </button>
        <button type="button" className="button secondary" onClick={onContinueAnyway}>
          Continue anyway
        </button>
        <button type="button" className="button primary" onClick={onOpenConfig}>
          Open Config
        </button>
      </div>
    </ModalDialog>
  );
}
