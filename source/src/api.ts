import { invoke } from "@tauri-apps/api/core";

/** Row categories used by the OpenWF version archive. */
export type CatalogKind =
  | "steamRelease"
  | "updatePatch"
  | "userInstallation"
  | "cafeRelease";

export type VersionRelation = "exact" | "approximate" | "before" | "unknown";

export interface NoteLink {
  text: string;
  href: string;
}

/** Normalized archive metadata returned by the Rust core. */
export interface CatalogEntry {
  stableId: string;
  archiveId: string;
  kind: CatalogKind;
  buildLabel: string | null;
  versionLabel: string;
  versionText: string;
  versionRelation: VersionRelation;
  title: string;
  notes: string;
  noteLinks: NoteLink[];
  baseManifestId: string | null;
  steamManifestId: string | null;
  megaUrl: string | null;
  magnetUri: string | null;
  languages: string[];
  graphicsDrivers: string[];
  catLabelsMagnet: string | null;
  discoveryWarnings: string[];
}

export interface CatalogWarning {
  archiveId: string | null;
  message: string;
}

export interface CommandError {
  code: string;
  message: string;
  detail: string | null;
  retryable: boolean;
  /** The action needs an elevated Windows process before it can continue. */
  requiresElevation?: boolean;
  /** Structured bind-check evidence for `server_port_in_use`. */
  portConflict?: ServerPortCheck | null;
  /** Exact missing Windows runtime packages/DLLs for `vc_redist_missing`. */
  missingPrerequisites?: MissingPrerequisite[] | null;
}

export interface CatalogView {
  entries: CatalogEntry[];
  warnings: CatalogWarning[];
  fetchedAt: string;
  sourceUrl: string;
  origin: "saved" | "bundledSeed";
  initialRefreshCompleted: boolean;
  lastAttemptAt: string | null;
  lastSuccessAt: string | null;
  lastError: string | null;
  storageWarning: CommandError | null;
}

/** Read the local catalog. This command never makes a network request. */
export function loadCatalog(): Promise<CatalogView> {
  return invoke<CatalogView>("load_catalog");
}

/** Explicitly fetch the archive. The UI calls this on first setup or click only. */
export function refreshCatalog(): Promise<CatalogView> {
  return invoke<CatalogView>("refresh_catalog");
}

export type ReadinessBlockerCode =
  | "versionNotExact"
  | "versionLabelMissing"
  | "steamManifestMissing"
  | "steamManifestInvalid"
  | "baseManifestMissing"
  | "baseManifestInvalid"
  | "patchSourceMissing"
  | "patchSourceInvalid"
  | "archiveWebSeedMissing"
  | "archiveFormatUnsupported"
  | "installCapabilitiesUnavailable"
  | "catalogRecipeInvalid"
  | "manualImportNotImplemented"
  | "cafeLayoutUnverified"
  | "legacyToolsBundleRequired"
  | "userInstallUnsupported"
  | "userInstallMagnetMissing"
  | "userInstallMagnetInvalid";

export interface ExecutionPin {
  version: string;
  baseManifestId: string;
  depotId: string;
}

export interface ReadinessEntry {
  stableId: string;
  kind: CatalogKind;
  version: string;
  status: "ready" | "blocked";
  method: "directoryPatch7z" | "wimUpdate7z" | "steamDepotMango" | "userInstallImport" | null;
  executionPin: ExecutionPin | null;
  blockers: { code: ReadinessBlockerCode; message: string }[];
  /** Concise description of exact built-in historical fixes for this row. */
  legacyFixSummary: string | null;
  hasBuiltInFix: boolean;
  /** 16.5.5 can crash without the optional local Chat server. */
  requiresChatServer: boolean;
  requiresToolsBundle: boolean;
  toolsBundleReady: boolean;
}

export interface InstallReadinessReport {
  schemaVersion: number;
  generatedAt: string;
  catalogOrigin: "saved" | "bundledSeed";
  catalogFetchedAt: string;
  compiledRecipes: ExecutionPin[];
  summary: {
    total: number;
    ready: number;
    blocked: number;
    byKind: { kind: CatalogKind; total: number; ready: number; blocked: number }[];
  };
  entries: ReadinessEntry[];
}

/** Compare local catalog rows with validated native installer recipes. Read-only. */
export function getInstallReadiness(): Promise<InstallReadinessReport> {
  return invoke<InstallReadinessReport>("get_install_readiness");
}

export interface InstalledInstance {
/** Validated direct folder name under Games\. */
  id: string;
  /** Numeric game version used for player-data compatibility. */
  version: string;
  /** Stable catalog row identity; empty for legacy manifests. */
  catalogId: string;
  /** Installed Bootstrapper filename, or null for a no-DLL < U8 launch. */
  bootstrapperDll: string | null;
  /** Executable from the manifest; defaults to Warframe.x64.exe for old installs. */
  executableName: string;
  /** Build-specific languages; empty means unrestricted/default. */
  supportedLanguages: string[];
  /** Build-specific graphics drivers; empty means unrestricted/default. */
  supportedGraphicsDrivers: string[];
  instanceDirectory: string;
  /** Result of quick manifest verification; not a deep content scan. */
  integrityStatus: "ok" | "damaged" | "missing_manifest" | "invalid_manifest";
  /** Pinned optional patch available for this installed build, if any. */
  optionalPatchLabel: string | null;
  /** True when the installed manifest records the pinned optional patch. */
  optionalPatchApplied: boolean;
}

export interface InstalledIssue {
  path: string;
  kind: "missing" | "reparse_point" | "not_file" | "size_mismatch" | "digest_mismatch";
  detail: string;
}

export interface InstalledVerification {
  status: "ok" | "damaged" | "missing_manifest" | "invalid_manifest";
  targetVersion: string | null;
  deep: boolean;
  filesExpected: number;
  filesChecked: number;
  bytesExpected: number;
  bytesHashed: number;
  issues: InstalledIssue[];
  issuesOmitted: number;
}

export interface SessionView {
  instanceId: string;
  /** Null for a standalone server-only session. */
  gamePid: number | null;
  /** False when the game is using an external server configured in Client Config.json. */
  serverManaged?: boolean;
  /** True when the session runs SpaceNinjaServer without a game client. */
  serverOnly?: boolean;
  serverPid: number | null;
  /** Active SpaceNinjaServer loopback HTTP port for this session. */
  httpPort: number | null;
  httpEndpoint: string | null;
  httpsEndpoint: string | null;
  profileDirectory: string;
  serverDataDirectory: string;
  playerDataBackup: PlayerDataBackupReceipt | null;
}

export type PlayerDataChoice = "backupAndContinue" | "continueWithoutBackup";
export type PlayerDataRelation = "firstUse" | "same" | "upgrade" | "downgrade";

export interface PlayerDataCompatibility {
  version: string;
  newestVersion: string | null;
  lastVersion: string | null;
  relation: PlayerDataRelation;
}

export interface SavedPlayerData {
  id: string;
  name: string;
  newestVersion: string | null;
  lastVersion: string | null;
  lastUsedAtMs: number | null;
  createdAtMs: number;
  kind: string;
  files: number;
  bytes: number;
}

export type PlayerDataBackupReceipt = SavedPlayerData;

export interface PlayerDataUsage {
  newestVersion: string;
  lastVersion: string;
  lastUsedAtMs: number;
}

export interface PlayerDataStatus {
  active: PlayerDataUsage | null;
  saved: SavedPlayerData[];
  /** Non-fatal problems in individual saved folders; valid backups stay listed. */
  warnings: string[];
}

export interface RestorePlayerDataReceipt {
  restored: SavedPlayerData;
  preserved: SavedPlayerData | null;
}

export interface FreshPlayerDataReceipt {
  preserved: SavedPlayerData | null;
}

export interface TrashPlayerDataReceipt {
  trashed: SavedPlayerData;
  /** Snapshot directory that was permanently deleted. */
  removedFrom: string;
}

export interface ExistingDatabaseCandidate {
  sourceDir: string;
  relativeLabel: string;
  sizeBytes: number;
  modifiedAtMs: number;
}

/** Native folder picker for an existing SpaceNinjaServer MongoDB database folder. */
export function pickExistingDatabaseFolder(): Promise<string | null> {
  return invoke<string | null>("pick_existing_database_folder");
}

/** Read-only scan of a folder for existing SpaceNinjaServer MongoDB databases. */
export function inspectExistingDatabaseFolder(
  folderPath: string,
): Promise<ExistingDatabaseCandidate[]> {
  return invoke<ExistingDatabaseCandidate[]>("inspect_existing_database_folder", { folderPath });
}

/** Back up active player data first, then activate a verified copy of the selected database. */
export function importPlayerDataDatabase(sourceDir: string): Promise<PlayerDataStatus> {
  return invoke<PlayerDataStatus>("import_player_data_database", { sourceDir });
}

/** Read-only comparison of the selected build with the newest recorded launch. */
export function getPlayerDataCompatibility(version: string): Promise<PlayerDataCompatibility> {
  return invoke<PlayerDataCompatibility>("get_player_data_compatibility", { version });
}

export function getPlayerDataStatus(): Promise<PlayerDataStatus> {
  return invoke<PlayerDataStatus>("get_player_data_status");
}

/** Explicit manual snapshot. Native code refuses while a launcher session exists. */
export function backupPlayerData(name: string | null = null): Promise<PlayerDataBackupReceipt> {
  return invoke<PlayerDataBackupReceipt>("backup_player_data", { name });
}

/** Restore creates a new active working copy and preserves the replaced data. */
export function restorePlayerData(snapshotId: string): Promise<RestorePlayerDataReceipt> {
  return invoke<RestorePlayerDataReceipt>("restore_player_data", { snapshotId });
}

/** Preserve current data, then clear active history for a new SNS database. */
export function startFreshPlayerData(): Promise<FreshPlayerDataReceipt> {
  return invoke<FreshPlayerDataReceipt>("start_fresh_player_data");
}

/** Permanently delete one saved backup folder; active data and other backups are untouched. */
export function trashPlayerData(snapshotId: string): Promise<TrashPlayerDataReceipt> {
  return invoke<TrashPlayerDataReceipt>("trash_player_data", { snapshotId });
}

export interface RunningWarframe {
  pid: number;
  executableName: string;
  /** Full executable path when Windows permits the read-only query. */
  imagePath: string | null;
  /** True for a game process under this launcher's own Games folder. */
  managedInstance: boolean;
}

export interface LiveGuardView {
  /** True when no external/live Warframe process is running. */
  clear: boolean;
  processes: RunningWarframe[];
}

/** Read-only process check. Errors are fail-closed and never stop any process. */
export function checkLiveWarframe(): Promise<LiveGuardView> {
  return invoke<LiveGuardView>("check_live_warframe");
}

export interface SessionStatus {
  running: boolean;
  session: SessionView | null;
}

/** Scan the launcher-owned Games folder. Never starts a process. */
export function listInstalled(): Promise<InstalledInstance[]> {
  return invoke<InstalledInstance[]>("list_installed");
}

/** Quick checks sizes plus exe/DLL hashes. Deep hashes every recorded file. */
export function verifyInstalledFiles(instanceId: string, deep: boolean): Promise<InstalledVerification> {
  return invoke<InstalledVerification>("verify_installed_files", { instanceId, deep });
}

/** Start the local runtime and one installed build after the native live guard. */
export function launchInstance(
  instanceId: string,
  playerDataChoice: PlayerDataChoice | null = null,
  acknowledgeMissingChatServer = false,
): Promise<SessionView> {
  return invoke<SessionView>("launch_instance", {
    instanceId,
    playerDataChoice,
    acknowledgeMissingChatServer,
  });
}

/** Start only the bundled SpaceNinjaServer, without launching a game. */
export function startServerOnly(): Promise<SessionView> {
  return invoke<SessionView>("start_server_only");
}

export interface ToolsBundleReceipt {
  id: string;
  label: string;
  cacheDirectory: string;
  treeSha256: string;
  files: number;
  bytes: number;
}

/** Native picker for the upstream Mega-distributed Tools archive (.7z/.zip). */
export function pickToolsBundleArchive(): Promise<ToolsBundleReceipt | null> {
  return invoke<ToolsBundleReceipt | null>("pick_tools_bundle_archive");
}

/** Native picker for an already extracted folder named Tools or containing Tools. */
export function pickToolsBundleFolder(): Promise<ToolsBundleReceipt | null> {
  return invoke<ToolsBundleReceipt | null>("pick_tools_bundle_folder");
}

export function sessionStatus(): Promise<SessionStatus> {
  return invoke<SessionStatus>("session_status");
}

export interface ServerDataStatus {
  dataDirectory: string;
  databaseDirectory: string;
  configFile: string;
  dataInitialized: boolean;
  legacyDatabasePresent: boolean;
  message: string;
}

export type NrsMode = "off" | "eNrs" | "oNrs" | "custom";

/** Editable SpaceNinjaServer settings and read-only NRS details. */
export interface ServerSettingsView {
  skipTutorial: boolean;
  autoCreateAccount: boolean;
  httpPort: number;
  httpsPort: number;
  bindAddress: string;
  myAddress: string;
  chatEnabled: boolean;
  hubEnabled: boolean;
  administratorNames: string[];
  nrsMode: NrsMode;
  nrsAddresses: string[];
  dtls: number | null;
}

export interface ServerSettingsUpdate {
  skipTutorial: boolean;
  autoCreateAccount: boolean;
  httpPort: number;
  httpsPort: number;
  bindAddress: string;
  myAddress: string;
  chatEnabled: boolean;
  hubEnabled: boolean;
  administratorNames: string[];
  nrsMode: NrsMode;
}

export type PortState = "free" | "occupied" | "usedByLauncher";

export interface PortObservation {
  port: number;
  state: PortState;
}

export interface ServerPortPair {
  httpPort: number;
  httpsPort: number;
}

export interface ServerPortCheck {
  http: PortObservation;
  https: PortObservation;
  suggested: ServerPortPair | null;
  sessionActive: boolean;
}

export interface ClientQuickSettings {
  server_host: string;
  http_port: number;
  https_port: number;
  fallback_language: string;
  fallback_languageVO: string;
  fallback_graphicsDriver: string;
  fallback_windowMode: number;
  fov_override: number;
  skip_mission_start_timer: boolean;
  pause_always_stops_time: boolean;
  keep_console_open: boolean;
  autologin: boolean;
  autologin_email: string;
  disable_nrs_connection: boolean;
}

export interface ClientSettingsSave {
  settings: ClientQuickSettings;
  changed: boolean;
}

export interface OptionalServiceInfo {
  id: "chat" | "hub";
  label: string;
  version: string;
  installed: boolean;
  executablePath: string;
}

export interface OptionalServicesStatus {
  chat: OptionalServiceInfo;
  hub: OptionalServiceInfo;
  runtimeReady: boolean;
}

export interface StrippedAssetsStatus {
  installed: boolean;
  version: string;
  destination: string;
  archiveBytes: number;
}

export interface OptionalServiceReceipt {
  service: "chat" | "hub";
  label: string;
  version: string;
  executablePath: string;
  archiveBytes: number;
  archiveSha256: string;
  alreadyInstalled: boolean;
}

export interface StrippedAssetsReceipt {
  version: string;
  destination: string;
  archiveBytes: number;
  archiveSha256: string;
  alreadyInstalled: boolean;
}

/** Read SpaceNinjaServer settings without creating OpenWF-Core\ServerData\config.json. */
export function getServerSettings(): Promise<ServerSettingsView> {
  return invoke<ServerSettingsView>("get_server_settings");
}

/** Non-destructively merge changed SNS preferences; only port changes are refused during a session. */
export function saveServerSettings(settings: ServerSettingsUpdate): Promise<ServerSettingsView> {
  return invoke<ServerSettingsView>("save_server_settings", { settings });
}

/** Real TCP bind checks on 127.0.0.1 and 0.0.0.0 for HTTP and HTTPS. */
export function checkServerPorts(): Promise<ServerPortCheck> {
  return invoke<ServerPortCheck>("check_server_ports");
}

/** Re-probe and switch to free ports; refused while a game session is active. */
export function switchToFreeServerPorts(httpPort: number, httpsPort: number): Promise<ServerPortCheck> {
  return invoke<ServerPortCheck>("switch_to_free_server_ports", { httpPort, httpsPort });
}

/** Read common Bootstrapper settings for one installed build. No secrets returned. */
export function getClientSettings(instanceId: string): Promise<ClientQuickSettings> {
  return invoke<ClientQuickSettings>("get_client_settings", { instanceId });
}

/** Merge only changed common Bootstrapper fields; the password hash is untouched. */
export function saveClientSettings(
  instanceId: string,
  settings: ClientQuickSettings,
): Promise<ClientSettingsSave> {
  return invoke<ClientSettingsSave>("save_client_settings", { instanceId, settings });
}

export type InstanceQuickFolder = "metadataPatches" | "scripts";

/** Create (if missing) and open one closed official OpenWF instance folder. */
export function openInstanceModFolder(instanceId: string, folder: InstanceQuickFolder): Promise<void> {
  return invoke<void>("open_instance_mod_folder", { instanceId, folder });
}

/** Open one validated installed build folder under Games\ in File Explorer. */
export function openInstanceFolder(instanceId: string): Promise<string> {
  return invoke<string>("open_instance_folder", { instanceId });
}

export type ModKind = "metadataPatch" | "script";

/** One copied mod in the central library. Paths stay native, never in the webview. */
export interface ModEntry {
  id: string;
  name: string;
  kind: ModKind;
  fileName: string;
  sha256: string;
  sizeBytes: number;
  addedAt: string;
  notes: string | null;
  minMajorVersion: number | null;
  maxMajorVersion: number | null;
}

export interface PickedModFile {
  kind: ModKind;
  sourcePath: string;
  fileName: string;
}

export interface ModAdvisory {
  code: string;
  severity: "warning" | "block";
  message: string;
  modId: string | null;
  modName: string | null;
}

export interface ModConflict {
  code: string;
  message: string;
  kind: ModKind | null;
  fileName: string | null;
  modIds: string[];
}

/** A supported file already in an official folder that the launcher does not own. */
export interface UnmanagedModFile {
  fileName: string;
  kind: ModKind;
  sizeBytes: number;
}

/** One stock sample script extracted by the OpenWF Bootstrapper. */
export interface BuiltInScriptEntry {
  fileName: string;
  displayName: string;
  relativePath: string;
  sizeBytes: number;
  autoStart: boolean;
}

/** Ordered loadout, compatibility guidance, unmanaged files, and blockers for one build. */
export interface InstanceModsView {
  instanceId: string;
  buildVersion: string;
  buildMajorVersion: number | null;
  modernBootstrapper: boolean;
  enabledModIds: string[];
  enabledMods: ModEntry[];
  metadataPatchesEnabled: boolean;
  scriptsEnabled: boolean;
  autoStartScriptIds: string[];
  advisories: ModAdvisory[];
  conflicts: ModConflict[];
  unmanagedFileCount: number;
  unmanagedFiles: UnmanagedModFile[];
  builtInScripts: BuiltInScriptEntry[];
}

export interface AdoptModReceipt {
  entry: ModEntry;
  view: InstanceModsView;
}

export interface ModTrashReceipt {
  modId: string;
  name: string;
  removedFrom: string;
}

/** Read the central library only. Never contacts the network or enables a mod. */
export function listModLibrary(): Promise<ModEntry[]> {
  return invoke<ModEntry[]>("list_mod_library");
}

/** Native file picker filtered by one kind, or `"any"` for all supported mod files. */
export function pickModFile(kind: ModKind | "any"): Promise<PickedModFile | null> {
  return invoke<PickedModFile | null>("pick_mod_file", { kind });
}

/** Native multi-file picker filtered by one kind, or `"any"` for all supported mod files. */
export function pickModFiles(kind: ModKind | "any"): Promise<PickedModFile[]> {
  return invoke<PickedModFile[]>("pick_mod_files", { kind });
}

/** Copy one user-selected file into the library. Never auto-enables it. */
export function importMod(
  name: string,
  kind: ModKind,
  sourcePath: string,
  notes: string | null,
  minMajorVersion: number | null = null,
  maxMajorVersion: number | null = null,
): Promise<ModEntry> {
  return invoke<ModEntry>("import_mod", {
    name,
    kind,
    sourcePath,
    notes,
    minMajorVersion,
    maxMajorVersion,
  });
}

/** Permanently remove a disabled library mod's launcher copy. */
export function trashLibraryMod(modId: string): Promise<ModTrashReceipt> {
  return invoke<ModTrashReceipt>("trash_library_mod", { modId });
}

/** Read ordered selection, compatibility advisories, unmanaged count, and conflicts. */
export function getInstanceMods(instanceId: string): Promise<InstanceModsView> {
  return invoke<InstanceModsView>("get_instance_mods", { instanceId });
}

/** Apply a validated loadout atomically with native rollback; refused while busy. */
export function setInstanceMods(
  instanceId: string,
  enabledModIds: string[],
  metadataPatchesEnabled: boolean,
  scriptsEnabled: boolean,
  autoStartScriptIds: string[],
): Promise<InstanceModsView> {
  return invoke<InstanceModsView>("set_instance_mods", {
    instanceId,
    enabledModIds,
    metadataPatchesEnabled,
    scriptsEnabled,
    autoStartScriptIds,
  });
}

/** Toggle one stock sample's entry in Client Config.json without touching the file. */
export function setBuiltInScriptAutoStart(
  instanceId: string,
  fileName: string,
  autoStart: boolean,
): Promise<InstanceModsView> {
  return invoke<InstanceModsView>("set_built_in_script_auto_start", {
    instanceId,
    fileName,
    autoStart,
  });
}

/** Copy an existing unmanaged folder file into the library and enable it in place. */
export function adoptInstanceMod(
  instanceId: string,
  kind: ModKind,
  fileName: string,
): Promise<AdoptModReceipt> {
  return invoke<AdoptModReceipt>("adopt_instance_mod", { instanceId, kind, fileName });
}

/** Ensure (if needed) and open OpenWF-Core\\ServerData\\config.json in the default editor. */
export function openServerConfigFile(): Promise<void> {
  return invoke<void>("open_server_config_file");
}

/** Ensure (if needed) and open one selected build's raw Bootstrapper config. */
export function openClientConfigFile(instanceId: string): Promise<void> {
  return invoke<void>("open_client_config_file", { instanceId });
}

export function getOptionalServicesStatus(): Promise<OptionalServicesStatus> {
  return invoke<OptionalServicesStatus>("get_optional_services_status");
}

export function getStrippedAssetsStatus(): Promise<StrippedAssetsStatus> {
  return invoke<StrippedAssetsStatus>("get_stripped_assets_status");
}

/** Install one pinned official optional Windows service into OpenWF-Core\\Services. */
export function startOptionalServiceInstall(service: "chat" | "hub"): Promise<JobView> {
  return invoke<JobView>("start_optional_service_install", { service });
}

/** Download and stage the server-wide stripped assets as a pausable job. */
export function startStrippedAssetsInstall(): Promise<JobView> {
  return invoke<JobView>("start_stripped_assets_install");
}

export interface RemovalReceipt {
  version: string;
  /** Installed-build directory that was permanently deleted. */
  removedFrom: string;
}

/** Permanently delete a stopped game build. Never touches OpenWF-Core\\ServerData or caches. */
export function removeInstalled(instanceId: string): Promise<RemovalReceipt> {
  return invoke<RemovalReceipt>("remove_installed", { instanceId });
}

/** Persistent player-account storage, separate from every game version. */
export function getServerDataStatus(): Promise<ServerDataStatus> {
  return invoke<ServerDataStatus>("get_server_data_status");
}

/** Stop only child processes owned by this launcher session. */
export function stopSession(): Promise<SessionView> {
  return invoke<SessionView>("stop_session");
}

/** Stop only the game and keep the managed local SpaceNinjaServer running. */
export function stopGameKeepServer(): Promise<SessionView> {
  return invoke<SessionView>("stop_game_keep_server");
}

export type LocalWebUiTarget = "server" | "bootstrapper";

/**
 * Open a launcher-generated loopback WebUI address in the default browser.
 * The native command accepts only this closed target set, never a URL.
 */
export function openLocalWebUi(target: LocalWebUiTarget): Promise<void> {
  return invoke<void>("open_local_webui", { target });
}

export interface CacheUsage {
  bytes: number;
  /** Regular files, with hard links counted at each path. */
  items: number;
}

export interface CacheStorageStatus {
  bases: CacheUsage;
  patches: CacheUsage;
  /** A running prepare, install, or runtime job blocks cleanup. */
  jobsActive: boolean;
  /** A running launcher-owned game session blocks cleanup. */
  sessionActive: boolean;
}

export interface CacheClearReceipt {
  scope: CacheClearScope;
  clearedBytes: number;
  clearedItems: number;
}

export type CacheClearScope = "bases" | "patches" | "all";

/** Read-only disk usage for retained base and patch download caches. */
export function getCacheStorageStatus(): Promise<CacheStorageStatus> {
  return invoke<CacheStorageStatus>("get_cache_storage_status");
}

/**
 * Permanently clear selected download caches. The native command refuses while
 * any job or launcher session is active and never touches installed games,
 * player data, backups, runtime, setup tools, or notices.
 */
export function clearDownloadCache(scope: CacheClearScope): Promise<CacheClearReceipt> {
  return invoke<CacheClearReceipt>("clear_download_cache", { scope });
}

export interface InstallCandidate {
  catalogId: string;
  version: string;
  source: "verifiedCache";
}

export interface InstallReceipt {
  operationId: string;
  catalogId: string;
  targetVersion: string;
  instanceDirectory: string;
  executableSha256: string;
  bootstrapperSha256: string;
  archiveSha256: string;
  installedFiles: number;
  installedBytes: number;
  manifestSha256: string;
}

export interface UserInstallImportReceipt {
  operationId: string;
  catalogId: string;
  targetVersion: string;
  instanceDirectory: string;
  executableName: string;
  bootstrapperDll: string | null;
  installKind: "userInstallationImport" | "existingGameImport";
  installedFiles: number;
  installedBytes: number;
  manifestSha256: string;
}

/** List verified cache install plans prepared under the launcher root. */
export function listInstallPlans(): Promise<InstallCandidate[]> {
  return invoke<InstallCandidate[]>("list_install_plans");
}

export interface PrepareReceipt {
  catalogId: string;
  version: string;
  planFile: string;
  baseDirectory: string;
  baseReused: boolean;
  archiveSha256: string | null;
}

export interface JobError {
  code: string;
  message: string;
  detail: string | null;
  retryable: boolean;
}

export interface JobView {
  id: string;
  kind:
    | "prepare"
    | "install"
    | "runtime"
    | "service"
    | "strippedAssets"
    | "userImport"
    | "launcherUpdate";
  /** Display label, normally the numeric game version. */
  version: string;
  /** Stable catalog row identity for prepare/install jobs. */
  catalogId: string | null;
  status: "running" | "paused" | "succeeded" | "failed" | "cancelled";
  phase: string;
  message: string;
  bytesDone: number | null;
  bytesTotal: number | null;
  /** Smoothed rolling transfer rate, present only while a transfer is running. */
  bytesPerSecond: number | null;
  /** Remaining whole seconds when both the total size and rate are known. */
  etaSeconds: number | null;
  percent: number | null;
  canCancel: boolean;
  canPause: boolean;
  attempt: number;
  /** ISO timestamp when the current phase began. */
  phaseStartedAt: string;
  updatedAt: string;
  error: JobError | null;
  result:
    | InstallReceipt
    | UserInstallImportReceipt
    | PrepareReceipt
    | RuntimeInstallReceipt
    | OptionalServiceReceipt
    | StrippedAssetsReceipt
    | StagedLauncherUpdate
    | null;
}

/** Start an observable cache-preparation job for one stable catalog row. */
export function startPrepare(catalogId: string): Promise<JobView> {
  return invoke<JobView>("start_prepare", { catalogId });
}

/** Start an observable install job for one stable catalog row. */
export function startInstall(catalogId: string): Promise<JobView> {
  return invoke<JobView>("start_install", { catalogId });
}

/** Hand the catalog's own validated magnet URI to the user's BitTorrent client. */
export function openMagnetLink(catalogId: string): Promise<void> {
  return invoke<void>("open_magnet_link", { catalogId });
}

/** Official destinations accepted by the native external-link allowlist. */
export type ExternalLinkTarget =
  | "openwfWebsite"
  | "openwfDiscord"
  | "githubRepo"
  | "launcherGuide";

/** Open one allowlisted official OpenWF or GitHub page in the default browser. */
export function openExternalLink(target: ExternalLinkTarget): Promise<void> {
  return invoke<void>("open_external_link", { target });
}

/** Native completed-download folder picker; returns null when canceled. */
export function pickUserInstallFolder(): Promise<string | null> {
  return invoke<string | null>("pick_user_install_folder");
}

/** Copy a completed user-installation folder into managed staging and commit it. */
export function startUserInstallImport(catalogId: string, sourceDir: string): Promise<JobView> {
  return invoke<JobView>("start_user_install_import", { catalogId, sourceDir });
}

export interface ExistingGameCandidate {
  sourceDir: string;
  relativeLabel: string;
  executableName: string;
  architecture: "x64" | "x86";
  sizeBytes: number;
  detectedVersion: string;
  matchedCatalogId: string | null;
}

/** Read-only scan of an existing Warframe folder for importable game builds. */
export function inspectExistingGameFolder(folderPath: string): Promise<ExistingGameCandidate[]> {
  return invoke<ExistingGameCandidate[]>("inspect_existing_game_folder", { folderPath });
}

/** Copy an existing Warframe folder into Games\<version> as a tracked, cancellable job. */
export function startExistingGameImport(
  sourceDir: string,
  versionLabel: string,
  catalogId: string | null,
): Promise<JobView> {
  return invoke<JobView>("start_existing_game_import", { sourceDir, versionLabel, catalogId });
}

export interface OptionalBuildPatchReceipt {
  instanceId: string;
  patchId: string;
  label: string;
  sha256: string;
  alreadyApplied: boolean;
  updatedFiles: string[];
}

/** Download, verify, and overlay the pinned optional patch for one installed build. */
export function installOptionalBuildPatch(instanceId: string): Promise<OptionalBuildPatchReceipt> {
  return invoke<OptionalBuildPatchReceipt>("install_optional_build_patch", { instanceId });
}

export function getJob(jobId: string): Promise<JobView> {
  return invoke<JobView>("get_job", { jobId });
}

/** The job currently running, including work started outside Play. */
export function getActiveJob(): Promise<JobView | null> {
  return invoke<JobView | null>("get_active_job");
}

export function cancelJob(jobId: string): Promise<JobView> {
  return invoke<JobView>("cancel_job", { jobId });
}

/** Cooperatively pause at the next safe boundary; partial files stay for Resume. */
export function pauseJob(jobId: string): Promise<JobView> {
  return invoke<JobView>("pause_job", { jobId });
}

export interface VcRedistStatus {
  installed: boolean;
  /** Required x64 MSVC runtime DLL names that are not present in System32. */
  missingDlls: string[];
}

/** Read-only check for the x64 Visual C++ 2015-2022 runtime DLLs. */
export function checkVcRedistStatus(): Promise<VcRedistStatus> {
  return invoke<VcRedistStatus>("check_vc_redist_status");
}

/**
 * Download and Authenticode-verify Microsoft's x64 runtime installer, then let
 * Windows prompt for administrator permission and wait for setup to finish.
 */
export function installVcRedist(): Promise<VcRedistStatus> {
  return invoke<VcRedistStatus>("install_vc_redist");
}

export type PrerequisiteId =
  | "vc14_x64"
  | "vc14_x86"
  | "vc12_x64"
  | "vc12_x86"
  | "vc11_x64"
  | "vc11_x86"
  | "vc10_x64"
  | "vc10_x86"
  | "directx_jun2010";

export interface MissingPrerequisite {
  id: PrerequisiteId;
  name: string;
  missingDlls: string[];
  /** `OpenWF server` and/or numeric installed build versions. */
  neededBy: string[];
}

export interface BuildPrerequisiteStatus {
  instanceId: string;
  version: string;
  architecture: "x64" | "x86" | null;
  missingPrerequisiteIds: PrerequisiteId[];
  missingDlls: string[];
}

export interface WindowsPrerequisiteStatus {
  installed: boolean;
  missing: MissingPrerequisite[];
  builds: BuildPrerequisiteStatus[];
  scanWarnings: string[];
}

/** Read-only base-server and PE-import scan for all installed builds. */
export function checkWindowsPrerequisites(): Promise<WindowsPrerequisiteStatus> {
  return invoke<WindowsPrerequisiteStatus>("check_windows_prerequisites");
}

/**
 * Download, Authenticode-verify, and install the selected missing Microsoft
 * packages (or every currently required package when omitted), then return
 * the freshly rechecked status.
 */
export function installWindowsPrerequisites(
  prerequisiteIds?: PrerequisiteId[],
): Promise<WindowsPrerequisiteStatus> {
  return invoke<WindowsPrerequisiteStatus>(
    "install_windows_prerequisites",
    prerequisiteIds === undefined ? {} : { prerequisiteIds },
  );
}

export interface RuntimeSetupStatus {
  label: string;
  installed: boolean;
  invalidExistingRuntime: boolean;
  packageConfigured: boolean;
  setupMethod: "environmentPackage" | "portableBootstrap" | "unavailable";
  packageSizeBytes: number | null;
  packageSha256: string | null;
  runtimeDirectory: string;
  noticesDirectory: string;
  noticesInstalled: boolean;
  configurationError: string | null;
}

export interface VerifiedRuntimeArchive {
  component: string;
  url: string;
  bytes: number;
  sha256: string;
}

export interface RuntimeInstallReceipt {
  label: string;
  source: "environmentPackage" | "portableBootstrap";
  runtimeDirectory: string;
  toolsDirectory: string;
  noticesDirectory: string;
  verifiedArchives: VerifiedRuntimeArchive[];
  manifestComponents: number;
  replacedPrevious: boolean;
  previousRuntimeBackup: string | null;
}

export function getRuntimeSetupStatus(): Promise<RuntimeSetupStatus> {
  return invoke<RuntimeSetupStatus>("get_runtime_setup_status");
}

export function startRuntimeSetup(replaceInvalid = false): Promise<JobView> {
  return invoke<JobView>("start_runtime_setup", { replaceInvalid });
}

export type LauncherLocationSource =
  | "environmentOverride"
  | "portable"
  | "savedPreference"
  | "unconfigured";

export interface LauncherLocationView {
  /** Folder used by this running process, or the suggested default before setup. */
  currentRoot: string;
  source: LauncherLocationSource;
  /** True until first-run folder confirmation activates or schedules the root. */
  needsSetup: boolean;
  preferenceFile: string;
  savedRoot: string | null;
  /** Saved folder waiting for the next application start. */
  pendingRoot: string | null;
  restartRequired: boolean;
  canChange: boolean;
  /** The chosen folder needs Administrator permission in this process. */
  requiresElevation: boolean;
  existingFilesAtCurrentRoot: boolean;
  configurationError: string | null;
}

/** Read the active launcher folder and any saved preference for next start. */
export function getLauncherLocation(): Promise<LauncherLocationView> {
  return invoke<LauncherLocationView>("get_launcher_location");
}

/**
 * Confirm the initial OpenWF folder. Writable folders become active immediately;
 * protected folders return needsSetup with requiresElevation so the UI can ask
 * to restart as administrator.
 */
export function completeInitialSetup(
  path: string,
  allowElevation = false,
): Promise<LauncherLocationView> {
  return invoke<LauncherLocationView>("complete_initial_setup", { path, allowElevation });
}

/**
 * Open the native folder picker without saving. Returns null when cancelled;
 * saving still goes through setLauncherLocation and its validation.
 */
export function pickLauncherFolder(initialPath?: string | null): Promise<string | null> {
  return invoke<string | null>("pick_launcher_folder", { initialPath: initialPath ?? null });
}

/**
 * Validate and save an absolute folder for the next application start. New
 * children of existing folders are created. Protected folders report
 * `launcher_location_requires_elevation` until `allowElevation` is confirmed.
 * The active process never switches roots mid-session.
 */
export function setLauncherLocation(path: string, allowElevation = false): Promise<LauncherLocationView> {
  return invoke<LauncherLocationView>("set_launcher_location", { path, allowElevation });
}

/**
 * Request Administrator permission and relaunch this executable. Resolves
 * after a successful ShellExecuteW; cancellation rejects with a readable,
 * non-fatal error while the current window stays open.
 */
export function restartAsAdministrator(): Promise<void> {
  return invoke<void>("restart_as_administrator");
}

export type SizeUnit = "decimal" | "binary";
export type SpeedUnit = "MBps" | "Mbps";

export interface LauncherPreferences {
  schemaVersion: number;
  /** Start the bundled local SpaceNinjaServer when launching a game. Enabled by default. */
  autoStartServer: boolean;
  /** Show SpaceNinjaServer in its own console window on the next launch. */
  keepServerConsoleOpen: boolean;
  /** Update SpaceNinjaServer on launch when upstream publishes a newer commit. */
  autoUpdateServer: boolean;
  /** Update Bootstrapper and dynamic OpenWF\Hotfix.owf on launch. */
  autoUpdateBootstrapper: boolean;
  /** Background signed GitHub Releases check after launcher startup. */
  checkLauncherUpdatesOnStartup: boolean;
  /** Display sizes as KB/MB/GB or KiB/MiB/GiB. */
  sizeUnit: SizeUnit;
  /** Display transfer rates as MB/s (or MiB/s) or Mbps. */
  speedUnit: SpeedUnit;
  /** Keep verified game downloads after a successful install. Off by default. */
  keepDownloadCache: boolean;
}

export function getPreferences(): Promise<LauncherPreferences> {
  return invoke<LauncherPreferences>("get_preferences");
}

export function setAutoStartServer(enabled: boolean): Promise<LauncherPreferences> {
  return invoke<LauncherPreferences>("set_auto_start_server", { enabled });
}

export function setKeepServerConsole(enabled: boolean): Promise<LauncherPreferences> {
  return invoke<LauncherPreferences>("set_keep_server_console", { enabled });
}

export function setAutoUpdatePreferences(
  autoUpdateServer: boolean,
  autoUpdateBootstrapper: boolean,
): Promise<LauncherPreferences> {
  return invoke<LauncherPreferences>("set_auto_update_preferences", {
    autoUpdateServer,
    autoUpdateBootstrapper,
  });
}

export function setLauncherUpdatePreference(
  checkLauncherUpdatesOnStartup: boolean,
): Promise<LauncherPreferences> {
  return invoke<LauncherPreferences>("set_launcher_update_preferences", {
    checkLauncherUpdatesOnStartup,
  });
}

export function setDisplayPreferences(
  sizeUnit: SizeUnit,
  speedUnit: SpeedUnit,
): Promise<LauncherPreferences> {
  return invoke<LauncherPreferences>("set_display_preferences", {
    sizeUnit,
    speedUnit,
  });
}

/**
 * Keep or automatically clean downloaded Steam bases and patch archives after
 * future successful installs. Off by default; changing this never deletes
 * files already in cache.
 */
export function setCachePreferences(keepDownloadCache: boolean): Promise<LauncherPreferences> {
  return invoke<LauncherPreferences>("set_cache_preferences", { keepDownloadCache });
}

export interface UpdateOutcome {
  component: "bootstrapper" | "spaceNinjaServer";
  status: "updated" | "upToDate" | "offline" | "skipped" | "failed";
  version: string | null;
  updated: boolean;
  message: string;
  warnings: string[];
}

export interface UpdateRunReceipt {
  checkedAt: string;
  bootstrapper: UpdateOutcome | null;
  server: UpdateOutcome | null;
  warnings: string[];
}

/** Manual component update check. Refused while a job, session, or update is active. */
export function checkForOpenwfUpdates(): Promise<UpdateRunReceipt> {
  return invoke<UpdateRunReceipt>("check_for_openwf_updates");
}

export type LauncherUpdateState =
  | "upToDate"
  | "updateAvailable"
  | "offline"
  | "unconfiguredKeys"
  | "verificationFailed"
  | "error";

export interface LauncherUpdateOffer {
  version: string;
  publishedAt: string;
  releaseNotes: string;
  assetName: string;
  sizeBytes: number;
}

export interface RollbackNotice {
  schemaVersion: number;
  failedVersion: string;
  reason: string;
  message: string;
  occurredAt: string;
  targetExecutable: string;
  logPath: string;
  noticePath: string;
  journalPath: string;
  restoredPrevious: boolean;
}

export interface LauncherUpdateStatus {
  currentVersion: string;
  channel: "stable";
  state: LauncherUpdateState;
  offer: LauncherUpdateOffer | null;
  message: string;
  lastRollbackNotice: RollbackNotice | null;
  /** Derived by native re-verification of the staged signature and payload. */
  stagedReady: boolean;
}

/**
 * Check the signed stable release channel. Offline, rate-limit, missing-key,
 * and verification failures are returned as structured states, not thrown.
 * Concurrent calls share one native in-flight request.
 */
export function checkLauncherUpdate(): Promise<LauncherUpdateStatus> {
  return invoke<LauncherUpdateStatus>("check_launcher_update");
}

/** Read the structured failed-update notice without making a network request. */
export function getLastLauncherRollbackNotice(): Promise<RollbackNotice | null> {
  return invoke<RollbackNotice | null>("get_last_launcher_rollback_notice");
}

export interface StagedLauncherUpdate {
  version: string;
  executableName: string;
  executablePath: string;
  sizeBytes: number;
  sha256: string;
  manifestPath: string;
  ready: boolean;
}

/**
 * Explicit consent to download the currently verified offer. Never called by
 * startup checks. Native code refuses while a job or game session is active.
 */
export function startLauncherUpdateDownload(): Promise<JobView> {
  return invoke<JobView>("start_launcher_update_download");
}

export interface ApplyUpdateReceipt {
  version: string;
  journalPath: string;
  helperPid: number;
}

/**
 * Re-verify the staged executable and launch the hidden rollback helper. The
 * Tauri process exits cleanly after the helper starts; the helper relaunches
 * the new launcher only after the parent has exited.
 */
export function applyStagedLauncherUpdate(): Promise<ApplyUpdateReceipt> {
  return invoke<ApplyUpdateReceipt>("apply_staged_launcher_update");
}

export interface RepairAction {
  component: string;
  action: string;
  path: string;
  detail: string;
}

export interface QuickRepairReceipt {
  instanceId: string;
  elapsedMs: number;
  ok: boolean;
  actions: RepairAction[];
  warnings: string[];
  quarantineLikely: boolean;
  quarantineFiles: string[];
  restoredFiles: string[];
  unresolvedFiles: string[];
  guidance: string | null;
}

/** Restore only small critical files and records. Never scans full game assets. */
export function quickRepairInstance(instanceId: string): Promise<QuickRepairReceipt> {
  return invoke<QuickRepairReceipt>("quick_repair_instance", { instanceId });
}

/** Build a single plain-text, redacted diagnostic report (never an archive). */
export function getSupportReport(): Promise<string> {
  return invoke<string>("get_support_report");
}

/** Show a native .txt Save dialog. Resolves to null when the user cancels. */
export function exportSupportReport(): Promise<string | null> {
  return invoke<string | null>("export_support_report");
}

export interface NodeFirewallStatus {
  runtimeInstalled: boolean;
  nodePath: string;
  privateAllowed: boolean;
  publicAllowed: boolean;
  hasBlockRule: boolean;
  checked: boolean;
  summary: string;
}

/** Read-only Windows Firewall check for the bundled node.exe (no UAC prompt). */
export function checkNodeFirewallStatus(): Promise<NodeFirewallStatus> {
  return invoke<NodeFirewallStatus>("check_node_firewall_status");
}

/** Elevate once to replace inbound Node.js rules with a Private/Public allow rule. */
export function allowNodeInFirewall(): Promise<NodeFirewallStatus> {
  return invoke<NodeFirewallStatus>("allow_node_in_firewall");
}

/** Capped UI error payload appended to the event-only runtime log. */
export interface FrontendErrorReport {
  kind: string;
  message: string;
  stack: string | null;
  source: string | null;
  line: number | null;
  column: number | null;
}

/** Best-effort frontend failure evidence; callers must never let this break recovery UI. */
export function logFrontendError(report: FrontendErrorReport): Promise<void> {
  return invoke<void>("log_frontend_error", { report });
}

/**
 * Tauri rejects an invoked command with the serialized CommandError. Unknown
 * rejection shapes are still made readable rather than displayed as [object].
 */
export function normalizeError(error: unknown): CommandError {
  if (
    typeof error === "object" &&
    error !== null &&
    "code" in error &&
    "message" in error &&
    typeof error.message === "string"
  ) {
    const candidate = error as Partial<CommandError>;
    return {
      code: typeof candidate.code === "string" ? candidate.code : "unexpected_error",
      message: error.message,
      detail: typeof candidate.detail === "string" ? candidate.detail : null,
      retryable: candidate.retryable !== false,
      requiresElevation: candidate.requiresElevation === true,
      portConflict:
        typeof candidate.portConflict === "object" && candidate.portConflict !== null
          ? candidate.portConflict
          : null,
      missingPrerequisites: Array.isArray(candidate.missingPrerequisites)
        ? candidate.missingPrerequisites
        : null,
    };
  }

  return {
    code: "unexpected_error",
    message: "OpenWF-Launcher could not complete that request.",
    detail: error instanceof Error ? error.message : String(error),
    retryable: true,
    requiresElevation: false,
    portConflict: null,
    missingPrerequisites: null,
  };
}
