import { useCallback, useEffect, useRef, useState } from "react";

import {
  type CatalogEntry,
  type CommandError,
  type ExistingDatabaseCandidate,
  type ExistingGameCandidate,
  type InstallCandidate,
  type InstalledInstance,
  type InstalledVerification,
  type JobView,
  type LauncherLocationView,
  type LiveGuardView,
  type LocalWebUiTarget,
  type PlayerDataChoice,
  type PlayerDataCompatibility,
  type QuickRepairReceipt,
  type RuntimeSetupStatus,
  type SessionStatus,
  type SessionView,
  type WindowsPrerequisiteStatus,
  cancelJob,
  checkWindowsPrerequisites,
  checkLiveWarframe,
  getCacheStorageStatus,
  getLauncherLocation,
  getPlayerDataCompatibility,
  getPreferences,
  getRuntimeSetupStatus,
  importPlayerDataDatabase,
  inspectExistingDatabaseFolder,
  inspectExistingGameFolder,
  installOptionalBuildPatch,
  installWindowsPrerequisites,
  launchInstance,
  listInstallPlans,
  listInstalled,
  normalizeError,
  openInstanceFolder,
  openLocalWebUi,
  pauseJob,
  pickExistingDatabaseFolder,
  pickUserInstallFolder,
  quickRepairInstance,
  removeInstalled,
  restartAsAdministrator,
  sessionStatus,
  startServerOnly,
  startExistingGameImport,
  startInstall,
  startPrepare,
  stopGameKeepServer,
  stopSession,
  switchToFreeServerPorts,
  verifyInstalledFiles,
} from "../api";
import {
  missingPrerequisiteIdsFor,
  missingPrerequisiteNamesFor,
  prerequisiteInstallButtonLabel,
} from "../prerequisiteDisplay";
import { formatByteSize } from "../units";
import { useDisplayUnits } from "../useDisplayUnits";
import { useTrackedJob } from "../useTrackedJob";
import { ChatServerDialog } from "./ChatServerDialog";
import { JobProgress } from "./JobProgress";
import { LauncherElevationBanner } from "./LauncherElevation";
import { ModalDialog } from "./ModalDialog";
import { PlayerDataDialog } from "./PlayerDataDialog";

function errorTitle(error: CommandError): string {
  if (error.code === "runtime_not_ready") return "Finish OpenWF setup first";
  if (error.code === "vc_redist_missing") return "Windows runtimes are required";
  if (error.code === "vc_redist_check_failed") return "Couldn’t check required Windows runtimes";
  if (
    error.code === "windows_prerequisite_cancelled" ||
    error.code === "vc_redist_cancelled"
  ) {
    return "Runtime installation was cancelled";
  }
  if (
    error.code.startsWith("windows_prerequisite_") ||
    error.code.startsWith("vc_redist_")
  ) {
    return "Couldn’t install required Windows runtimes";
  }
  if (error.code.startsWith("optional_patch_")) return "Couldn’t install the English patch";
  if (error.code.startsWith("existing_game_")) return "Couldn’t import the existing game";
  if (error.code.startsWith("user_import_") || error.code.startsWith("user_install_")) {
    return "Couldn’t import the downloaded folder";
  }
  if (error.code === "chat_server_required") return "Chat server recommended";
  if (error.code === "live_warframe_running") return "Close Warframe before launching OpenWF";
  if (error.code === "server_port_in_use") return "A server port is already in use";
  if (
    error.code === "folder_open_failed" ||
    error.code === "instance_not_found" ||
    error.code === "instance_inspect_failed" ||
    error.code === "invalid_instance_id" ||
    error.code === "installed_manifest_invalid" ||
    error.code === "instance_folder_task_failed"
  ) {
    return "Couldn’t open the game folder";
  }
  if (error.code === "build_not_installed") return "Couldn’t uninstall the game";
  if (error.code === "player_data_backup_failed" || error.code === "player_data_in_use") {
    return "Couldn’t back up player data";
  }
  if (error.code.startsWith("player_data_state") || error.code === "player_data_version_invalid") {
    return "Couldn’t check player-data compatibility";
  }
  if (error.code.startsWith("remove_")) return "Couldn’t uninstall the game";
  if (error.code.startsWith("verify_")) return "Couldn’t verify the game files";
  if (error.code.startsWith("repair_")) return "Couldn’t run Quick Repair";
  if (
    error.code.startsWith("prepare_") ||
    error.code.startsWith("base_") ||
    error.code.startsWith("patch_") ||
    error.code.startsWith("download_") ||
    error.code.startsWith("jobs_busy")
  ) {
    return "Couldn’t start the download";
  }
  if (error.code.startsWith("install_")) return "Couldn’t install the game";
  if (error.code.startsWith("administrator_")) return "Couldn’t restart as administrator";
  if (error.code.includes("webui") || error.code === "invalid_server_config") {
    return "Couldn’t open the WebUI";
  }
  return "Couldn’t start OpenWF";
}

function buildKindLabel(catalogId: string): string {
  if (catalogId.startsWith("steam:")) return "Steam release";
  if (catalogId.startsWith("patch:")) return "Update patch";
  if (catalogId.startsWith("user:")) return "User installation";
  if (catalogId === "") return "Legacy build";
  return "Archived build";
}

function catalogKindOrder(kind: CatalogEntry["kind"]): number {
  switch (kind) {
    case "updatePatch":
      return 0;
    case "steamRelease":
      return 1;
    case "userInstallation":
      return 2;
    case "cafeRelease":
      return 3;
    default:
      return 4;
  }
}

function normalizedComparableVersion(text: string): string | null {
  const trimmed = text.trim();
  if (!/^\d+(?:\.\d+)*$/.test(trimmed)) return null;
  const parts = trimmed.split(".").map((part) => Number(part));
  if (parts.some((part) => !Number.isSafeInteger(part))) return null;
  while (parts.length > 1 && parts[parts.length - 1] === 0) parts.pop();
  return parts.join(".");
}

function catalogVersionsMatch(left: string, right: string): boolean {
  const leftTrimmed = left.trim();
  const rightTrimmed = right.trim();
  if (leftTrimmed === "" || rightTrimmed === "") return false;
  if (leftTrimmed.toLowerCase() === rightTrimmed.toLowerCase()) return true;
  const normalizedLeft = normalizedComparableVersion(leftTrimmed);
  return (
    normalizedLeft !== null &&
    normalizedLeft === normalizedComparableVersion(rightTrimmed)
  );
}

function findVersionTextCatalogEntry(
  version: string,
  entries: readonly CatalogEntry[],
): CatalogEntry | null {
  const target = version.trim();
  if (!target) return null;
  const matches = entries.filter((entry) => catalogVersionsMatch(target, entry.versionText));
  matches.sort((left, right) => {
    const leftExact = left.versionRelation === "exact" ? 0 : 1;
    const rightExact = right.versionRelation === "exact" ? 0 : 1;
    return (
      leftExact - rightExact ||
      catalogKindOrder(left.kind) - catalogKindOrder(right.kind) ||
      (left.stableId < right.stableId ? -1 : left.stableId > right.stableId ? 1 : 0)
    );
  });
  return matches[0] ?? null;
}

interface ExistingCatalogMatch {
  stableId: string;
  title: string;
  versionText: string;
}

function matchExistingDialogCatalog(
  candidate: ExistingGameCandidate,
  versionLabel: string,
  catalogEntries: readonly CatalogEntry[],
  catalogTitles: ReadonlyMap<string, string>,
): ExistingCatalogMatch | null {
  const trimmed = versionLabel.trim();
  if (!trimmed) return null;
  if (
    candidate.matchedCatalogId &&
    catalogVersionsMatch(trimmed, candidate.detectedVersion)
  ) {
    const entry = catalogEntries.find((item) => item.stableId === candidate.matchedCatalogId);
    return {
      stableId: candidate.matchedCatalogId,
      title:
        entry?.title ??
        catalogTitles.get(candidate.matchedCatalogId) ??
        candidate.detectedVersion,
      versionText: entry?.versionText ?? candidate.detectedVersion,
    };
  }
  const entry = findVersionTextCatalogEntry(trimmed, catalogEntries);
  return entry
    ? { stableId: entry.stableId, title: entry.title, versionText: entry.versionText }
    : null;
}

function formatDatabaseTime(value: number): string {
  return new Intl.DateTimeFormat(undefined, {
    dateStyle: "medium",
    timeStyle: "short",
  }).format(value);
}

export function PlayView({
  active,
  refreshKey,
  onOpenSettings,
  onOpenSettingsFolder,
  onOpenStorage,
  onOpenConfig,
  onOpenVersions,
  onDataChanged,
  catalogTitles,
  catalogEntries,
  incomingJob = null,
  incomingAutoInstall = false,
}: {
  active: boolean;
  refreshKey: number;
  onOpenSettings: () => void;
  onOpenSettingsFolder?: () => void;
  onOpenStorage: () => void;
  onOpenConfig: () => void;
  onOpenVersions: () => void;
  onDataChanged: () => void;
  catalogTitles: ReadonlyMap<string, string>;
  catalogEntries: readonly CatalogEntry[];
  incomingJob?: JobView | null;
  incomingAutoInstall?: boolean;
}) {
  const displayUnits = useDisplayUnits();
  const [games, setGames] = useState<InstalledInstance[]>([]);
  const [candidates, setCandidates] = useState<InstallCandidate[]>([]);
  const [runtime, setRuntime] = useState<RuntimeSetupStatus | null>(null);
  const [autoStartServer, setAutoStartServer] = useState(true);
  const [prerequisiteStatus, setPrerequisiteStatus] =
    useState<WindowsPrerequisiteStatus | null>(null);
  const [installingPrerequisites, setInstallingPrerequisites] = useState(false);
  const [location, setLocation] = useState<LauncherLocationView | null>(null);
  const [session, setSession] = useState<SessionStatus>({ running: false, session: null });
  const [liveGuard, setLiveGuard] = useState<LiveGuardView | null>(null);
  const [liveGuardError, setLiveGuardError] = useState<CommandError | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [restartingAdmin, setRestartingAdmin] = useState(false);
  const [webUiBusy, setWebUiBusy] = useState<LocalWebUiTarget | null>(null);
  const [error, setError] = useState<CommandError | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [keptBaseCacheBytes, setKeptBaseCacheBytes] = useState<number | null>(null);
  const [pendingDowngrade, setPendingDowngrade] = useState<{
    instanceId: string;
    compatibility: PlayerDataCompatibility;
  } | null>(null);
  const [pendingChatServer, setPendingChatServer] = useState<{
    instanceId: string;
    version: string;
    choice: PlayerDataChoice | null;
    message: string;
  } | null>(null);
  const [portRetry, setPortRetry] = useState<{
    instanceId: string;
    version: string;
    choice: PlayerDataChoice | null;
    acknowledgeChat: boolean;
  } | null>(null);
  const [pendingRemove, setPendingRemove] = useState<InstalledInstance | null>(null);
  const [uninstallError, setUninstallError] = useState<CommandError | null>(null);
  const [existingGameDialog, setExistingGameDialog] = useState<{
    candidates: ExistingGameCandidate[];
    selectedIndex: number;
    versionLabel: string;
    importDatabase: boolean;
    databaseCandidates: ExistingDatabaseCandidate[];
    databaseSelectedIndex: number;
  } | null>(null);
  const [existingGameError, setExistingGameError] = useState<CommandError | null>(null);
  const [existingDatabaseError, setExistingDatabaseError] = useState<CommandError | null>(
    null,
  );
  const [existingDatabasePicking, setExistingDatabasePicking] = useState(false);
  const [existingGameSubmitting, setExistingGameSubmitting] = useState(false);
  const [verification, setVerification] = useState<{
    version: string;
    result: InstalledVerification;
  } | null>(null);
  const [repairResult, setRepairResult] = useState<{
    version: string;
    result: QuickRepairReceipt;
  } | null>(null);
  const mountedRef = useRef(true);
  const reloadRequestRef = useRef(0);
  const liveCheckInFlightRef = useRef(false);
  const lastJobStateRef = useRef<{ id: string; status: string } | null>(null);
  const cacheNoticeRequestRef = useRef(0);
  const keptBaseCacheBytesRef = useRef<number | null>(null);

  const updateKeptBaseCacheBytes = useCallback((bytes: number | null) => {
    keptBaseCacheBytesRef.current = bytes;
    setKeptBaseCacheBytes(bytes);
  }, []);

  const refreshKeptBaseCacheNotice = useCallback(async () => {
    const request = ++cacheNoticeRequestRef.current;
    try {
      const [preferences, status] = await Promise.all([
        getPreferences(),
        getCacheStorageStatus(),
      ]);
      if (!mountedRef.current || request !== cacheNoticeRequestRef.current) return;
      const keptBytes = status.bases.bytes + status.patches.bytes;
      updateKeptBaseCacheBytes(
        preferences.keepDownloadCache === true && keptBytes > 0 ? keptBytes : null,
      );
    } catch {
      // Only show the kept-cache notice when both preference and cache usage are confirmed.
      if (mountedRef.current && request === cacheNoticeRequestRef.current) {
        updateKeptBaseCacheBytes(null);
      }
    }
  }, [updateKeptBaseCacheBytes]);

  const reload = useCallback(async () => {
    const request = ++reloadRequestRef.current;
    try {
      const [
        installed,
        current,
        plans,
        runtimeStatus,
        savedLocation,
        prerequisites,
        preferences,
      ] = await Promise.all([
        listInstalled(),
        sessionStatus(),
        listInstallPlans(),
        getRuntimeSetupStatus(),
        getLauncherLocation(),
        checkWindowsPrerequisites(),
        getPreferences(),
      ]);
      if (request !== reloadRequestRef.current) return;
      setGames(installed);
      setSession(current);
      setCandidates(
        plans.filter(
          (plan) =>
            !installed.some(
              (item) =>
                item.catalogId === plan.catalogId ||
                (item.catalogId === "" &&
                  plan.catalogId === `patch:${plan.version}` &&
                  item.id === plan.version &&
                  item.version === plan.version),
            ),
        ),
      );
      setRuntime(runtimeStatus);
      setAutoStartServer(preferences.autoStartServer !== false);
      setPrerequisiteStatus(prerequisites);
      setLocation(savedLocation);
      if (keptBaseCacheBytesRef.current !== null) {
        await refreshKeptBaseCacheNotice();
      }
    } catch (caught) {
      if (request === reloadRequestRef.current) setError(normalizeError(caught));
    } finally {
      if (request === reloadRequestRef.current) setLoaded(true);
    }
  }, [refreshKeptBaseCacheNotice]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (!active) return;
    void reload();
  }, [active, refreshKey, reload]);

  useEffect(() => {
    if (!active || (session.running && session.session?.serverOnly !== true)) return;
    let stopped = false;
    const check = async () => {
      if (liveCheckInFlightRef.current) return;
      liveCheckInFlightRef.current = true;
      try {
        const next = await checkLiveWarframe();
        if (stopped) return;
        setLiveGuard(next);
        setLiveGuardError(null);
      } catch (caught) {
        if (stopped) return;
        setLiveGuard(null);
        setLiveGuardError(normalizeError(caught));
      } finally {
        liveCheckInFlightRef.current = false;
      }
    };
    void check();
    const timer = window.setInterval(() => void check(), 3000);
    const onFocus = () => void check();
    window.addEventListener("focus", onFocus);
    return () => {
      stopped = true;
      window.clearInterval(timer);
      window.removeEventListener("focus", onFocus);
    };
  }, [active, session.running, session.session?.serverOnly]);

  useEffect(() => {
    if (!active || !session.running) return;
    let stopped = false;
    let checking = false;
    const timer = window.setInterval(async () => {
      if (checking) return;
      checking = true;
      try {
        const next = await sessionStatus();
        if (stopped) return;
        setSession(next);
        if (!next.running) void reload();
      } catch {
        // Keep the last known running state until the next poll/reload.
      } finally {
        checking = false;
      }
    }, 1500);
    return () => {
      stopped = true;
      window.clearInterval(timer);
    };
  }, [active, session.running, reload]);

  useEffect(() => {
    const closeMenusOnPointerDown = (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof Node)) return;
      document.querySelectorAll<HTMLDetailsElement>(".row-menu[open]").forEach((menu) => {
        if (!menu.contains(target)) menu.removeAttribute("open");
      });
    };
    const closeMenusOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      document.querySelectorAll<HTMLDetailsElement>(".row-menu[open]").forEach((menu) => {
        menu.removeAttribute("open");
      });
    };
    document.addEventListener("pointerdown", closeMenusOnPointerDown);
    document.addEventListener("keydown", closeMenusOnEscape);
    return () => {
      document.removeEventListener("pointerdown", closeMenusOnPointerDown);
      document.removeEventListener("keydown", closeMenusOnEscape);
    };
  }, []);

  const refreshAfterJob = useCallback(() => {
    onDataChanged();
    void reload();
  }, [onDataChanged, reload]);
  const { job, setJob, dismiss } = useTrackedJob(refreshAfterJob);
  useEffect(() => {
    const previous = lastJobStateRef.current;
    lastJobStateRef.current = job ? { id: job.id, status: job.status } : null;
    if (
      !job ||
      job.kind !== "install" ||
      job.status !== "succeeded" ||
      !previous ||
      previous.id !== job.id ||
      previous.status !== "running"
    ) {
      return;
    }
    void refreshKeptBaseCacheNotice();
  }, [job, refreshKeptBaseCacheNotice]);
  const autoInstallVersion = useRef<string | null>(null);
  const autoInstallJobId = job?.id;
  const autoInstallJobKind = job?.kind;
  const autoInstallJobStatus = job?.status;
  const autoInstallCatalogId = job?.catalogId;
  useEffect(() => {
    if (incomingJob) {
      autoInstallVersion.current = incomingAutoInstall ? incomingJob.catalogId : null;
      setJob(incomingJob);
    }
  }, [incomingJob, incomingAutoInstall, setJob]);
  useEffect(() => {
    if (
      autoInstallJobKind !== "prepare" ||
      autoInstallJobStatus !== "succeeded" ||
      autoInstallCatalogId === null ||
      autoInstallVersion.current !== autoInstallCatalogId
    ) {
      return;
    }
    autoInstallVersion.current = null;
    startInstall(autoInstallCatalogId)
      .then((next) => {
        if (mountedRef.current) setJob(next);
      })
      .catch((caught) => {
        if (mountedRef.current) setError(normalizeError(caught));
      });
  }, [
    autoInstallJobId,
    autoInstallJobKind,
    autoInstallJobStatus,
    autoInstallCatalogId,
    setJob,
  ]);
  const working = job?.status === "running" || busyId !== null || installingPrerequisites;
  const runtimeReady = runtime?.installed === true;
  const launchRuntimeReady = runtimeReady || !autoStartServer;
  const missingPrerequisites = prerequisiteStatus?.missing ?? [];
  const onlyBaseRuntimeMissing =
    missingPrerequisites.length === 1 &&
    missingPrerequisites[0]?.id === "vc14_x64" &&
    missingPrerequisites[0].neededBy.includes("OpenWF server");

  async function runAction(id: string, action: () => Promise<void>) {
    setBusyId(id);
    setError(null);
    setNotice(null);
    try {
      await action();
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setBusyId(null);
    }
  }

  function launch(
    instanceId: string,
    gameVersion: string,
    choice: PlayerDataChoice | null = null,
    acknowledgeMissingChatServer = false,
  ) {
    setPendingDowngrade(null);
    setPortRetry(null);
    return runAction(`launch:${instanceId}`, async () => {
      const attachesToLocalServer = session.running && session.session?.serverOnly === true;
      if (choice === null && (autoStartServer || attachesToLocalServer)) {
        const compatibility = await getPlayerDataCompatibility(gameVersion);
        if (compatibility.relation === "downgrade") {
          setPendingDowngrade({ instanceId, compatibility });
          return;
        }
      }
      let next: SessionView;
      try {
        next = await launchInstance(instanceId, choice, acknowledgeMissingChatServer);
      } catch (caught) {
        const failure = normalizeError(caught);
        if (failure.code === "vc_redist_missing") {
          try {
            setPrerequisiteStatus(await checkWindowsPrerequisites());
          } catch {
            await reload();
          }
          return;
        }
        if (failure.code === "chat_server_required") {
          setPendingChatServer({
            instanceId,
            version: gameVersion,
            choice,
            message: failure.message,
          });
          return;
        }
        if (failure.code === "server_port_in_use" && failure.portConflict?.suggested) {
          setPortRetry({
            instanceId,
            version: gameVersion,
            choice,
            acknowledgeChat: acknowledgeMissingChatServer,
          });
        }
        throw caught;
      }
      setSession({ running: true, session: next });
      if (next.playerDataBackup) {
        setNotice("Player data backed up before launch.");
      }
    });
  }

  async function installRequiredRuntimes() {
    const missingIds = missingPrerequisites.map((missing) => missing.id);
    if (missingIds.length === 0) return;
    setInstallingPrerequisites(true);
    setError(null);
    setNotice(null);
    try {
      const next = await installWindowsPrerequisites(missingIds);
      setPrerequisiteStatus(next);
      if (next.installed) {
        setNotice("Required Windows runtimes installed. OpenWF is ready to play.");
      } else {
        setNotice("Windows runtime installation completed. Some required runtimes are still missing.");
      }
    } catch (caught) {
      setError(normalizeError(caught));
      try {
        setPrerequisiteStatus(await checkWindowsPrerequisites());
      } catch {
        // Keep the last known prerequisite banner; the install error stays visible.
      }
    } finally {
      setInstallingPrerequisites(false);
    }
  }

  async function switchPortsAndRetry() {
    const retry = portRetry;
    const suggestion = error?.portConflict?.suggested;
    if (!retry || !suggestion) return;
    setBusyId("switch-ports");
    setError(null);
    setNotice(null);
    try {
      await switchToFreeServerPorts(suggestion.httpPort, suggestion.httpsPort);
      setPortRetry(null);
      await launch(retry.instanceId, retry.version, retry.choice, retry.acknowledgeChat);
    } catch (caught) {
      const failure = normalizeError(caught);
      if (failure.code === "server_port_in_use" && failure.portConflict?.suggested) {
        setPortRetry(retry);
      }
      setError(failure);
    } finally {
      setBusyId(null);
    }
  }

  function stop() {
    const wasServerOnly = session.session?.serverOnly === true;
    const hadGame = session.session?.gamePid != null && session.session?.serverManaged === true;
    return runAction("stop", async () => {
      await stopSession();
      setSession({ running: false, session: null });
      if (wasServerOnly) {
        setNotice("SpaceNinjaServer stopped.");
      } else if (hadGame) {
        setNotice("Game and SpaceNinjaServer stopped.");
      }
      await reload();
    });
  }

  function stopGameKeepLocalServer() {
    setError(null);
    setNotice(null);
    return runAction("stop-game-keep-server", async () => {
      const next = await stopGameKeepServer();
      setSession({ running: true, session: next });
      setNotice("Game stopped. SpaceNinjaServer is still running.");
      await reload();
    });
  }

  function startStandaloneServer() {
    setError(null);
    setNotice(null);
    return runAction("start-server-only", async () => {
      try {
        const next = await startServerOnly();
        setSession({ running: true, session: next });
        setNotice(
          next.gamePid != null
            ? "SpaceNinjaServer is running and attached to the current game session."
            : "SpaceNinjaServer is running without a game client.",
        );
      } catch (caught) {
        const failure = normalizeError(caught);
        if (failure.code === "vc_redist_missing") {
          try {
            setPrerequisiteStatus(await checkWindowsPrerequisites());
          } catch {
            await reload();
          }
        }
        throw caught;
      }
    });
  }

  async function openWebUi(target: LocalWebUiTarget) {
    setWebUiBusy(target);
    setError(null);
    setNotice(null);
    try {
      await openLocalWebUi(target);
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setWebUiBusy(null);
    }
  }

  async function openGameFolder(instance: InstalledInstance) {
    setError(null);
    try {
      await openInstanceFolder(instance.id);
      setNotice(`Opened the ${instance.version} game folder in File Explorer.`);
    } catch (caught) {
      setNotice(null);
      setError(normalizeError(caught));
    }
  }

  function beginExistingImport() {
    setExistingGameError(null);
    setExistingDatabaseError(null);
    setVerification(null);
    setRepairResult(null);
    return runAction("import-existing-game", async () => {
      const folderPath = await pickUserInstallFolder();
      if (!folderPath) return;
      const candidates = await inspectExistingGameFolder(folderPath);
      const first = candidates[0];
      if (!first) return;
      setExistingGameError(null);
      setExistingGameDialog({
        candidates,
        selectedIndex: 0,
        versionLabel: first.detectedVersion,
        importDatabase: false,
        databaseCandidates: [],
        databaseSelectedIndex: 0,
      });
    });
  }

  async function chooseExistingDatabaseFolder() {
    if (!existingGameDialog || existingGameSubmitting || existingDatabasePicking) return;
    setExistingDatabaseError(null);
    setExistingDatabasePicking(true);
    try {
      const folderPath = await pickExistingDatabaseFolder();
      if (!folderPath) return;
      const databaseCandidates = await inspectExistingDatabaseFolder(folderPath);
      if (databaseCandidates.length === 0) return;
      setExistingGameDialog((current) =>
        current
          ? {
              ...current,
              importDatabase: true,
              databaseCandidates,
              databaseSelectedIndex: 0,
            }
          : current,
      );
    } catch (caught) {
      setExistingDatabaseError(normalizeError(caught));
    } finally {
      setExistingDatabasePicking(false);
    }
  }

  async function submitExistingImport() {
    const dialog = existingGameDialog;
    const candidate = dialog?.candidates[dialog.selectedIndex] ?? dialog?.candidates[0];
    if (!dialog || !candidate || existingGameSubmitting || existingDatabasePicking) return;
    const versionLabel = dialog.versionLabel.trim();
    if (!versionLabel) {
      setExistingGameError({
        code: "existing_game_version_invalid",
        message: "Enter a version label for the imported build.",
        detail: null,
        retryable: false,
      });
      return;
    }
    const selectedDatabase =
      dialog.databaseCandidates[dialog.databaseSelectedIndex] ??
      dialog.databaseCandidates[0] ??
      null;
    if (dialog.importDatabase && !selectedDatabase) {
      setExistingDatabaseError({
        code: "player_data_database_not_found",
        message: "Choose a SpaceNinjaServer database folder before importing.",
        detail: null,
        retryable: false,
      });
      return;
    }
    const catalogMatch = matchExistingDialogCatalog(
      candidate,
      versionLabel,
      catalogEntries,
      catalogTitles,
    );
    const catalogId = catalogMatch?.stableId ?? null;
    setExistingGameSubmitting(true);
    setExistingGameError(null);
    setExistingDatabaseError(null);
    let importingDatabase = false;
    let databaseImported = false;
    try {
      if (dialog.importDatabase && selectedDatabase) {
        importingDatabase = true;
        await importPlayerDataDatabase(selectedDatabase.sourceDir);
        importingDatabase = false;
        databaseImported = true;
        onDataChanged();
        setExistingGameDialog((current) =>
          current
            ? {
                ...current,
                importDatabase: false,
                databaseCandidates: [],
                databaseSelectedIndex: 0,
              }
            : current,
        );
      }
      const nextJob = await startExistingGameImport(
        candidate.sourceDir,
        versionLabel,
        catalogId,
      );
      setExistingGameDialog(null);
      setJob(nextJob);
      setNotice(
        databaseImported
          ? `Imported player data from SpaceNinjaServer, then started importing ${versionLabel} from the existing folder. The original folders will not be changed.`
          : `Importing ${versionLabel} from the existing folder. The original folder will not be changed.`,
      );
    } catch (caught) {
      const error = normalizeError(caught);
      if (importingDatabase) {
        setExistingDatabaseError(error);
      } else if (databaseImported) {
        setExistingGameError({
          ...error,
          message: `The SpaceNinjaServer database was imported, but the game folder import could not be started. ${error.message}`,
        });
      } else {
        setExistingGameError(error);
      }
    } finally {
      setExistingGameSubmitting(false);
    }
  }

  function install(catalogId: string) {
    setVerification(null);
    setNotice(null);
    autoInstallVersion.current = null;
    return runAction(`install:${catalogId}`, async () => {
      setJob(await startInstall(catalogId));
    });
  }

  async function pause() {
    if (!job) return;
    try {
      setJob(await pauseJob(job.id));
    } catch (caught) {
      setError(normalizeError(caught));
    }
  }

  async function cancelImport() {
    if (!job || job.kind !== "userImport") return;
    try {
      setJob(await cancelJob(job.id));
    } catch (caught) {
      setError(normalizeError(caught));
    }
  }

  function resume() {
    if (!job || job.status === "running" || job.kind === "runtime" || job.kind === "userImport") return;
    const target = job;
    const catalogId = target.catalogId;
    if (!catalogId) {
      setError({
        code: "job_target_missing",
        message: "OpenWF couldn’t identify which build this operation belongs to. Start it again from Versions.",
        detail: null,
        retryable: false,
      });
      return;
    }
    setVerification(null);
    setNotice(null);
    return runAction(`resume:${target.id}`, async () => {
      if (target.kind === "prepare") {
        autoInstallVersion.current = catalogId;
        setJob(await startPrepare(catalogId));
      } else {
        setJob(await startInstall(catalogId));
      }
    });
  }

  function verify(instance: InstalledInstance) {
    setNotice(null);
    setVerification(null);
    return runAction(`verify:${instance.id}`, async () => {
      const result = await verifyInstalledFiles(instance.id, true);
      setVerification({ version: instance.version, result });
      await reload();
    });
  }

  function quickRepair(instance: InstalledInstance) {
    setNotice(null);
    setVerification(null);
    setRepairResult(null);
    return runAction(`repair:${instance.id}`, async () => {
      const result = await quickRepairInstance(instance.id);
      setRepairResult({ version: instance.version, result });
      await reload();
    });
  }

  function installEnglishPatch(instance: InstalledInstance) {
    setNotice(null);
    setVerification(null);
    setRepairResult(null);
    return runAction(`patch:${instance.id}`, async () => {
      await installOptionalBuildPatch(instance.id);
      setNotice("English patch installed.");
      onDataChanged();
      await reload();
    });
  }

  async function remove(instance: InstalledInstance) {
    setBusyId(`remove:${instance.id}`);
    setUninstallError(null);
    setError(null);
    setNotice(null);
    setVerification(null);
    try {
      await removeInstalled(instance.id);
      setPendingRemove(null);
      setUninstallError(null);
      setNotice(`Uninstalled ${instance.version}. Player data and cached downloads were not changed.`);
      onDataChanged();
      await reload();
    } catch (caught) {
      setUninstallError(normalizeError(caught));
    } finally {
      setBusyId(null);
    }
  }

  async function restartElevated() {
    setRestartingAdmin(true);
    setError(null);
    try {
      await restartAsAdministrator();
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setRestartingAdmin(false);
    }
  }

  const externalLive = (liveGuard?.processes ?? []).filter((process) => !process.managedInstance);
  const liveGuardPending = liveGuard === null && liveGuardError === null;
  const liveGuardBlocked = externalLive.length > 0 || liveGuardError !== null;
  const liveProcessText = externalLive
    .map((process) => `${process.executableName} (PID ${process.pid})`)
    .join(", ");
  const repairedFromVerifiedCache =
    repairResult !== null &&
    repairResult.result.ok &&
    repairResult.result.restoredFiles.length > 0 &&
    repairResult.result.unresolvedFiles.length === 0;
  const repairNeedsAttention =
    repairResult !== null &&
    (!repairResult.result.ok || repairResult.result.unresolvedFiles.length > 0);
  const repairedFiles = repairResult?.result.restoredFiles.join(", ") ?? "";
  const versionCounts = new Map<string, number>();
  for (const instance of games) {
    versionCounts.set(instance.version, (versionCounts.get(instance.version) ?? 0) + 1);
  }
  const selectedExistingCandidate = existingGameDialog
    ? (existingGameDialog.candidates[existingGameDialog.selectedIndex] ??
      existingGameDialog.candidates[0])
    : null;
  const existingVersionLabel = existingGameDialog?.versionLabel.trim() ?? "";
  const existingCatalogMatch =
    existingGameDialog && selectedExistingCandidate
      ? matchExistingDialogCatalog(
          selectedExistingCandidate,
          existingGameDialog.versionLabel,
          catalogEntries,
          catalogTitles,
        )
      : null;
  const selectedExistingDatabase = existingGameDialog
    ? (existingGameDialog.databaseCandidates[existingGameDialog.databaseSelectedIndex] ??
      existingGameDialog.databaseCandidates[0] ??
      null)
    : null;

  return (
    <div className="view-stack">
      {location?.requiresElevation ? (
        <LauncherElevationBanner
          root={location.pendingRoot ?? location.currentRoot}
          busy={restartingAdmin}
          onRestart={() => void restartElevated()}
          onChangeFolder={onOpenSettingsFolder ?? onOpenSettings}
        />
      ) : null}
      {prerequisiteStatus && !prerequisiteStatus.installed ? (
        <div className="banner is-warning" role="alert">
          <div>
            <strong>
              {onlyBaseRuntimeMissing
                ? "Microsoft Visual C++ Runtime (x64) is required"
                : "Required Windows runtimes are missing"}
            </strong>
            <p>
              OpenWF found Microsoft runtime packages required by the local server or installed
              builds. Windows will ask for administrator permission for setup.
            </p>
            <ul className="issue-list">
              {missingPrerequisites.map((missing) => (
                <li key={missing.id}>
                  <b>{missing.name}</b>
                  {missing.neededBy.length > 0
                    ? `: needed by ${missing.neededBy.join(", ")}`
                    : ""}
                  . Missing: <code>{missing.missingDlls.join(", ")}</code>
                </li>
              ))}
            </ul>
          </div>
          <div className="banner-actions">
            <button
              type="button"
              className="button primary compact"
              disabled={installingPrerequisites}
              onClick={() => void installRequiredRuntimes()}
            >
              {installingPrerequisites
                ? "Installing runtimes…"
                : prerequisiteInstallButtonLabel(missingPrerequisites)}
            </button>
          </div>
        </div>
      ) : null}
      {externalLive.length > 0 ? (
        <div className="banner is-danger" role="alert">
          <div>
            <strong>Live Warframe is running. Close it before playing OpenWF.</strong>
            <p>
              Running OpenWF alongside live Warframe risks an account ban. Detected: {liveProcessText}. Play is
              disabled until it is closed.
            </p>
          </div>
        </div>
      ) : liveGuardError ? (
        <div className="banner is-danger" role="alert">
          <div>
            <strong>Couldn’t check for live Warframe</strong>
            <p>{liveGuardError.message} Play stays disabled until the check succeeds.</p>
          </div>
        </div>
      ) : null}
      {autoStartServer && runtime && !runtime.installed && runtime.invalidExistingRuntime ? (
        <div className="banner">
          <div>
            <strong>OpenWF needs repair before it can run</strong>
            <p>
              The existing runtime failed verification and will not be overwritten automatically.
            </p>
          </div>
          <button type="button" className="button primary" onClick={onOpenSettings}>
            Open setup
          </button>
        </div>
      ) : null}
      {loaded &&
      games.length > 0 &&
      autoStartServer &&
      runtime &&
      !runtime.installed &&
      !runtime.invalidExistingRuntime ? (
        <div className="onboarding-strip" role="group" aria-label="First steps">
          <button
            type="button"
            className="onboarding-step is-action"
            onClick={onOpenSettings}
          >
            1. Install runtime
          </button>
          <span className="onboarding-arrow" aria-hidden="true">→</span>
          <span className="onboarding-step">2. Choose a version</span>
        </div>
      ) : null}

      {error ? (
        <div className="banner is-error" role="alert">
          <div>
            <strong>{errorTitle(error)}</strong>
            <p>{error.message}</p>
            {error.detail ? (
              <details className="technical">
                <summary>Details</summary>
                <code>{error.detail}</code>
              </details>
            ) : null}
          </div>
          <div className="banner-actions">
            {error.code === "server_port_in_use" &&
            error.portConflict?.suggested &&
            portRetry ? (
              <button
                type="button"
                className="button primary compact"
                disabled={busyId !== null}
                onClick={() => void switchPortsAndRetry()}
              >
                {busyId === "switch-ports" ? "Switching…" : "Switch to free ports"}
              </button>
            ) : null}
            <button
              type="button"
              className="button quiet compact"
              onClick={() => {
                setError(null);
                setPortRetry(null);
              }}
            >
              Dismiss
            </button>
          </div>
        </div>
      ) : null}

      {job ? (
        <JobProgress
          job={job}
          onPause={() => void pause()}
          onResume={
            job.kind === "prepare" || job.kind === "install"
              ? () => void resume()
              : undefined
          }
          onCancel={job.kind === "userImport" ? () => void cancelImport() : undefined}
          onDismiss={dismiss}
        />
      ) : null}
      {keptBaseCacheBytes !== null && keptBaseCacheBytes > 0 ? (
        <div className="banner storage-cache-notice" role="status">
          <div>
            <strong>Downloaded game cache kept</strong>
            <p>
              OpenWF kept {formatByteSize(keptBaseCacheBytes, displayUnits.sizeUnit)} of downloaded
              game files in cache so reinstalling or switching update patches won’t re-download the
              full game. You can free this space or disable caching in Storage &amp; Backups.
            </p>
          </div>
          <div className="banner-actions">
            <button
              type="button"
              className="button secondary compact"
              onClick={() => {
                cacheNoticeRequestRef.current += 1;
                updateKeptBaseCacheBytes(null);
                onOpenStorage();
              }}
            >
              Open Storage &amp; Backups
            </button>
            <button
              type="button"
              className="button quiet compact"
              onClick={() => {
                cacheNoticeRequestRef.current += 1;
                updateKeptBaseCacheBytes(null);
              }}
            >
              Dismiss
            </button>
          </div>
        </div>
      ) : null}
      {notice ? (
        <div className="banner is-success" role="status">
          <p>{notice}</p>
          <button type="button" className="button quiet compact" onClick={() => setNotice(null)}>
            Dismiss
          </button>
        </div>
      ) : null}
      {verification ? (
        <div
          className={verification.result.status === "ok" ? "banner is-success" : "banner is-error"}
          role="status"
        >
          <div>
            {verification.result.status === "ok" ? (
              <p>
                <strong>{verification.version} is intact.</strong> All {verification.result.filesChecked} recorded
                files match.
              </p>
            ) : (
              <>
                <strong>{verification.version} has damaged or missing files</strong>
              <p>{verification.result.issues.length} problems found. Uninstall this build and install it again.</p>
                <ul className="issue-list">
                  {verification.result.issues.slice(0, 4).map((issue) => (
                    <li key={`${issue.kind}:${issue.path}`}>
                      <code>{issue.path}</code>{" "}
                      {issue.kind.replaceAll("_", " ")}
                    </li>
                  ))}
                </ul>
              </>
            )}
          </div>
          <button type="button" className="button quiet compact" onClick={() => setVerification(null)}>
            Dismiss
          </button>
        </div>
      ) : null}
      {repairResult ? (
        <div
          className={
            repairedFromVerifiedCache
              ? "banner is-warning"
              : repairNeedsAttention
                ? "banner is-error"
                : "banner is-success"
          }
          role="status"
        >
          <div>
            <strong>
              {repairedFromVerifiedCache
                ? `Quick Repair restored ${repairedFiles} for ${repairResult.version}`
                : repairNeedsAttention
                  ? `Quick Repair finished with warnings for ${repairResult.version}`
                  : `Quick Repair finished for ${repairResult.version}`}
            </strong>
            <p>
              {repairedFromVerifiedCache
                ? `${repairedFiles} ${repairResult.result.restoredFiles.length === 1 ? "was restored from the verified cache and passed its SHA-256 check." : "were restored from the verified cache and passed their SHA-256 checks."} ${repairResult.version} is ready to play. Critical launcher, Bootstrapper, config, and runtime files checked in ${repairResult.result.elapsedMs} ms. Full game assets were not re-verified.`
                : repairNeedsAttention
                  ? `Some critical files still need attention (${repairResult.result.elapsedMs} ms). Full game assets were not re-verified.`
                  : `Critical launcher, Bootstrapper, config, and runtime files checked in ${repairResult.result.elapsedMs} ms. Full game assets were not re-verified.`}
            </p>
            {repairResult.result.guidance ? (
              <p className="repair-guidance">{repairResult.result.guidance}</p>
            ) : null}
            {repairResult.result.warnings.length > 0 ? (
              <ul className="issue-list">
                {repairResult.result.warnings.slice(0, 6).map((warning) => (
                  <li key={warning}>{warning}</li>
                ))}
              </ul>
            ) : null}
          </div>
          <button type="button" className="button quiet compact" onClick={() => setRepairResult(null)}>
            Dismiss
          </button>
        </div>
      ) : null}

      <section aria-labelledby="installed-heading">
        <div className="section-heading">
          <h2 id="installed-heading">Installed</h2>
          <div className="heading-actions">
            {loaded ? (
              <button
                type="button"
                className="button secondary compact"
                disabled={
                  working ||
                  !runtimeReady ||
                  installingPrerequisites ||
                  session.running
                }
                title={
                  !runtimeReady
                    ? "Install the OpenWF runtime first."
                    : session.running
                      ? "Stop the current OpenWF session before importing an existing game."
                      : working || installingPrerequisites
                        ? "Wait for the current job to finish."
                        : undefined
                }
                onClick={() => void beginExistingImport()}
              >
                {busyId === "import-existing-game" ? "Checking folder…" : "Import existing game"}
              </button>
            ) : null}
            {loaded &&
            runtimeReady &&
            !(session.running && session.session?.serverManaged === true) &&
            job?.status !== "running" &&
            !installingPrerequisites ? (
              <button
                type="button"
                className="button secondary compact"
                disabled={working}
                onClick={() => void startStandaloneServer()}
              >
                {busyId === "start-server-only" ? "Starting server…" : "Start server only"}
              </button>
            ) : null}
            {loaded && games.length > 0 ? (
              <button type="button" className="button secondary compact" onClick={onOpenVersions}>
                Browse versions
              </button>
            ) : null}
          </div>
        </div>

        {session.running && session.session?.serverOnly === true ? (
          <div className="server-only-card" role="status">
            <div className="server-only-info">
              <h3>SpaceNinjaServer · Running (server only)</h3>
              <p>
                Friends can connect using your host address. You can still play an installed build
                against this server from this PC.
              </p>
            </div>
            <div className="server-only-actions">
              <button
                type="button"
                className="button secondary"
                disabled={webUiBusy !== null}
                onClick={() => void openWebUi("server")}
              >
                {webUiBusy === "server" ? "Opening…" : "Server WebUI"}
              </button>
              <button
                type="button"
                className="button danger-secondary"
                disabled={working || webUiBusy !== null}
                onClick={() => void stop()}
              >
                {busyId === "stop" ? "Stopping…" : "Stop server"}
              </button>
            </div>
          </div>
        ) : null}

        {!loaded ? (
          <div className="empty-panel" role="status">
            <p>Loading games…</p>
          </div>
        ) : games.length === 0 ? (
          <div className="empty-panel play-empty">
            <div>
              <strong>No games installed yet</strong>
              <p>
                {runtime?.installed === false
                  ? "Install the OpenWF runtime, then choose a Warframe build from Versions."
                  : "Choose a Warframe build from Versions to install your first game."}
              </p>
            </div>
            <div className="play-empty-actions">
              {runtime?.installed === false ? (
                <>
                  <button type="button" className="button primary" onClick={onOpenSettings}>
                    Install runtime
                  </button>
                  <button type="button" className="button secondary" onClick={onOpenVersions}>
                    Browse versions
                  </button>
                </>
              ) : (
                <button type="button" className="button primary" onClick={onOpenVersions}>
                  Browse versions
                </button>
              )}
            </div>
          </div>
        ) : (
          <div className="game-list">
            {games.map((instance) => {
              const runningHere = session.running && session.session?.instanceId === instance.id;
              const runningWithoutManagedServer =
                runningHere && session.session?.serverManaged === false;
              const standaloneServerRunning =
                session.running && session.session?.serverOnly === true;
              const healthy = instance.integrityStatus === "ok";
              const updateTitle = catalogTitles.get(instance.catalogId);
              const duplicateVersion = (versionCounts.get(instance.version) ?? 1) > 1;
              const missingRuntimeIds = prerequisiteStatus
                ? missingPrerequisiteIdsFor(prerequisiteStatus, instance.id)
                : [];
              const blockedByPrerequisites = missingRuntimeIds.length > 0;
              const missingRuntimeNames = prerequisiteStatus
                ? missingPrerequisiteNamesFor(prerequisiteStatus, instance.id)
                : [];
              let playTitle: string | undefined;
              if (installingPrerequisites) {
                playTitle = "Installing required Windows runtimes…";
              } else if (blockedByPrerequisites) {
                playTitle = `Install ${missingRuntimeNames.join(", ") || "the required Windows runtime"} before playing`;
              } else if (liveGuardBlocked) {
                playTitle = "Close live Warframe before playing OpenWF";
              } else if (liveGuardPending) {
                playTitle = "Checking for live Warframe…";
              } else if (!launchRuntimeReady) {
                playTitle = "Finish setting up OpenWF first";
              } else if (!healthy) {
                playTitle = "Verify or reinstall this build first";
              } else if (session.running && !standaloneServerRunning) {
                playTitle = "Stop the current session first";
              } else if (working) {
                playTitle = "Wait for the current operation to finish";
              }
              const playDisabled =
                working ||
                !healthy ||
                !launchRuntimeReady ||
                (session.running && !standaloneServerRunning) ||
                liveGuardBlocked ||
                liveGuardPending ||
                installingPrerequisites ||
                blockedByPrerequisites;
              let gameStateLabel: string;
              let gameStateClass: string;
              if (runningHere) {
                gameStateLabel = "Running";
                gameStateClass = "is-running";
              } else if (!healthy) {
                gameStateLabel = "Files need attention";
                gameStateClass = "is-attention";
              } else if (working) {
                gameStateLabel = "Busy";
                gameStateClass = "is-muted";
              } else if (blockedByPrerequisites) {
                gameStateLabel = "Runtime missing";
                gameStateClass = "is-attention";
              } else if (liveGuardBlocked) {
                gameStateLabel = "Close live Warframe";
                gameStateClass = "is-attention";
              } else if (liveGuardPending) {
                gameStateLabel = "Busy";
                gameStateClass = "is-muted";
              } else if (!launchRuntimeReady) {
                gameStateLabel = "Setup required";
                gameStateClass = "is-attention";
              } else if (session.running && !standaloneServerRunning) {
                gameStateLabel = "Busy";
                gameStateClass = "is-muted";
              } else {
                gameStateLabel = "Ready to play";
                gameStateClass = "is-ready";
              }
              return (
                <article className={runningHere ? "game-row is-running" : "game-row"} key={instance.id}>
                  <div className="game-info">
                    <div className="game-title-row">
                      <h3>{instance.version}</h3>
                      {updateTitle ? <span className="game-subtitle">{updateTitle}</span> : null}
                    </div>
                    <div className="game-meta">
                      <span className={`game-state ${gameStateClass}`}>{gameStateLabel}</span>
                      {runningWithoutManagedServer ? (
                        <span className="build-kind-label">External server</span>
                      ) : null}
                      <span className="build-kind-label">{buildKindLabel(instance.catalogId)}</span>
                      {instance.optionalPatchLabel && instance.optionalPatchApplied ? (
                        <span className="optional-patch-status">English patch installed</span>
                      ) : null}
                      {duplicateVersion ? (
                        <span
                          className="build-id-label"
                          title={`Install folder: ${instance.id}`}
                        >
                          {instance.id !== instance.version
                            ? instance.id
                            : instance.catalogId || instance.id}
                        </span>
                      ) : null}
                    </div>
                  </div>
                  <div className="game-actions">
                    {runningHere ? (
                      <>
                        {!runningWithoutManagedServer ? (
                          <button
                            type="button"
                            className="button secondary"
                            disabled={webUiBusy !== null}
                            onClick={() => void openWebUi("server")}
                          >
                            {webUiBusy === "server" ? "Opening…" : "Server WebUI"}
                          </button>
                        ) : null}
                        {instance.bootstrapperDll !== null ? (
                          <button
                            type="button"
                            className="button secondary"
                            disabled={webUiBusy !== null}
                            onClick={() => void openWebUi("bootstrapper")}
                          >
                            {webUiBusy === "bootstrapper" ? "Opening…" : "Bootstrapper UI"}
                          </button>
                        ) : null}
                        {!runningWithoutManagedServer ? (
                          <>
                            <button
                              type="button"
                              className="button secondary"
                              disabled={working || webUiBusy !== null}
                              onClick={() => void stopGameKeepLocalServer()}
                            >
                              {busyId === "stop-game-keep-server"
                                ? "Stopping game…"
                                : "Stop game (keep server)"}
                            </button>
                            <button
                              type="button"
                              className="button danger-secondary"
                              disabled={working || webUiBusy !== null}
                              onClick={() => void stop()}
                            >
                              {busyId === "stop" ? "Stopping…" : "Stop game & server"}
                            </button>
                          </>
                        ) : (
                          <button
                            type="button"
                            className="button danger-secondary"
                            disabled={working || webUiBusy !== null}
                            onClick={() => void stop()}
                          >
                            {busyId === "stop" ? "Stopping…" : "Stop game"}
                          </button>
                        )}
                      </>
                    ) : (
                      playDisabled ? (
                        <span className="disabled-action-wrap" title={playTitle}>
                          <button type="button" className="button primary" disabled>
                            {busyId === `launch:${instance.id}` ? "Starting…" : "Play"}
                          </button>
                        </span>
                      ) : (
                        <button
                          type="button"
                          className="button primary"
                          onClick={() => void launch(instance.id, instance.version)}
                        >
                          {busyId === `launch:${instance.id}` ? "Starting…" : "Play"}
                        </button>
                      )
                    )}
                    <details className="row-menu">
                      <summary>Manage</summary>
                      <div className="row-menu-panel repair-panel" role="menu" aria-label={`Manage ${instance.id}`}>
                        <button
                          type="button"
                          role="menuitem"
                          onClick={(event) => {
                            event.currentTarget.closest("details")?.removeAttribute("open");
                            void openGameFolder(instance);
                          }}
                        >
                          Open game folder
                        </button>
                        <button
                          type="button"
                          role="menuitem"
                          disabled={working || session.running}
                          onClick={(event) => {
                            event.currentTarget.closest("details")?.removeAttribute("open");
                            void verify(instance);
                          }}
                        >
                          {busyId === `verify:${instance.id}` ? "Verifying…" : "Verify files"}
                        </button>
                        <div className="repair-option" role="none">
                          <button
                            type="button"
                            role="menuitem"
                            disabled={working || session.running}
                            onClick={(event) => {
                              event.currentTarget.closest("details")?.removeAttribute("open");
                              void quickRepair(instance);
                            }}
                          >
                            {busyId === `repair:${instance.id}` ? "Repairing…" : "Quick repair"}
                          </button>
                          <p className="repair-explanation">
                            Restores launcher, Bootstrapper &amp; config (&lt;1s) — does not verify full game assets
                          </p>
                        </div>
                        {instance.optionalPatchLabel && !instance.optionalPatchApplied ? (
                          <button
                            type="button"
                            role="menuitem"
                            disabled={working || session.running}
                            title={`Install ${instance.optionalPatchLabel}`}
                            onClick={(event) => {
                              event.currentTarget.closest("details")?.removeAttribute("open");
                              void installEnglishPatch(instance);
                            }}
                          >
                            {busyId === `patch:${instance.id}`
                              ? "Installing English patch…"
                              : "Install English patch"}
                          </button>
                        ) : null}
                        <button
                          type="button"
                          role="menuitem"
                          className="danger-item"
                          disabled={working || session.running}
                          onClick={(event) => {
                            event.currentTarget.closest("details")?.removeAttribute("open");
                            setUninstallError(null);
                            setPendingRemove(instance);
                          }}
                        >
                          {busyId === `remove:${instance.id}` ? "Uninstalling…" : "Uninstall"}
                        </button>
                      </div>
                    </details>
                  </div>
                </article>
              );
            })}
          </div>
        )}
      </section>

      {loaded && candidates.length > 0 ? (
        <section aria-labelledby="available-heading">
          <div className="section-heading">
            <h2 id="available-heading">Ready to install</h2>
          </div>
          <div className="available-list">
            {candidates.map((candidate) => (
              <div className="available-row" key={candidate.catalogId}>
                <div>
                  <h3>{catalogTitles.get(candidate.catalogId) ?? candidate.version}</h3>
                  <p>
                    {candidate.version} · Cached on this PC
                  </p>
                </div>
                <button
                  type="button"
                  className="button secondary"
                  disabled={working || !runtimeReady || session.running}
                  onClick={() => void install(candidate.catalogId)}
                >
                  {busyId === `install:${candidate.catalogId}` ? "Starting…" : "Install"}
                </button>
              </div>
            ))}
          </div>
        </section>
      ) : null}
      {existingGameDialog && selectedExistingCandidate ? (
        <ModalDialog
          className="existing-game-import-dialog"
          labelledBy="existing-game-import-title"
          onClose={() => {
            if (!existingGameSubmitting && !existingDatabasePicking) {
              setExistingGameDialog(null);
              setExistingGameError(null);
              setExistingDatabaseError(null);
            }
          }}
          closeDisabled={existingGameSubmitting || existingDatabasePicking}
        >
          <h2 id="existing-game-import-title">Import existing Warframe folder</h2>
          <p>
            OpenWF copies the selected folder into its managed Games folder and leaves the
            original folder untouched.
          </p>
          {existingGameDialog.candidates.length > 1 ? (
            <label className="dialog-field" htmlFor="existing-game-choice">
              <span>Warframe build to import</span>
              <select
                id="existing-game-choice"
                value={existingGameDialog.selectedIndex}
                disabled={existingGameSubmitting || existingDatabasePicking}
                onChange={(event) => {
                  const selectedIndex = Number(event.target.value);
                  const next = existingGameDialog.candidates[selectedIndex];
                  if (!next) return;
                  setExistingGameError(null);
                  setExistingDatabaseError(null);
                  setExistingGameDialog({
                    ...existingGameDialog,
                    selectedIndex,
                    versionLabel: next.detectedVersion,
                  });
                }}
              >
                {existingGameDialog.candidates.map((candidate, index) => (
                  <option key={candidate.sourceDir} value={index}>
                    {candidate.relativeLabel} · {candidate.executableName} ({candidate.architecture}) ·{" "}
                    {formatByteSize(candidate.sizeBytes, displayUnits.sizeUnit)}
                  </option>
                ))}
              </select>
            </label>
          ) : null}
          <div className="dialog-note">
            <p>
              <strong>
                {selectedExistingCandidate.relativeLabel === "."
                  ? "Selected folder"
                  : "Found in"}
              </strong>
              : <code>{selectedExistingCandidate.sourceDir}</code>
            </p>
            <p>
              {selectedExistingCandidate.executableName} ({selectedExistingCandidate.architecture}) ·{" "}
              {formatByteSize(selectedExistingCandidate.sizeBytes, displayUnits.sizeUnit)}
            </p>
          </div>
          <label className="dialog-field" htmlFor="existing-game-version">
            <span>Version</span>
            <input
              id="existing-game-version"
              type="text"
              value={existingGameDialog.versionLabel}
              maxLength={64}
              disabled={existingGameSubmitting || existingDatabasePicking}
              placeholder="For example 44.1.4.1"
              onChange={(event) => {
                setExistingGameDialog({
                  ...existingGameDialog,
                  versionLabel: event.target.value,
                });
                setExistingGameError(null);
                setExistingDatabaseError(null);
              }}
            />
          </label>
          {existingCatalogMatch ? (
            <p className="dialog-note" role="status">
              Matched catalog build:{" "}
              <strong>{existingCatalogMatch.title}</strong> ({existingCatalogMatch.versionText}).
              Versions will show it as Installed after import.
            </p>
          ) : (
            <p className="dialog-note" role="status">
              No catalog match for this version. It will be imported as a custom build and will
              still appear on the Play tab.
            </p>
          )}
          <p className="dialog-note">
            The original folder is read-only during import. Nothing is moved, renamed, or changed
            there.
          </p>
          <label className="setting-row toggle-row existing-database-toggle">
            <span>
              <strong>Also import an existing SpaceNinjaServer database</strong>
              <span>Optional. Import player progress from a previous SpaceNinjaServer folder.</span>
            </span>
            <input
              type="checkbox"
              checked={existingGameDialog.importDatabase}
              disabled={existingGameSubmitting || existingDatabasePicking}
              onChange={(event) => {
                setExistingGameError(null);
                setExistingDatabaseError(null);
                setExistingGameDialog({
                  ...existingGameDialog,
                  importDatabase: event.target.checked,
                });
              }}
            />
          </label>
          {existingGameDialog.importDatabase ? (
            <div className="existing-database-panel">
              <button
                type="button"
                className="button secondary compact"
                disabled={existingGameSubmitting || existingDatabasePicking}
                onClick={() => void chooseExistingDatabaseFolder()}
              >
                {existingDatabasePicking ? "Checking folder…" : "Choose SpaceNinjaServer folder"}
              </button>
              {selectedExistingDatabase ? (
                <>
                  {existingGameDialog.databaseCandidates.length > 1 ? (
                    <label className="dialog-field" htmlFor="existing-database-choice">
                      <span>SpaceNinjaServer database</span>
                      <select
                        id="existing-database-choice"
                        value={existingGameDialog.databaseSelectedIndex}
                        disabled={existingGameSubmitting || existingDatabasePicking}
                        onChange={(event) => {
                          const databaseSelectedIndex = Number(event.target.value);
                          setExistingDatabaseError(null);
                          setExistingGameDialog({
                            ...existingGameDialog,
                            databaseSelectedIndex,
                          });
                        }}
                      >
                        {existingGameDialog.databaseCandidates.map((candidate, index) => (
                          <option key={candidate.sourceDir} value={index}>
                            {candidate.relativeLabel} ·{" "}
                            {formatByteSize(candidate.sizeBytes, displayUnits.sizeUnit)} ·
                            Modified {formatDatabaseTime(candidate.modifiedAtMs)}
                          </option>
                        ))}
                      </select>
                    </label>
                  ) : null}
                  <div className="dialog-note">
                    <p>
                      <strong>
                        {selectedExistingDatabase.relativeLabel === "."
                          ? "Selected database"
                          : "Found in"}
                      </strong>
                      : <code>{selectedExistingDatabase.sourceDir}</code>
                    </p>
                    <p>
                      {formatByteSize(selectedExistingDatabase.sizeBytes, displayUnits.sizeUnit)} ·
                      Modified {formatDatabaseTime(selectedExistingDatabase.modifiedAtMs)}
                    </p>
                  </div>
                </>
              ) : (
                <p className="dialog-note">
                  Choose a folder containing an existing SpaceNinjaServer database (WiredTiger,
                  storage.bson, or .wt files).
                </p>
              )}
              <p className="dialog-note">
                Your current active player data will be backed up automatically first, and the
                original database folder will stay untouched.
              </p>
              {existingDatabaseError ? (
                <div className="mods-dialog-error" role="alert">
                  <strong>Couldn’t import the SpaceNinjaServer database</strong>
                  <p>{existingDatabaseError.message}</p>
                  {existingDatabaseError.detail ? (
                    <details className="technical">
                      <summary>Details</summary>
                      <code>{existingDatabaseError.detail}</code>
                    </details>
                  ) : null}
                </div>
              ) : null}
            </div>
          ) : null}
          {existingGameError ? (
            <div className="mods-dialog-error" role="alert">
              <strong>{errorTitle(existingGameError)}</strong>
              <p>{existingGameError.message}</p>
              {existingGameError.detail ? (
                <details className="technical">
                  <summary>Details</summary>
                  <code>{existingGameError.detail}</code>
                </details>
              ) : null}
            </div>
          ) : null}
          <div className="dialog-actions">
            <button
              type="button"
              className="button secondary"
              disabled={existingGameSubmitting || existingDatabasePicking}
              onClick={() => {
                setExistingGameDialog(null);
                setExistingGameError(null);
                setExistingDatabaseError(null);
              }}
            >
              Cancel
            </button>
            <button
              type="button"
              className="button primary"
              disabled={
                existingGameSubmitting ||
                existingDatabasePicking ||
                existingVersionLabel === "" ||
                (existingGameDialog.importDatabase && !selectedExistingDatabase)
              }
              onClick={() => void submitExistingImport()}
            >
              {existingGameSubmitting ? "Starting import…" : "Import"}
            </button>
          </div>
        </ModalDialog>
      ) : null}
      {pendingDowngrade ? (
        <PlayerDataDialog
          compatibility={pendingDowngrade.compatibility}
          onCancel={() => setPendingDowngrade(null)}
          onBackupAndContinue={() =>
            void launch(
              pendingDowngrade.instanceId,
              pendingDowngrade.compatibility.version,
              "backupAndContinue",
            )
          }
          onContinueWithoutBackup={() =>
            void launch(
              pendingDowngrade.instanceId,
              pendingDowngrade.compatibility.version,
              "continueWithoutBackup",
            )
          }
        />
      ) : null}
      {pendingChatServer ? (
        <ChatServerDialog
          version={pendingChatServer.version}
          message={pendingChatServer.message}
          onCancel={() => setPendingChatServer(null)}
          onOpenConfig={() => {
            setPendingChatServer(null);
            onOpenConfig();
          }}
          onContinueAnyway={() => {
            const pending = pendingChatServer;
            setPendingChatServer(null);
            void launch(pending.instanceId, pending.version, pending.choice, true);
          }}
        />
      ) : null}
      {pendingRemove ? (
        <ModalDialog
          role="alertdialog"
          labelledBy="uninstall-build-title"
          onClose={() => {
            if (busyId !== `remove:${pendingRemove.id}`) {
              setPendingRemove(null);
              setUninstallError(null);
            }
          }}
          closeDisabled={busyId === `remove:${pendingRemove.id}`}
        >
          <h2 id="uninstall-build-title">Uninstall {pendingRemove.version}?</h2>
          <p>
            Permanently deletes this installed build. Your player data and cached downloads are
            untouched.
          </p>
          {uninstallError ? (
            <div className="mods-dialog-error" role="alert">
              <strong>{errorTitle(uninstallError)}</strong>
              <p>{uninstallError.message}</p>
              {uninstallError.detail ? (
                <details className="technical">
                  <summary>Details</summary>
                  <code>{uninstallError.detail}</code>
                </details>
              ) : null}
            </div>
          ) : null}
          <div className="dialog-actions">
            <button
              type="button"
              className="button secondary"
              disabled={busyId === `remove:${pendingRemove.id}`}
              onClick={() => {
                setPendingRemove(null);
                setUninstallError(null);
              }}
            >
              Cancel
            </button>
            <button
              type="button"
              className="button danger"
              disabled={busyId === `remove:${pendingRemove.id}`}
              onClick={() => void remove(pendingRemove)}
            >
              {busyId === `remove:${pendingRemove.id}` ? "Uninstalling…" : "Uninstall"}
            </button>
          </div>
        </ModalDialog>
      ) : null}
    </div>
  );
}
