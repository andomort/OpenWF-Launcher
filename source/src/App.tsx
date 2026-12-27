import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { getCurrentWindow } from "@tauri-apps/api/window";

import {
  type CatalogView,
  type CommandError,
  type ExternalLinkTarget,
  type InstalledInstance,
  type JobView,
  type LauncherUpdateStatus,
  type LauncherLocationView,
  type NoteLink,
  type ReadinessEntry,
  type RollbackNotice,
  checkLauncherUpdate,
  cancelJob,
  getActiveJob,
  getJob,
  getLauncherLocation,
  getLastLauncherRollbackNotice,
  getInstallReadiness,
  getPreferences,
  getRuntimeSetupStatus,
  installOptionalBuildPatch,
  listInstallPlans,
  listInstalled,
  loadCatalog,
  normalizeError,
  openExternalLink,
  openMagnetLink,
  pauseJob,
  pickUserInstallFolder,
  pickToolsBundleArchive,
  pickToolsBundleFolder,
  refreshCatalog,
  startInstall,
  startPrepare,
  startUserInstallImport,
  sessionStatus,
  stopSession,
} from "./api";
import {
  KIND_FILTERS,
  type Installability,
  type KindFilter,
  type KnownIssues,
  archiveNoteLinksFor,
  countByKind,
  filterEntries,
  findInstalledInstance,
  formatTimestamp,
  installActionForStatus,
  installabilityFor,
  isOneClickReadyStatus,
  knownIssuesFor,
  type VersionInstallAction,
} from "./catalogDisplay";
import { DEFAULT_DISPLAY_UNITS, formatByteSize, type DisplayUnits } from "./units";
import { DisplayUnitsContext } from "./useDisplayUnits";
import { BrandMark } from "./components/BrandMark";
import { ConfigView } from "./components/ConfigView";
import { FirstRunSetup } from "./components/FirstRunSetup";
import { ModsView } from "./components/ModsView";
import { ModalDialog } from "./components/ModalDialog";
import { PlayView } from "./components/PlayView";
import { SettingsView } from "./components/SettingsView";
import { VersionDetails } from "./components/VersionDetails";
import { VersionTable } from "./components/VersionTable";

type View = "play" | "versions" | "mods" | "config" | "settings";
const EMPTY_PREPARED = new Set<string>();
const EMPTY_INSTALLED: InstalledInstance[] = [];
const SIDEBAR_LINKS: ReadonlyArray<{
  target: ExternalLinkTarget;
  label: string;
  tooltip: string;
  accessibleLabel: string;
}> = [
  {
    target: "launcherGuide",
    label: "Guide",
    tooltip: "Open https://github.com/andomort/OpenWF-Launcher/blob/main/GUIDE.md",
    accessibleLabel: "Open the OpenWF-Launcher guide in your default browser",
  },
  {
    target: "openwfWebsite",
    label: "OpenWF",
    tooltip: "Open https://openwf.io/",
    accessibleLabel: "Open the official OpenWF website in your default browser",
  },
  {
    target: "openwfDiscord",
    label: "Discord",
    tooltip: "Join the official OpenWF Discord: https://discord.gg/PNNZ3asUuY",
    accessibleLabel: "Join the official OpenWF Discord in your default browser",
  },
  {
    target: "githubRepo",
    label: "GitHub",
    tooltip: "Open https://github.com/andomort/OpenWF-Launcher",
    accessibleLabel: "Open the OpenWF-Launcher GitHub repository in your default browser",
  },
];

interface CatalogReadiness {
  catalog: CatalogView;
  entries: Map<string, ReadinessEntry>;
}

interface ClosePrompt {
  kind: "session" | "job";
  job: JobView | null;
  canCloseAnyway: boolean;
  serverOnly: boolean;
  serverManaged: boolean;
}

function closePromptCopy(prompt: ClosePrompt): { title: string; description: string } {
  if (prompt.kind === "job") {
    return {
      title: "A download or install is still running. Pause/cancel it and exit?",
      description:
        "OpenWF will let the active job pause safely, or cancel an import, before closing.",
    };
  }
  if (prompt.serverOnly) {
    return {
      title: "SpaceNinjaServer is still running. Stop the server and exit?",
      description: "OpenWF will stop SpaceNinjaServer cleanly before closing.",
    };
  }
  if (prompt.serverManaged) {
    return {
      title: "Warframe and SpaceNinjaServer are still running. Stop the session and exit?",
      description:
        "OpenWF will stop the game and local server cleanly before closing so saves are not interrupted.",
    };
  }
  return {
    title: "Warframe is still running. Stop the game and exit?",
    description: "OpenWF will stop the game cleanly before closing so saves are not interrupted.",
  };
}

interface VersionLocalState {
  installed: InstalledInstance[];
  prepared: Set<string>;
  runtimeReady: boolean;
}

function versionActionErrorTitle(error: CommandError): string {
  if (error.code.startsWith("optional_patch_")) return "Couldn’t install the English patch";
  if (error.code.startsWith("tools_bundle_") || error.code === "seven_zip_missing") {
    return "Couldn’t add the Tools bundle";
  }
  if (error.code.startsWith("magnet_")) return "Couldn’t open the magnet link";
  if (
    error.code.startsWith("user_import_") ||
    error.code.startsWith("user_install_") ||
    error.code.startsWith("userInstall")
  ) {
    return "Couldn’t import the downloaded folder";
  }
  if (error.code === "runtime_not_ready") return "OpenWF setup isn’t ready";
  if (error.code.startsWith("install_")) return "Couldn’t install the game";
  if (error.code.startsWith("prepare_") || error.code.startsWith("base_")) {
    return "Couldn’t start the download";
  }
  if (error.code === "jobs_busy") return "Another operation is already running";
  return "Couldn’t check available install actions";
}

function ViewIcon({ view }: { view: View }) {
  if (view === "play") {
    return (
      <svg viewBox="0 0 24 24" aria-hidden="true">
        <path d="M8 5.5v13l10-6.5Z" fill="currentColor" />
      </svg>
    );
  }
  if (view === "versions") {
    return (
      <svg viewBox="0 0 24 24" aria-hidden="true">
        <path
          d="M5 6h14M5 12h14M5 18h14"
          fill="none"
          stroke="currentColor"
          strokeLinecap="round"
          strokeWidth="1.8"
        />
      </svg>
    );
  }
  if (view === "mods") {
    return (
      <svg viewBox="0 0 24 24" aria-hidden="true">
        <rect
          x="6"
          y="3.5"
          width="12"
          height="17"
          rx="1.5"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.8"
        />
        <path
          d="M9 8h6M9 11.7h6M9 15.4h3.8"
          fill="none"
          stroke="currentColor"
          strokeLinecap="round"
          strokeWidth="1.8"
        />
      </svg>
    );
  }
  if (view === "config") {
    return (
      <svg viewBox="0 0 24 24" aria-hidden="true">
        <path
          d="M5 7h8M16 7h3M5 17h3M11 17h8M13 4v6M8 14v6"
          fill="none"
          stroke="currentColor"
          strokeLinecap="round"
          strokeWidth="1.8"
        />
      </svg>
    );
  }
  return (
    <svg viewBox="0 0 24 24" aria-hidden="true">
      <circle cx="12" cy="12" r="3" fill="none" stroke="currentColor" strokeWidth="1.8" />
      <path
        d="M12 2.5v2.2M12 19.3v2.2M2.5 12h2.2M19.3 12h2.2M5.3 5.3l1.6 1.6M17.1 17.1l1.6 1.6M18.7 5.3l-1.6 1.6M6.9 17.1l-1.6 1.6"
        fill="none"
        stroke="currentColor"
        strokeLinecap="round"
        strokeWidth="1.8"
      />
    </svg>
  );
}

function ExternalLinkIcon({ target }: { target: ExternalLinkTarget }) {
  if (target === "openwfWebsite") {
    return (
      <svg viewBox="0 0 24 24" aria-hidden="true" focusable="false">
        <circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" strokeWidth="1.6" />
        <path
          d="M3.7 12h16.6M12 3.5c2.6 2.4 4 5.2 4 8.5s-1.4 6.1-4 8.5c-2.6-2.4-4-5.2-4-8.5s1.4-6.1 4-8.5Z"
          fill="none"
          stroke="currentColor"
          strokeLinecap="round"
          strokeWidth="1.6"
        />
      </svg>
    );
  }
  if (target === "openwfDiscord") {
    return (
      <svg viewBox="0 0 24 24" aria-hidden="true" focusable="false">
        <path
          d="M20.317 4.3698a19.7913 19.7913 0 0 0-4.8851-1.5152.0741.0741 0 0 0-.0785.0371c-.211.3753-.4447.8648-.6083 1.2495-1.8447-.2762-3.68-.2762-5.4868 0-.1636-.3933-.4058-.8742-.6177-1.2495a.077.077 0 0 0-.0785-.037 19.7363 19.7363 0 0 0-4.8852 1.515.0699.0699 0 0 0-.0321.0277C.5334 9.0458-.319 13.5799.0992 18.0578a.0824.0824 0 0 0 .0312.0561c2.0528 1.5076 4.0413 2.4228 5.9929 3.0294a.0777.0777 0 0 0 .0842-.0276c.4616-.6304.8731-1.2952 1.226-1.9942a.076.076 0 0 0-.0416-.1057c-.6528-.2476-1.2743-.5495-1.8722-.8923a.077.077 0 0 1-.0076-.1277c.1258-.0943.2517-.1923.3718-.2914a.0743.0743 0 0 1 .0776-.0105c3.9278 1.7933 8.18 1.7933 12.0614 0a.0739.0739 0 0 1 .0785.0095c.1202.099.246.1981.3728.2924a.077.077 0 0 1-.0066.1276 12.2986 12.2986 0 0 1-1.873.8914.0766.0766 0 0 0-.0407.1067c.3604.698.7719 1.3628 1.225 1.9932a.076.076 0 0 0 .0842.0286c1.961-.6067 3.9495-1.5219 6.0023-3.0294a.077.077 0 0 0 .0313-.0552c.5004-5.177-.8382-9.6739-3.5485-13.6604a.061.061 0 0 0-.0312-.0286zM8.02 15.3312c-1.1825 0-2.1569-1.0857-2.1569-2.419 0-1.3332.9555-2.4189 2.157-2.4189 1.2108 0 2.1757 1.0952 2.1568 2.419 0 1.3332-.9555 2.4189-2.1569 2.4189zm7.9748 0c-1.1825 0-2.1569-1.0857-2.1569-2.419 0-1.3332.9554-2.4189 2.1569-2.4189 1.2108 0 2.1757 1.0952 2.1568 2.419 0 1.3332-.946 2.4189-2.1568 2.4189Z"
          fill="currentColor"
        />
      </svg>
    );
  }
  if (target === "launcherGuide") {
    return (
      <svg viewBox="0 0 24 24" aria-hidden="true" focusable="false">
        <path
          d="M5 4.5h6.5a2 2 0 0 1 2 2V20a2 2 0 0 0-2-1.5H5Zm14 0h-3.5a2 2 0 0 0-2 2V20a2 2 0 0 1 2-1.5h3.5Z"
          fill="none"
          stroke="currentColor"
          strokeLinejoin="round"
          strokeWidth="1.6"
        />
      </svg>
    );
  }
  return (
    <svg viewBox="0 0 24 24" aria-hidden="true" focusable="false">
      <path
        d="M12 .297c-6.63 0-12 5.373-12 12 0 5.303 3.438 9.8 8.205 11.385.6.113.82-.258.82-.577 0-.285-.01-1.04-.015-2.04-3.338.724-4.042-1.61-4.042-1.61C4.422 18.07 3.633 17.7 3.633 17.7c-1.087-.744.084-.729.084-.729 1.205.084 1.838 1.236 1.838 1.236 1.07 1.835 2.809 1.305 3.495.998.108-.776.417-1.305.76-1.605-2.665-.3-5.466-1.332-5.466-5.93 0-1.31.465-2.38 1.235-3.22-.135-.303-.54-1.523.105-3.176 0 0 1.005-.322 3.3 1.23.96-.267 1.98-.399 3-.405 1.02.006 2.04.138 3 .405 2.28-1.552 3.285-1.23 3.285-1.23.645 1.653.24 2.873.12 3.176.765.84 1.23 1.91 1.23 3.22 0 4.61-2.805 5.625-5.475 5.92.42.36.81 1.096.81 2.22 0 1.606-.015 2.896-.015 3.286 0 .315.21.69.825.57C20.565 22.092 24 17.592 24 12.297c0-6.627-5.373-12-12-12"
        fill="currentColor"
      />
    </svg>
  );
}

function RefreshIcon({ spinning }: { spinning: boolean }) {
  return (
    <svg
      className={spinning ? "refresh-icon is-spinning" : "refresh-icon"}
      viewBox="0 0 24 24"
      aria-hidden="true"
    >
      <path
        d="M20 7v5h-5M4 17v-5h5M6.1 8.3A7 7 0 0 1 18.6 7M17.9 15.7A7 7 0 0 1 5.4 17"
        fill="none"
        stroke="currentColor"
        strokeLinecap="round"
        strokeLinejoin="round"
        strokeWidth="1.8"
      />
    </svg>
  );
}

function SearchIcon() {
  return (
    <svg className="search-icon" viewBox="0 0 24 24" aria-hidden="true">
      <circle cx="10.5" cy="10.5" r="6" fill="none" stroke="currentColor" strokeWidth="1.8" />
      <path d="m15 15 4.5 4.5" fill="none" stroke="currentColor" strokeLinecap="round" strokeWidth="1.8" />
    </svg>
  );
}

function LoadingScreen() {
  return (
    <div className="center-screen">
      <BrandMark />
      <span className="loading-ring" aria-hidden="true" />
      <span>Loading OpenWF…</span>
    </div>
  );
}

export default function App() {
  const [view, setView] = useState<View>("play");
  const [refreshKey, setRefreshKey] = useState(0);
  const [catalog, setCatalog] = useState<CatalogView | null>(null);
  const [location, setLocation] = useState<LauncherLocationView | null>(null);
  const [isLoading, setIsLoading] = useState(true);
  const [isRefreshing, setIsRefreshing] = useState(false);
  const [bootError, setBootError] = useState<CommandError | null>(null);
  const [error, setError] = useState<CommandError | null>(null);
  const [externalLinkError, setExternalLinkError] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [kindFilter, setKindFilter] = useState<KindFilter>("all");
  const [oneClickOnly, setOneClickOnly] = useState(false);
  const [hideKnownIssues, setHideKnownIssues] = useState(false);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [catalogReadiness, setCatalogReadiness] = useState<CatalogReadiness | null>(null);
  const [versionLocal, setVersionLocal] = useState<VersionLocalState | null>(null);
  const [versionActionBusy, setVersionActionBusy] = useState(false);
  const [magnetBusy, setMagnetBusy] = useState(false);
  const [importBusy, setImportBusy] = useState(false);
  const [optionalPatchBusy, setOptionalPatchBusy] = useState(false);
  const [versionActionError, setVersionActionError] = useState<CommandError | null>(null);
  const [readinessKey, setReadinessKey] = useState(0);
  const [toolsInputBusy, setToolsInputBusy] = useState<"archive" | "folder" | null>(null);
  const [readinessError, setReadinessError] = useState<CommandError | null>(null);
  const [localVersionError, setLocalVersionError] = useState<CommandError | null>(null);
  const [incomingPlayJob, setIncomingPlayJob] = useState<{
    job: JobView;
    installAfter: boolean;
  } | null>(null);
  const [launcherUpdate, setLauncherUpdate] = useState<LauncherUpdateStatus | null>(null);
  const [rollbackNotice, setRollbackNotice] = useState<RollbackNotice | null>(null);
  const [dismissedUpdateVersion, setDismissedUpdateVersion] = useState<string | null>(null);
  const [dismissedRollbackAt, setDismissedRollbackAt] = useState<string | null>(null);
  const [launcherUpdateFocus, setLauncherUpdateFocus] = useState(0);
  const [launcherVersion, setLauncherVersion] = useState<string | null>(null);
  const [displayUnits, setDisplayUnits] = useState<DisplayUnits>(DEFAULT_DISPLAY_UNITS);
  const [generalSettingsFocus, setGeneralSettingsFocus] = useState(0);
  const [launcherFolderFocus, setLauncherFolderFocus] = useState(0);
  const [storageSettingsFocus, setStorageSettingsFocus] = useState(0);
  const [configServicesFocus, setConfigServicesFocus] = useState(0);
  const [closePrompt, setClosePrompt] = useState<ClosePrompt | null>(null);
  const [closeBusy, setCloseBusy] = useState(false);
  const [closeError, setCloseError] = useState<string | null>(null);
  const bootStarted = useRef(false);
  const startupUpdateCheckStarted = useRef(false);
  const closeCheckInFlightRef = useRef(false);

  useEffect(() => {
    let disposed = false;
    void getVersion()
      .then((version) => {
        if (!disposed && version.trim()) setLauncherVersion(version.trim());
      })
      .catch(() => {
        // Keep the fallback label when the app version API is unavailable.
      });
    return () => {
      disposed = true;
    };
  }, []);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void getCurrentWindow()
      .onCloseRequested(async (event) => {
        if (closeCheckInFlightRef.current) {
          event.preventDefault();
          return;
        }
        closeCheckInFlightRef.current = true;
        try {
          const [session, activeJob] = await Promise.all([sessionStatus(), getActiveJob()]);
          if (disposed) return;
          if (!session.running && !activeJob) return;
          event.preventDefault();
          setCloseError(null);
          setClosePrompt({
            kind: session.running ? "session" : "job",
            job: activeJob,
            canCloseAnyway: false,
            serverOnly: session.running && session.session?.serverOnly === true,
            serverManaged: session.running && session.session?.serverManaged === true,
          });
        } catch (caught) {
          if (disposed) return;
          event.preventDefault();
          setCloseError(normalizeError(caught).message);
          setClosePrompt({
            kind: "job",
            job: null,
            canCloseAnyway: true,
            serverOnly: false,
            serverManaged: false,
          });
        } finally {
          closeCheckInFlightRef.current = false;
        }
      })
      .then((stop) => {
        if (disposed) stop();
        else unlisten = stop;
      })
      .catch(() => {
        // Browser-only previews have no native window events.
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  async function confirmCloseExit() {
    if (!closePrompt || closeBusy) return;
    setCloseBusy(true);
    setCloseError(null);
    try {
      if (closePrompt.kind === "session") {
        await stopSession();
      }
      let active = await getActiveJob();
      if (!active && closePrompt.job?.status === "running") {
        active = await getJob(closePrompt.job.id).catch(() => null);
        if (active?.status !== "running") active = null;
      }
      if (active && active.status === "running") {
        if (active.canPause) await pauseJob(active.id);
        else await cancelJob(active.id);
        let settled = false;
        for (let attempt = 0; attempt < 200; attempt += 1) {
          const next = await getJob(active.id).catch(() => null);
          if (!next || next.status !== "running") {
            settled = true;
            break;
          }
          await new Promise<void>((resolve) => window.setTimeout(resolve, 100));
        }
        if (!settled) {
          throw new Error(
            "The active job is still stopping safely. Keep OpenWF open and try closing again once it has stopped.",
          );
        }
      }
      await getCurrentWindow().destroy();
      setClosePrompt(null);
    } catch (caught) {
      setClosePrompt((current) => (current ? { ...current, canCloseAnyway: true } : current));
      setCloseError(caught instanceof Error ? caught.message : normalizeError(caught).message);
      setCloseBusy(false);
    }
  }

  async function closeWindowAnyway() {
    if (closeBusy) return;
    setCloseBusy(true);
    setCloseError(null);
    try {
      await getCurrentWindow().destroy();
      setClosePrompt(null);
    } catch (caught) {
      setCloseError(caught instanceof Error ? caught.message : normalizeError(caught).message);
      setCloseBusy(false);
    }
  }

  const bumpRefresh = useCallback(() => setRefreshKey((value) => value + 1), []);
  const openGeneralSettings = useCallback(() => {
    setView("settings");
    setGeneralSettingsFocus((value) => value + 1);
  }, []);
  const openLauncherFolderSettings = useCallback(() => {
    setView("settings");
    setLauncherFolderFocus((value) => value + 1);
  }, []);
  const openStorageSettings = useCallback(() => {
    setView("settings");
    setStorageSettingsFocus((value) => value + 1);
  }, []);
  const openConfigServices = useCallback(() => {
    setView("config");
    setConfigServicesFocus((value) => value + 1);
  }, []);
  const applyLauncherUpdateStatus = useCallback((status: LauncherUpdateStatus) => {
    setLauncherUpdate(status);
    if (status.lastRollbackNotice) setRollbackNotice(status.lastRollbackNotice);
  }, []);
  const updateDisplayUnits = useCallback((next: DisplayUnits) => {
    setDisplayUnits((current) =>
      current.sizeUnit === next.sizeUnit && current.speedUnit === next.speedUnit ? current : next,
    );
  }, []);
  const openSidebarLink = useCallback((target: ExternalLinkTarget) => {
    setExternalLinkError(null);
    void openExternalLink(target).catch((caught) => {
      setExternalLinkError(normalizeError(caught).message);
    });
  }, []);
  const displayUnitsContext = useMemo(
    () => ({ units: displayUnits, update: updateDisplayUnits }),
    [displayUnits, updateDisplayUnits],
  );

  const applyCatalog = useCallback((next: CatalogView) => {
    setCatalog(next);
    setSelectedId((current) =>
      current !== null && next.entries.some((entry) => entry.stableId === current)
        ? current
        : (next.entries[0]?.stableId ?? null),
    );
  }, []);

  const runRefresh = useCallback(async () => {
    setIsRefreshing(true);
    setError(null);
    try {
      applyCatalog(await refreshCatalog());
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setIsRefreshing(false);
    }
  }, [applyCatalog]);

  const loadLocal = useCallback(async () => {
    setIsLoading(true);
    setBootError(null);
    try {
      const next = await loadCatalog();
      applyCatalog(next);
      if (next.storageWarning) setError(next.storageWarning);
      // Only an incomplete first refresh contacts the archive on open.
      if (!next.initialRefreshCompleted) void runRefresh();
    } catch (caught) {
      setBootError(normalizeError(caught));
    } finally {
      setIsLoading(false);
    }
  }, [applyCatalog, runRefresh]);

  const initialize = useCallback(async () => {
    setIsLoading(true);
    setBootError(null);
    try {
      const nextLocation = await getLauncherLocation();
      setLocation(nextLocation);
      if (nextLocation.needsSetup) {
        setIsLoading(false);
        return;
      }
      await loadLocal();
    } catch (caught) {
      setBootError(normalizeError(caught));
      setIsLoading(false);
    }
  }, [loadLocal]);

  const finishSetup = useCallback(
    (updatedLocation: LauncherLocationView) => {
      setLocation(updatedLocation);
      void loadLocal();
    },
    [loadLocal],
  );

  useEffect(() => {
    if (bootStarted.current) return;
    bootStarted.current = true;
    void initialize();
  }, [initialize]);

  useEffect(() => {
    // This dependency runs only after a real launcher folder is active. The
    // network check is deliberately not awaited by loadLocal/initialize, so
    // an offline or slow GitHub response never delays startup or Play.
    if (!location || location.needsSetup || startupUpdateCheckStarted.current) return;
    startupUpdateCheckStarted.current = true;
    void getPreferences()
      .then((preferences) => {
        updateDisplayUnits({
          sizeUnit: preferences.sizeUnit,
          speedUnit: preferences.speedUnit,
        });
        if (!preferences.checkLauncherUpdatesOnStartup) {
          return getLastLauncherRollbackNotice().then((notice) => {
            if (notice) setRollbackNotice(notice);
            return null;
          });
        }
        return checkLauncherUpdate();
      })
      .then((status) => {
        if (status) applyLauncherUpdateStatus(status);
      })
      .catch(() => {
        // Update checks are never allowed to surface as a boot error or block
        // local versions. Settings reports explicit manual-check failures.
      });
  }, [location, applyLauncherUpdateStatus, updateDisplayUnits]);

  useEffect(() => {
    if (!catalog) return;
    let current = true;
    setReadinessError(null);
    getInstallReadiness()
      .then((readiness) => {
        if (!current) return;
        setCatalogReadiness({
          catalog,
          entries: new Map(readiness.entries.map((entry) => [entry.stableId, entry])),
        });
      })
      .catch((caught) => {
        if (current) setReadinessError(normalizeError(caught));
      });
    return () => {
      current = false;
    };
  }, [catalog, readinessKey, refreshKey]);

  useEffect(() => {
    if (view !== "versions") return;
    let current = true;
    setLocalVersionError(null);
    Promise.all([listInstalled(), listInstallPlans(), getRuntimeSetupStatus()])
      .then(([installed, plans, runtime]) => {
        if (!current) return;
        setVersionLocal({
          installed,
          prepared: new Set(plans.map((plan) => plan.catalogId)),
          runtimeReady: runtime.installed === true,
        });
      })
      .catch((caught) => {
        if (current) setLocalVersionError(normalizeError(caught));
      });
    return () => {
      current = false;
    };
  }, [view, refreshKey]);

  const entries = catalog?.entries ?? [];
  const catalogTitles = useMemo(
    () => new Map(entries.map((entry) => [entry.stableId, entry.title])),
    [entries],
  );
  const readinessEntries =
    catalogReadiness?.catalog === catalog ? catalogReadiness.entries : null;
  const installed = versionLocal?.installed ?? EMPTY_INSTALLED;
  const prepared = versionLocal?.prepared ?? EMPTY_PREPARED;
  const installability = useMemo(() => {
    const byEntry = new Map<string, Installability>();
    for (const entry of entries) {
      byEntry.set(
        entry.stableId,
        installabilityFor(
          entry,
          readinessEntries?.get(entry.stableId),
          installed,
          prepared,
        ),
      );
    }
    return byEntry;
  }, [entries, installed, prepared, readinessEntries]);
  const counts = useMemo(() => countByKind(entries), [entries]);
  const knownIssuesByEntry = useMemo(() => {
    const byEntry = new Map<string, KnownIssues>();
    for (const entry of entries) {
      byEntry.set(entry.stableId, knownIssuesFor(entry, readinessEntries?.get(entry.stableId)));
    }
    return byEntry;
  }, [entries, readinessEntries]);
  const archiveNoteLinksByEntry = useMemo(() => {
    const byEntry = new Map<string, NoteLink[]>();
    for (const entry of entries) {
      byEntry.set(entry.stableId, archiveNoteLinksFor(entry, readinessEntries?.get(entry.stableId)));
    }
    return byEntry;
  }, [entries, readinessEntries]);
  const kindAndSearchEntries = useMemo(
    () => filterEntries(entries, kindFilter, query),
    [entries, kindFilter, query],
  );
  const oneClickCount = useMemo(() => {
    let count = 0;
    for (const item of installability.values()) {
      if (isOneClickReadyStatus(item.status)) count += 1;
    }
    return count;
  }, [installability]);
  const knownIssueCount = useMemo(() => {
    let count = 0;
    for (const item of knownIssuesByEntry.values()) {
      if (item.hasIssues) count += 1;
    }
    return count;
  }, [knownIssuesByEntry]);
  const filteredEntries = useMemo(() => {
    return kindAndSearchEntries.filter((entry) => {
      if (oneClickOnly) {
        const item = installability.get(entry.stableId);
        if (!isOneClickReadyStatus(item?.status)) return false;
      }
      if (hideKnownIssues && knownIssuesByEntry.get(entry.stableId)?.hasIssues) {
        return false;
      }
      return true;
    });
  }, [hideKnownIssues, installability, kindAndSearchEntries, knownIssuesByEntry, oneClickOnly]);
  const effectiveSelectedEntry =
    filteredEntries.find((entry) => entry.stableId === selectedId) ??
    filteredEntries[0] ??
    null;
  const selectedEntry = effectiveSelectedEntry;
  const selectedReadiness = selectedEntry
    ? (readinessEntries?.get(selectedEntry.stableId) ?? null)
    : null;
  const selectedKnownIssues = selectedEntry
    ? (knownIssuesByEntry.get(selectedEntry.stableId) ?? null)
    : null;
  const selectedStatus = selectedEntry
    ? installability.get(selectedEntry.stableId)?.status
    : undefined;
  const selectedInstallAction = installActionForStatus(selectedStatus);
  const selectedInstance = selectedEntry ? findInstalledInstance(selectedEntry, installed) : undefined;

  async function startVersionInstall(catalogId: string, action: VersionInstallAction | null) {
    if (!action || action === "installed") return;
    setVersionActionBusy(true);
    setVersionActionError(null);
    try {
      const job =
        action === "prepared" ? await startInstall(catalogId) : await startPrepare(catalogId);
      setIncomingPlayJob({ job, installAfter: action !== "prepared" });
      setView("play");
    } catch (caught) {
      setVersionActionError(normalizeError(caught));
    } finally {
      setVersionActionBusy(false);
    }
  }

  async function provideToolsBundle(kind: "archive" | "folder") {
    setToolsInputBusy(kind);
    setVersionActionError(null);
    try {
      const receipt =
        kind === "archive" ? await pickToolsBundleArchive() : await pickToolsBundleFolder();
      if (receipt) {
        setReadinessKey((value) => value + 1);
        bumpRefresh();
      }
    } catch (caught) {
      setVersionActionError(normalizeError(caught));
    } finally {
      setToolsInputBusy(null);
    }
  }

  async function openMagnet(catalogId: string) {
    if (!catalogId) return;
    setMagnetBusy(true);
    setVersionActionError(null);
    try {
      await openMagnetLink(catalogId);
    } catch (caught) {
      setVersionActionError(normalizeError(caught));
    } finally {
      setMagnetBusy(false);
    }
  }

  async function importUserFolder(catalogId: string) {
    if (!catalogId) return;
    setImportBusy(true);
    setVersionActionError(null);
    try {
      const sourceDir = await pickUserInstallFolder();
      if (!sourceDir) return;
      const job = await startUserInstallImport(catalogId, sourceDir);
      setIncomingPlayJob({ job, installAfter: false });
      setView("play");
    } catch (caught) {
      setVersionActionError(normalizeError(caught));
    } finally {
      setImportBusy(false);
    }
  }

  async function installSelectedOptionalPatch(instanceId: string) {
    if (!instanceId) return;
    setOptionalPatchBusy(true);
    setVersionActionError(null);
    try {
      await installOptionalBuildPatch(instanceId);
      bumpRefresh();
    } catch (caught) {
      setVersionActionError(normalizeError(caught));
    } finally {
      setOptionalPatchBusy(false);
    }
  }

  if (location?.needsSetup) {
    return <FirstRunSetup location={location} onCompleted={finishSetup} />;
  }
  if (isLoading && !catalog) return <LoadingScreen />;
  if (!catalog) {
    return (
      <div className="center-screen">
        <BrandMark />
        <strong>{location ? "Couldn’t load versions" : "Couldn’t check the launcher folder"}</strong>
        <span>{bootError?.message ?? "The local service didn’t respond."}</span>
        <button
          type="button"
          className="button primary"
          onClick={() => void (location ? loadLocal() : initialize())}
        >
          Try again
        </button>
      </div>
    );
  }

  const savedTime = formatTimestamp(catalog.lastSuccessAt ?? catalog.fetchedAt);
  const versionError = versionActionError ?? readinessError ?? localVersionError;
  const offeredUpdate =
    launcherUpdate?.state === "updateAvailable" ? launcherUpdate.offer : null;
  const showUpdateNotice =
    offeredUpdate !== null && dismissedUpdateVersion !== offeredUpdate.version;
  const showRollbackWarning =
    rollbackNotice !== null && dismissedRollbackAt !== rollbackNotice.occurredAt;
  const pageSummary =
    view === "play"
      ? "Installed builds, ready to launch."
      : view === "versions"
        ? `${entries.length} builds · Updated ${savedTime}`
        : view === "mods"
          ? "Metadata patches (.txt) and scripts (.pluto / .lua) for U8+ 64-bit builds (excluding 32-bit 13.1.1)."
          : view === "config"
            ? "Server, services, and per-build Bootstrapper settings."
            : "Runtime, updates, storage, and diagnostics.";
  const closeGuardCopy = closePrompt ? closePromptCopy(closePrompt) : null;

  return (
    <DisplayUnitsContext.Provider value={displayUnitsContext}>
      <div className="app-shell">
      <aside className="sidebar">
        <div className="brand-lockup">
          <BrandMark />
          <div>
            <span className="brand-name">OpenWF</span>
            <span className="brand-subtitle">Launcher</span>
          </div>
        </div>

        <nav className="side-nav" aria-label="Primary navigation">
          {(["play", "versions", "mods", "config", "settings"] as const).map((item) => {
            const label =
              item === "play"
                ? "Play"
                : item === "versions"
                  ? "Versions"
                  : item === "mods"
                    ? "Mods"
                    : item === "config"
                      ? "Config"
                      : "Settings";
            return (
              <button
                type="button"
                key={item}
                className={view === item ? "nav-item is-active" : "nav-item"}
                aria-current={view === item ? "page" : undefined}
                onClick={() => setView(item)}
              >
                <ViewIcon view={item} />
                <span className="nav-label">{label}</span>
              </button>
            );
          })}
        </nav>
        <div className="sidebar-footer">
          <nav className="sidebar-links" aria-label="OpenWF and project links">
            {SIDEBAR_LINKS.map((link) => (
              <button
                type="button"
                key={link.target}
                className={
                  link.target === "launcherGuide"
                    ? "sidebar-link sidebar-link-wide"
                    : "sidebar-link"
                }
                title={link.tooltip}
                aria-label={link.accessibleLabel}
                onClick={() => openSidebarLink(link.target)}
              >
                <ExternalLinkIcon target={link.target} />
                <span>{link.label}</span>
              </button>
            ))}
          </nav>
          <div className="sidebar-tagline">
            {launcherVersion ? `Launcher Version ${launcherVersion}` : "Launcher"}
          </div>
          {externalLinkError ? (
            <div className="sidebar-link-error" role="alert">
              {externalLinkError}
            </div>
          ) : null}
        </div>
      </aside>

      <main className={view === "versions" ? "main-content is-versions" : "main-content"} aria-label="Main content">
        <header className="page-header">
          <div className="page-title">
            <h1>
              {view === "play"
                ? "Play"
                : view === "versions"
                  ? "Versions"
                  : view === "mods"
                    ? "Mods"
                    : view === "config"
                      ? "Config"
                      : "Settings"}
            </h1>
            <p className="page-summary">{pageSummary}</p>
          </div>
          {view === "versions" ? (
            <button
              type="button"
              className="button secondary"
              onClick={() => void runRefresh()}
              disabled={isRefreshing}
            >
              <RefreshIcon spinning={isRefreshing} />
              {isRefreshing ? "Refreshing…" : "Refresh versions"}
            </button>
          ) : null}
        </header>

        {view !== "settings" && (showRollbackWarning || showUpdateNotice) ? (
          <div className="app-update-notices">
            {showRollbackWarning && rollbackNotice ? (
              <div className="banner is-danger update-rollback-banner" role="alert">
                <div>
                  <strong>Launcher update failed and was automatically rolled back</strong>
                  <p>{rollbackNotice.message}</p>
                  <p>
                    Local runtime log: <code>{rollbackNotice.logPath}</code>
                  </p>
                </div>
                <button
                  type="button"
                  className="button quiet compact"
                  onClick={() => setDismissedRollbackAt(rollbackNotice.occurredAt)}
                >
                  Dismiss
                </button>
              </div>
            ) : null}
            {showUpdateNotice && offeredUpdate && launcherUpdate ? (
              <div className="banner update-notice" role="status">
                <div>
                  <strong>Launcher update available on the Stable channel</strong>
                  <p>
                    <strong>
                      v{launcherUpdate.currentVersion} → v{offeredUpdate.version}
                    </strong>
                    {" · "}
                    {formatByteSize(offeredUpdate.sizeBytes, displayUnits.sizeUnit)}
                    {" · "}
                    {launcherUpdate.stagedReady
                      ? "Downloaded and verified, ready to install from Settings."
                      : "Nothing is downloaded or replaced until you choose."}
                  </p>
                </div>
                <div className="banner-actions">
                  <button
                    type="button"
                    className="button secondary compact"
                    onClick={() => {
                      setDismissedUpdateVersion(offeredUpdate.version);
                      setView("settings");
                      setLauncherUpdateFocus((value) => value + 1);
                    }}
                  >
                    View update
                  </button>
                  <button
                    type="button"
                    className="button quiet compact"
                    onClick={() => setDismissedUpdateVersion(offeredUpdate.version)}
                  >
                    Later
                  </button>
                </div>
              </div>
            ) : null}
          </div>
        ) : null}

        {/* Views stay mounted; active views reload once on entry and on refreshKey. */}
        <div className="view-pane" hidden={view !== "play"}>
          <PlayView
            active={view === "play"}
            refreshKey={refreshKey}
            onOpenSettings={openGeneralSettings}
            onOpenSettingsFolder={openLauncherFolderSettings}
            onOpenStorage={openStorageSettings}
            onOpenConfig={openConfigServices}
            onOpenVersions={() => setView("versions")}
            onDataChanged={bumpRefresh}
            catalogTitles={catalogTitles}
            catalogEntries={entries}
            incomingJob={incomingPlayJob?.job ?? null}
            incomingAutoInstall={incomingPlayJob?.installAfter === true}
          />
        </div>
        <div className="view-pane" hidden={view !== "settings"}>
          <SettingsView
            refreshKey={refreshKey}
            onDataChanged={bumpRefresh}
            active={view === "settings"}
            launcherUpdateStatus={launcherUpdate}
            onLauncherUpdateStatusChange={applyLauncherUpdateStatus}
            focusLauncherUpdates={launcherUpdateFocus}
            focusGeneralSettings={generalSettingsFocus}
            focusLauncherFolder={launcherFolderFocus}
            focusStorage={storageSettingsFocus}
          />
        </div>
        <div className="view-pane" hidden={view !== "config"}>
          <ConfigView
            active={view === "config"}
            refreshKey={refreshKey}
            onDataChanged={bumpRefresh}
            focusServicesSection={configServicesFocus}
          />
        </div>
        <div className="view-pane" hidden={view !== "mods"}>
          <ModsView active={view === "mods"} refreshKey={refreshKey} onOpenVersions={() => setView("versions")} />
        </div>

        <div className="view-pane versions-pane" hidden={view !== "versions"}>
          <div className="view-stack versions-stack">
            {error ? (
              <div className="banner is-error" role="alert">
                <div>
                  <strong>Couldn’t refresh versions</strong>
                  <p>{error.message}</p>
                  {error.detail ? (
                    <details className="technical">
                      <summary>Details</summary>
                      <code>{error.detail}</code>
                    </details>
                  ) : null}
                </div>
                {error.retryable && !isRefreshing ? (
                  <button type="button" className="button secondary" onClick={() => void runRefresh()}>
                    Try again
                  </button>
                ) : null}
              </div>
            ) : null}
            {versionError ? (
              <div className="banner is-error" role="alert">
                <div>
                  <strong>{versionActionErrorTitle(versionError)}</strong>
                  <p>{versionError.message}</p>
                  {versionError.detail ? (
                    <details className="technical">
                      <summary>Details</summary>
                      <code>{versionError.detail}</code>
                    </details>
                  ) : null}
                </div>
                <button
                  type="button"
                  className="button quiet compact"
                  onClick={() => {
                    setVersionActionError(null);
                    setReadinessError(null);
                    setLocalVersionError(null);
                  }}
                >
                  Dismiss
                </button>
              </div>
            ) : null}

            <div className="library-toolbar" aria-label="Version filters">
              <label className="search-box">
                <SearchIcon />
                <span className="visually-hidden">Search versions</span>
                <input
                  type="search"
                  value={query}
                  onChange={(event) => setQuery(event.target.value)}
                  placeholder="Search versions or titles"
                />
              </label>
              <button
                type="button"
                className={
                  oneClickOnly
                    ? "filter-chip one-click-filter is-active"
                    : "filter-chip one-click-filter"
                }
                aria-pressed={oneClickOnly}
                title="Show only versions that can be installed in one click now. Installed, user-install, and unsupported rows are hidden."
                onClick={() => setOneClickOnly((active) => !active)}
              >
                One-click ready only
                <span>{readinessEntries ? oneClickCount : "…"}</span>
              </button>
              <button
                type="button"
                className={
                  hideKnownIssues
                    ? "filter-chip known-issues-filter is-active"
                    : "filter-chip known-issues-filter"
                }
                aria-pressed={hideKnownIssues}
                title="Hide versions with known gameplay issues or language restrictions. Builds with only automatic fixes stay visible."
                onClick={() => setHideKnownIssues((active) => !active)}
              >
                Hide known issues
                <span>{knownIssueCount}</span>
              </button>
              <div className="filter-row" role="group" aria-label="Filter by type">
                {KIND_FILTERS.map((filter) => {
                  const count = filter.id === "all" ? entries.length : counts[filter.id];
                  const active = filter.id === kindFilter;
                  return (
                    <button
                      type="button"
                      key={filter.id}
                      className={active ? "filter-chip is-active" : "filter-chip"}
                      aria-pressed={active}
                      onClick={() => setKindFilter(filter.id)}
                    >
                      {filter.label}
                      <span>{count}</span>
                    </button>
                  );
                })}
              </div>
            </div>

            <div className="workspace-grid">
              <section className="table-panel" aria-label="Archived versions">
                <VersionTable
                  entries={filteredEntries}
                  installability={installability}
                  knownIssues={knownIssuesByEntry}
                  archiveNoteLinks={archiveNoteLinksByEntry}
                  checkingOneClick={
                    oneClickOnly && readinessEntries === null && readinessError === null
                  }
                  selectedId={effectiveSelectedEntry?.stableId ?? null}
                  onSelect={setSelectedId}
                />
                <footer className="table-footer">
                  <span>
                    {filteredEntries.length} of {entries.length} versions
                  </span>
                </footer>
              </section>
              <VersionDetails
                entry={effectiveSelectedEntry}
                readiness={selectedReadiness}
                knownIssues={selectedKnownIssues}
                installAction={selectedInstallAction}
                installBusy={versionActionBusy}
                magnetBusy={magnetBusy}
                importBusy={importBusy}
                toolsInputBusy={toolsInputBusy}
                runtimeReady={versionLocal?.runtimeReady === true}
                optionalPatchLabel={selectedInstance?.optionalPatchLabel ?? null}
                optionalPatchApplied={selectedInstance?.optionalPatchApplied === true}
                optionalPatchBusy={optionalPatchBusy}
                onInstall={() => void startVersionInstall(selectedEntry?.stableId ?? "", selectedInstallAction)}
                onInstallOptionalPatch={() =>
                  void installSelectedOptionalPatch(selectedInstance?.id ?? "")
                }
                onOpenMagnet={() => void openMagnet(selectedEntry?.stableId ?? "")}
                onImportFolder={() => void importUserFolder(selectedEntry?.stableId ?? "")}
                onProvideToolsArchive={() => void provideToolsBundle("archive")}
                onProvideToolsFolder={() => void provideToolsBundle("folder")}
              />
            </div>
          </div>
        </div>
      </main>
      </div>
      {closePrompt ? (
        <ModalDialog
          role="alertdialog"
          labelledBy="close-guard-title"
          describedBy="close-guard-description"
          onClose={() => {
            if (!closeBusy) {
              setClosePrompt(null);
              setCloseError(null);
            }
          }}
          closeDisabled={closeBusy}
        >
          <h2 id="close-guard-title">
            {closeGuardCopy?.title}
          </h2>
          <p id="close-guard-description">
            {closeGuardCopy?.description}
          </p>
          {closeError ? (
            <div className="mods-dialog-error" role="alert">
              <p>{closeError}</p>
            </div>
          ) : null}
          {closePrompt.canCloseAnyway ? (
            <p>
              OpenWF couldn’t confirm that the session and active jobs have stopped. You can still
              close the window.
            </p>
          ) : null}
          <div className="dialog-actions">
            <button
              type="button"
              className="button secondary"
              disabled={closeBusy}
              onClick={() => {
                setClosePrompt(null);
                setCloseError(null);
              }}
            >
              Cancel
            </button>
            {closePrompt.canCloseAnyway ? (
              <button
                type="button"
                className="button danger"
                disabled={closeBusy}
                onClick={() => void closeWindowAnyway()}
              >
                Close anyway
              </button>
            ) : (
              <button
                type="button"
                className="button danger"
                disabled={closeBusy}
                onClick={() => void confirmCloseExit()}
              >
                {closeBusy
                  ? "Stopping…"
                  : closePrompt.kind === "session"
                    ? "Stop session and exit"
                    : closePrompt.job?.canPause
                      ? "Pause and exit"
                      : "Cancel job and exit"}
              </button>
            )}
          </div>
        </ModalDialog>
      ) : null}
    </DisplayUnitsContext.Provider>
  );
}
