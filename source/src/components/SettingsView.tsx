import { useCallback, useEffect, useRef, useState } from "react";
import { getVersion } from "@tauri-apps/api/app";

import {
  type CacheClearScope,
  type CacheStorageStatus,
  type CacheUsage,
  type CommandError,
  type LauncherLocationSource,
  type LauncherLocationView,
  type LauncherPreferences,
  type LauncherUpdateState,
  type LauncherUpdateStatus,
  type NodeFirewallStatus,
  type PlayerDataStatus,
  type RuntimeSetupStatus,
  type SavedPlayerData,
  type ServerDataStatus,
  type SizeUnit,
  type SpeedUnit,
  type UpdateRunReceipt,
  allowNodeInFirewall,
  applyStagedLauncherUpdate,
  backupPlayerData,
  cancelJob,
  checkLauncherUpdate,
  checkNodeFirewallStatus,
  checkForOpenwfUpdates,
  clearDownloadCache,
  exportSupportReport,
  getCacheStorageStatus,
  getLauncherLocation,
  getPlayerDataStatus,
  getPreferences,
  getRuntimeSetupStatus,
  getServerDataStatus,
  getSupportReport,
  normalizeError,
  pauseJob,
  pickLauncherFolder,
  restorePlayerData,
  restartAsAdministrator,
  sessionStatus,
  setAutoStartServer,
  setAutoUpdatePreferences,
  setCachePreferences,
  setDisplayPreferences,
  setLauncherLocation,
  setKeepServerConsole,
  setLauncherUpdatePreference,
  startFreshPlayerData,
  startLauncherUpdateDownload,
  startRuntimeSetup,
  trashPlayerData,
} from "../api";
import { formatByteSize } from "../units";
import { useDisplayUnits, useUpdateDisplayUnits } from "../useDisplayUnits";
import { useTrackedJob } from "../useTrackedJob";
import { InfoHint } from "./InfoHint";
import { JobProgress } from "./JobProgress";
import { ElevationConfirmDialog, LauncherElevationBanner } from "./LauncherElevation";
import { ModalDialog } from "./ModalDialog";
import { BackupNameDialog, DeleteBackupDialog, FreshDataDialog, RestoreDataDialog } from "./PlayerDataDialogs";

type SettingsSection = "general" | "updates" | "storage" | "diagnostics";

function formatSavedTime(value: number): string {
  return new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" }).format(value);
}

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

function locationSourceLabel(source: LauncherLocationSource): string {
  if (source === "environmentOverride") return "Set by OPENWF_LAUNCHER_HOME for this launch.";
  if (source === "portable") return "Portable mode: data stays beside openwf-launcher.exe.";
  if (source === "savedPreference") return "Using your saved launcher folder.";
  return "Waiting for you to choose the first OpenWF folder.";
}

function launcherUpdateStateLabel(state: LauncherUpdateState | null): string {
  switch (state) {
    case "upToDate":
      return "Up to date";
    case "updateAvailable":
      return "Update available";
    case "offline":
      return "Offline or unavailable";
    case "unconfiguredKeys":
      return "Signing keys not configured";
    case "verificationFailed":
      return "Verification failed";
    case "error":
      return "Check failed";
    default:
      return "Not checked";
  }
}

function isLauncherManifestNotPublished(status: LauncherUpdateStatus | null): boolean {
  return (
    status?.state === "error" &&
    status.message.includes("No signed launcher release manifest is published at the Stable channel yet")
  );
}

function formatPublishedAt(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;
  return new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" }).format(date);
}

function revealSettingsTop() {
  window.requestAnimationFrame(() => {
    document.querySelector(".main-content")?.scrollTo({ top: 0, behavior: "smooth" });
  });
}

export function SettingsView({
  refreshKey,
  onDataChanged,
  active,
  launcherUpdateStatus,
  onLauncherUpdateStatusChange,
  focusLauncherUpdates,
  focusGeneralSettings = 0,
  focusLauncherFolder = 0,
  focusStorage = 0,
}: {
  refreshKey: number;
  onDataChanged: () => void;
  active: boolean;
  launcherUpdateStatus: LauncherUpdateStatus | null;
  onLauncherUpdateStatusChange: (status: LauncherUpdateStatus) => void;
  focusLauncherUpdates: number;
  focusGeneralSettings?: number;
  focusLauncherFolder?: number;
  focusStorage?: number;
}) {
  const displayUnits = useDisplayUnits();
  const updateDisplayUnits = useUpdateDisplayUnits();
  const [runtime, setRuntime] = useState<RuntimeSetupStatus | null>(null);
  const [location, setLocation] = useState<LauncherLocationView | null>(null);
  const [locationPath, setLocationPath] = useState("");
  const [savingLocation, setSavingLocation] = useState(false);
  const [pickingFolder, setPickingFolder] = useState(false);
  const [restartingElevation, setRestartingElevation] = useState(false);
  const [elevationTarget, setElevationTarget] = useState<string | null>(null);
  const locationEdited = useRef(false);
  const locationInputRef = useRef<HTMLInputElement>(null);
  const [preferences, setPreferences] = useState<LauncherPreferences | null>(null);
  const [playerData, setPlayerData] = useState<ServerDataStatus | null>(null);
  const [dataStatus, setDataStatus] = useState<PlayerDataStatus | null>(null);
  const [savingAutoStartServer, setSavingAutoStartServer] = useState(false);
  const [savingConsole, setSavingConsole] = useState(false);
  const [savingCachePreference, setSavingCachePreference] = useState(false);
  const [savingUpdatePrefs, setSavingUpdatePrefs] = useState(false);
  const [savingUnits, setSavingUnits] = useState(false);
  const [updatesBusy, setUpdatesBusy] = useState(false);
  const [updateReceipt, setUpdateReceipt] = useState<UpdateRunReceipt | null>(null);
  const [sessionActive, setSessionActive] = useState(false);
  const [diagnosticsBusy, setDiagnosticsBusy] = useState<"copy" | "save" | null>(null);
  const [diagnosticsNotice, setDiagnosticsNotice] = useState<string | null>(null);
  const [firewall, setFirewall] = useState<NodeFirewallStatus | null>(null);
  const [firewallBusy, setFirewallBusy] = useState<"check" | "allow" | null>(null);
  const [firewallError, setFirewallError] = useState<CommandError | null>(null);
  const [firewallNotice, setFirewallNotice] = useState<string | null>(null);
  const firewallInFlightRef = useRef(false);
  const [startingRuntime, setStartingRuntime] = useState(false);
  const [dataActionBusy, setDataActionBusy] = useState(false);
  const [dataDialogError, setDataDialogError] = useState<CommandError | null>(null);
  const [dataNotice, setDataNotice] = useState<string | null>(null);
  const [backupNaming, setBackupNaming] = useState(false);
  const [restoreTarget, setRestoreTarget] = useState<SavedPlayerData | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<SavedPlayerData | null>(null);
  const [reinstallRuntimeDialog, setReinstallRuntimeDialog] = useState(false);
  const [freshDialog, setFreshDialog] = useState(false);
  const [cacheStatus, setCacheStatus] = useState<CacheStorageStatus | null>(null);
  const [cacheActionBusy, setCacheActionBusy] = useState(false);
  const [cacheConfirmScope, setCacheConfirmScope] = useState<"bases" | "patches" | null>(null);
  const [cacheNotice, setCacheNotice] = useState<string | null>(null);
  const [launcherCheckBusy, setLauncherCheckBusy] = useState(false);
  const [savingLauncherUpdatePref, setSavingLauncherUpdatePref] = useState(false);
  const [launcherDownloadStarting, setLauncherDownloadStarting] = useState(false);
  const [applyingLauncherUpdate, setApplyingLauncherUpdate] = useState(false);
  const [launcherApplyNotice, setLauncherApplyNotice] = useState<string | null>(null);
  const [localVersion, setLocalVersion] = useState<string | null>(null);
  const launcherUpdateSectionRef = useRef<HTMLElement>(null);
  const launcherAutoCheckAttempted = useRef(false);
  const lastLauncherFocusRef = useRef(0);
  const lastGeneralFocusRef = useRef(0);
  const lastFolderFocusRef = useRef(0);
  const lastStorageFocusRef = useRef(0);
  const pendingFolderFocusRef = useRef(false);
  const [settingsSection, setSettingsSection] = useState<SettingsSection>("general");
  const [error, setError] = useState<CommandError | null>(null);

  const reload = useCallback(async () => {
    try {
      const [runtimeStatus, savedPreferences, storage, savedData, savedLocation, currentSession] = await Promise.all([
        getRuntimeSetupStatus(),
        getPreferences(),
        getServerDataStatus(),
        getPlayerDataStatus(),
        getLauncherLocation(),
        sessionStatus(),
      ]);
      setRuntime(runtimeStatus);
      setPreferences(savedPreferences);
      updateDisplayUnits({
        sizeUnit: savedPreferences.sizeUnit,
        speedUnit: savedPreferences.speedUnit,
      });
      setPlayerData(storage);
      setDataStatus(savedData);
      setLocation(savedLocation);
      setSessionActive(currentSession.running);
      if (!locationEdited.current) {
        setLocationPath(savedLocation.pendingRoot ?? savedLocation.savedRoot ?? savedLocation.currentRoot);
      }
    } catch (caught) {
      setError(normalizeError(caught));
    }
    try {
      setCacheStatus(await getCacheStorageStatus());
    } catch (caught) {
      setError(normalizeError(caught));
    }
  }, [updateDisplayUnits]);

  useEffect(() => {
    if (!active) return;
    void reload();
  }, [active, refreshKey, reload]);

  useEffect(() => {
    if (!active || settingsSection !== "diagnostics" || runtime?.installed !== true) return;
    void checkFirewall();
  }, [active, settingsSection, runtime?.installed]);

  useEffect(() => {
    let current = true;
    getVersion()
      .then((version) => {
        if (current) setLocalVersion(version);
      })
      .catch(() => {
        // Keep the neutral fallback if the local app version cannot be read.
      });
    return () => {
      current = false;
    };
  }, []);

  const refreshLauncherUpdate = useCallback(async () => {
    setLauncherCheckBusy(true);
    setLauncherApplyNotice(null);
    setError(null);
    try {
      onLauncherUpdateStatusChange(await checkLauncherUpdate());
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setLauncherCheckBusy(false);
    }
  }, [onLauncherUpdateStatusChange]);

  useEffect(() => {
    // Opening Settings only auto-checks when the saved startup preference is
    // enabled. The manual Check for updates button remains independent.
    if (
      !active ||
      launcherUpdateStatus !== null ||
      launcherAutoCheckAttempted.current ||
      !preferences
    ) {
      return;
    }
    launcherAutoCheckAttempted.current = true;
    if (preferences.checkLauncherUpdatesOnStartup) void refreshLauncherUpdate();
  }, [active, launcherUpdateStatus, preferences, refreshLauncherUpdate]);

  useEffect(() => {
    if (
      !active ||
      focusLauncherUpdates <= 0 ||
      lastLauncherFocusRef.current === focusLauncherUpdates
    ) {
      return;
    }
    lastLauncherFocusRef.current = focusLauncherUpdates;
    setSettingsSection("updates");
    const frame = window.requestAnimationFrame(() => {
      const section = document.getElementById("launcher-updates-setting");
      section?.scrollIntoView({ behavior: "smooth", block: "start" });
      launcherUpdateSectionRef.current?.focus({ preventScroll: true });
    });
    return () => window.cancelAnimationFrame(frame);
  }, [active, focusLauncherUpdates]);

  useEffect(() => {
    if (
      !active ||
      focusGeneralSettings <= 0 ||
      lastGeneralFocusRef.current === focusGeneralSettings
    ) {
      return;
    }
    lastGeneralFocusRef.current = focusGeneralSettings;
    setSettingsSection("general");
    const frame = window.requestAnimationFrame(() => {
      document.getElementById("runtime-setting")?.scrollIntoView({
        behavior: "smooth",
        block: "center",
      });
    });
    return () => window.cancelAnimationFrame(frame);
  }, [active, focusGeneralSettings]);

  useEffect(() => {
    if (
      !active ||
      focusLauncherFolder <= 0 ||
      lastFolderFocusRef.current === focusLauncherFolder
    ) {
      return;
    }
    lastFolderFocusRef.current = focusLauncherFolder;
    focusFolderField();
  }, [active, focusLauncherFolder]);

  useEffect(() => {
    if (
      !active ||
      focusStorage <= 0 ||
      lastStorageFocusRef.current === focusStorage
    ) {
      return;
    }
    lastStorageFocusRef.current = focusStorage;
    setSettingsSection("storage");
    const frame = window.requestAnimationFrame(() => {
      document.getElementById("cache-setting")?.scrollIntoView({
        behavior: "smooth",
        block: "start",
      });
    });
    return () => window.cancelAnimationFrame(frame);
  }, [active, focusStorage]);

  useEffect(() => {
    if (
      !pendingFolderFocusRef.current ||
      settingsSection !== "general" ||
      !location
    ) {
      return;
    }
    const frame = window.requestAnimationFrame(() => {
      if (!locationInputRef.current) return;
      pendingFolderFocusRef.current = false;
      locationInputRef.current.scrollIntoView({ block: "center" });
      locationInputRef.current.focus();
      locationInputRef.current.select();
    });
    return () => window.cancelAnimationFrame(frame);
  }, [location, settingsSection]);

  function focusFolderField() {
    setSettingsSection("general");
    pendingFolderFocusRef.current = true;
    window.requestAnimationFrame(() => {
      if (!locationInputRef.current) return;
      pendingFolderFocusRef.current = false;
      locationInputRef.current.scrollIntoView({ block: "center" });
      locationInputRef.current.focus();
      locationInputRef.current.select();
    });
  }

  const cacheJobsActive = cacheStatus?.jobsActive === true;
  const cacheSessionActive = cacheStatus?.sessionActive === true;
  useEffect(() => {
    if (!active || (!cacheJobsActive && !cacheSessionActive)) return;
    let stopped = false;
    let polling = false;
    const poll = async () => {
      if (polling) return;
      polling = true;
      try {
        const next = await getCacheStorageStatus();
        if (!stopped) {
          setCacheStatus(next);
          setSessionActive(next.sessionActive);
        }
      } catch {
        // Keep the current disabled state; the next explicit reload reports errors.
      } finally {
        polling = false;
      }
    };
    const timer = window.setInterval(() => void poll(), 1500);
    return () => {
      stopped = true;
      window.clearInterval(timer);
    };
  }, [active, cacheJobsActive, cacheSessionActive]);

  const refreshAfterJob = useCallback(() => {
    onDataChanged();
  }, [onDataChanged]);
  const { job, setJob, dismiss } = useTrackedJob(refreshAfterJob);
  useEffect(() => {
    if (
      job?.kind !== "launcherUpdate" ||
      job.status !== "succeeded" ||
      !launcherUpdateStatus ||
      launcherUpdateStatus.state !== "updateAvailable" ||
      launcherUpdateStatus.stagedReady
    ) {
      return;
    }
    onLauncherUpdateStatusChange({
      ...launcherUpdateStatus,
      stagedReady: true,
      message: `v${launcherUpdateStatus.offer?.version ?? ""} is downloaded and signature-verified. Ready to install; only the launcher will close.`,
    });
  }, [job?.kind, job?.status, launcherUpdateStatus, onLauncherUpdateStatusChange]);
  const working =
    startingRuntime || savingLocation || job?.status === "running" || cacheJobsActive;
  const runtimeBusy =
    startingRuntime || (job?.kind === "runtime" && job.status === "running");
  const playerDataLocked = dataActionBusy || sessionActive || working;
  const cacheLocked =
    working ||
    cacheActionBusy ||
    dataActionBusy ||
    cacheStatus?.jobsActive === true ||
    cacheStatus?.sessionActive === true;

  async function changeConsole(enabled: boolean) {
    setSavingConsole(true);
    setError(null);
    try {
      setPreferences(await setKeepServerConsole(enabled));
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setSavingConsole(false);
    }
  }

  async function changeAutoStartServer(enabled: boolean) {
    if (!preferences || savingAutoStartServer) return;
    setSavingAutoStartServer(true);
    setError(null);
    try {
      setPreferences(await setAutoStartServer(enabled));
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setSavingAutoStartServer(false);
    }
  }

  async function changeAutoUpdate(field: "server" | "bootstrapper", enabled: boolean) {
    if (!preferences) return;
    setSavingUpdatePrefs(true);
    setError(null);
    try {
      const next =
        field === "server"
          ? await setAutoUpdatePreferences(enabled, preferences.autoUpdateBootstrapper)
          : await setAutoUpdatePreferences(preferences.autoUpdateServer, enabled);
      setPreferences(next);
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setSavingUpdatePrefs(false);
    }
  }

  async function changeKeepDownloadCache(enabled: boolean) {
    if (!preferences || savingCachePreference) return;
    setSavingCachePreference(true);
    setError(null);
    try {
      setPreferences(await setCachePreferences(enabled));
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setSavingCachePreference(false);
    }
  }

  async function changeLauncherUpdateStartup(enabled: boolean) {
    if (!preferences || savingLauncherUpdatePref) return;
    setSavingLauncherUpdatePref(true);
    setError(null);
    try {
      setPreferences(await setLauncherUpdatePreference(enabled));
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setSavingLauncherUpdatePref(false);
    }
  }

  async function downloadLauncherUpdate() {
    if (launcherDownloadStarting || launcherUpdateLocked) return;
    setLauncherDownloadStarting(true);
    setLauncherApplyNotice(null);
    setError(null);
    try {
      setJob(await startLauncherUpdateDownload());
      revealSettingsTop();
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setLauncherDownloadStarting(false);
    }
  }

  async function installLauncherUpdate() {
    if (applyingLauncherUpdate || launcherUpdateLocked) return;
    setApplyingLauncherUpdate(true);
    setLauncherApplyNotice(null);
    setError(null);
    try {
      const receipt = await applyStagedLauncherUpdate();
      setLauncherApplyNotice(
        `Update helper ${receipt.helperPid} is starting. The launcher will restart; games and OpenWF-Core\\ServerData stay in place.`,
      );
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setApplyingLauncherUpdate(false);
    }
  }

  async function changeUnits(sizeUnit: SizeUnit, speedUnit: SpeedUnit) {
    if (!preferences || savingUnits) return;
    setSavingUnits(true);
    setError(null);
    try {
      const saved = await setDisplayPreferences(sizeUnit, speedUnit);
      setPreferences(saved);
      updateDisplayUnits({ sizeUnit: saved.sizeUnit, speedUnit: saved.speedUnit });
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setSavingUnits(false);
    }
  }

  async function checkUpdatesNow() {
    setUpdatesBusy(true);
    setError(null);
    setUpdateReceipt(null);
    try {
      const receipt = await checkForOpenwfUpdates();
      setUpdateReceipt(receipt);
      onDataChanged();
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setUpdatesBusy(false);
    }
  }

  async function copyDiagnostics() {
    setDiagnosticsBusy("copy");
    setError(null);
    setDiagnosticsNotice(null);
    try {
      const report = await getSupportReport();
      let copied = false;
      if (navigator.clipboard?.writeText) {
        try {
          await navigator.clipboard.writeText(report);
          copied = true;
        } catch {
          // WebView clipboard access can be denied; use the selection fallback below.
        }
      }
      if (!copied) {
        const area = document.createElement("textarea");
        area.value = report;
        area.setAttribute("readonly", "");
        area.style.position = "fixed";
        area.style.opacity = "0";
        document.body.appendChild(area);
        area.select();
        try {
          copied = document.execCommand("copy");
        } catch {
          copied = false;
        } finally {
          document.body.removeChild(area);
        }
      }
      if (!copied) throw new Error("Clipboard access is unavailable in this window.");
      setDiagnosticsNotice("Diagnostics copied to the clipboard.");
    } catch (caught) {
      setError(
        caught instanceof Error && !("code" in caught)
          ? {
              code: "diagnostics_clipboard_failed",
              message: `Could not copy diagnostics to the clipboard: ${caught.message}`,
              detail: null,
              retryable: true,
            }
          : normalizeError(caught),
      );
    } finally {
      setDiagnosticsBusy(null);
    }
  }

  async function saveSupportReport() {
    setDiagnosticsBusy("save");
    setError(null);
    setDiagnosticsNotice(null);
    try {
      const saved = await exportSupportReport();
      if (saved) setDiagnosticsNotice(`Saved the plain-text support report to ${saved}.`);
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setDiagnosticsBusy(null);
    }
  }

  async function checkFirewall() {
    if (firewallInFlightRef.current) return;
    firewallInFlightRef.current = true;
    setFirewallBusy("check");
    setFirewallError(null);
    setFirewallNotice(null);
    try {
      setFirewall(await checkNodeFirewallStatus());
    } catch (caught) {
      setFirewallError(normalizeError(caught));
    } finally {
      firewallInFlightRef.current = false;
      setFirewallBusy(null);
    }
  }

  async function allowFirewall() {
    if (firewallInFlightRef.current) return;
    firewallInFlightRef.current = true;
    setFirewallBusy("allow");
    setFirewallError(null);
    setFirewallNotice(null);
    try {
      const status = await allowNodeInFirewall();
      setFirewall(status);
      setFirewallNotice(
        status.checked && status.privateAllowed && status.publicAllowed && !status.hasBlockRule
          ? "Windows Firewall now allows Node.js on Private and Public networks."
          : "Windows Firewall was updated. Review the status below.",
      );
    } catch (caught) {
      setFirewallError(normalizeError(caught));
      try {
        setFirewall(await checkNodeFirewallStatus());
      } catch {
        // Keep the last known status when Windows Firewall cannot be queried.
      }
    } finally {
      firewallInFlightRef.current = false;
      setFirewallBusy(null);
    }
  }

  async function setupRuntime(replaceInvalid = false) {
    setStartingRuntime(true);
    setError(null);
    try {
      setJob(await startRuntimeSetup(replaceInvalid));
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setStartingRuntime(false);
    }
  }

  async function saveLocation() {
    if (!location) return;
    setSavingLocation(true);
    setError(null);
    try {
      const updated = await setLauncherLocation(locationPath);
      setLocation(updated);
      locationEdited.current = false;
      setLocationPath(updated.pendingRoot ?? updated.savedRoot ?? updated.currentRoot);
    } catch (caught) {
      const normalized = normalizeError(caught);
      if (normalized.code === "launcher_location_requires_elevation" || normalized.requiresElevation === true) {
        setElevationTarget(locationPath.trim());
      } else {
        setError(normalized);
      }
    } finally {
      setSavingLocation(false);
    }
  }

  async function browseLocation() {
    if (!location || pickingFolder) return;
    setPickingFolder(true);
    setError(null);
    try {
      const selected = await pickLauncherFolder(locationPath.trim() || location.currentRoot);
      if (selected !== null) {
        locationEdited.current = true;
        setLocationPath(selected);
      }
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setPickingFolder(false);
    }
  }

  async function restartElevated() {
    setRestartingElevation(true);
    setError(null);
    try {
      await restartAsAdministrator();
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setRestartingElevation(false);
    }
  }

  async function confirmElevatedLocation() {
    if (!elevationTarget) return;
    const target = elevationTarget;
    setRestartingElevation(true);
    setError(null);
    let saved = false;
    try {
      const updated = await setLauncherLocation(target, true);
      saved = true;
      setLocation(updated);
      locationEdited.current = false;
      setLocationPath(updated.pendingRoot ?? updated.savedRoot ?? updated.currentRoot);
      setElevationTarget(null);
      await restartAsAdministrator();
    } catch (caught) {
      if (!saved) setElevationTarget(null);
      setError(normalizeError(caught));
    } finally {
      setRestartingElevation(false);
    }
  }

  async function pause() {
    if (!job) return;
    try {
      setJob(await pauseJob(job.id));
    } catch (caught) {
      setError(normalizeError(caught));
    }
  }

  async function cancelLauncherUpdate() {
    if (!job) return;
    try {
      setJob(await cancelJob(job.id));
    } catch (caught) {
      setError(normalizeError(caught));
    }
  }

  async function resume() {
    if (!job) return;
    if (job.kind === "launcherUpdate") {
      setLauncherDownloadStarting(true);
      setError(null);
      try {
        setJob(await startLauncherUpdateDownload());
        revealSettingsTop();
      } catch (caught) {
        setError(normalizeError(caught));
      } finally {
        setLauncherDownloadStarting(false);
      }
      return;
    }
    if (job.kind !== "runtime") return;
    setStartingRuntime(true);
    setError(null);
    try {
      setJob(await startRuntimeSetup(runtime?.invalidExistingRuntime === true));
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setStartingRuntime(false);
    }
  }

  async function backupData(name: string | null) {
    setDataActionBusy(true);
    setError(null);
    setDataDialogError(null);
    setDataNotice(null);
    try {
      const receipt = await backupPlayerData(name);
      setBackupNaming(false);
      setDataNotice(`Saved “${receipt.name}”.`);
      await reload();
    } catch (caught) {
      setDataDialogError(normalizeError(caught));
    } finally {
      setDataActionBusy(false);
    }
  }

  async function restoreData(snapshot: SavedPlayerData) {
    setDataActionBusy(true);
    setError(null);
    setDataDialogError(null);
    setDataNotice(null);
    try {
      const receipt = await restorePlayerData(snapshot.id);
      setRestoreTarget(null);
      setDataNotice(
        receipt.preserved
          ? `Restored “${receipt.restored.name}”. Your previous data was saved as “${receipt.preserved.name}”.`
          : `Restored “${receipt.restored.name}”.`,
      );
      await reload();
    } catch (caught) {
      setDataDialogError(normalizeError(caught));
    } finally {
      setDataActionBusy(false);
    }
  }

  async function startFresh() {
    setDataActionBusy(true);
    setError(null);
    setDataDialogError(null);
    setDataNotice(null);
    try {
      const receipt = await startFreshPlayerData();
      setFreshDialog(false);
      setDataNotice(
        receipt.preserved
          ? `Fresh player data is ready. Your previous data was saved as “${receipt.preserved.name}”.`
          : "Fresh player data is ready.",
      );
      await reload();
    } catch (caught) {
      setDataDialogError(normalizeError(caught));
    } finally {
      setDataActionBusy(false);
    }
  }

  async function deleteBackup(snapshot: SavedPlayerData) {
    setDataActionBusy(true);
    setError(null);
    setDataDialogError(null);
    setDataNotice(null);
    try {
      const receipt = await trashPlayerData(snapshot.id);
      setDeleteTarget(null);
      setDataNotice(`Permanently deleted the backup “${receipt.trashed.name}”.`);
      await reload();
    } catch (caught) {
      setDataDialogError(normalizeError(caught));
    } finally {
      setDataActionBusy(false);
    }
  }

  async function clearCache(scope: "bases" | "patches") {
    setCacheActionBusy(true);
    setError(null);
    setCacheNotice(null);
    try {
      const receipt = await clearDownloadCache(scope);
      setCacheConfirmScope(null);
      setCacheNotice(
        `Cleared ${formatByteSize(receipt.clearedBytes, displayUnits.sizeUnit)} of cached ${scope === "bases" ? "game bases" : "patch archives"}.`,
      );
      onDataChanged();
    } catch (caught) {
      setCacheConfirmScope(null);
      setError(normalizeError(caught));
      await reload();
    } finally {
      setCacheActionBusy(false);
    }
  }

  const configured = runtime?.packageConfigured === true && runtime.configurationError === null;
  const updateMessages = [updateReceipt?.server?.message, updateReceipt?.bootstrapper?.message].filter(
    (message): message is string => Boolean(message),
  );
  const updateWarnings = (updateReceipt?.warnings ?? []).filter((warning) => !updateMessages.includes(warning));
  const updatesLocked =
    working || updatesBusy || cacheStatus?.jobsActive === true || sessionActive;
  const launcherUpdateLocked =
    sessionActive ||
    cacheStatus?.jobsActive === true ||
    job?.status === "running" ||
    launcherDownloadStarting ||
    applyingLauncherUpdate;
  const launcherUpdateBusy = launcherCheckBusy || launcherDownloadStarting || applyingLauncherUpdate;
  const displayedLauncherVersion = launcherUpdateStatus?.currentVersion || localVersion;

  return (
    <div className="settings-stack">
      <nav className="sub-tabs" role="tablist" aria-label="Settings sections">
        {(
          [
            ["general", "General & Runtime"],
            ["updates", "Updates"],
            ["storage", "Storage & Backups"],
            ["diagnostics", "Diagnostics"],
          ] as const
        ).map(([id, label]) => (
          <button
            type="button"
            key={id}
            id={`settings-tab-${id}`}
            className="sub-tab"
            role="tab"
            aria-selected={settingsSection === id}
            aria-controls={`settings-panel-${id}`}
            onClick={() => setSettingsSection(id)}
          >
            {label}
          </button>
        ))}
      </nav>
      {location?.requiresElevation ? (
        <LauncherElevationBanner
          root={location.pendingRoot ?? location.currentRoot}
          busy={restartingElevation}
          onRestart={() => void restartElevated()}
          onChangeFolder={focusFolderField}
        />
      ) : null}
      {error ? (
        <div className="banner is-error" role="alert">
          <div>
            <strong>
              {error.code.startsWith("administrator_")
                ? "Couldn’t restart as administrator"
                : error.code.startsWith("updates_")
                  ? "Couldn’t check for OpenWF updates"
                  : error.code.startsWith("launcher_update_")
                    ? "Couldn’t update OpenWF-Launcher"
                  : error.code.startsWith("support_report") || error.code.startsWith("diagnostics_")
                    ? "Couldn’t create the support report"
                : error.code.startsWith("cache_")
                  ? "Couldn’t complete cache storage action"
                  : "Couldn’t complete that action"}
            </strong>
            <p>{error.message}</p>
            {error.detail ? (
              <details className="technical">
                <summary>Details</summary>
                <code>{error.detail}</code>
              </details>
            ) : null}
          </div>
          <button type="button" className="button quiet compact" onClick={() => setError(null)}>
            Dismiss
          </button>
        </div>
      ) : null}
      {job ? (
        <JobProgress
          job={job}
          onPause={() => void pause()}
          onResume={
            job.kind === "runtime" || job.kind === "launcherUpdate"
              ? () => void resume()
              : undefined
          }
          onCancel={job.kind === "userImport" || job.kind === "launcherUpdate" ? () => void cancelLauncherUpdate() : undefined}
          onDismiss={dismiss}
        />
      ) : null}

      <div
        className="sub-tab-panel"
        id={`settings-panel-${settingsSection}`}
        role="tabpanel"
        aria-labelledby={`settings-tab-${settingsSection}`}
      >
      {settingsSection === "general" ? (
        <>
      <section className="settings-section" aria-labelledby="folder-setting">
        <h2 id="folder-setting">
          Launcher folder
          <InfoHint
            label="About the launcher folder"
            text="The folder that holds OpenWF games, runtime files, caches, and player data. Changing it never moves existing files."
          />
        </h2>
        {location ? (
          <>
            <div className="setting-block">
              <strong>Current folder</strong>
              <p><code>{location.currentRoot}</code></p>
              <p className="muted">{locationSourceLabel(location.source)}</p>
            </div>
            {location.canChange ? (
              <form
                className="location-form"
                onSubmit={(event) => {
                  event.preventDefault();
                  void saveLocation();
                }}
              >
                <label htmlFor="launcher-folder-input">
                  Use another folder
                </label>
                <div className="location-controls">
                  <input
                    ref={locationInputRef}
                    id="launcher-folder-input"
                    type="text"
                    value={locationPath}
                    spellCheck={false}
                    autoComplete="off"
                    placeholder="E:\OpenWF-Data"
                    disabled={savingLocation || job?.status === "running" || cacheJobsActive}
                    onChange={(event) => {
                      locationEdited.current = true;
                      setLocationPath(event.target.value);
                    }}
                  />
                  <button
                    type="button"
                    className="button secondary folder-picker"
                    aria-label="Browse for folder"
                    title="Browse for folder"
                    disabled={working || savingLocation || pickingFolder || job?.status === "running"}
                    onClick={() => void browseLocation()}
                  >
                    <FolderIcon />
                  </button>
                  <button
                    type="submit"
                    className="button secondary"
                    disabled={
                      working ||
                      !locationPath.trim() ||
                      locationPath.trim() === (location.pendingRoot ?? location.currentRoot)
                    }
                  >
                    {savingLocation ? "Saving…" : "Save folder"}
                  </button>
                </div>
                <p className="muted">
                  Missing folders are created. Existing files are not moved.
                </p>
              </form>
            ) : (
              <p className="muted">
                This copy&apos;s launcher folder is fixed by its environment or portable marker.
              </p>
            )}
            {location.configurationError ? (
              <p className="muted">{location.configurationError}</p>
            ) : null}
            {location.restartRequired && location.pendingRoot && !location.requiresElevation ? (
              <div className="banner is-success" role="status">
                <div>
                  <strong>Restart to use the new folder</strong>
                  <p>
                    OpenWF will use <code>{location.pendingRoot}</code> after restart.
                    {location.existingFilesAtCurrentRoot
                      ? ` Existing files in ${location.currentRoot} stay there.`
                      : ""}
                  </p>
                </div>
              </div>
            ) : null}
          </>
        ) : (
          <p className="muted">Checking launcher folder…</p>
        )}
      </section>

      <section className="settings-section" aria-labelledby="runtime-setting">
        <h2 id="runtime-setting">
          Runtime
        </h2>
        {runtime?.installed ? (
          <div className="setting-row">
            <div>
              <strong>OpenWF runtime is ready</strong>
              <p>Runtime files are intact.</p>
            </div>
            {configured ? (
              <button
                type="button"
                className="button secondary"
                disabled={working}
                onClick={() => void setupRuntime()}
              >
                {runtimeBusy ? "Updating…" : "Replace runtime"}
              </button>
            ) : null}
          </div>
        ) : runtime?.invalidExistingRuntime ? (
          <div className="setting-block">
            <strong>Runtime files need attention</strong>
            <p>
              The existing runtime failed verification. It will not be overwritten automatically.
              Reinstall it to replace the damaged files.
            </p>
            <button
              type="button"
              className="button primary"
              disabled={working || !configured}
              onClick={() => setReinstallRuntimeDialog(true)}
            >
              {runtimeBusy ? "Reinstalling…" : "Reinstall runtime"}
            </button>
            {!configured ? (
              <p className="muted">
                {runtime.configurationError ?? "Runtime setup isn’t available in this build."}
              </p>
            ) : null}
          </div>
        ) : runtime ? (
          <div className="setting-block">
            <p>Install the local runtime before downloading or playing.</p>
            <button
              type="button"
              className="button primary"
              disabled={working || !configured}
              onClick={() => void setupRuntime()}
            >
              {runtimeBusy ? "Installing…" : "Install runtime"}
            </button>
            {!configured ? (
              <p className="muted">
                {runtime.configurationError ?? "Runtime setup isn’t available in this build."}
              </p>
            ) : null}
          </div>
        ) : (
          <p className="muted">Checking runtime…</p>
        )}
      </section>
        </>
      ) : null}

      {settingsSection === "updates" ? (
        <>
          <section className="settings-section" aria-labelledby="component-updates-heading">
            <h2 id="component-updates-heading">Component updates</h2>
            <div className="runtime-update-controls">
              <label className="setting-row toggle-row">
                <span>
                  <strong>
                    Update SpaceNinjaServer on launch
                  </strong>
                  <span>Checks before Play and updates only when the commit changes. Offline launches use local files.</span>
                </span>
                <input
                  type="checkbox"
                  role="switch"
                  checked={preferences?.autoUpdateServer ?? true}
                  disabled={!preferences || savingUpdatePrefs}
                  onChange={(event) => void changeAutoUpdate("server", event.target.checked)}
                />
              </label>
              <label className="setting-row toggle-row">
                <span>
                  <strong>
                    Update Bootstrapper &amp; Hotfix.owf on launch
                  </strong>
                  <span>Updates the DLL and OpenWF\Hotfix.owf when needed. Offline launches use local files.</span>
                </span>
                <input
                  type="checkbox"
                  role="switch"
                  checked={preferences?.autoUpdateBootstrapper ?? true}
                  disabled={!preferences || savingUpdatePrefs}
                  onChange={(event) => void changeAutoUpdate("bootstrapper", event.target.checked)}
                />
              </label>
              <div className="setting-row runtime-update-check">
                <div>
                  <strong>
                    Check for component updates now
                  </strong>
                  <p>Updates cached runtime components and installed builds immediately.</p>
                </div>
                <button
                  type="button"
                  className="button secondary"
                  disabled={updatesLocked}
                  title={
                    sessionActive
                      ? "Stop the OpenWF session first"
                      : cacheStatus?.jobsActive || working
                        ? "Wait for the running job to finish"
                        : undefined
                  }
                  onClick={() => void checkUpdatesNow()}
                >
                  {updatesBusy ? "Checking…" : "Check for updates now"}
                </button>
              </div>
              {updatesLocked ? (
                <p className="muted">
                  {sessionActive
                    ? "Stop the OpenWF session first."
                    : "Available after the running job finishes."}
                </p>
              ) : null}
              {updateReceipt ? (
                <div
                  className={updateWarnings.length > 0 ? "banner is-error" : "banner is-success"}
                  role="status"
                >
                  <div>
                    <strong>
                      {updateWarnings.length > 0
                        ? "Update check finished with notices"
                        : "Component updates checked"}
                    </strong>
                    {updateReceipt.server ? <p><strong>SpaceNinjaServer:</strong> {updateReceipt.server.message}</p> : null}
                    {updateReceipt.bootstrapper ? (
                      <p><strong>Bootstrapper:</strong> {updateReceipt.bootstrapper.message}</p>
                    ) : null}
                    {updateWarnings.length > 0 ? (
                      <ul className="issue-list">
                        {updateWarnings.slice(0, 6).map((warning) => (
                          <li key={warning}>{warning}</li>
                        ))}
                      </ul>
                    ) : null}
                  </div>
                  <button type="button" className="button quiet compact" onClick={() => setUpdateReceipt(null)}>
                    Dismiss
                  </button>
                </div>
              ) : null}
            </div>
          </section>

      <section
        ref={launcherUpdateSectionRef}
        id="launcher-updates-setting"
        className="settings-section launcher-updates-section"
        aria-labelledby="launcher-updates-heading"
        tabIndex={-1}
      >
        <h2 id="launcher-updates-heading">
          Launcher updates
        </h2>
        <div className="launcher-update-meta">
          <div>
            <span>Current version</span>
            <strong>
              {displayedLauncherVersion ? `v${displayedLauncherVersion}` : "Loading…"}
            </strong>
          </div>
          <div>
            <span>Channel</span>
            <strong>Stable</strong>
          </div>
        </div>
        <label className="setting-row toggle-row launcher-update-toggle">
          <span>
            <strong>
              Check for launcher updates on startup
            </strong>
            <span>
              One signed check at startup. Updates are never installed automatically.
            </span>
          </span>
          <input
            type="checkbox"
            role="switch"
            checked={preferences?.checkLauncherUpdatesOnStartup ?? true}
            disabled={!preferences || savingLauncherUpdatePref}
            onChange={(event) => void changeLauncherUpdateStartup(event.target.checked)}
          />
        </label>
        <div className="launcher-update-toolbar">
          <button
            type="button"
            className="button secondary"
            disabled={
              launcherUpdateBusy ||
              (job?.kind === "launcherUpdate" && job.status === "running")
            }
            onClick={() => void refreshLauncherUpdate()}
          >
            {launcherCheckBusy ? "Checking for updates…" : "Check for updates"}
          </button>
          <p className="muted">
            Signed GitHub Releases check with a short timeout.
          </p>
        </div>
        <div
          className={`launcher-update-status ${
            isLauncherManifestNotPublished(launcherUpdateStatus)
              ? "is-not-published"
              : `is-${launcherUpdateStatus?.state ?? "idle"}`
          }`}
          role="status"
          aria-live="polite"
        >
          <span className="update-state-chip">
            {launcherCheckBusy
              ? "Checking"
              : isLauncherManifestNotPublished(launcherUpdateStatus)
                ? "Not published yet"
                : launcherUpdateStateLabel(launcherUpdateStatus?.state ?? null)}
          </span>
          <p>
            {launcherUpdateStatus?.message ??
              "Not checked yet. Use Check for updates."}
          </p>
        </div>
        {launcherUpdateStatus?.lastRollbackNotice ? (
          <div className="launcher-update-rollback" role="alert">
            <strong>Previous launcher update failed and was rolled back</strong>
            <p>{launcherUpdateStatus.lastRollbackNotice.message}</p>
            <p>
              Local log: <code>{launcherUpdateStatus.lastRollbackNotice.logPath}</code>
            </p>
          </div>
        ) : null}
        {launcherUpdateStatus?.state === "updateAvailable" && launcherUpdateStatus.offer ? (
          <div className="launcher-update-offer">
            <div className="launcher-update-offer-heading">
              <div>
                <h3>OpenWF-Launcher v{launcherUpdateStatus.offer.version}</h3>
              </div>
              <span className="launcher-update-size">
                {formatByteSize(launcherUpdateStatus.offer.sizeBytes, displayUnits.sizeUnit)}
              </span>
            </div>
            <p className="launcher-update-asset">
              {launcherUpdateStatus.offer.assetName}
              <span aria-hidden="true"> · </span>
              Published {formatPublishedAt(launcherUpdateStatus.offer.publishedAt)}
            </p>
            <div className="launcher-update-release-notes">
              <h4>Release notes</h4>
              <p>
                {launcherUpdateStatus.offer.releaseNotes ||
                  "This release did not include written release notes."}
              </p>
            </div>
            <div className="launcher-update-offer-actions">
              {launcherUpdateStatus.stagedReady ? (
                <button
                  type="button"
                  className="button primary"
                  disabled={launcherUpdateLocked}
                  onClick={() => void installLauncherUpdate()}
                >
                  {applyingLauncherUpdate ? "Preparing restart…" : "Install update & restart"}
                </button>
              ) : (
                <button
                  type="button"
                  className="button primary"
                  disabled={launcherUpdateLocked}
                  onClick={() => void downloadLauncherUpdate()}
                >
                  {launcherDownloadStarting
                    ? "Starting download…"
                    : job?.kind === "launcherUpdate" && job.status === "running"
                      ? "Downloading update…"
                      : "Download update"}
                </button>
              )}
              <p className="muted">
                {launcherUpdateStatus.stagedReady
                  ? "Verified again. Only the launcher executable is replaced."
                  : "Downloads to Launcher\\cache\\updates, then verifies the signature before installation."}
              </p>
            </div>
            {launcherUpdateLocked ? (
              <p className="muted launcher-update-lock">
                {sessionActive
                  ? "Stop the OpenWF session before updating the launcher."
                  : "Wait for the running job to finish before updating the launcher."}
              </p>
            ) : null}
            {launcherApplyNotice ? (
              <p className="launcher-update-apply-notice" role="status">
                {launcherApplyNotice}
              </p>
            ) : null}
          </div>
        ) : null}
      </section>
        </>
      ) : null}

      {settingsSection === "general" ? (
        <>
      <section className="settings-section" aria-labelledby="server-launch-setting">
        <h2 id="server-launch-setting">
          Local server
        </h2>
        <label className="setting-row toggle-row">
          <span>
            <strong>
              Auto-start local SpaceNinjaServer
            </strong>
            <span>
              Start the bundled local SpaceNinjaServer automatically when launching a game. Turn off
              if you run your own server or connect to a remote server in Client Config.json.
            </span>
          </span>
          <input
            type="checkbox"
            role="switch"
            checked={preferences?.autoStartServer ?? true}
            disabled={!preferences || savingAutoStartServer}
            onChange={(event) => void changeAutoStartServer(event.target.checked)}
          />
        </label>
        <label className="setting-row toggle-row">
          <span>
            <strong>
              Show server console
            </strong>
            <span>Opens a separate window while you play. Takes effect on the next launch.</span>
          </span>
          <input
            type="checkbox"
            role="switch"
            checked={preferences?.keepServerConsoleOpen ?? false}
            disabled={
              !preferences || savingConsole || working || preferences.autoStartServer === false
            }
            onChange={(event) => void changeConsole(event.target.checked)}
          />
        </label>
        {preferences?.autoStartServer === false ? (
          <p className="muted">
            Applies when local SpaceNinjaServer auto-start is enabled.
          </p>
        ) : null}
      </section>

      <section className="settings-section" aria-labelledby="units-setting">
        <h2 id="units-setting">
          Units
          <InfoHint
            label="About display units"
            text="Choose how OpenWF displays download sizes, transfer speeds, cache sizes, and saved player data."
          />
        </h2>
        <p>Used for download progress, cache sizes, and saved player data.</p>
        <div className="unit-preference-list">
          <div className="setting-row unit-setting-row">
            <div>
              <strong>
                Size units
              </strong>
              <p>Decimal is 1000-based; binary is 1024-based.</p>
            </div>
            <div className="unit-selector" role="group" aria-label="Size units">
              <button
                type="button"
                className="unit-option"
                aria-pressed={(preferences?.sizeUnit ?? "decimal") === "decimal"}
                disabled={!preferences || savingUnits}
                onClick={() => void changeUnits("decimal", preferences?.speedUnit ?? "MBps")}
              >
                GB / MB
              </button>
              <button
                type="button"
                className="unit-option"
                aria-pressed={preferences?.sizeUnit === "binary"}
                disabled={!preferences || savingUnits}
                onClick={() => void changeUnits("binary", preferences?.speedUnit ?? "MBps")}
              >
                GiB / MiB
              </button>
            </div>
          </div>
          <div className="setting-row unit-setting-row">
            <div>
              <strong>
                Speed units
              </strong>
              <p>Megabits use decimal bits (Mbps).</p>
            </div>
            <div className="unit-selector" role="group" aria-label="Speed units">
              <button
                type="button"
                className="unit-option"
                aria-pressed={(preferences?.speedUnit ?? "MBps") === "MBps"}
                disabled={!preferences || savingUnits}
                onClick={() => void changeUnits(preferences?.sizeUnit ?? "decimal", "MBps")}
              >
                {preferences?.sizeUnit === "binary" ? "MiB/s" : "MB/s"}
              </button>
              <button
                type="button"
                className="unit-option"
                aria-pressed={preferences?.speedUnit === "Mbps"}
                disabled={!preferences || savingUnits}
                onClick={() => void changeUnits(preferences?.sizeUnit ?? "decimal", "Mbps")}
              >
                Mbps
              </button>
            </div>
          </div>
        </div>
      </section>
        </>
      ) : null}

      {settingsSection === "storage" ? (
        <>
      <section className="settings-section" aria-labelledby="cache-setting">
        <h2 id="cache-setting">
          Storage &amp; caches
        </h2>
        <p>
          Cached bases and patches avoid repeat downloads when switching builds.
        </p>
        <label className="setting-row toggle-row">
          <span>
            <strong>Keep downloaded game cache</strong>
            <span>
              Keep downloaded Steam base files and patch archives after installing so reinstalling or
              switching update patches is faster. Off by default to save disk space.
            </span>
          </span>
          <input
            type="checkbox"
            role="switch"
            checked={preferences?.keepDownloadCache ?? false}
            disabled={!preferences || savingCachePreference}
            onChange={(event) => void changeKeepDownloadCache(event.target.checked)}
          />
        </label>
        <div className="cache-list">
          <div className="cache-row">
            <div className="cache-summary">
              <strong>
                Cached game bases
              </strong>
              <span className="cache-size">
                {cacheStatus
                  ? formatByteSize(cacheStatus.bases.bytes, displayUnits.sizeUnit)
                  : "Checking…"}
              </span>
              <span className="cache-items">
                {cacheStatus
                  ? `${cacheStatus.bases.items.toLocaleString()} ${cacheStatus.bases.items === 1 ? "file" : "files"}`
                  : "Reading cache usage"}
              </span>
            </div>
            <button
              type="button"
              className="button secondary"
              disabled={!cacheStatus || cacheStatus.bases.bytes === 0 || cacheLocked}
              title={
                cacheStatus?.jobsActive
                  ? "Wait for the running job to finish"
                  : cacheStatus?.sessionActive
                    ? "Stop the OpenWF session first"
                    : cacheStatus && cacheStatus.bases.bytes === 0
                      ? "No cached game bases to clear"
                      : undefined
              }
              onClick={() => setCacheConfirmScope("bases")}
            >
              Clear base cache
            </button>
          </div>
          <div className="cache-row">
            <div className="cache-summary">
              <strong>
                Cached patch archives
              </strong>
              <span className="cache-size">
                {cacheStatus
                  ? formatByteSize(cacheStatus.patches.bytes, displayUnits.sizeUnit)
                  : "Checking…"}
              </span>
              <span className="cache-items">
                {cacheStatus
                  ? `${cacheStatus.patches.items.toLocaleString()} ${cacheStatus.patches.items === 1 ? "file" : "files"}`
                  : "Reading cache usage"}
              </span>
            </div>
            <button
              type="button"
              className="button secondary"
              disabled={!cacheStatus || cacheStatus.patches.bytes === 0 || cacheLocked}
              title={
                cacheStatus?.jobsActive
                  ? "Wait for the running job to finish"
                  : cacheStatus?.sessionActive
                    ? "Stop the OpenWF session first"
                    : cacheStatus && cacheStatus.patches.bytes === 0
                      ? "No cached patch archives to clear"
                      : undefined
              }
              onClick={() => setCacheConfirmScope("patches")}
            >
              Clear patch cache
            </button>
          </div>
        </div>
        {cacheStatus?.jobsActive || cacheStatus?.sessionActive ? (
          <p className="muted">Available after jobs and sessions stop.</p>
        ) : null}
        {cacheNotice ? (
          <p className="success-text" role="status">
            {cacheNotice}
          </p>
        ) : null}
      </section>

      <section className="settings-section" aria-labelledby="data-setting">
        <h2 id="data-setting">
          Player data
        </h2>
        <p>
          Profiles and progress stay separate from game installs.
        </p>
        <div className="setting-row">
          <div>
            <strong>
              Active player data
            </strong>
            <p>
              {dataStatus?.active
                ? `Version ${dataStatus.active.newestVersion} · Last used ${formatSavedTime(dataStatus.active.lastUsedAtMs)}`
                : "Not used yet"}
            </p>
          </div>
          <div className="data-actions">
            <button
              type="button"
              className="button secondary"
              disabled={playerDataLocked}
              onClick={() => {
                setDataDialogError(null);
                setBackupNaming(true);
              }}
            >
              Back up now
            </button>
            <button
              type="button"
              className="button secondary"
              disabled={playerDataLocked}
              onClick={() => {
                setDataDialogError(null);
                setFreshDialog(true);
              }}
            >
              Start fresh player data
            </button>
          </div>
        </div>
        {dataNotice ? (
          <p className="success-text" role="status">
            {dataNotice}
          </p>
        ) : null}
        <div className="saved-data">
          <h3>
            Saved player data
          </h3>
          {!dataStatus?.saved.length ? (
            <p className="muted">No saved backups yet.</p>
          ) : (
            <div className="snapshot-list">
              {dataStatus.saved.map((snapshot) => (
                <div className="snapshot-row" key={snapshot.id}>
                  <div>
                    <strong>{snapshot.name}</strong>
                    <p>
                      Version {snapshot.newestVersion ?? "Not used yet"} · Created {formatSavedTime(snapshot.createdAtMs)} ·{" "}
                      {formatByteSize(snapshot.bytes, displayUnits.sizeUnit)}
                    </p>
                  </div>
                  <div className="data-actions">
                    <button
                      type="button"
                      className="button secondary compact"
                      disabled={playerDataLocked}
                      onClick={() => {
                        setDataDialogError(null);
                        setRestoreTarget(snapshot);
                      }}
                    >
                      Restore
                    </button>
                    <button
                      type="button"
                      className="button quiet compact danger-text"
                      disabled={playerDataLocked}
                      onClick={() => {
                        setDataDialogError(null);
                        setDeleteTarget(snapshot);
                      }}
                    >
                      Delete backup
                    </button>
                  </div>
                </div>
              ))}
            </div>
          )}
          {dataStatus?.warnings.length ? (
            <ul className="issue-list" role="status" aria-label="Saved backup warnings">
              {dataStatus.warnings.map((warning) => (
                <li key={warning}>{warning}</li>
              ))}
            </ul>
          ) : null}
        </div>
        {playerData?.legacyDatabasePresent && !playerData.dataInitialized ? (
          <p className="muted">Existing data moves to the separate data folder on next launch.</p>
        ) : null}
        {playerData ? (
          <details className="technical">
            <summary>Storage details</summary>
            <dl className="technical-list">
              <dt>Player database</dt>
              <dd><code>{playerData.databaseDirectory}</code></dd>
              <dt>Game files</dt>
              <dd><code>{playerData.dataDirectory.replace(/OpenWF-Core[\\/]+ServerData[\\/]?$/i, "Games")}</code></dd>
            </dl>
          </details>
        ) : null}
      </section>
        </>
      ) : null}

      {settingsSection === "diagnostics" ? (
        <>
      <section className="settings-section" aria-labelledby="diagnostics-setting">
        <h2 id="diagnostics-setting">
          Diagnostics &amp; logs
        </h2>
        <p>
          Plain-text report with launcher, runtime, builds, ports, and recent logs.
        </p>
        <div className="diagnostics-actions">
          <span className="diagnostics-action">
            <button
              type="button"
              className="button secondary"
              disabled={diagnosticsBusy !== null}
              onClick={() => void copyDiagnostics()}
            >
              {diagnosticsBusy === "copy" ? "Copying…" : "Copy diagnostics"}
            </button>
          </span>
          <span className="diagnostics-action">
            <button
              type="button"
              className="button secondary"
              disabled={diagnosticsBusy !== null}
              onClick={() => void saveSupportReport()}
            >
              {diagnosticsBusy === "save" ? "Saving…" : "Save support report (.txt)"}
            </button>
          </span>
        </div>
        {diagnosticsNotice ? (
          <p className="success-text" role="status">
            {diagnosticsNotice}
          </p>
        ) : null}
      </section>
      <section className="settings-section" aria-labelledby="firewall-setting">
        <h2 id="firewall-setting">Windows Firewall (Node.js)</h2>
        <p>
          Lets friends on your LAN or VPN reach SpaceNinjaServer. Checking is read-only; allowing
          Node.js asks Windows for administrator permission.
        </p>
        <div className="diagnostics-actions">
          <span className="diagnostics-action">
            <button
              type="button"
              className="button secondary"
              disabled={runtime?.installed !== true || firewallBusy !== null}
              onClick={() => void checkFirewall()}
            >
              {firewallBusy === "check" ? "Checking…" : "Check firewall"}
            </button>
          </span>
          {firewall &&
          firewall.runtimeInstalled &&
          (!firewall.privateAllowed || !firewall.publicAllowed || firewall.hasBlockRule) ? (
            <span className="diagnostics-action">
              <button
                type="button"
                className="button primary"
                disabled={firewallBusy !== null}
                onClick={() => void allowFirewall()}
              >
                {firewallBusy === "allow"
                  ? "Waiting for Windows…"
                  : "Allow Node.js (Private & Public)"}
              </button>
            </span>
          ) : null}
        </div>
        {runtime?.installed !== true ? (
          <p className="config-help">
            Install the OpenWF runtime first to check or allow the bundled Node.js executable.
          </p>
        ) : null}
        {firewall ? (
          <div className="firewall-status" role="status">
            {firewall.runtimeInstalled && firewall.checked ? (
              <div className="firewall-profiles" aria-label="Windows Firewall profile status">
                <span
                  className={`firewall-profile ${firewall.privateAllowed ? "is-allowed" : "is-blocked"}`}
                >
                  <strong>Private</strong>
                  <span>
                    {firewall.privateAllowed
                      ? "Allowed"
                      : firewall.hasBlockRule
                        ? "Blocked"
                        : "Not allowed"}
                  </span>
                </span>
                <span
                  className={`firewall-profile ${firewall.publicAllowed ? "is-allowed" : "is-blocked"}`}
                >
                  <strong>Public</strong>
                  <span>
                    {firewall.publicAllowed
                      ? "Allowed"
                      : firewall.hasBlockRule
                        ? "Blocked"
                        : "Not allowed"}
                  </span>
                </span>
              </div>
            ) : null}
            <p className="config-help">{firewall.summary}</p>
            {firewall.hasBlockRule ? (
              <p className="firewall-warning" role="alert">
                An inbound Block rule for this Node.js copy overrides allow rules. Click Allow
                Node.js to replace it.
              </p>
            ) : null}
          </div>
        ) : (
          <p className="config-help">Firewall status has not been checked yet.</p>
        )}
        {firewallError ? (
          <p className="firewall-error" role="alert">
            {firewallError.message}
          </p>
        ) : null}
        {firewallNotice ? (
          <p className="success-text" role="status">
            {firewallNotice}
          </p>
        ) : null}
      </section>
        </>
      ) : null}
      </div>

      {cacheConfirmScope && cacheStatus ? (
        <CacheClearDialog
          scope={cacheConfirmScope}
          usage={cacheStatus[cacheConfirmScope]}
          sizeUnit={displayUnits.sizeUnit}
          busy={cacheActionBusy}
          onCancel={() => setCacheConfirmScope(null)}
          onConfirm={() => void clearCache(cacheConfirmScope)}
        />
      ) : null}
      {backupNaming ? (
        <BackupNameDialog
          defaultName={dataStatus?.active ? `Player data · ${dataStatus.active.newestVersion}` : "Unused player data"}
          busy={dataActionBusy}
          actionBusy={playerDataLocked}
          error={dataDialogError}
          onCancel={() => {
            setDataDialogError(null);
            setBackupNaming(false);
          }}
          onSubmit={(name) => void backupData(name)}
        />
      ) : null}
      {restoreTarget ? (
        <RestoreDataDialog
          snapshot={restoreTarget}
          busy={dataActionBusy}
          actionBusy={playerDataLocked}
          error={dataDialogError}
          onCancel={() => {
            setDataDialogError(null);
            setRestoreTarget(null);
          }}
          onConfirm={() => void restoreData(restoreTarget)}
        />
      ) : null}
      {deleteTarget ? (
        <DeleteBackupDialog
          snapshot={deleteTarget}
          busy={dataActionBusy}
          actionBusy={playerDataLocked}
          error={dataDialogError}
          onCancel={() => {
            setDataDialogError(null);
            setDeleteTarget(null);
          }}
          onConfirm={() => void deleteBackup(deleteTarget)}
        />
      ) : null}
      {freshDialog ? (
        <FreshDataDialog
          busy={dataActionBusy}
          actionBusy={playerDataLocked}
          error={dataDialogError}
          onCancel={() => {
            setDataDialogError(null);
            setFreshDialog(false);
          }}
          onConfirm={() => void startFresh()}
        />
      ) : null}
      {reinstallRuntimeDialog ? (
        <ReinstallRuntimeDialog
          busy={startingRuntime}
          onCancel={() => setReinstallRuntimeDialog(false)}
          onConfirm={() => {
            setReinstallRuntimeDialog(false);
            void setupRuntime(true);
          }}
        />
      ) : null}
      {elevationTarget ? (
        <ElevationConfirmDialog
          path={elevationTarget}
          busy={restartingElevation}
          onCancel={() => setElevationTarget(null)}
          onConfirm={() => void confirmElevatedLocation()}
        />
      ) : null}
    </div>
  );
}

function ReinstallRuntimeDialog({
  busy,
  onCancel,
  onConfirm,
}: {
  busy: boolean;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const cancelRef = useRef<HTMLButtonElement>(null);
  return (
    <ModalDialog
      role="alertdialog"
      labelledBy="reinstall-runtime-title"
      initialFocusRef={cancelRef}
      onClose={onCancel}
      closeDisabled={busy}
    >
      <h2 id="reinstall-runtime-title">Reinstall the runtime?</h2>
      <p>
        The damaged runtime, setup tools, and notices will be replaced with a freshly verified
        copy. Temporary rollback files are deleted after the new runtime passes verification.
      </p>
      <p className="dialog-note">
        Your OpenWF-Core\ServerData, installed builds, caches, and backups are preserved.
      </p>
      <div className="dialog-actions">
        <button ref={cancelRef} type="button" className="button secondary" disabled={busy} onClick={onCancel}>
          Cancel
        </button>
        <button type="button" className="button danger" disabled={busy} onClick={onConfirm}>
          {busy ? "Reinstalling…" : "Reinstall runtime"}
        </button>
      </div>
    </ModalDialog>
  );
}

function CacheClearDialog({
  scope,
  usage,
  sizeUnit,
  busy,
  onCancel,
  onConfirm,
}: {
  scope: Exclude<CacheClearScope, "all">;
  usage: CacheUsage;
  sizeUnit: SizeUnit;
  busy: boolean;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const bases = scope === "bases";
  const actionLabel = bases ? "Clear base cache" : "Clear patch cache";
  return (
    <ModalDialog
      role="alertdialog"
      labelledBy="cache-dialog-title"
      onClose={onCancel}
      closeDisabled={busy}
    >
      <h2 id="cache-dialog-title">{bases ? "Clear base cache?" : "Clear patch cache?"}</h2>
      <p>
        This permanently removes{" "}
        <strong>{formatByteSize(usage.bytes, sizeUnit)}</strong> of cached{" "}
        {bases ? "game bases and temporary base downloads" : "patch archives and temporary WIM files"}.
      </p>
      <p>
        {bases
          ? "Games already installed stay playable, but preparing them again may download their base again."
          : "Saved install plans that need these patch files are removed too. Games already installed stay playable."}
      </p>
      <p className="dialog-note">
        Installed games, player data, backups, the runtime, setup tools, and notices are not changed.
      </p>
      <div className="dialog-actions">
        <button type="button" className="button secondary" disabled={busy} onClick={onCancel}>
          Cancel
        </button>
        <button type="button" className="button danger" disabled={busy} onClick={onConfirm}>
          {busy ? (bases ? "Clearing bases…" : "Clearing patches…") : actionLabel}
        </button>
      </div>
    </ModalDialog>
  );
}
