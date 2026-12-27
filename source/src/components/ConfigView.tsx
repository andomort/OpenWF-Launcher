import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type FormEvent,
  type ReactNode,
} from "react";

import {
  type ClientQuickSettings,
  type CommandError,
  type InstalledInstance,
  type NodeFirewallStatus,
  type NrsMode,
  type OptionalServicesStatus,
  type ServerPortCheck,
  type ServerSettingsUpdate,
  type ServerSettingsView,
  type StrippedAssetsStatus,
  allowNodeInFirewall,
  checkNodeFirewallStatus,
  checkServerPorts,
  getClientSettings,
  getOptionalServicesStatus,
  getPreferences,
  getServerSettings,
  getStrippedAssetsStatus,
  listInstalled,
  normalizeError,
  openClientConfigFile,
  openServerConfigFile,
  pauseJob,
  saveClientSettings,
  saveServerSettings,
  setAutoStartServer as setAutoStartServerPreference,
  setKeepServerConsole,
  startOptionalServiceInstall,
  startStrippedAssetsInstall,
  switchToFreeServerPorts,
} from "../api";
import { graphicsDriverLabel, languageLabel } from "../catalogDisplay";
import { useDisplayUnits } from "../useDisplayUnits";
import { useTrackedJob } from "../useTrackedJob";
import { formatByteSize } from "../units";
import { InfoHint } from "./InfoHint";
import { JobProgress } from "./JobProgress";

interface ServerForm {
  skipTutorial: boolean;
  autoCreateAccount: boolean;
  httpPort: string;
  httpsPort: string;
  bindAddress: string;
  myAddress: string;
  chatEnabled: boolean;
  hubEnabled: boolean;
  administratorNames: string[];
  nrsMode: NrsMode;
}

type ClientForm = Omit<ClientQuickSettings, "fov_override" | "http_port" | "https_port"> & {
  fov_override: string;
  http_port: string;
  https_port: string;
};
type ConfigSection = "server" | "services" | "client" | "multiplayer";

const GRAPHICS_DRIVERS = [
  { value: "dx11", label: "DirectX 11" },
  { value: "dx12", label: "DirectX 12" },
  { value: "dx9", label: "DirectX 9" },
  { value: "dx10", label: "DirectX 10 (older builds)" },
];

const WINDOW_MODES = [
  { value: -1, label: "Game default" },
  { value: 0, label: "Windowed" },
  { value: 1, label: "Fullscreen" },
  { value: 2, label: "Borderless window (U40+)" },
];

function serverFormFrom(view: ServerSettingsView): ServerForm {
  return {
    skipTutorial: view.skipTutorial,
    autoCreateAccount: view.autoCreateAccount,
    httpPort: String(view.httpPort),
    httpsPort: String(view.httpsPort),
    bindAddress: view.bindAddress,
    myAddress: view.myAddress,
    chatEnabled: view.chatEnabled,
    hubEnabled: view.hubEnabled,
    administratorNames: [...view.administratorNames],
    nrsMode: view.nrsMode,
  };
}

function restrictedChoice(current: string, supported: string[]): string {
  if (supported.length === 0 || supported.includes(current)) return current;
  return supported[0] ?? current;
}

function clientFormFrom(
  settings: ClientQuickSettings,
  supportedLanguages: string[] = [],
  supportedDrivers: string[] = [],
): ClientForm {
  return {
    ...settings,
    fallback_language: restrictedChoice(settings.fallback_language, supportedLanguages),
    fallback_languageVO: restrictedChoice(settings.fallback_languageVO, supportedLanguages),
    fallback_graphicsDriver: restrictedChoice(settings.fallback_graphicsDriver, supportedDrivers),
    fov_override: String(settings.fov_override),
    http_port: String(settings.http_port),
    https_port: String(settings.https_port),
  };
}

function displayHostAddress(value: string): string {
  let host = value.trim();
  for (const scheme of ["https://", "http://"]) {
    if (host.toLowerCase().startsWith(scheme)) {
      host = host.slice(scheme.length);
      break;
    }
  }
  host = host.replace(/\/+$/, "");
  return host || "localhost";
}

function isServerFormDirty(form: ServerForm | null, saved: ServerSettingsView | null): boolean {
  return (
    form !== null &&
    saved !== null &&
    JSON.stringify(form) !== JSON.stringify(serverFormFrom(saved))
  );
}

function isClientFormDirty(
  form: ClientForm | null,
  saved: ClientQuickSettings | null,
  supportedLanguages: string[],
  supportedDrivers: string[],
): boolean {
  return (
    form !== null &&
    saved !== null &&
    JSON.stringify(form) !==
      JSON.stringify(clientFormFrom(saved, supportedLanguages, supportedDrivers))
  );
}

function parseServerForm(form: ServerForm): ServerSettingsUpdate | string {
  const http = Number(form.httpPort.trim());
  const https = Number(form.httpsPort.trim());
  if (
    !/^\d+$/.test(form.httpPort.trim()) ||
    !/^\d+$/.test(form.httpsPort.trim()) ||
    !Number.isInteger(http) ||
    !Number.isInteger(https) ||
    http < 1 ||
    http > 65535 ||
    https < 1 ||
    https > 65535
  ) {
    return "HTTP and HTTPS ports must be whole numbers from 1 to 65535.";
  }
  if (http === https) {
    return "Choose different HTTP and HTTPS ports.";
  }
  return {
    skipTutorial: form.skipTutorial,
    autoCreateAccount: form.autoCreateAccount,
    httpPort: http,
    httpsPort: https,
    bindAddress: form.bindAddress,
    myAddress: form.myAddress,
    chatEnabled: form.chatEnabled,
    hubEnabled: form.hubEnabled,
    administratorNames: [...form.administratorNames],
    nrsMode: form.nrsMode,
  };
}

function parseClientForm(form: ClientForm): ClientQuickSettings | string {
  const fovText = form.fov_override.trim();
  const fov = Number(fovText);
  if (!fovText || !Number.isFinite(fov) || (fov !== 0 && (fov < 1 || fov > 226))) {
    return "FOV override must be 0 (off) or a number from 1 to 226.";
  }
  const httpText = form.http_port.trim();
  const httpsText = form.https_port.trim();
  const httpPort = Number(httpText);
  const httpsPort = Number(httpsText);
  if (
    !/^\d+$/.test(httpText) ||
    !/^\d+$/.test(httpsText) ||
    !Number.isInteger(httpPort) ||
    !Number.isInteger(httpsPort) ||
    httpPort < 1 ||
    httpPort > 65535 ||
    httpsPort < 1 ||
    httpsPort > 65535
  ) {
    return "HTTP and HTTPS ports must be whole numbers from 1 to 65535.";
  }
  if (httpPort === httpsPort) {
    return "Choose different HTTP and HTTPS ports.";
  }
  return {
    ...form,
    fov_override: fov,
    http_port: httpPort,
    https_port: httpsPort,
  };
}

function portStateLabel(state: "free" | "occupied" | "usedByLauncher"): string {
  if (state === "free") return "Available";
  if (state === "usedByLauncher") return "In use by this OpenWF session";
  return "In use by another process";
}

function portConflictTitle(error: CommandError): string {
  if (error.code === "server_port_in_use") return "A server port is already in use";
  if (error.code === "config_file_open_failed" || error.code.startsWith("client_config_file_") || error.code.startsWith("server_config_file_")) {
    return "Couldn’t open the config file";
  }
  if (error.code.startsWith("client_config") || error.code === "invalid_client_config") {
    return "Couldn’t save Bootstrapper settings";
  }
  if (error.code.startsWith("optional_") || error.code.startsWith("stripped_") || error.code.startsWith("chat_")) {
    return "Couldn’t install the optional component";
  }
  if (error.code.startsWith("folder_") || error.code.startsWith("mod_")) {
    return "Couldn’t open the OpenWF folder";
  }
  if (error.code.startsWith("server_config") || error.code === "invalid_server_config") {
    return "Couldn’t save SpaceNinjaServer settings";
  }
  return "Couldn’t complete that action";
}

function PortIndicator({ port, state }: { port: number; state: "free" | "occupied" | "usedByLauncher" }) {
  return (
    <span className={`port-indicator is-${state}`}>
      <span className="port-number">Port {port}</span>
      <span>{portStateLabel(state)}</span>
    </span>
  );
}

function DisabledActionWrap({
  title,
  disabled,
  children,
}: {
  title?: string;
  disabled: boolean;
  children: ReactNode;
}) {
  if (!disabled || !title) return <>{children}</>;
  return (
    <span className="disabled-action-wrap" title={title}>
      {children}
    </span>
  );
}

export function ConfigView({
  active,
  refreshKey,
  onDataChanged,
  focusServicesSection = 0,
}: {
  active: boolean;
  refreshKey: number;
  onDataChanged: () => void;
  focusServicesSection?: number;
}) {
  const displayUnits = useDisplayUnits();
  const [installed, setInstalled] = useState<InstalledInstance[] | null>(null);
  const [selectedId, setSelectedId] = useState("");
  const [serverSaved, setServerSaved] = useState<ServerSettingsView | null>(null);
  const [serverForm, setServerForm] = useState<ServerForm | null>(null);
  const [services, setServices] = useState<OptionalServicesStatus | null>(null);
  const [stripped, setStripped] = useState<StrippedAssetsStatus | null>(null);
  const [ports, setPorts] = useState<ServerPortCheck | null>(null);
  const [autoStartServer, setAutoStartServer] = useState(true);
  const [keepServerConsoleOpen, setKeepServerConsoleOpen] = useState(false);
  const [preferenceBusy, setPreferenceBusy] = useState<"autoStart" | "console" | null>(null);
  const [serverAction, setServerAction] = useState<"save" | "check" | "switch" | null>(null);
  const [clientSaved, setClientSaved] = useState<ClientQuickSettings | null>(null);
  const [clientForm, setClientForm] = useState<ClientForm | null>(null);
  const [clientLoadedId, setClientLoadedId] = useState("");
  const [clientUnavailableId, setClientUnavailableId] = useState("");
  const [clientLoading, setClientLoading] = useState(false);
  const [clientBusy, setClientBusy] = useState(false);
  const [configOpenBusy, setConfigOpenBusy] = useState<"server" | "client" | null>(null);
  const [adminDraft, setAdminDraft] = useState("");
  const [startingJob, setStartingJob] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<CommandError | null>(null);
  const [firewall, setFirewall] = useState<NodeFirewallStatus | null>(null);
  const [firewallBusy, setFirewallBusy] = useState<"check" | "allow" | null>(null);
  const [firewallError, setFirewallError] = useState<CommandError | null>(null);
  const [firewallNotice, setFirewallNotice] = useState<string | null>(null);
  const firewallInFlightRef = useRef(false);
  const [configSection, setConfigSection] = useState<ConfigSection>("server");
  const serverFormRef = useRef<ServerForm | null>(null);
  const serverSavedRef = useRef<ServerSettingsView | null>(null);
  const clientFormRef = useRef<ClientForm | null>(null);
  const clientSavedRef = useRef<ClientQuickSettings | null>(null);
  const clientLoadedIdRef = useRef("");
  const loadRequestRef = useRef(0);
  const resumeInFlightRef = useRef(false);
  const lastServicesFocusRef = useRef(0);
  useLayoutEffect(() => {
    serverFormRef.current = serverForm;
  }, [serverForm]);
  useLayoutEffect(() => {
    serverSavedRef.current = serverSaved;
  }, [serverSaved]);
  useLayoutEffect(() => {
    clientFormRef.current = clientForm;
  }, [clientForm]);
  useLayoutEffect(() => {
    clientSavedRef.current = clientSaved;
  }, [clientSaved]);

  const selectedGame = installed?.find((game) => game.id === selectedId) ?? null;
  const supportedLanguages = selectedGame?.supportedLanguages ?? [];
  const supportedDrivers = selectedGame?.supportedGraphicsDrivers ?? [];
  const supportedLanguageKey = supportedLanguages.join(",");
  const supportedDriverKey = supportedDrivers.join(",");
  const restrictedBuildLabel = [
    supportedLanguages.length > 0 ? supportedLanguages.map(languageLabel).join(", ") : null,
    supportedDrivers.length > 0 ? supportedDrivers.map(graphicsDriverLabel).join(", ") : null,
  ]
    .filter(Boolean)
    .join(", ");
  const graphicsOptions =
    supportedDrivers.length > 0
      ? supportedDrivers.map((value) => ({
          value,
          label:
            GRAPHICS_DRIVERS.find((driver) => driver.value === value)?.label ??
            graphicsDriverLabel(value),
        }))
      : GRAPHICS_DRIVERS;

  const loadAll = useCallback(async () => {
    const request = ++loadRequestRef.current;
    setError(null);
    try {
      const [server, serviceStatus, strippedStatus, portStatus, games, preferences] =
        await Promise.all([
          getServerSettings(),
          getOptionalServicesStatus(),
          getStrippedAssetsStatus(),
          checkServerPorts(),
          listInstalled(),
          getPreferences(),
        ]);
      if (request !== loadRequestRef.current) return;
      const keepServerDraft = isServerFormDirty(serverFormRef.current, serverSavedRef.current);
      const nextSessionActive = portStatus.sessionActive === true;
      const nextServerForm =
        keepServerDraft && serverFormRef.current
          ? nextSessionActive
            ? {
                ...serverFormRef.current,
                httpPort: String(server.httpPort),
                httpsPort: String(server.httpsPort),
              }
            : serverFormRef.current
          : serverFormFrom(server);
      serverSavedRef.current = server;
      serverFormRef.current = nextServerForm;
      setServerSaved(server);
      setServerForm(nextServerForm);
      setServices(serviceStatus);
      setStripped(strippedStatus);
      setPorts(portStatus);
      setInstalled(games);
      setAutoStartServer(preferences.autoStartServer !== false);
      setKeepServerConsoleOpen(preferences.keepServerConsoleOpen === true);
      setSelectedId((current) =>
        games.some((game) => game.id === current) ? current : (games[0]?.id ?? ""),
      );
    } catch (caught) {
      if (request === loadRequestRef.current) setError(normalizeError(caught));
    }
  }, []);

  useEffect(() => {
    if (active) void loadAll();
  }, [active, refreshKey, loadAll]);

  useEffect(() => {
    if (
      !active ||
      focusServicesSection <= 0 ||
      lastServicesFocusRef.current === focusServicesSection
    ) {
      return;
    }
    lastServicesFocusRef.current = focusServicesSection;
    setConfigSection("services");
    const frame = window.requestAnimationFrame(() => {
      document
        .getElementById("config-panel-services")
        ?.scrollIntoView({ behavior: "smooth", block: "start" });
      document.getElementById("config-tab-services")?.focus({ preventScroll: true });
    });
    return () => window.cancelAnimationFrame(frame);
  }, [active, focusServicesSection]);

  useEffect(() => {
    if (!active) return;
    if (!selectedId) {
      clientLoadedIdRef.current = "";
      clientFormRef.current = null;
      clientSavedRef.current = null;
      setClientLoadedId("");
      setClientUnavailableId("");
      setClientSaved(null);
      setClientForm(null);
      setClientLoading(false);
      return;
    }
    let current = true;
    const requestId = selectedId;
    if (clientLoadedIdRef.current !== requestId) {
      clientLoadedIdRef.current = "";
      clientFormRef.current = null;
      clientSavedRef.current = null;
      setClientLoadedId("");
      setClientSaved(null);
      setClientForm(null);
    }
    setClientUnavailableId("");
    setClientLoading(true);
    getClientSettings(requestId)
      .then((settings) => {
        if (!current) return;
        const keepDraft =
          clientLoadedIdRef.current === requestId &&
          isClientFormDirty(
            clientFormRef.current,
            clientSavedRef.current,
            supportedLanguages,
            supportedDrivers,
          );
        setClientSaved(settings);
        if (!keepDraft) {
          setClientForm(clientFormFrom(settings, supportedLanguages, supportedDrivers));
        }
        clientLoadedIdRef.current = requestId;
        setClientLoadedId(requestId);
      })
      .catch((caught) => {
        if (!current) return;
        setClientUnavailableId(requestId);
        setError(normalizeError(caught));
      })
      .finally(() => {
        if (current) setClientLoading(false);
      });
    return () => {
      current = false;
    };
  }, [active, selectedId, supportedLanguageKey, supportedDriverKey]);

  const { job, setJob, dismiss } = useTrackedJob(onDataChanged);
  const jobRunning = job?.status === "running";
  const jobBusy = jobRunning || startingJob !== null;

  const serverDirty = isServerFormDirty(serverForm, serverSaved);
  const portsDirty =
    serverForm !== null &&
    serverSaved !== null &&
    (serverForm.httpPort !== String(serverSaved.httpPort) ||
      serverForm.httpsPort !== String(serverSaved.httpsPort));
  const clientDirty = isClientFormDirty(
    clientForm,
    clientSaved,
    supportedLanguages,
    supportedDrivers,
  );
  const sessionActive = ports?.sessionActive === true;
  const runtimeReady = services?.runtimeReady === true;
  const serverLocked = serverAction !== null || jobBusy || !runtimeReady;
  const portConflict = ports?.http.state === "occupied" || ports?.https.state === "occupied";
  const firewallNeedsAttention =
    firewall !== null &&
    firewall.checked &&
    (!firewall.privateAllowed || !firewall.publicAllowed || firewall.hasBlockRule);
  const firewallAllGreen =
    firewall?.checked === true &&
    firewall.privateAllowed &&
    firewall.publicAllowed &&
    !firewall.hasBlockRule;

  useEffect(() => {
    if (!active || !sessionActive) return;
    let stopped = false;
    let polling = false;
    const timer = window.setInterval(async () => {
      if (polling) return;
      polling = true;
      try {
        const next = await checkServerPorts();
        if (!stopped) setPorts(next);
      } catch {
        // Keep the current locked state until the next poll or explicit reload.
      } finally {
        polling = false;
      }
    }, 1500);
    return () => {
      stopped = true;
      window.clearInterval(timer);
    };
  }, [active, sessionActive]);

  useEffect(() => {
    if (!active || configSection !== "multiplayer" || !runtimeReady || !serverForm) return;
    if (serverForm.bindAddress === "127.0.0.1") return;
    void checkFirewall();
  }, [active, configSection, runtimeReady, serverForm?.bindAddress]);

  const conflictedLabel = ports
    ? [
        ports.http.state === "occupied" ? `HTTP port ${ports.http.port}` : null,
        ports.https.state === "occupied" ? `HTTPS port ${ports.https.port}` : null,
      ]
        .filter(Boolean)
        .join(" and ")
    : "";

  function patchServer(patch: Partial<ServerForm>) {
    setServerForm((current) => (current ? { ...current, ...patch } : current));
  }

  function patchClient(patch: Partial<ClientForm>) {
    setClientForm((current) => (current ? { ...current, ...patch } : current));
  }

  async function changeAutoStartServer(enabled: boolean) {
    if (preferenceBusy) return;
    setPreferenceBusy("autoStart");
    setError(null);
    setNotice(null);
    try {
      const saved = await setAutoStartServerPreference(enabled);
      setAutoStartServer(saved.autoStartServer !== false);
      setKeepServerConsoleOpen(saved.keepServerConsoleOpen === true);
      setNotice(
        enabled
          ? "Auto-start local SpaceNinjaServer enabled."
          : "Auto-start local SpaceNinjaServer disabled.",
      );
      onDataChanged();
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setPreferenceBusy(null);
    }
  }

  async function changeKeepServerConsole(enabled: boolean) {
    if (preferenceBusy) return;
    setPreferenceBusy("console");
    setError(null);
    setNotice(null);
    try {
      const saved = await setKeepServerConsole(enabled);
      setAutoStartServer(saved.autoStartServer !== false);
      setKeepServerConsoleOpen(saved.keepServerConsoleOpen === true);
      setNotice(
        enabled ? "Show server console enabled." : "Show server console disabled.",
      );
      onDataChanged();
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setPreferenceBusy(null);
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

  function addAdministrator() {
    const name = adminDraft.trim();
    if (!name) return;
    setServerForm((current) => {
      if (!current) return current;
      if (current.administratorNames.some((existing) => existing.toLowerCase() === name.toLowerCase())) {
        return current;
      }
      return { ...current, administratorNames: [...current.administratorNames, name] };
    });
    setAdminDraft("");
  }

  function removeAdministrator(name: string) {
    setServerForm((current) =>
      current
        ? { ...current, administratorNames: current.administratorNames.filter((existing) => existing !== name) }
        : current,
    );
  }

  async function openConfigFile(kind: "server" | "client") {
    if (kind === "client" && !selectedId) return;
    setConfigOpenBusy(kind);
    setError(null);
    setNotice(null);
    try {
      if (kind === "server") {
        await openServerConfigFile();
      } else {
        await openClientConfigFile(selectedId);
      }
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setConfigOpenBusy(null);
    }
  }

  async function saveServer(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!serverForm || !serverSaved) return;
    const formForSave =
      sessionActive
        ? {
            ...serverForm,
            httpPort: String(serverSaved.httpPort),
            httpsPort: String(serverSaved.httpsPort),
          }
        : serverForm;
    const parsed = parseServerForm(formForSave);
    if (typeof parsed === "string") {
      setNotice(null);
      setError({ code: "invalid_server_ports", message: parsed, detail: null, retryable: false });
      return;
    }
    setServerAction("save");
    setError(null);
    setNotice(null);
    try {
      const saved = await saveServerSettings(parsed);
      const bindingChanged =
        parsed.httpPort !== serverSaved.httpPort || parsed.httpsPort !== serverSaved.httpsPort;
      const bindAddressChanged = saved.bindAddress !== serverSaved.bindAddress;
      setServerSaved(saved);
      setServerForm(serverFormFrom(saved));
      setPorts(await checkServerPorts());
      setNotice(
        sessionActive
          ? "Server settings saved. SpaceNinjaServer reloads bindAddress, myAddress, general settings, WebUI administrators, and NRS live. Chat/Hub service changes and port changes apply on the next SpaceNinjaServer start."
          : bindingChanged && bindAddressChanged
            ? "Server settings saved. Future launches will use the new ports and bind address."
            : bindingChanged
              ? "Server settings saved. Future launches will use the new ports."
              : bindAddressChanged
                ? "Server settings saved. The new bind address applies the next time SpaceNinjaServer starts."
                : "Server settings saved.",
      );
      onDataChanged();
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setServerAction(null);
    }
  }

  async function checkPorts() {
    setServerAction("check");
    setError(null);
    try {
      setPorts(await checkServerPorts());
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setServerAction(null);
    }
  }

  async function switchPorts() {
    const suggestion = ports?.suggested;
    if (!suggestion) return;
    setServerAction("switch");
    setError(null);
    setNotice(null);
    try {
      const checked = await switchToFreeServerPorts(suggestion.httpPort, suggestion.httpsPort);
      const saved = await getServerSettings();
      setServerSaved(saved);
      setServerForm(serverFormFrom(saved));
      setPorts(checked);
      setNotice(
        `Switched to HTTP ${suggestion.httpPort} and HTTPS ${suggestion.httpsPort}. Games use them next launch.`,
      );
      onDataChanged();
    } catch (caught) {
      const next = normalizeError(caught);
      setError(next);
      if (next.portConflict) setPorts(next.portConflict);
    } finally {
      setServerAction(null);
    }
  }

  async function installService(service: "chat" | "hub") {
    setStartingJob(`service:${service}`);
    setError(null);
    setNotice(null);
    try {
      setJob(await startOptionalServiceInstall(service));
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setStartingJob(null);
    }
  }

  async function installStripped() {
    setStartingJob("stripped-assets");
    setError(null);
    setNotice(null);
    try {
      setJob(await startStrippedAssetsInstall());
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setStartingJob(null);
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

  async function resume() {
    if (!job || resumeInFlightRef.current) return;
    resumeInFlightRef.current = true;
    setError(null);
    try {
      if (job.kind === "strippedAssets") {
        setJob(await startStrippedAssetsInstall());
      } else if (job.kind === "service" && (job.version === "chat" || job.version === "hub")) {
        setJob(await startOptionalServiceInstall(job.version));
      }
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      resumeInFlightRef.current = false;
    }
  }

  async function saveClient(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!selectedId || !clientForm || !clientSaved || clientLoadedId !== selectedId) return;
    const targetId = selectedId;
    const parsed = parseClientForm(clientForm);
    if (typeof parsed === "string") {
      setNotice(null);
      setError({
        code: "invalid_client_config",
        message: parsed,
        detail: null,
        retryable: false,
      });
      return;
    }
    setClientBusy(true);
    setError(null);
    setNotice(null);
    try {
      const result = await saveClientSettings(targetId, parsed);
      setClientSaved(result.settings);
      setClientForm(clientFormFrom(result.settings, supportedLanguages, supportedDrivers));
      clientLoadedIdRef.current = targetId;
      setClientLoadedId(targetId);
      setNotice(
        result.changed
          ? sessionActive
            ? "Bootstrapper settings saved for this build. They take effect on the next launch."
            : "Bootstrapper settings saved for this build."
          : "No Bootstrapper settings changed.",
      );
    } catch (caught) {
      setError(normalizeError(caught));
    } finally {
      setClientBusy(false);
    }
  }

  const selectedVersion = installed?.find((game) => game.id === selectedId)?.version ?? selectedId;
  const adminName = adminDraft.trim();
  const adminDuplicate =
    adminName.length > 0 &&
    (serverForm?.administratorNames.some((existing) => existing.toLowerCase() === adminName.toLowerCase()) ?? false);

  return (
    <div className="settings-stack config-stack">
      <nav className="sub-tabs" role="tablist" aria-label="Configuration sections">
        {(
          [
            ["server", "Server"],
            ["services", "Services & NRS"],
            ["client", "Client (Per-Build)"],
            ["multiplayer", "Multiplayer"],
          ] as const
        ).map(([id, label]) => (
          <button
            type="button"
            key={id}
            id={`config-tab-${id}`}
            className="sub-tab"
            role="tab"
            aria-selected={configSection === id}
            aria-controls={`config-panel-${id}`}
            onClick={() => setConfigSection(id)}
          >
            {label}
          </button>
        ))}
      </nav>
      {error ? (
        <div className="banner is-error" role="alert">
          <div>
            <strong>{portConflictTitle(error)}</strong>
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
      {notice ? (
        <div className="banner is-success" role="status">
          <p>{notice}</p>
          <button type="button" className="button quiet compact" onClick={() => setNotice(null)}>
            Dismiss
          </button>
        </div>
      ) : null}
      {job ? (
        <JobProgress
          job={job}
          onPause={() => void pause()}
          onResume={
            job.kind === "strippedAssets" ||
            (job.kind === "service" && (job.version === "chat" || job.version === "hub"))
              ? () => void resume()
              : undefined
          }
          onDismiss={dismiss}
        />
      ) : null}

      {!serverForm || !serverSaved || !services || !stripped || !ports ? (
        <div className="empty-panel" role="status">
          <p>Loading configuration…</p>
        </div>
      ) : (
        <>
          {configSection === "server" ? (
          <>
          <form
            id="config-panel-server"
            className="settings-section config-section config-panel"
            role="tabpanel"
            aria-labelledby="config-tab-server"
            noValidate
            onSubmit={(event) => void saveServer(event)}
          >
            <div className="config-section-heading">
              <h2 id="sns-settings">SpaceNinjaServer settings</h2>
              <span className="config-file-label">OpenWF-Core\ServerData\config.json</span>
            </div>
            {!autoStartServer ? (
              <p className="muted config-server-autostart-note">
                Auto-start local SpaceNinjaServer is off in Launcher server options below. These
                settings apply only when launching with the bundled local server.
              </p>
            ) : null}
            <p>Account options and local ports for SpaceNinjaServer.</p>
            <div className="config-file-tools">
              <button
                type="button"
                className="button secondary compact"
                disabled={configOpenBusy !== null}
                onClick={() => void openConfigFile("server")}
              >
                {configOpenBusy === "server" ? "Opening…" : "Open config.json"}
              </button>
              <span className="config-help">
                Manual OpenWF keys are preserved.
              </span>
            </div>

            <div className="config-toggle-stack">
              <label className="setting-row toggle-row">
                <span>
                  <strong>
                    Skip tutorial for new accounts
                  </strong>
                  <span>Only new accounts are affected.</span>
                </span>
                <input
                  type="checkbox"
                  role="switch"
                  checked={serverForm.skipTutorial}
                  disabled={serverLocked}
                  onChange={(event) => patchServer({ skipTutorial: event.target.checked })}
                />
              </label>
              <label className="setting-row toggle-row">
                <span>
                  <strong>
                    Create account on first in-game login
                  </strong>
                  <span>Entering any new email and password in-game automatically creates a profile.</span>
                </span>
                <input
                  type="checkbox"
                  role="switch"
                  checked={serverForm.autoCreateAccount}
                  disabled={serverLocked}
                  onChange={(event) => patchServer({ autoCreateAccount: event.target.checked })}
                />
              </label>
            </div>

            <div className="config-subsection admin-section">
              <div className="config-subsection-heading">
                <div>
                  <h3>
                    WebUI Administrators
                  </h3>
                  <p id="sns-administrator-note">
                    These usernames get WebUI administrator access.
                  </p>
                </div>
              </div>
              <div className="admin-chip-list" aria-label="WebUI administrators">
                {serverForm.administratorNames.length === 0 ? (
                  <span className="admin-empty">No WebUI administrators configured.</span>
                ) : (
                  serverForm.administratorNames.map((name) => (
                    <span className="admin-chip" key={name}>
                      <span>{name}</span>
                      <button
                        type="button"
                        aria-label={`Remove WebUI administrator ${name}`}
                        disabled={serverLocked}
                        onClick={() => removeAdministrator(name)}
                      >
                        ×
                      </button>
                    </span>
                  ))
                )}
              </div>
              <div className="admin-add-row">
                <input
                  type="text"
                  aria-label="Add WebUI administrator account name"
                  placeholder="Account username"
                  spellCheck={false}
                  autoComplete="off"
                  value={adminDraft}
                  disabled={serverLocked}
                  aria-describedby="sns-administrator-note"
                  onChange={(event) => setAdminDraft(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") {
                      event.preventDefault();
                      addAdministrator();
                    }
                  }}
                />
                <DisabledActionWrap
                  title={adminDuplicate ? "That account name is already listed." : undefined}
                  disabled={serverLocked || !adminName || adminDuplicate}
                >
                  <button
                    type="button"
                    className="button secondary compact"
                    disabled={serverLocked || !adminName || adminDuplicate}
                    title={adminDuplicate ? "That account name is already listed." : undefined}
                    onClick={addAdministrator}
                  >
                    Add
                  </button>
                </DisabledActionWrap>
              </div>
            </div>

            <div className="config-field-grid port-fields">
              <div className="config-field">
                <label htmlFor="sns-http-port">
                  HTTP port
                </label>
                <input
                  id="sns-http-port"
                  type="text"
                  inputMode="numeric"
                  value={serverForm.httpPort}
                  disabled={serverLocked || sessionActive}
                  onChange={(event) => patchServer({ httpPort: event.target.value })}
                />
                {sessionActive ? (
                  <span className="config-help">Stop the running session to change ports.</span>
                ) : null}
              </div>
              <div className="config-field">
                <label htmlFor="sns-https-port">
                  HTTPS port
                </label>
                <input
                  id="sns-https-port"
                  type="text"
                  inputMode="numeric"
                  value={serverForm.httpsPort}
                  disabled={serverLocked || sessionActive}
                  onChange={(event) => patchServer({ httpsPort: event.target.value })}
                />
                {sessionActive ? (
                  <span className="config-help">Stop the running session to change ports.</span>
                ) : null}
              </div>
            </div>

            <div className="port-panel">
              <div className="port-panel-heading">
                <div>
                  <strong>
                    Local port availability
                  </strong>
                  <span>Checks whether both local ports are free on this PC.</span>
                </div>
                <DisabledActionWrap
                  title={portsDirty ? "Save the edited port numbers before checking them" : undefined}
                  disabled={serverAction !== null || jobBusy || portsDirty}
                >
                  <button
                    type="button"
                    className="button secondary compact"
                    disabled={serverAction !== null || jobBusy || portsDirty}
                    title={portsDirty ? "Save the edited port numbers before checking them" : undefined}
                    onClick={() => void checkPorts()}
                  >
                    {serverAction === "check" ? "Checking…" : "Check ports"}
                  </button>
                </DisabledActionWrap>
              </div>
              <div className="port-indicators">
                <PortIndicator port={ports.http.port} state={ports.http.state} />
                <PortIndicator port={ports.https.port} state={ports.https.state} />
              </div>
              {portConflict ? (
                <div className="port-conflict" role="status">
                  <div>
                    <strong>Another process is using {conflictedLabel}.</strong>
                    <p>
                      {ports.suggested
                        ? `Suggested free pair: HTTP ${ports.suggested.httpPort} and HTTPS ${ports.suggested.httpsPort}.`
                        : "No free pair found. Close the conflicting app or choose other ports."}
                    </p>
                  </div>
                  {ports.suggested ? (
                    <DisabledActionWrap
                      title={
                        sessionActive
                          ? "Stop the running session to change ports."
                          : serverDirty
                            ? "Save or discard other unsaved server changes first"
                            : undefined
                      }
                      disabled={serverLocked || sessionActive || serverDirty || portsDirty}
                    >
                      <button
                        type="button"
                        className="button primary compact"
                        disabled={serverLocked || sessionActive || serverDirty || portsDirty}
                        title={
                          sessionActive
                            ? "Stop the running session to change ports."
                            : serverDirty
                              ? "Save or discard other unsaved server changes first"
                              : undefined
                        }
                        onClick={() => void switchPorts()}
                      >
                        {serverAction === "switch" ? "Switching…" : "Switch to free ports"}
                      </button>
                    </DisabledActionWrap>
                  ) : null}
                </div>
              ) : ports.http.state === "usedByLauncher" || ports.https.state === "usedByLauncher" ? (
                <p className="port-note">SpaceNinjaServer is using its configured ports for this OpenWF session.</p>
              ) : (
                <p className="port-note">Both configured ports are free for SpaceNinjaServer.</p>
              )}
            </div>

          </form>
          <section
            id="config-panel-server-options"
            className="settings-section config-section config-panel"
            aria-labelledby="launcher-server-options-heading"
          >
            <div className="config-section-heading">
              <h2 id="launcher-server-options-heading">Launcher server options</h2>
            </div>
            <p>Controls how the launcher starts the local SpaceNinjaServer.</p>
            <div className="config-toggle-stack">
              <label className="setting-row toggle-row">
                <span>
                  <strong>
                    Auto-start local SpaceNinjaServer
                  </strong>
                  <span>
                    Start the bundled local SpaceNinjaServer automatically when launching a game.
                    Turn off if you run your own server or connect to another server.
                  </span>
                </span>
                <input
                  type="checkbox"
                  role="switch"
                  checked={autoStartServer}
                  disabled={preferenceBusy !== null}
                  onChange={(event) => void changeAutoStartServer(event.target.checked)}
                />
              </label>
              <label className="setting-row toggle-row">
                <span>
                  <strong>
                    Show server console
                  </strong>
                  <span>
                    Opens a separate SpaceNinjaServer window for local launches. Standalone server
                    mode always opens the console.
                  </span>
                </span>
                <input
                  type="checkbox"
                  role="switch"
                  checked={keepServerConsoleOpen}
                  disabled={preferenceBusy !== null}
                  onChange={(event) => void changeKeepServerConsole(event.target.checked)}
                />
              </label>
            </div>
          </section>
          </>
          ) : null}

          {configSection === "services" ? (
          <form
            id="config-panel-services"
            className="settings-section config-section config-panel"
            role="tabpanel"
            aria-labelledby="config-tab-services"
            noValidate
            onSubmit={(event) => void saveServer(event)}
          >
            <div className="config-section-heading">
              <h2 id="optional-services">Services, NRS &amp; stripped assets</h2>
            </div>
            <p>
              Optional services run alongside SpaceNinjaServer. No router or port-forwarding
              changes are made.
            </p>

            <div className="service-list">
              <div className="service-block">
                <div className="service-summary">
                  <div>
                    <strong>
                      Stripped assets
                      <InfoHint
                        label="About stripped assets"
                        text="Optional shared media such as ability videos that were removed from some archived builds."
                      />
                    </strong>
                    <p>
                      Ability videos and other stripped data, shared by every build. Download:{" "}
                      {formatByteSize(stripped.archiveBytes, displayUnits.sizeUnit)}.
                    </p>
                  </div>
                  {stripped.installed ? (
                    <span className="status-badge is-installed">Installed</span>
                  ) : (
                    <DisabledActionWrap
                      title={
                        !services.runtimeReady
                          ? "Install the OpenWF runtime first"
                          : sessionActive
                            ? "Stop the running OpenWF session first"
                            : undefined
                      }
                      disabled={!services.runtimeReady || jobBusy || sessionActive}
                    >
                      <button
                        type="button"
                        className="button secondary compact service-install-button"
                        disabled={!services.runtimeReady || jobBusy || sessionActive}
                        title={
                          !services.runtimeReady
                            ? "Install the OpenWF runtime first"
                            : sessionActive
                              ? "Stop the running OpenWF session first"
                              : undefined
                        }
                        onClick={() => void installStripped()}
                      >
                        {startingJob === "stripped-assets" ? "Starting…" : "Install stripped assets"}
                      </button>
                    </DisabledActionWrap>
                  )}
                </div>
              </div>
              {(["chat", "hub"] as const).map((id) => {
                const service = services[id];
                const enabled = id === "chat" ? serverForm.chatEnabled : serverForm.hubEnabled;
                const versionLabel = id === "chat" ? "Chat server" : "Hub server";
                const canToggle = service.installed || enabled;
                return (
                  <div className="service-block" key={id}>
                    <div className="service-summary">
                      <div>
                        <strong>{versionLabel}</strong>
                        <p>
                          warframe-{id}-server {service.version}
                          {!service.installed && enabled
                            ? " · enabled, executable missing"
                            : !service.installed && !services.runtimeReady
                              ? " · runtime needed"
                              : ""}
                        </p>
                      </div>
                      {!service.installed ? (
                        <button
                          type="button"
                          className="button secondary compact service-install-button"
                          disabled={!services.runtimeReady || jobBusy || sessionActive}
                          onClick={() => void installService(id)}
                        >
                          {startingJob === `service:${id}` ? "Starting…" : `Install ${id} server`}
                        </button>
                      ) : (
                        <span className="status-badge is-installed">Installed</span>
                      )}
                    </div>
                    <label className="setting-row toggle-row">
                      <span>
                        <strong>
                          {id === "chat" ? "Start chat server with SpaceNinjaServer" : "Start hub server with SpaceNinjaServer"}
                          {id === "hub" ? (
                            <InfoHint
                              label="About the Hub server and DTLS"
                              text="Runs the local hub service for hubs, relays, and dojos. It does not support DTLS."
                            />
                          ) : null}
                        </strong>
                        <span>
                          {id === "chat"
                            ? "Local in-game chat."
                            : "Hubs, relays, and dojos. Does not support DTLS."}
                        </span>
                      </span>
                      <input
                        type="checkbox"
                        role="switch"
                        checked={enabled}
                        disabled={serverLocked || !canToggle}
                        title={!canToggle ? `Install ${versionLabel} first` : undefined}
                        onChange={(event) =>
                          patchServer(id === "chat" ? { chatEnabled: event.target.checked } : { hubEnabled: event.target.checked })
                        }
                      />
                    </label>
                  </div>
                );
              })}
            </div>

            <div className="config-field nrs-field">
              <label htmlFor="sns-nrs-mode">
                NRS presence for squads
                <InfoHint
                  label="About NRS presence"
                  text="Chooses whether squad presence uses a local-only setup or an external OpenWF relay. Per-build NRS can be changed under Client."
                />
              </label>
              <select
                id="sns-nrs-mode"
                value={serverForm.nrsMode}
                disabled={serverLocked}
                onChange={(event) => patchServer({ nrsMode: event.target.value as NrsMode })}
              >
                <option value="off">Off (local / LAN only)</option>
                <option value="eNrs">e-nrs.source.wf · versions 7.3.0–43.5.4 and proxying</option>
                <option value="oNrs">o-nrs.source.wf · versions 35.5.0–40.0.5.1</option>
                {serverForm.nrsMode === "custom" ? (
                  <option value="custom" disabled>
                    Keep existing custom NRS settings
                  </option>
                ) : null}
              </select>
              <span className="config-help">
                {serverForm.nrsMode === "custom"
                  ? serverSaved.nrsMode === "custom"
                    ? `Custom NRS stays untouched: ${serverSaved.nrsAddresses.join(", ") || "no addresses"}${serverSaved.dtls === null ? "" : ` with DTLS ${serverSaved.dtls}`}.`
                    : "Custom NRS settings are kept in config.json and left unchanged."
                  : serverForm.nrsMode === "off"
                    ? "Local / LAN only; no external relay is contacted. Per-build NRS is under Client."
                    : "Uses an external OpenWF endpoint. Per-build NRS is under Client."}
              </span>
            </div>
          </form>
          ) : null}

          {configSection === "server" || configSection === "services" ? (
            <div className="config-actions config-savebar">
              <span className={`config-dirty${serverDirty ? " is-dirty" : ""}`}>
                {!runtimeReady
                  ? "Install the runtime in Settings first."
                  : serverDirty
                    ? "Unsaved server changes"
                    : sessionActive
                      ? "SpaceNinjaServer reloads bindAddress, myAddress, general settings, WebUI administrators, and NRS live; Chat/Hub service changes and port changes apply on the next SpaceNinjaServer start."
                      : "Server settings are saved"}
              </span>
              <button
                type="submit"
                form={`config-panel-${configSection}`}
                className="button primary"
                disabled={!serverDirty || serverLocked}
              >
                {serverAction === "save" ? "Saving…" : "Save server settings"}
              </button>
            </div>
          ) : null}

          {configSection === "client" ? (
          <form
            id="config-panel-client"
            className="settings-section config-section config-panel"
            role="tabpanel"
            aria-labelledby="config-tab-client"
            noValidate
            onSubmit={(event) => void saveClient(event)}
          >
            <div className="config-section-heading">
              <h2 id="bootstrapper-settings">Bootstrapper quick configuration</h2>
              <span className="config-file-label">OpenWF\Client Config.json</span>
            </div>
            <p>
              Launch preferences for the selected build. Only changed settings are written.
            </p>
            <div className="config-file-tools">
              <button
                type="button"
                className="button secondary compact"
                disabled={!selectedId || clientBusy || clientLoading || configOpenBusy !== null}
                onClick={() => void openConfigFile("client")}
              >
                {configOpenBusy === "client" ? "Opening…" : "Open Client Config.json"}
              </button>
              <span className="config-help">
                Opens in your default editor. Manual keys are preserved.
              </span>
            </div>

            {installed === null ? (
              <p className="config-help">Checking installed builds…</p>
            ) : installed.length === 0 ? (
              <div className="config-empty" role="note">
                <strong>No game builds are installed yet.</strong>
                <p>Install a build from Versions to configure it here.</p>
              </div>
            ) : (
              <>
                <div className="config-field build-selector">
                  <label htmlFor="bootstrapper-instance">
                    Installed build
                  </label>
                  <select
                    id="bootstrapper-instance"
                    value={selectedId}
                    disabled={clientBusy || configOpenBusy !== null}
                    onChange={(event) => setSelectedId(event.target.value)}
                  >
                    {installed.map((game) => (
                      <option value={game.id} key={game.id}>
                        {game.version}
                        {game.id === game.version ? "" : ` (${game.id})`}
                      </option>
                    ))}
                  </select>
                </div>
                {restrictedBuildLabel ? (
                  <p className="config-help build-restriction-note" role="note">
                    This build includes only: {restrictedBuildLabel}.
                  </p>
                ) : null}

                {clientLoadedId !== selectedId || !clientForm || !clientSaved ? (
                  <p className="config-help" role="status">
                    {clientLoading || clientUnavailableId !== selectedId
                      ? "Loading Bootstrapper settings…"
                      : "Bootstrapper settings aren’t available for this build."}
                  </p>
                ) : (
                  <>
                    <div className="config-field-grid">
                      <div className="config-field">
                        <label htmlFor="bootstrapper-language">
                          Fallback language
                        </label>
                        {supportedLanguages.length > 0 ? (
                          <select
                            id="bootstrapper-language"
                            value={clientForm.fallback_language}
                            disabled={clientBusy}
                            onChange={(event) => patchClient({ fallback_language: event.target.value })}
                          >
                            {supportedLanguages.map((language) => (
                              <option value={language} key={language}>
                                {languageLabel(language)}
                              </option>
                            ))}
                          </select>
                        ) : (
                          <input
                            id="bootstrapper-language"
                            type="text"
                            maxLength={16}
                            spellCheck={false}
                            placeholder="en"
                            value={clientForm.fallback_language}
                            disabled={clientBusy}
                            onChange={(event) => patchClient({ fallback_language: event.target.value })}
                          />
                        )}
                        <span className="config-help">
                          {supportedLanguages.length > 0
                            ? "Included with this build."
                            : "Language code (en, zh, ru). Empty uses the Bootstrapper default."}
                        </span>
                      </div>
                      <div className="config-field">
                        <label htmlFor="bootstrapper-language-vo">
                          Fallback voiceover language
                        </label>
                        {supportedLanguages.length > 0 ? (
                          <select
                            id="bootstrapper-language-vo"
                            value={clientForm.fallback_languageVO}
                            disabled={clientBusy}
                            onChange={(event) => patchClient({ fallback_languageVO: event.target.value })}
                          >
                            {supportedLanguages.map((language) => (
                              <option value={language} key={language}>
                                {languageLabel(language)}
                              </option>
                            ))}
                          </select>
                        ) : (
                          <input
                            id="bootstrapper-language-vo"
                            type="text"
                            maxLength={16}
                            spellCheck={false}
                            placeholder="en"
                            value={clientForm.fallback_languageVO}
                            disabled={clientBusy}
                            onChange={(event) => patchClient({ fallback_languageVO: event.target.value })}
                          />
                        )}
                        <span className="config-help">
                          {supportedLanguages.length > 0
                            ? "Included with this build."
                            : "Voiceover language for U39+."}
                        </span>
                      </div>
                      <div className="config-field">
                        <label htmlFor="bootstrapper-graphics">
                          Fallback graphics driver
                          <InfoHint
                            label="About the graphics driver"
                            text="DirectX version used when the game has no saved graphics setting. Older builds usually need DX9 or DX10."
                          />
                        </label>
                        <select
                          id="bootstrapper-graphics"
                          value={clientForm.fallback_graphicsDriver}
                          disabled={clientBusy}
                          onChange={(event) => patchClient({ fallback_graphicsDriver: event.target.value })}
                        >
                          {supportedDrivers.length === 0 && !GRAPHICS_DRIVERS.some((driver) => driver.value === clientForm.fallback_graphicsDriver) ? (
                            <option value={clientForm.fallback_graphicsDriver}>{clientForm.fallback_graphicsDriver}</option>
                          ) : null}
                          {graphicsOptions.map((driver) => (
                            <option value={driver.value} key={driver.value}>
                              {driver.label}
                            </option>
                          ))}
                        </select>
                        <span className="config-help">
                          {supportedDrivers.length > 0
                            ? "Included with this build."
                            : "DX11 / DX12 for modern builds; DX9 / DX10 for older ones."}
                        </span>
                      </div>
                      <div className="config-field">
                        <label htmlFor="bootstrapper-window">
                          Fallback window mode
                        </label>
                        <select
                          id="bootstrapper-window"
                          value={clientForm.fallback_windowMode}
                          disabled={clientBusy}
                          onChange={(event) => patchClient({ fallback_windowMode: Number(event.target.value) })}
                        >
                          {WINDOW_MODES.map((mode) => (
                            <option value={mode.value} key={mode.value}>
                              {mode.label}
                            </option>
                          ))}
                        </select>
                        <span className="config-help">Older builds support windowed or fullscreen only.</span>
                      </div>
                      <div className="config-field">
                        <label htmlFor="bootstrapper-fov">
                          FOV override
                        </label>
                        <input
                          id="bootstrapper-fov"
                          type="number"
                          min={0}
                          max={226}
                          step="any"
                          value={clientForm.fov_override}
                          disabled={clientBusy}
                          onChange={(event) => patchClient({ fov_override: event.target.value })}
                        />
                        <span className="config-help">0 disables it. Valid range: 1–226.</span>
                      </div>
                    </div>

                    <div className="config-toggle-stack">
                      <label className="setting-row toggle-row">
                        <span>
                          <strong>
                            Skip mission start timer
                          </strong>
                          <span>Skips the five-second mission countdown.</span>
                        </span>
                        <input
                          type="checkbox"
                          role="switch"
                          checked={clientForm.skip_mission_start_timer}
                          disabled={clientBusy}
                          onChange={(event) => patchClient({ skip_mission_start_timer: event.target.checked })}
                        />
                      </label>
                      <label className="setting-row toggle-row">
                        <span>
                          <strong>
                            Pause always stops time
                          </strong>
                          <span>For U37+ when server settings allow it.</span>
                        </span>
                        <input
                          type="checkbox"
                          role="switch"
                          checked={clientForm.pause_always_stops_time}
                          disabled={clientBusy}
                          onChange={(event) => patchClient({ pause_always_stops_time: event.target.checked })}
                        />
                      </label>
                      <label className="setting-row toggle-row">
                        <span>
                          <strong>
                            Keep Bootstrapper console open
                          </strong>
                          <span>Keeps the OpenWF Bootstrapper debug console open while playing.</span>
                        </span>
                        <input
                          type="checkbox"
                          role="switch"
                          checked={clientForm.keep_console_open}
                          disabled={clientBusy}
                          onChange={(event) => patchClient({ keep_console_open: event.target.checked })}
                        />
                      </label>
                      <label className="setting-row toggle-row">
                        <span>
                          <strong>
                            Autologin
                          </strong>
                          <span>Uses credentials already stored by the Bootstrapper.</span>
                        </span>
                        <input
                          type="checkbox"
                          role="switch"
                          checked={clientForm.autologin}
                          disabled={clientBusy}
                          onChange={(event) => patchClient({ autologin: event.target.checked })}
                        />
                      </label>
                      <label className="setting-row toggle-row">
                        <span>
                          <strong>
                            Disable NRS connection
                            <InfoHint
                              label="About disabling NRS"
                              text="Stops this build from contacting the NRS presence service. Safe to enable when playing only against the local server."
                            />
                          </strong>
                          <span>For NRS-enabled Bootstrapper builds. Optional for local play.</span>
                        </span>
                        <input
                          type="checkbox"
                          role="switch"
                          checked={clientForm.disable_nrs_connection}
                          disabled={clientBusy}
                          onChange={(event) => patchClient({ disable_nrs_connection: event.target.checked })}
                        />
                      </label>
                    </div>

                    <div className="config-field autologin-email">
                      <label htmlFor="bootstrapper-autologin-email">
                        Autologin email
                      </label>
                      <input
                        id="bootstrapper-autologin-email"
                        type="text"
                        inputMode="email"
                        spellCheck={false}
                        autoComplete="off"
                        maxLength={254}
                        placeholder="player@example.com"
                        value={clientForm.autologin_email}
                        disabled={clientBusy}
                        onChange={(event) => patchClient({ autologin_email: event.target.value })}
                      />
                      <span className="config-help">
                        Lowercased by the Bootstrapper. Sign in once in its UI to store the password; the hash is
                        never shown here.
                      </span>
                    </div>

                    <div className="config-actions">
                      <span className={`config-dirty${clientDirty ? " is-dirty" : ""}`}>
                        {clientDirty
                          ? `Unsaved changes for ${selectedVersion}`
                          : sessionActive
                            ? "Saved for the next launch; the running game keeps its current settings."
                            : "Bootstrapper settings are saved"}
                      </span>
                      <button
                        type="submit"
                        className="button primary"
                        disabled={!clientDirty || clientBusy || clientLoading}
                      >
                        {clientBusy ? "Saving…" : "Save Bootstrapper settings"}
                      </button>
                    </div>
                  </>
                )}

              </>
            )}
          </form>
          ) : null}

          {configSection === "multiplayer" ? (
            <div
              id="config-panel-multiplayer"
              className="multiplayer-stack"
              role="tabpanel"
              aria-labelledby="config-tab-multiplayer"
            >
              <form
                id="config-panel-multiplayer-host"
                className="settings-section config-section config-panel"
                noValidate
                onSubmit={(event) => void saveServer(event)}
              >
                <div className="config-section-heading">
                  <h2 id="multiplayer-host-heading">Host a server</h2>
                  <span className="config-file-label">OpenWF-Core\ServerData\config.json</span>
                </div>
                <p>Let friends connect to SpaceNinjaServer running on this PC.</p>

                <label className="setting-row toggle-row multiplayer-toggle">
                  <span>
                    <strong>
                      Allow network connections
                    </strong>
                    <span>
                      {serverForm.bindAddress === "0.0.0.0"
                        ? "SpaceNinjaServer listens on all network interfaces."
                        : serverForm.bindAddress === "127.0.0.1"
                          ? "Only this PC can connect to SpaceNinjaServer."
                          : `Using custom bind address ${serverForm.bindAddress} from config.json. Toggling replaces it.`}
                    </span>
                  </span>
                  <input
                    type="checkbox"
                    role="switch"
                    checked={serverForm.bindAddress !== "127.0.0.1"}
                    disabled={serverLocked}
                    onChange={(event) =>
                      patchServer({
                        bindAddress: event.target.checked ? "0.0.0.0" : "127.0.0.1",
                      })
                    }
                  />
                </label>

                {serverForm.bindAddress !== "127.0.0.1" && firewallNeedsAttention ? (
                  <div className="banner is-warning firewall-alert" role="alert">
                    <div>
                      <strong>Node.js is not allowed on both Private and Public networks</strong>
                      <p>
                        Friends may not be able to connect until Windows Firewall allows the bundled
                        Node.js runtime.
                      </p>
                    </div>
                    <button
                      type="button"
                      className="button secondary compact"
                      onClick={() =>
                        document
                          .getElementById("multiplayer-firewall")
                          ?.scrollIntoView({ behavior: "smooth", block: "start" })
                      }
                    >
                      Review firewall
                    </button>
                  </div>
                ) : null}

                {serverForm.bindAddress !== "127.0.0.1" ? (
                  <div className="hosting-address">
                    <div className="config-field">
                      <label htmlFor="sns-my-address">
                        Host address (myAddress)
                      </label>
                      <input
                        id="sns-my-address"
                        type="text"
                        spellCheck={false}
                        autoComplete="off"
                        placeholder="e.g. 26.x.x.x (Radmin / Tailscale / LAN IP)"
                        value={serverForm.myAddress}
                        disabled={serverLocked}
                        onChange={(event) => patchServer({ myAddress: event.target.value })}
                      />
                      <span className="config-help">
                        Use your LAN, Radmin VPN, public IP if port forwarding, or other multiplayer
                        VPN address.
                      </span>
                    </div>
                    <p className="hosting-note">
                      Friends enter <code>{displayHostAddress(serverForm.myAddress)}</code> in
                      Server address (browser test:{" "}
                      <code>{`http://${displayHostAddress(serverForm.myAddress)}${serverForm.httpPort === "80" ? "" : `:${serverForm.httpPort}`}`}</code>).
                    </p>
                    <div className="hosting-nrs-row">
                      <span className="config-help">
                        Set NRS presence under Services &amp; NRS for squad features.
                      </span>
                      <button
                        type="button"
                        className="button secondary compact"
                        onClick={() => setConfigSection("services")}
                      >
                        Open Services &amp; NRS
                      </button>
                    </div>
                  </div>
                ) : null}

                <div className="config-subsection multiplayer-firewall" id="multiplayer-firewall">
                  <div className="config-subsection-heading">
                    <div>
                      <h3>Windows Firewall (Node.js)</h3>
                      <p>
                        Checking is read-only. Allowing Node.js in Windows Firewall asks Windows
                        for administrator permission.
                      </p>
                    </div>
                  </div>
                  <div className="diagnostics-actions">
                    <button
                      type="button"
                      className="button secondary compact"
                      disabled={!runtimeReady || firewallBusy !== null}
                      onClick={() => void checkFirewall()}
                    >
                      {firewallBusy === "check" ? "Checking…" : "Check firewall"}
                    </button>
                    <button
                      type="button"
                      className={firewallAllGreen ? "button secondary compact" : "button primary compact"}
                      disabled={!runtimeReady || firewallBusy !== null}
                      onClick={() => void allowFirewall()}
                    >
                      {firewallBusy === "allow"
                        ? "Waiting for Windows…"
                        : "Allow Node.js in Windows Firewall"}
                    </button>
                  </div>
                  {!runtimeReady ? (
                    <p className="config-help">
                      Install the OpenWF runtime first to check or allow the bundled Node.js
                      executable.
                    </p>
                  ) : null}
                  {firewall ? (
                    <div className="firewall-status" role="status">
                      {firewall.runtimeInstalled && firewall.checked ? (
                        <div
                          className="firewall-profiles"
                          aria-label="Windows Firewall profile status"
                        >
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
                          <span
                            className={`firewall-profile ${firewall.hasBlockRule ? "is-blocked" : "is-allowed"}`}
                          >
                            <strong>Block rule</strong>
                            <span>{firewall.hasBlockRule ? "Present" : "None"}</span>
                          </span>
                        </div>
                      ) : null}
                      <p className="config-help">{firewall.summary}</p>
                      {firewall.hasBlockRule ? (
                        <p className="firewall-warning" role="alert">
                          An inbound Block rule for this Node.js copy overrides allow rules. Use
                          Allow Node.js in Windows Firewall to replace it.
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
                </div>

                <div className="config-actions">
                  <span className={`config-dirty${serverDirty ? " is-dirty" : ""}`}>
                    {!runtimeReady
                      ? "Install the runtime first."
                      : serverDirty
                        ? "Unsaved host changes"
                        : "Host settings are saved"}
                  </span>
                  <button
                    type="submit"
                    className="button primary"
                    disabled={!serverDirty || serverLocked}
                  >
                    {serverAction === "save" ? "Saving…" : "Save host settings"}
                  </button>
                </div>
              </form>

              <form
                id="config-panel-multiplayer-join"
                className="settings-section config-section config-panel"
                noValidate
                onSubmit={(event) => void saveClient(event)}
              >
                <div className="config-section-heading">
                  <h2 id="multiplayer-join-heading">Join a friend&apos;s server</h2>
                  <span className="config-file-label">Client Config.json</span>
                </div>
                <p>Point an installed build at another SpaceNinjaServer.</p>

                <label className="setting-row toggle-row multiplayer-toggle">
                  <span>
                    <strong>
                      Auto-start local SpaceNinjaServer
                    </strong>
                    <span>
                      Shared with Config &gt; Server. Turn off to connect this build to the server
                      address below.
                    </span>
                  </span>
                  <input
                    type="checkbox"
                    role="switch"
                    checked={autoStartServer}
                    disabled={preferenceBusy !== null}
                    onChange={(event) => void changeAutoStartServer(event.target.checked)}
                  />
                </label>
                {autoStartServer ? (
                  <p className="config-help remote-server-note-inline">
                    These fields are used when Auto-start local SpaceNinjaServer is turned off.
                  </p>
                ) : null}

                {installed === null ? (
                  <p className="config-help">Checking installed builds…</p>
                ) : installed.length === 0 ? (
                  <div className="config-empty" role="note">
                    <strong>No game builds are installed yet.</strong>
                    <p>Install a build from Versions to configure it here.</p>
                  </div>
                ) : (
                  <>
                    <div className="config-field build-selector">
                      <label htmlFor="multiplayer-instance">Installed build</label>
                      <select
                        id="multiplayer-instance"
                        value={selectedId}
                        disabled={clientBusy}
                        onChange={(event) => setSelectedId(event.target.value)}
                      >
                        {installed.map((game) => (
                          <option value={game.id} key={game.id}>
                            {game.version}
                            {game.id === game.version ? "" : ` (${game.id})`}
                          </option>
                        ))}
                      </select>
                    </div>
                    {restrictedBuildLabel ? (
                      <p className="config-help build-restriction-note" role="note">
                        This build includes only: {restrictedBuildLabel}.
                      </p>
                    ) : null}

                    {clientLoadedId !== selectedId || !clientForm || !clientSaved ? (
                      <p className="config-help" role="status">
                        {clientLoading || clientUnavailableId !== selectedId
                          ? "Loading Bootstrapper settings…"
                          : "Bootstrapper settings aren’t available for this build."}
                      </p>
                    ) : (
                      <>
                        <div className="config-field-grid remote-server-fields">
                          <div className="config-field">
                            <label htmlFor="multiplayer-server-host">
                              Server address (server_host)
                            </label>
                            <input
                              id="multiplayer-server-host"
                              type="text"
                              spellCheck={false}
                              autoComplete="off"
                              placeholder="e.g. 26.x.x.x"
                              value={clientForm.server_host}
                              disabled={clientBusy}
                              onChange={(event) =>
                                patchClient({ server_host: event.target.value })
                              }
                            />
                            <span className="config-help">
                              Enter the host&apos;s LAN, VPN, or port-forwarded address.
                            </span>
                          </div>
                          <div className="config-field">
                            <label htmlFor="multiplayer-http-port">HTTP port</label>
                            <input
                              id="multiplayer-http-port"
                              type="text"
                              inputMode="numeric"
                              value={clientForm.http_port}
                              disabled={clientBusy}
                              onChange={(event) =>
                                patchClient({ http_port: event.target.value })
                              }
                            />
                          </div>
                          <div className="config-field">
                            <label htmlFor="multiplayer-https-port">HTTPS port</label>
                            <input
                              id="multiplayer-https-port"
                              type="text"
                              inputMode="numeric"
                              value={clientForm.https_port}
                              disabled={clientBusy}
                              onChange={(event) =>
                                patchClient({ https_port: event.target.value })
                              }
                            />
                            <span className="config-help">
                              Match the host&apos;s ports. Defaults: HTTP 80, HTTPS 443.
                            </span>
                          </div>
                        </div>
                        <div className="config-actions">
                          <span className={`config-dirty${clientDirty ? " is-dirty" : ""}`}>
                            {clientDirty
                              ? `Unsaved changes for ${selectedVersion}`
                              : "Join settings are saved"}
                          </span>
                          <button
                            type="submit"
                            className="button primary"
                            disabled={!clientDirty || clientBusy || clientLoading}
                          >
                            {clientBusy ? "Saving…" : "Save join settings"}
                          </button>
                        </div>
                      </>
                    )}
                  </>
                )}
              </form>
            </div>
          ) : null}
        </>
      )}
    </div>
  );
}
