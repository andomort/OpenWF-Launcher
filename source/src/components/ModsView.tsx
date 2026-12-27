import { useCallback, useEffect, useLayoutEffect, useRef, useState, type FormEvent } from "react";

import {
  type BuiltInScriptEntry,
  type CommandError,
  type InstalledInstance,
  type InstanceModsView,
  type ModEntry,
  type ModKind,
  type ModTrashReceipt,
  type PickedModFile,
  type UnmanagedModFile,
  adoptInstanceMod,
  getInstanceMods,
  importMod,
  listInstalled,
  listModLibrary,
  normalizeError,
  openInstanceModFolder,
  pickModFiles,
  setBuiltInScriptAutoStart,
  setInstanceMods,
  trashLibraryMod,
} from "../api";
import { useDisplayUnits } from "../useDisplayUnits";
import { formatByteSize } from "../units";
import { ModalDialog } from "./ModalDialog";

interface ActionMessage {
  title: string;
  error: CommandError;
  lines?: string[];
}

const MAX_MANAGED_MOD_BYTES = 16 * 1024 * 1024;

interface ImportSelection {
  kind: ModKind;
  sourcePath: string;
  fileName: string;
}

type ModsGroupId = "metadataPatches" | "customScripts" | "builtInScripts";

function kindLabel(kind: ModKind): string {
  return kind === "metadataPatch" ? "Patch" : "Script";
}

function fileNameStem(fileName: string): string {
  const dot = fileName.lastIndexOf(".");
  return dot > 0 ? fileName.slice(0, dot) : fileName;
}

function rangeLabel(mod: ModEntry): string | null {
  const { minMajorVersion: min, maxMajorVersion: max } = mod;
  if (min !== null && max !== null) return `U${min}–U${max}`;
  if (min !== null) return `U${min}+`;
  if (max !== null) return `Up to U${max}`;
  return null;
}

function conflictTitle(code: string): string {
  switch (code) {
    case "duplicate_target_filename":
      return "Two enabled mods target the same file";
    case "unmanaged_file":
      return "Your existing file would be overwritten";
    case "managed_file_modified":
      return "A launcher-managed file was changed outside the library";
    case "missing_library_mod":
      return "This loadout refers to a missing library mod";
    case "invalid_auto_start_script":
      return "Only enabled scripts can auto-start";
    case "library_item_missing":
    case "library_item_changed":
      return "A copied library file needs attention";
    default:
      return "Resolve this mod conflict before applying";
  }
}

function modActionTitle(error: CommandError): string {
  if (error.code === "mod_conflicts") return "Resolve conflicts before applying this loadout";
  if (error.code === "mods_incompatible") return "This build cannot load mods";
  if (error.code === "mod_materialize_rollback_failed") return "Mod rollback needs attention";
  if (error.code === "mod_adopt_rollback_failed") return "Adoption cleanup needs attention";
  if (error.code === "mod_built_in_rollback_failed") return "Built-in script rollback needs attention";
  if (error.code === "mod_materialize_failed") return "Couldn’t apply the mod loadout";
  if (error.code === "mod_client_config_invalid") return "Client Config.json needs attention";
  if (error.code === "mod_storage_failed") return "Couldn’t save changes to the build";
  if (error.code === "mod_built_in_script_missing") return "That built-in script is no longer available";
  if (error.code === "mod_adopt_source_changed") return "The folder file changed during adoption";
  if (error.code === "mod_category_disabled") return "Turn this category on first";
  if (error.code === "mod_unmanaged_not_found") return "That folder file is no longer detected";
  if (error.code === "mod_already_managed") return "That file is already launcher-managed";
  if (error.code === "mod_loadout_invalid") return "The saved loadout needs attention";
  if (error.code === "mod_operation_jobs_active") return "A launcher job is currently running";
  if (error.code === "mod_operation_busy") return "Another update or repair is already running";
  if (error.code === "runtime_not_ready") return "Finish setting up OpenWF first";
  if (error.code === "mod_file_too_large") return "That file is too large to manage";
  if (error.code === "mod_in_use") return "Disable this mod on its builds first";
  if (error.code === "mod_reparse_point" || error.code === "mod_path_unsafe") {
    return "An unsafe linked path was refused";
  }
  if (
    error.code === "mod_file_type_invalid" ||
    error.code === "mod_name_invalid" ||
    error.code === "mod_version_range_invalid" ||
    error.code === "mod_source_path_invalid"
  ) {
    return "Check the selected file and its details";
  }
  if (error.code === "folder_open_failed") return "Couldn’t open the OpenWF mod folder";
  return "Couldn’t complete that mod action";
}

function parseOptionalMajor(text: string): number | null | "invalid" {
  const trimmed = text.trim();
  if (trimmed === "") return null;
  if (!/^\d+$/.test(trimmed)) return "invalid";
  const value = Number(trimmed);
  if (!Number.isSafeInteger(value) || value < 1 || value > 9999) return "invalid";
  return value;
}

function FolderIcon() {
  return (
    <svg className="mods-action-icon" viewBox="0 0 24 24" aria-hidden="true">
      <path
        d="M3.8 7.2h6l1.8 2h8.6v8.9a1.7 1.7 0 0 1-1.7 1.7H5.5a1.7 1.7 0 0 1-1.7-1.7Z"
        fill="none"
        stroke="currentColor"
        strokeLinejoin="round"
        strokeWidth="1.7"
      />
      <path d="M3.8 9.2h16.4" fill="none" stroke="currentColor" strokeWidth="1.7" />
    </svg>
  );
}

function WarningIcon() {
  return (
    <svg className="mods-advisory-icon" viewBox="0 0 24 24" aria-hidden="true">
      <path
        d="M12 3.8 21 19.5H3Z"
        fill="none"
        stroke="currentColor"
        strokeLinejoin="round"
        strokeWidth="1.7"
      />
      <path d="M12 9v4.8M12 16.7v.2" fill="none" stroke="currentColor" strokeLinecap="round" strokeWidth="1.9" />
    </svg>
  );
}

function BehaviorNotice() {
  return (
    <p className="mods-behavior-note" role="note">
      Scripts run in the Bootstrapper and patches change game data. Enable only files you trust.
    </p>
  );
}

function ImportModDialog({
  selection,
  onClose,
  onImported,
}: {
  selection: ImportSelection;
  onClose: () => void;
  onImported: (entry: ModEntry) => void;
}) {
  const [name, setName] = useState(() => fileNameStem(selection.fileName));
  const [notes, setNotes] = useState("");
  const [minMajor, setMinMajor] = useState("");
  const [maxMajor, setMaxMajor] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<CommandError | null>(null);
  const nameRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    nameRef.current?.select();
  }, []);

  async function submit(event: FormEvent) {
    event.preventDefault();
    setError(null);
    const trimmedName = name.trim();
    if (!trimmedName) {
      setError({
        code: "mod_name_invalid",
        message: "Enter a name for this mod so it is easy to recognize in your library.",
        detail: null,
        retryable: false,
      });
      return;
    }
    const parsedMin = parseOptionalMajor(minMajor);
    const parsedMax = parseOptionalMajor(maxMajor);
    if (parsedMin === "invalid" || parsedMax === "invalid") {
      setError({
        code: "mod_version_range_invalid",
        message: "Version limits must be whole game major numbers from 1 to 9999, or left blank.",
        detail: null,
        retryable: false,
      });
      return;
    }
    if (parsedMin !== null && parsedMax !== null && parsedMin > parsedMax) {
      setError({
        code: "mod_version_range_invalid",
        message: "The minimum game major cannot be greater than the maximum.",
        detail: null,
        retryable: false,
      });
      return;
    }
    setBusy(true);
    try {
      const entry = await importMod(
        trimmedName,
        selection.kind,
        selection.sourcePath,
        notes.trim() === "" ? null : notes,
        parsedMin,
        parsedMax,
      );
      onImported(entry);
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setBusy(false);
    }
  }

  return (
    <ModalDialog
      labelledBy="mods-import-title"
      className="mods-import-dialog"
      initialFocusRef={nameRef}
      onClose={onClose}
      closeDisabled={busy}
    >
      <form noValidate onSubmit={(event) => void submit(event)}>
        <h2 id="mods-import-title">Import {kindLabel(selection.kind).toLowerCase()}</h2>
        <p>
          Copies the file into your library. The original stays untouched and nothing is enabled.
        </p>
        <div className="mods-import-file">
          <span className={`mods-kind-chip is-${selection.kind}`}>{kindLabel(selection.kind)}</span>
          <code title={selection.fileName}>{selection.fileName}</code>
        </div>
        {error ? (
          <div className="mods-dialog-error" role="alert">
            <strong>{modActionTitle(error)}</strong>
            <p>{error.message}</p>
          </div>
        ) : null}
        <label className="dialog-field" htmlFor="mods-import-name">
          <span>Name</span>
          <input
            ref={nameRef}
            id="mods-import-name"
            type="text"
            value={name}
            maxLength={120}
            disabled={busy}
            placeholder="A clear name for this mod"
            onChange={(event) => setName(event.target.value)}
          />
        </label>
        <label className="dialog-field" htmlFor="mods-import-notes">
          <span>Notes (optional)</span>
          <textarea
            id="mods-import-notes"
            className="mods-notes-input"
            value={notes}
            rows={2}
            maxLength={2000}
            disabled={busy}
            placeholder="Source, intended use, or a reminder for later"
            onChange={(event) => setNotes(event.target.value)}
          />
        </label>
        <div className="mods-range-fields">
          <label className="dialog-field" htmlFor="mods-import-min">
            <span>Min game major (optional)</span>
            <input
              id="mods-import-min"
              type="number"
              inputMode="numeric"
              min={1}
              max={9999}
              step={1}
              value={minMajor}
              disabled={busy}
              placeholder="Any"
              onChange={(event) => setMinMajor(event.target.value)}
            />
          </label>
          <label className="dialog-field" htmlFor="mods-import-max">
            <span>Max game major (optional)</span>
            <input
              id="mods-import-max"
              type="number"
              inputMode="numeric"
              min={1}
              max={9999}
              step={1}
              value={maxMajor}
              disabled={busy}
              placeholder="Any"
              onChange={(event) => setMaxMajor(event.target.value)}
            />
          </label>
        </div>
        <p className="mods-range-help">
          Optional major-version range, such as U22–U44. Outside it, OpenWF shows a warning.
        </p>
        <p className="dialog-note">
          {selection.kind === "script"
            ? "Accepts .pluto and .lua files. Scripts can execute code in the Bootstrapper."
            : "Accepts .txt patches. Patches can change game behavior and metadata."}
        </p>
        <div className="dialog-actions">
          <button type="button" className="button secondary" disabled={busy} onClick={onClose}>
            Cancel
          </button>
          <button type="submit" className="button primary" disabled={busy}>
            {busy ? "Copying into library…" : "Add to library"}
          </button>
        </div>
      </form>
    </ModalDialog>
  );
}

function TrashModDialog({
  mod,
  onClose,
  onTrashed,
}: {
  mod: ModEntry;
  onClose: () => void;
  onTrashed: (receipt: ModTrashReceipt) => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<CommandError | null>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);

  async function confirm() {
    setBusy(true);
    setError(null);
    try {
      onTrashed(await trashLibraryMod(mod.id));
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setBusy(false);
    }
  }

  return (
    <ModalDialog
      role="alertdialog"
      labelledBy="mods-trash-title"
      initialFocusRef={cancelRef}
      onClose={onClose}
      closeDisabled={busy}
    >
      <h2 id="mods-trash-title">Remove “{mod.name}” from the library?</h2>
      <p>
        Deletes the launcher&apos;s copy. Your original file is untouched.
      </p>
      <p className="dialog-note">
        Disable it on every build first. No game files or player data are deleted.
      </p>
      {error ? (
        <div className="mods-dialog-error" role="alert">
          <strong>{modActionTitle(error)}</strong>
          <p>{error.message}</p>
        </div>
      ) : null}
      <div className="dialog-actions">
        <button
          ref={cancelRef}
          type="button"
          className="button secondary"
          disabled={busy}
          onClick={onClose}
        >
          Cancel
        </button>
        <button type="button" className="button danger" disabled={busy} onClick={() => void confirm()}>
          {busy ? "Removing…" : "Remove from library"}
        </button>
      </div>
    </ModalDialog>
  );
}

export function ModsView({
  active,
  refreshKey,
  onOpenVersions,
}: {
  active: boolean;
  refreshKey: number;
  onOpenVersions: () => void;
}) {
  const displayUnits = useDisplayUnits();
  const [library, setLibrary] = useState<ModEntry[] | null>(null);
  const [installed, setInstalled] = useState<InstalledInstance[] | null>(null);
  const [selectedId, setSelectedId] = useState("");
  const [loadout, setLoadout] = useState<InstanceModsView | null>(null);
  const [initialLoading, setInitialLoading] = useState(false);
  const [initialError, setInitialError] = useState<CommandError | null>(null);
  const [loadoutLoading, setLoadoutLoading] = useState(false);
  const [loadoutError, setLoadoutError] = useState<{
    instanceId: string;
    error: CommandError;
  } | null>(null);
  const [loadoutKey, setLoadoutKey] = useState(0);
  const [retryKey, setRetryKey] = useState(0);
  const [picking, setPicking] = useState(false);
  const [openGroups, setOpenGroups] = useState<Record<ModsGroupId, boolean>>({
    metadataPatches: true,
    customScripts: true,
    builtInScripts: false,
  });
  const [applying, setApplying] = useState(false);
  const [adoptingFile, setAdoptingFile] = useState<string | null>(null);
  const [togglingBuiltIn, setTogglingBuiltIn] = useState<string | null>(null);
  const [openingFolder, setOpeningFolder] = useState<"metadataPatches" | "scripts" | null>(null);
  const [importSelection, setImportSelection] = useState<ImportSelection | null>(null);
  const [trashTarget, setTrashTarget] = useState<ModEntry | null>(null);
  const [actionError, setActionError] = useState<ActionMessage | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const actionErrorRef = useRef<HTMLDivElement>(null);

  const clearMessages = useCallback(() => {
    setActionError(null);
    setNotice(null);
  }, []);
  const selectedBuildInstalled = installed?.some((build) => build.id === selectedId) ?? false;

  useEffect(() => {
    if (!actionError) return;
    actionErrorRef.current?.scrollIntoView({ behavior: "smooth", block: "nearest" });
  }, [actionError]);

  useLayoutEffect(() => {
    if (!active) return;
    let current = true;
    setInitialLoading(true);
    setInitialError(null);
    Promise.all([listModLibrary(), listInstalled()])
      .then(([nextLibrary, nextInstalled]) => {
        if (!current) return;
        setLibrary(nextLibrary);
        setInstalled(nextInstalled);
        setSelectedId((previous) =>
          nextInstalled.some((build) => build.id === previous)
            ? previous
            : (nextInstalled[0]?.id ?? ""),
        );
      })
      .catch((caught) => {
        if (current) setInitialError(normalizeError(caught));
      })
      .finally(() => {
        if (current) setInitialLoading(false);
      });
    return () => {
      current = false;
    };
  }, [active, refreshKey, retryKey]);

  useLayoutEffect(() => {
    if (!active || !selectedId || !selectedBuildInstalled) {
      setLoadout(null);
      setLoadoutError(null);
      setLoadoutLoading(false);
      return;
    }
    let current = true;
    setLoadout((previous) => (previous?.instanceId === selectedId ? previous : null));
    setLoadoutError(null);
    setLoadoutLoading(true);
    getInstanceMods(selectedId)
      .then((next) => {
        if (current) setLoadout(next);
      })
      .catch((caught) => {
        if (current) {
          setLoadoutError({ instanceId: selectedId, error: normalizeError(caught) });
        }
      })
      .finally(() => {
        if (current) setLoadoutLoading(false);
      });
    return () => {
      current = false;
    };
  }, [active, selectedId, selectedBuildInstalled, refreshKey, retryKey, loadoutKey]);

  const visibleLoadout = selectedId && loadout?.instanceId === selectedId ? loadout : null;
  const visibleLoadoutError =
    !initialLoading &&
    !initialError &&
    loadoutError?.instanceId === selectedId &&
    selectedBuildInstalled
      ? loadoutError.error
      : null;
  const blocked = visibleLoadout?.advisories.some((advisory) => advisory.severity === "block") ?? false;
  const busy =
    applying ||
    adoptingFile !== null ||
    togglingBuiltIn !== null ||
    picking ||
    openingFolder !== null ||
    importSelection !== null ||
    trashTarget !== null;
  const installedBuilds = installed ?? [];
  const libraryById = library ? new Map(library.map((mod) => [mod.id, mod])) : null;
  const allLibrary = library ?? [];
  // Missing library items are not visible rows, so Up / Down moves within the
  // enabled order of the row's own category rather than the raw ID list.
  const visibleEnabledIds = visibleLoadout
    ? visibleLoadout.enabledModIds.filter((id) => libraryById?.has(id) === true)
    : [];
  const enabledMetadataIds = visibleEnabledIds.filter(
    (id) => libraryById?.get(id)?.kind === "metadataPatch",
  );
  const enabledCustomScriptIds = visibleEnabledIds.filter(
    (id) => libraryById?.get(id)?.kind === "script",
  );
  const enabledMetadataSet = new Set(enabledMetadataIds);
  const enabledCustomScriptSet = new Set(enabledCustomScriptIds);
  const metadataRows = libraryById
    ? [
        ...enabledMetadataIds.map((id) => libraryById.get(id)!),
        ...allLibrary.filter(
          (mod) => mod.kind === "metadataPatch" && !enabledMetadataSet.has(mod.id),
        ),
      ]
    : [];
  const customScriptRows = libraryById
    ? [
        ...enabledCustomScriptIds.map((id) => libraryById.get(id)!),
        ...allLibrary.filter((mod) => mod.kind === "script" && !enabledCustomScriptSet.has(mod.id)),
      ]
    : [];
  const patchCount = allLibrary.filter((mod) => mod.kind === "metadataPatch").length;
  const scriptCount = allLibrary.length - patchCount;
  const loadoutPending = selectedBuildInstalled && !visibleLoadout && !visibleLoadoutError;
  const selectedMetadataCount =
    visibleLoadout?.enabledMods.filter((mod) => mod.kind === "metadataPatch").length ?? 0;
  const selectedScriptCount =
    visibleLoadout?.enabledMods.filter((mod) => mod.kind === "script").length ?? 0;
  const blockers = visibleLoadout?.advisories.filter((advisory) => advisory.severity === "block") ?? [];
  const warnings = visibleLoadout?.advisories.filter((advisory) => advisory.severity === "warning") ?? [];
  const metadataChecked = visibleLoadout?.metadataPatchesEnabled ?? false;
  const scriptsChecked = visibleLoadout?.scriptsEnabled ?? false;
  const metadataDisabled =
    busy ||
    !visibleLoadout ||
    (blocked && !metadataChecked && selectedMetadataCount > 0);
  const scriptsDisabled =
    busy || !visibleLoadout || (blocked && !scriptsChecked && selectedScriptCount > 0);

  let metadataTitle: string | undefined;
  if (installed === null) {
    metadataTitle = "Checking installed builds…";
  } else if (!selectedBuildInstalled) {
    metadataTitle = "Install a build to configure metadata patches.";
  } else if (!visibleLoadout) {
    metadataTitle = visibleLoadoutError
      ? "This build’s mod settings could not be read."
      : "Reading this build’s mod settings…";
  } else if (blocked && !metadataChecked && selectedMetadataCount > 0) {
    metadataTitle = "This build has no modern 64-bit Bootstrapper.";
  }

  let scriptsTitle: string | undefined;
  if (installed === null) {
    scriptsTitle = "Checking installed builds…";
  } else if (!selectedBuildInstalled) {
    scriptsTitle = "Install a build to configure scripts.";
  } else if (!visibleLoadout) {
    scriptsTitle = visibleLoadoutError
      ? "This build’s mod settings could not be read."
      : "Reading this build’s mod settings…";
  } else if (blocked && !scriptsChecked && selectedScriptCount > 0) {
    scriptsTitle = "This build has no modern 64-bit Bootstrapper.";
  }

  let compatibilityLabel = "Compatibility unavailable";
  let compatibilityTone = "is-neutral";
  let compatibilityTitle: string | undefined;
  if (initialError) {
    compatibilityTitle = initialError.message;
  } else if (installed === null) {
    compatibilityLabel = "Checking builds…";
  } else if (installed.length === 0) {
    compatibilityLabel = "No build installed";
    compatibilityTitle = "Install a build from Versions to enable mods.";
  } else if (loadoutPending || loadoutLoading) {
    compatibilityLabel = "Checking compatibility…";
  } else if (visibleLoadoutError) {
    compatibilityTitle = visibleLoadoutError.message;
  } else if (blocked) {
    compatibilityLabel = "Mods unsupported";
    compatibilityTone = "is-danger";
    compatibilityTitle = blockers[0]?.message;
  } else if (visibleLoadout) {
    compatibilityLabel =
      visibleLoadout.buildMajorVersion !== null
        ? `U${visibleLoadout.buildMajorVersion} · Mod-ready`
        : "Mod-ready";
    compatibilityTone = "is-ready";
  }

  const builtInAutoStartTitle = blocked
    ? "This build cannot load OpenWF mods."
    : busy
      ? "Wait for the current mod action to finish."
      : "Changes only auto_start_scripts in OpenWF\\Client Config.json. Stock script files are never modified.";

  function toggleGroup(group: ModsGroupId) {
    setOpenGroups((current) => ({ ...current, [group]: !current[group] }));
  }

  async function beginImport() {
    clearMessages();
    setPicking(true);
    try {
      const picked: PickedModFile[] = await pickModFiles("any");
      if (picked.length === 0) return;
      if (picked.length === 1) {
        const single = picked[0];
        if (!single) return;
        setImportSelection({
          kind: single.kind,
          sourcePath: single.sourcePath,
          fileName: single.fileName,
        });
        return;
      }
      const added: ModEntry[] = [];
      const failures: { fileName: string; error: CommandError }[] = [];
      for (const file of picked) {
        try {
          const entry = await importMod(
            fileNameStem(file.fileName),
            file.kind,
            file.sourcePath,
            null,
            null,
            null,
          );
          added.push(entry);
        } catch (caught) {
          failures.push({ fileName: file.fileName, error: normalizeError(caught) });
        }
      }
      if (added.length > 0) {
        setLibrary((current) => [...(current ?? []), ...added]);
      }
      if (failures.length === 0) {
        setActionError(null);
        setNotice(
          `Added ${added.length} ${added.length === 1 ? "mod" : "mods"} to your library. Originals stayed untouched and nothing was enabled on any build.`,
        );
      } else {
        setNotice(null);
        setActionError({
          title:
            added.length > 0
              ? `Added ${added.length} of ${picked.length} mods; some files could not be imported`
              : "Couldn’t import the selected mods",
          error: {
            code: "mod_batch_import_partial",
            message:
              added.length > 0
                ? `${added.length === 1 ? "1 mod was" : `${added.length} mods were`} added to your library without being enabled. The following files could not be imported:`
                : "None of the selected files were added. The following files could not be imported:",
            detail: null,
            retryable: false,
          },
          lines: failures.map((failure) => `${failure.fileName}: ${failure.error.message}`),
        });
      }
    } catch (caught) {
      const error = normalizeError(caught);
      setActionError({ title: modActionTitle(error), error });
    } finally {
      setPicking(false);
    }
  }

  function handleImported(entry: ModEntry) {
    setLibrary((current) => [...(current ?? []), entry]);
    setImportSelection(null);
    setActionError(null);
    setNotice(`Added “${entry.name}” to your library. It was not enabled on any build.`);
  }

  function handleTrashed(receipt: ModTrashReceipt) {
    setLibrary((current) => (current ?? []).filter((entry) => entry.id !== receipt.modId));
    setTrashTarget(null);
    setActionError(null);
      setNotice(`Removed “${receipt.name}” from the library.`);
  }

  async function applyLoadout(
    changes: Partial<
      Pick<
        InstanceModsView,
        "enabledModIds" | "metadataPatchesEnabled" | "scriptsEnabled" | "autoStartScriptIds"
      >
    >,
  ) {
    const current = visibleLoadout;
    if (!selectedId || !current || applying || adoptingFile !== null) return;
    clearMessages();
    setApplying(true);
    try {
      setLoadout(
        await setInstanceMods(
          selectedId,
          changes.enabledModIds ?? current.enabledModIds,
          changes.metadataPatchesEnabled ?? current.metadataPatchesEnabled,
          changes.scriptsEnabled ?? current.scriptsEnabled,
          changes.autoStartScriptIds ?? current.autoStartScriptIds,
        ),
      );
    } catch (caught) {
      const error = normalizeError(caught);
      setActionError({ title: modActionTitle(error), error });
      setLoadoutKey((value) => value + 1);
    } finally {
      setApplying(false);
    }
  }

  function removeMissingReferences(modIds: string[]) {
    const current = visibleLoadout;
    if (!current) return;
    const missing = new Set(modIds);
    for (const conflict of current.conflicts) {
      if (conflict.code !== "missing_library_mod") continue;
      for (const id of conflict.modIds) missing.add(id);
    }
    void applyLoadout({
      enabledModIds: current.enabledModIds.filter((id) => !missing.has(id)),
      autoStartScriptIds: current.autoStartScriptIds.filter((id) => !missing.has(id)),
    });
  }

  function moveVisibleEnabledMod(modId: string, offset: -1 | 1) {
    const current = visibleLoadout;
    const kind = libraryById?.get(modId)?.kind;
    if (!current || !kind) return;
    const enabledForKind =
      kind === "metadataPatch" ? enabledMetadataIds : enabledCustomScriptIds;
    const visibleIndex = enabledForKind.indexOf(modId);
    const targetId = enabledForKind[visibleIndex + offset];
    if (visibleIndex < 0 || targetId === undefined) return;
    const nextIds = [...current.enabledModIds];
    const currentIndex = nextIds.indexOf(modId);
    const targetIndex = nextIds.indexOf(targetId);
    if (currentIndex < 0 || targetIndex < 0) return;
    nextIds[currentIndex] = targetId;
    nextIds[targetIndex] = modId;
    void applyLoadout({ enabledModIds: nextIds });
  }

  async function manageDetectedFile(file: UnmanagedModFile) {
    if (!selectedId || busy) return;
    const key = `${file.kind}:${file.fileName}`;
    clearMessages();
    setAdoptingFile(key);
    try {
      const receipt = await adoptInstanceMod(selectedId, file.kind, file.fileName);
      setLibrary((current) => {
        const entries = current ?? [];
        return entries.some((entry) => entry.id === receipt.entry.id)
          ? entries
          : [...entries, receipt.entry];
      });
      setLoadout(receipt.view);
      setNotice(
        `Now managing “${receipt.entry.name}” in place. It is enabled for this build${
          receipt.entry.kind === "script"
            ? ". Use Auto-start if you also want it started with the game."
            : "."
        }`,
      );
    } catch (caught) {
      const error = normalizeError(caught);
      setActionError({ title: modActionTitle(error), error });
      setLoadoutKey((value) => value + 1);
    } finally {
      setAdoptingFile(null);
    }
  }

  async function toggleBuiltInAutoStart(script: BuiltInScriptEntry, enabled: boolean) {
    if (!selectedId || !visibleLoadout || busy || blocked) return;
    clearMessages();
    setTogglingBuiltIn(script.fileName);
    try {
      setLoadout(await setBuiltInScriptAutoStart(selectedId, script.fileName, enabled));
    } catch (caught) {
      const error = normalizeError(caught);
      setActionError({ title: modActionTitle(error), error });
      setLoadoutKey((value) => value + 1);
    } finally {
      setTogglingBuiltIn(null);
    }
  }

  async function openFolder(folder: "metadataPatches" | "scripts") {
    if (!selectedId || openingFolder) return;
    clearMessages();
    setOpeningFolder(folder);
    try {
      await openInstanceModFolder(selectedId, folder);
    } catch (caught) {
      const error = normalizeError(caught);
      setActionError({ title: modActionTitle(error), error });
    } finally {
      setOpeningFolder(null);
    }
  }

  function renderModRows(kind: ModKind) {
    const rows = kind === "metadataPatch" ? metadataRows : customScriptRows;
    const enabledIds =
      kind === "metadataPatch" ? enabledMetadataIds : enabledCustomScriptIds;
    return (
      <div
        className="mods-mod-list"
        role="list"
        aria-label={kind === "metadataPatch" ? "Imported metadata patches" : "Custom scripts"}
      >
        {rows.map((mod) => {
          const enabledIndex = enabledIds.indexOf(mod.id);
          const enabled = enabledIndex >= 0;
          const range = rangeLabel(mod);
          const categoryOn = kind === "metadataPatch" ? metadataChecked : scriptsChecked;
          const paused = enabled && !categoryOn;
          const autoStart =
            mod.kind === "script" &&
            enabled &&
            (visibleLoadout?.autoStartScriptIds.includes(mod.id) ?? false);
          const blockingEnable = blocked && !enabled;
          const enableDisabled = busy || !visibleLoadout || blockingEnable;
          let enableTitle: string | undefined;
          if (installed === null) {
            enableTitle = "Checking installed builds…";
          } else if (!selectedBuildInstalled) {
            enableTitle = "Install a build to enable mods.";
          } else if (!visibleLoadout) {
            enableTitle = visibleLoadoutError
              ? "This build’s mod settings could not be read."
              : "Reading this build’s mod settings…";
          } else if (blockingEnable) {
            enableTitle =
              "This build cannot load mods because it has no modern 64-bit Bootstrapper.";
          }
          const loadoutLocked = selectedBuildInstalled && loadoutPending;
          const removeDisabled = busy || enabled || loadoutLocked;
          const removeTitle = enabled
            ? "Disable this mod before removing"
            : loadoutLocked
              ? "Checking this build’s mods before removing"
              : undefined;
          const autoStartTitle =
            !scriptsChecked
              ? "Scripts are paused for this build. Turn Scripts on to change Auto-start."
              : blocked
                ? "This build cannot load mods because it has no modern 64-bit Bootstrapper."
                : "Start this script automatically when OpenWF loads.";
          return (
            <div
              className={`mods-mod-row${enabled ? " is-enabled" : ""}${
                paused ? " is-paused" : ""
              }`}
              role="listitem"
              key={mod.id}
            >
              <label className="mods-switch" title={enableTitle}>
                <input
                  type="checkbox"
                  role="switch"
                  checked={enabled}
                  disabled={enableDisabled}
                  aria-label={`${enabled ? "Disable" : "Enable"} ${mod.name} for this build`}
                  onChange={() => {
                    if (!visibleLoadout) return;
                    const nextIds = enabled
                      ? visibleLoadout.enabledModIds.filter((id) => id !== mod.id)
                      : [...visibleLoadout.enabledModIds, mod.id];
                    const nextAutoStartIds =
                      mod.kind === "script" && enabled
                        ? visibleLoadout.autoStartScriptIds.filter((id) => id !== mod.id)
                        : visibleLoadout.autoStartScriptIds;
                    void applyLoadout({
                      enabledModIds: nextIds,
                      autoStartScriptIds: nextAutoStartIds,
                    });
                  }}
                />
                <span aria-hidden="true" />
              </label>
              <div className="mods-mod-main">
                <div className="mods-row-title">
                  {enabled ? (
                    <span
                      className="mods-order-index"
                      title={`${kind === "metadataPatch" ? "Patch" : "Script"} load order ${
                        enabledIndex + 1
                      }`}
                    >
                      #{String(enabledIndex + 1).padStart(2, "0")}
                    </span>
                  ) : null}
                  <span className={`mods-kind-chip is-${mod.kind}`}>{kindLabel(mod.kind)}</span>
                  <strong>{mod.name}</strong>
                </div>
                <div className="mods-file-meta">
                  <span className="mods-file-name" title={mod.fileName}>
                    {mod.fileName}
                  </span>
                  <span>{formatByteSize(mod.sizeBytes, displayUnits.sizeUnit)}</span>
                  {range ? <span className="mods-range-chip">{range}</span> : null}
                  {paused ? <span className="mods-paused-label">Paused</span> : null}
                  {enabled && mod.kind === "script" ? (
                    <label className="mods-autostart" title={autoStartTitle}>
                      <input
                        type="checkbox"
                        role="switch"
                        checked={autoStart}
                        disabled={busy || !scriptsChecked || blocked}
                        aria-label={`Auto-start ${mod.name} with this build`}
                        onChange={(event) => {
                          if (!visibleLoadout) return;
                          const nextAutoStartIds = event.target.checked
                            ? [...visibleLoadout.autoStartScriptIds, mod.id]
                            : visibleLoadout.autoStartScriptIds.filter((id) => id !== mod.id);
                          void applyLoadout({ autoStartScriptIds: nextAutoStartIds });
                        }}
                      />
                      <span className="mods-autostart-track" aria-hidden="true" />
                      <span>Auto-start</span>
                    </label>
                  ) : null}
                </div>
                {mod.notes ? (
                  <p className="mods-notes" title={mod.notes}>
                    {mod.notes}
                  </p>
                ) : null}
              </div>
              <div className="mods-mod-actions">
                {enabled ? (
                  <div
                    className="mods-order-actions"
                    role="group"
                    aria-label={`Load order for ${mod.name}`}
                  >
                    <button
                      type="button"
                      className="button secondary compact mods-order-button"
                      aria-label={`Move ${mod.name} up`}
                      title="Move up"
                      disabled={busy || enabledIndex <= 0}
                      onClick={() => moveVisibleEnabledMod(mod.id, -1)}
                    >
                      ↑
                    </button>
                    <button
                      type="button"
                      className="button secondary compact mods-order-button"
                      aria-label={`Move ${mod.name} down`}
                      title="Move down"
                      disabled={busy || enabledIndex >= enabledIds.length - 1}
                      onClick={() => moveVisibleEnabledMod(mod.id, 1)}
                    >
                      ↓
                    </button>
                  </div>
                ) : (
                  <span className="mods-off-label">{blocked ? "Blocked" : "Off"}</span>
                )}
                <span className="mods-remove-wrap" title={removeTitle}>
                  <button
                    type="button"
                    className="button quiet compact mods-trash-button"
                    disabled={removeDisabled}
                    title={removeTitle}
                    aria-label={`Remove ${mod.name}`}
                    onClick={() => {
                      clearMessages();
                      setTrashTarget(mod);
                    }}
                  >
            Remove from library
                  </button>
                </span>
              </div>
            </div>
          );
        })}
      </div>
    );
  }

  return (
    <div className="view-stack mods-stack">
      {actionError ? (
        <div
          ref={actionErrorRef}
          className="banner is-error"
          role="alert"
          tabIndex={-1}
        >
          <div>
            <strong>{actionError.title}</strong>
            <p>{actionError.error.message}</p>
            {actionError.lines?.length ? (
              <ul className="issue-list">
                {actionError.lines.map((line, index) => (
                  <li key={`${index}:${line}`}>{line}</li>
                ))}
              </ul>
            ) : null}
            {actionError.error.detail ? (
              <details className="technical">
                <summary>Details</summary>
                <code>{actionError.error.detail}</code>
              </details>
            ) : null}
          </div>
          <button type="button" className="button quiet compact" onClick={() => setActionError(null)}>
            Dismiss
          </button>
        </div>
      ) : null}
      {notice ? (
        <div className="banner is-success" role="status">
          <div>
            <strong>{notice}</strong>
          </div>
          <button type="button" className="button quiet compact" onClick={() => setNotice(null)}>
            Dismiss
          </button>
        </div>
      ) : null}
      {initialError ? (
        <div className="banner is-error" role="alert">
          <div>
            <strong>Couldn’t read the Mod Library</strong>
            <p>{initialError.message}</p>
          </div>
          <button
            type="button"
            className="button secondary compact"
            onClick={() => setRetryKey((value) => value + 1)}
          >
            Try again
          </button>
        </div>
      ) : null}

      <section
        className="settings-section mods-card mods-workspace-card"
        aria-label="Mods workspace"
        aria-busy={
          initialLoading ||
          loadoutLoading ||
          applying ||
          adoptingFile !== null ||
          togglingBuiltIn !== null
        }
      >
        <div className="mods-controlbar">
          <div className="mods-build-control">
            <label className="mods-build-field" htmlFor="mods-build-select">
              <span>Installed build</span>
              <select
                id="mods-build-select"
                value={selectedId}
                disabled={busy || initialLoading || !installed || installed.length === 0}
                onChange={(event) => {
                  clearMessages();
                  setSelectedId(event.target.value);
                }}
              >
                {installedBuilds.length > 0 ? (
                  installedBuilds.map((build) => (
                    <option value={build.id} key={build.id}>
                      {build.version === build.id ? build.version : `${build.version} · ${build.id}`}
                    </option>
                  ))
                ) : (
                  <option value="">
                    {installed === null ? "Checking installed builds…" : "No installed builds"}
                  </option>
                )}
              </select>
            </label>
            <span
              className={`mods-compat-badge ${compatibilityTone}`}
              title={compatibilityTitle}
            >
              {compatibilityLabel}
            </span>
          </div>
          <div className="mods-primary-actions" aria-label="Mod actions">
            <button
              type="button"
              className="button primary compact mods-action-button mods-import-button"
              disabled={busy || library === null}
              onClick={() => void beginImport()}
            >
              <span className="mods-import-plus" aria-hidden="true">+</span>
              {picking ? "Importing…" : "Import mod"}
            </button>
            <button
              type="button"
              className="button secondary compact mods-action-button"
              disabled={busy || !selectedId || !selectedBuildInstalled}
              title="Open this build's OpenWF\Metadata Patches folder"
              onClick={() => void openFolder("metadataPatches")}
            >
              <FolderIcon />
              {openingFolder === "metadataPatches" ? "Opening…" : "Patches folder"}
            </button>
            <button
              type="button"
              className="button secondary compact mods-action-button"
              disabled={busy || !selectedId || !selectedBuildInstalled}
              title="Open this build's OpenWF\Scripts folder"
              onClick={() => void openFolder("scripts")}
            >
              <FolderIcon />
              {openingFolder === "scripts" ? "Opening…" : "Scripts folder"}
            </button>
          </div>
        </div>

        {installed !== null && installed.length === 0 ? (
          <div className="mods-build-hint" role="note">
            <span>
              Install a build to enable and apply mods. You can still import, review, and remove files now.
            </span>
            <button type="button" className="button quiet compact" onClick={onOpenVersions}>
              Browse versions
            </button>
          </div>
        ) : null}

        <BehaviorNotice />

        <div className="mods-list-panel">
          {library === null && !initialError ? (
            <div className="mods-inline-state">
              <span className="loading-ring" aria-hidden="true" />
              <span>Reading your Mod Library…</span>
            </div>
          ) : null}

          {visibleLoadoutError ? (
            <div className="banner is-error mods-loadout-error" role="alert">
              <div>
                <strong>Couldn’t read this build’s mod loadout</strong>
                <p>{visibleLoadoutError.message}</p>
              </div>
              <button
                type="button"
                className="button secondary compact"
                onClick={() => setLoadoutKey((value) => value + 1)}
              >
                Try again
              </button>
            </div>
          ) : null}

          {loadoutPending ? (
            <div className="mods-inline-state is-compact">
              <span className="loading-ring" aria-hidden="true" />
              <span>Reading this build’s loadout…</span>
            </div>
          ) : null}

          {visibleLoadout ? (
            <>
              {blockers.map((advisory, index) => (
                <div
                  className="banner is-danger mods-advisory-block"
                  role="alert"
                  key={`block-${advisory.code}-${index}`}
                >
                  <div>
                    <strong>Mods are blocked for this build</strong>
                    <p>{advisory.message}</p>
                  </div>
                </div>
              ))}
              {warnings.length > 0 ? (
                <div className="mods-warning-list" role="status" aria-label="Compatibility advisories">
                  {warnings.map((advisory, index) => (
                    <div
                      className="mods-advisory-warning"
                      key={`warning-${advisory.code}-${advisory.modId ?? "build"}-${index}`}
                    >
                      <WarningIcon />
                      <p>
                        <strong>Compatibility advisory</strong>
                        {advisory.message}
                      </p>
                    </div>
                  ))}
                </div>
              ) : null}
              {visibleLoadout.conflicts.map((conflict, index) => (
                <div
                  className="banner is-error mods-conflict-banner"
                  role="alert"
                  key={`conflict-${conflict.code}-${conflict.fileName ?? "mod"}-${index}`}
                >
                  <div>
                    <strong>{conflictTitle(conflict.code)}</strong>
                    <p>{conflict.message}</p>
                  </div>
                  {conflict.code === "missing_library_mod" && conflict.modIds.length > 0 ? (
                    <button
                      type="button"
                      className="button secondary compact"
                      disabled={busy}
                      onClick={() => removeMissingReferences(conflict.modIds)}
                    >
                      Remove missing reference
                    </button>
                  ) : null}
                </div>
              ))}
            </>
          ) : null}

          {visibleLoadout && visibleLoadout.unmanagedFiles.length > 0 ? (
            <section className="mods-unmanaged" aria-labelledby="mods-unmanaged-title">
              <div className="mods-unmanaged-header">
                <h2 className="mods-unmanaged-title" id="mods-unmanaged-title">
                  Found in this build’s folder{" "}
                  <span className="mods-unmanaged-count">
                    ({visibleLoadout.unmanagedFiles.length})
                  </span>
                </h2>
                <p className="mods-unmanaged-copy">
                  These files were placed directly in your build folder. Choose Manage to add them
                  to the launcher and toggle them on or off.
                </p>
              </div>
              <div
                className="mods-unmanaged-list"
                role="list"
                aria-label="Files found in this build folder"
              >
                {visibleLoadout.unmanagedFiles.map((file) => {
                  const key = `${file.kind}:${file.fileName}`;
                  const categoryOn =
                    file.kind === "metadataPatch" ? metadataChecked : scriptsChecked;
                  const categoryName =
                    file.kind === "metadataPatch" ? "Metadata patches" : "Scripts";
                  const disabledReason = busy
                    ? "Wait for the current mod action to finish."
                    : !categoryOn
                      ? `Turn ${categoryName} on before managing this file.`
                      : blocked
                        ? "This build cannot load mods because it has no modern 64-bit Bootstrapper."
                        : file.sizeBytes > MAX_MANAGED_MOD_BYTES
                          ? "Files over 16 MiB cannot be managed by the launcher."
                          : undefined;
                  const manageDisabled = disabledReason !== undefined;
                  return (
                    <div className="mods-unmanaged-row" role="listitem" key={key}>
                      <div className="mods-unmanaged-file">
                        <span className={`mods-kind-chip is-${file.kind}`}>
                          {kindLabel(file.kind)}
                        </span>
                        <span className="mods-unmanaged-name" title={file.fileName}>
                          {file.fileName}
                        </span>
                        <span className="mods-unmanaged-size">
                          {formatByteSize(file.sizeBytes, displayUnits.sizeUnit)}
                        </span>
                      </div>
                      <span
                        className={manageDisabled ? "disabled-action-wrap" : undefined}
                        title={disabledReason}
                      >
                        <button
                          type="button"
                          className="button primary compact mods-manage-button"
                          disabled={manageDisabled}
                          title={disabledReason}
                          onClick={() => void manageDetectedFile(file)}
                        >
                          {adoptingFile === key ? "Managing…" : "Manage"}
                        </button>
                      </span>
                    </div>
                  );
                })}
              </div>
            </section>
          ) : null}

          {library && (!selectedBuildInstalled || visibleLoadout || visibleLoadoutError) ? (
            <div className="mods-groups">
              <section
                className={`mods-group${openGroups.metadataPatches ? " is-open" : ""}`}
                aria-labelledby="mods-group-metadata-title"
              >
                <div className="mods-group-header">
                  <h3 className="mods-group-heading">
                    <button
                      type="button"
                      id="mods-group-metadata-title"
                      className="mods-group-toggle"
                      aria-expanded={openGroups.metadataPatches}
                      aria-controls="mods-group-metadata-body"
                      onClick={() => toggleGroup("metadataPatches")}
                    >
                      <span className="mods-group-chevron" aria-hidden="true">▸</span>
                      <span className="mods-group-title">
                        Metadata Patches{" "}
                        <span className="mods-group-count">({patchCount})</span>
                      </span>
                    </button>
                  </h3>
                  <div className="mods-group-aside">
                    <label
                      className={`mods-inline-toggle${metadataChecked ? " is-on" : ""}`}
                      title={metadataTitle}
                    >
                      <span>Metadata patches</span>
                      <span className="mods-switch">
                        <input
                          type="checkbox"
                          role="switch"
                          checked={metadataChecked}
                          disabled={metadataDisabled}
                          aria-label={
                            metadataChecked
                              ? "Pause metadata patches for this build"
                              : "Enable metadata patches for this build"
                          }
                          onChange={() =>
                            void applyLoadout({ metadataPatchesEnabled: !metadataChecked })
                          }
                        />
                        <span aria-hidden="true" />
                      </span>
                    </label>
                  </div>
                </div>
                <div
                  className="mods-group-body"
                  id="mods-group-metadata-body"
                  hidden={!openGroups.metadataPatches}
                >
                  {metadataRows.length === 0 ? (
                    <p className="mods-group-empty">
                      No metadata patches imported yet. Use + Import mod to add a .txt patch.
                    </p>
                  ) : (
                    renderModRows("metadataPatch")
                  )}
                </div>
              </section>

              <section
                className={`mods-group${openGroups.customScripts ? " is-open" : ""}`}
                aria-labelledby="mods-group-custom-title"
              >
                <div className="mods-group-header">
                  <h3 className="mods-group-heading">
                    <button
                      type="button"
                      id="mods-group-custom-title"
                      className="mods-group-toggle"
                      aria-expanded={openGroups.customScripts}
                      aria-controls="mods-group-custom-body"
                      onClick={() => toggleGroup("customScripts")}
                    >
                      <span className="mods-group-chevron" aria-hidden="true">▸</span>
                      <span className="mods-group-title">
                        Custom Scripts{" "}
                        <span className="mods-group-count">({scriptCount})</span>
                      </span>
                    </button>
                  </h3>
                  <div className="mods-group-aside">
                    <label
                      className={`mods-inline-toggle${scriptsChecked ? " is-on" : ""}`}
                      title={scriptsTitle}
                    >
                      <span>Scripts</span>
                      <span className="mods-switch">
                        <input
                          type="checkbox"
                          role="switch"
                          checked={scriptsChecked}
                          disabled={scriptsDisabled}
                          aria-label={
                            scriptsChecked
                              ? "Pause scripts for this build"
                              : "Enable scripts for this build"
                          }
                          onChange={() => void applyLoadout({ scriptsEnabled: !scriptsChecked })}
                        />
                        <span aria-hidden="true" />
                      </span>
                    </label>
                  </div>
                </div>
                <div
                  className="mods-group-body"
                  id="mods-group-custom-body"
                  hidden={!openGroups.customScripts}
                >
                  {customScriptRows.length === 0 ? (
                    <p className="mods-group-empty">
                      No custom scripts imported yet. Use + Import mod to add a .pluto or .lua
                      script.
                    </p>
                  ) : (
                    renderModRows("script")
                  )}
                </div>
              </section>

              {visibleLoadout ? (
                <section
                  className={`mods-group${openGroups.builtInScripts ? " is-open" : ""}`}
                  aria-labelledby="mods-group-builtin-title"
                >
                  <div className="mods-group-header">
                    <h3 className="mods-group-heading">
                      <button
                        type="button"
                        id="mods-group-builtin-title"
                        className="mods-group-toggle"
                        aria-expanded={openGroups.builtInScripts}
                        aria-controls="mods-group-builtin-body"
                        onClick={() => toggleGroup("builtInScripts")}
                      >
                        <span className="mods-group-chevron" aria-hidden="true">▸</span>
                        <span className="mods-group-title">
                          Built-in OpenWF scripts{" "}
                          <span className="mods-group-count">
                            ({visibleLoadout.builtInScripts.length})
                          </span>
                        </span>
                      </button>
                    </h3>
                    <div className="mods-group-aside">
                      <span className="mods-group-hint">Auto-start in Client Config</span>
                    </div>
                  </div>
                  <div
                    className="mods-group-body"
                    id="mods-group-builtin-body"
                    hidden={!openGroups.builtInScripts}
                  >
                    {visibleLoadout.builtInScripts.length === 0 ? (
                      <p className="mods-group-empty">
                        {blocked
                          ? "This build cannot load built-in OpenWF scripts."
                          : "Launch this build once to unpack OpenWF’s built-in sample scripts."}
                      </p>
                    ) : (
                      visibleLoadout.builtInScripts.map((script) => (
                        <div className="mods-builtin-row" key={script.fileName}>
                          <div className="mods-builtin-main">
                            <div className="mods-builtin-heading">
                              <span className="mods-kind-chip is-script">SCRIPT</span>
                              <strong className="mods-builtin-name">{script.displayName}</strong>
                            </div>
                            <div className="mods-builtin-meta">
                              <span className="mods-builtin-path" title={script.relativePath}>
                                {script.relativePath}
                              </span>
                              <span className="mods-builtin-size">
                                {formatByteSize(script.sizeBytes, displayUnits.sizeUnit)}
                              </span>
                            </div>
                          </div>
                          <label
                            className="mods-autostart mods-builtin-toggle"
                            title={builtInAutoStartTitle}
                          >
                            <input
                              type="checkbox"
                              role="switch"
                              checked={script.autoStart}
                              disabled={busy || blocked}
                              aria-label={`Auto-start ${script.displayName} with this build`}
                              onChange={() =>
                                void toggleBuiltInAutoStart(script, !script.autoStart)
                              }
                            />
                            <span className="mods-autostart-track" aria-hidden="true" />
                            <span>Auto-start</span>
                          </label>
                        </div>
                      ))
                    )}
                  </div>
                </section>
              ) : null}
            </div>
          ) : null}

        </div>
      </section>

      {importSelection ? (
        <ImportModDialog
          selection={importSelection}
          onClose={() => setImportSelection(null)}
          onImported={handleImported}
        />
      ) : null}
      {trashTarget ? (
        <TrashModDialog
          mod={trashTarget}
          onClose={() => setTrashTarget(null)}
          onTrashed={handleTrashed}
        />
      ) : null}
    </div>
  );
}
