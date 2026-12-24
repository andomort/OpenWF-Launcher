import type {
  CatalogEntry,
  CatalogKind,
  InstalledInstance,
  NoteLink,
  ReadinessBlockerCode,
  ReadinessEntry,
} from "./api";

export const KIND_LABELS: Record<CatalogKind, string> = {
  steamRelease: "Steam release",
  updatePatch: "Update patch",
  userInstallation: "User install",
  cafeRelease: "Café",
};

export type KindFilter = "all" | CatalogKind;

export const KIND_FILTERS: ReadonlyArray<{ id: KindFilter; label: string }> = [
  { id: "all", label: "All" },
  { id: "updatePatch", label: "Update patches" },
  { id: "steamRelease", label: "Steam releases" },
  { id: "userInstallation", label: "User installs" },
  { id: "cafeRelease", label: "Café" },
];

export const BLOCKER_COPY: Record<ReadinessBlockerCode, string> = {
  versionNotExact: "This release label doesn’t identify an exact payload yet.",
  versionLabelMissing: "This row doesn’t have a usable game version label.",
  steamManifestMissing: "This Steam release doesn’t list a manifest ID yet.",
  steamManifestInvalid: "The Steam manifest ID isn’t a valid numeric identifier.",
  baseManifestMissing: "This update doesn’t name the Steam base it needs.",
  baseManifestInvalid: "The base manifest ID isn’t a valid numeric identifier.",
  patchSourceMissing: "This update doesn’t list a usable patch download source.",
  patchSourceInvalid: "The patch download source is malformed.",
  archiveWebSeedMissing: "This update doesn’t include a direct HTTPS download for its patch archive.",
  archiveFormatUnsupported: "This update archive format isn’t supported yet.",
  installCapabilitiesUnavailable: "OpenWF can’t determine the launch setup for this version label.",
  catalogRecipeInvalid: "This catalog row can’t be turned into an install plan.",
  manualImportNotImplemented: "This is a manual installation. Importing manual archives isn’t available yet.",
  cafeLayoutUnverified: "Café releases aren’t supported yet.",
  legacyToolsBundleRequired:
    "OpenWF downloads and verifies the 2015.10.21.12.48 Tools bundle automatically during installation.",
  userInstallUnsupported: "This user installation is marked Unsupported.",
  userInstallMagnetMissing: "This user installation does not list a magnet link.",
  userInstallMagnetInvalid: "This user installation has a malformed magnet link.",
};

const LANGUAGE_NAMES: Record<string, string> = {
  de: "German",
  en: "English",
  es: "Spanish",
  fr: "French",
  it: "Italian",
  ja: "Japanese",
  ko: "Korean",
  pl: "Polish",
  pt: "Portuguese",
  ru: "Russian",
  tc: "Chinese (Traditional)",
  tr: "Turkish",
  uk: "Ukrainian",
  zh: "Chinese",
};

export function languageLabel(code: string): string {
  const normalized = code.trim().toLowerCase();
  const name = LANGUAGE_NAMES[normalized];
  return name ? `${name} (${normalized})` : code;
}

export function formatBuildLanguages(codes: string[]): string {
  const labels = codes.map(languageLabel);
  if (labels.length === 1) return `${labels[0]} only`;
  return labels.join(", ");
}

export function graphicsDriverLabel(code: string): string {
  const normalized = code.trim().toLowerCase();
  if (/^dx[0-9]+$/.test(normalized)) return `DX${normalized.slice(2).toUpperCase()}`;
  return normalized.toUpperCase();
}

export function formatBuildGraphicsDrivers(codes: string[]): string {
  const order = ["dx9", "dx10", "dx11", "dx12"];
  return [...codes]
    .sort((left, right) => {
      const leftIndex = order.indexOf(left.toLowerCase());
      const rightIndex = order.indexOf(right.toLowerCase());
      if (leftIndex !== -1 || rightIndex !== -1) {
        return (leftIndex === -1 ? order.length : leftIndex) - (rightIndex === -1 ? order.length : rightIndex);
      }
      return left.localeCompare(right);
    })
    .map(graphicsDriverLabel)
    .join(" / ");
}

export type InstallabilityStatus =
  | "installed"
  | "prepared"
  | "oneClick"
  | "oneClickFix"
  | "specialFix"
  | "userInstall"
  | "unsupported"
  | "checking";

export interface Installability {
  status: InstallabilityStatus;
  label: string;
  title: string;
}

export interface KnownIssues {
  hasIssues: boolean;
  badgeLabel: string | null;
  summary: string | null;
  issues: string[];
  languageRestriction: string | null;
}

export type VersionInstallAction = "installed" | "prepared" | "download" | "userImport";

/**
 * The one source of truth for the primary action in Version details. Both
 * one-click statuses are downloadable: a built-in historical fix is applied by
 * the normal prepare/install flow and must not hide the Install button.
 */
export function installActionForStatus(
  status: InstallabilityStatus | undefined,
): VersionInstallAction | null {
  switch (status) {
    case "installed":
      return "installed";
    case "prepared":
      return "prepared";
    case "oneClick":
    case "oneClickFix":
      return "download";
    case "userInstall":
      return "userImport";
    default:
      return null;
  }
}

/** Filter truth: built-in automated fixes stay one-click; missing manual fixes do not. */
export function isOneClickReadyStatus(status: InstallabilityStatus | undefined): boolean {
  return status === "prepared" || installActionForStatus(status) === "download";
}

const CHAT_SERVER_ISSUE = "Requires local Chat server to avoid random crashes.";
const TOOLS_REQUIREMENT_PREFIX =
  /^needs\s+tools\s+folder\s+from\s+\d{4}(?:\.\d+)+\.?(?:\s*(?:&|and)\s*)?/i;
const HANDLED_FONT_NOTICE =
  /^(?:needs\s+)?(?:a\s+)?hacky\s+font\s+(?:patch|fix)(?:\s+here)?\.?$/i;
const HANDLED_CRASH_NOTICE =
  /^(?:needs\s+)?(?:a\s+)?hacky\s+crash\s+(?:fix|patch)(?:\s+here)?\.?$/i;
const ENGLISH_PATCH_INCLUDED_NOTICE = /^hacky\s+english\s+patch\s+included\.?$/i;
const ENGLISH_PATCH_OPTIONAL_NOTICE = /^hacky\s+english\s+patch\s+here\.?$/i;
const FONT_PROBLEM_NOTICE = /^(?:some\s+)?fonts?\s+(?:are|is)\s+broken\.?$/i;
const CRASH_BOOT_PROBLEM =
  /^(?:can['’]t|cannot|won['’]t|will\s+not)\s+boot(?:\s+properly)?\.?$/i;
const CACHE_DATE_NOTICE = /^cache\s+date\s*:/i;
const SPECIAL_RUNTIME_BOOTSTRAPPER_NOTICE =
  /^use\s+32-bitstrapper\s+instead\s+of\s+bootstrapper\.?$/i;
const SPECIAL_RUNTIME_PATCH_NOTICE =
  /^not\s+supported\s+by\s+any\s+client\s+patch;\s*instructions\s+on\s+discord\.?$/i;
const CHAT_SERVER_AVOID_CRASH =
  /^(?:local\s+)?chat(?:\/irc)?\s+server\b.*\bavoid\s+random\s+crashes/i;
const SUPPLEMENTAL_PATCH_LINK =
  /(?:font|crash)[\s_-]*(?:patch|fix)|(?:patch|fix)[\s_-]*(?:font|crash)/i;
const ABOUT_OPENWF_ORIGIN = "https://about.openwf.io/";
const PINNED_OPTIONAL_PATCH_LINKS: ReadonlyMap<string, string> = new Map([
  // Mirrors optionalEnglishPatch.cache source in user-install-fixes.json.
  ["user:5.1.0", "supplementals/5.1.0 hacky english patch.7z"],
]);

function normalizeNoteText(note: string): string {
  return note
    .replace(/\s+/g, " ")
    .replace(/\s+([.,;:!?])/g, "$1")
    .trim();
}

function noteSentences(note: string): string[] {
  const normalized = normalizeNoteText(note);
  if (!normalized) return [];
  return normalized
    .split(/(?<=[.!?])\s+/)
    .map((sentence) => sentence.trim())
    .filter(Boolean);
}

function tidyIssue(sentence: string): string {
  const trimmed = sentence.trim().replace(/^[-;,:]+\s*/, "");
  if (!trimmed) return "";
  const capitalized = `${trimmed[0]?.toLocaleUpperCase() ?? ""}${trimmed.slice(1)}`;
  return /[.!?]$/.test(capitalized) ? capitalized : `${capitalized}.`;
}

function soleRestrictedLanguage(entry: CatalogEntry): string | null {
  const languages = entry.languages ?? [];
  if (languages.length !== 1) return null;
  const code = (languages[0] ?? "").trim().toLowerCase();
  return code && code !== "en" ? code : null;
}

type EnglishPatchMode = "included" | "optional" | null;

function englishPatchModeFor(
  entry: CatalogEntry,
  languageCode: string | null,
): EnglishPatchMode {
  if (!languageCode) return null;
  const sentences = noteSentences(entry.notes ?? "");
  if (sentences.some((sentence) => ENGLISH_PATCH_INCLUDED_NOTICE.test(sentence))) {
    return "included";
  }
  if (sentences.some((sentence) => ENGLISH_PATCH_OPTIONAL_NOTICE.test(sentence))) {
    return "optional";
  }
  return null;
}

function languageBadge(code: string, patchMode: EnglishPatchMode = null): string {
  // The archive uses "CN" for Simplified Chinese rows even though their language
  // code is "zh"; other languages fall back to their uppercase archive code.
  const archiveCode = code === "zh" ? "CN" : code.toUpperCase();
  return patchMode ? `${archiveCode} + EN patch` : `${archiveCode} only`;
}

function languageRestrictionFor(code: string, patchMode: EnglishPatchMode): string {
  const languageName = LANGUAGE_NAMES[code] ?? code.toUpperCase();
  if (patchMode === "included") {
    return `${languageName} client (community English patch included in the torrent)`;
  }
  if (patchMode === "optional") {
    return `${languageName} client (optional community English patch available — 1-click install after importing)`;
  }
  return `${languageName} only`;
}

function hasHandledUserRuntime(
  entry: CatalogEntry,
  readiness: ReadinessEntry | null | undefined,
): boolean {
  if (entry.kind !== "userInstallation" || readiness?.status !== "ready") return false;
  return readiness.method === "userInstallImport" || readiness.kind === "userInstallation";
}

/**
 * Separate unresolved catalog warnings from symptoms already handled by the
 * launcher. Fixes are recognized from readiness metadata, note wording and
 * note-link metadata rather than from a version allowlist, so future catalog
 * rows keep surfacing anything OpenWF does not handle automatically.
 */
export function knownIssuesFor(
  entry: CatalogEntry,
  readiness: ReadinessEntry | null | undefined,
): KnownIssues {
  const languageCode = soleRestrictedLanguage(entry);
  const englishPatchMode = englishPatchModeFor(entry, languageCode);
  const languageRestriction = languageCode
    ? languageRestrictionFor(languageCode, englishPatchMode)
    : null;
  const languageBadgeLabel = languageCode
    ? languageBadge(languageCode, englishPatchMode)
    : null;

  const issues: string[] = [];
  if (readiness?.requiresChatServer === true) {
    issues.push(CHAT_SERVER_ISSUE);
  }

  const note = entry.notes ?? "";
  const autoHandledFix =
    readiness?.hasBuiltInFix === true || readiness?.requiresToolsBundle === true;
  const specialRuntimeHandled = hasHandledUserRuntime(entry, readiness);
  const fixEvidence = [
    note,
    readiness?.legacyFixSummary ?? "",
    ...(entry.noteLinks ?? []).map((link) => `${link.text} ${link.href}`),
  ].join(" ");
  const fontFixHandled =
    autoHandledFix && /(?:hacky\s+)?font\s+(?:patch|fix)/i.test(fixEvidence);
  const crashFixHandled =
    autoHandledFix && /(?:hacky\s+)?crash\s+(?:fix|patch)/i.test(fixEvidence);

  for (const rawSentence of noteSentences(note)) {
    let sentence = rawSentence;

    if (
      languageRestriction &&
      sentence.replace(/[.!?]+$/, "").toLocaleLowerCase() ===
        languageRestriction.toLocaleLowerCase()
    ) {
      continue;
    }

    if (
      specialRuntimeHandled &&
      (SPECIAL_RUNTIME_BOOTSTRAPPER_NOTICE.test(sentence) ||
        SPECIAL_RUNTIME_PATCH_NOTICE.test(sentence))
    ) {
      continue;
    }
    if (
      englishPatchMode &&
      (ENGLISH_PATCH_INCLUDED_NOTICE.test(sentence) ||
        ENGLISH_PATCH_OPTIONAL_NOTICE.test(sentence))
    ) {
      continue;
    }

    if (autoHandledFix && TOOLS_REQUIREMENT_PREFIX.test(sentence)) {
      sentence = sentence.replace(TOOLS_REQUIREMENT_PREFIX, "").trim();
      if (!sentence) continue;
      if (CHAT_SERVER_AVOID_CRASH.test(sentence)) {
        if (readiness?.requiresChatServer === true) continue;
        const issue = tidyIssue(sentence);
        if (issue && !issues.includes(issue)) issues.push(issue);
        continue;
      }
    }

    if (
      autoHandledFix &&
      (HANDLED_FONT_NOTICE.test(sentence) || HANDLED_CRASH_NOTICE.test(sentence))
    ) {
      continue;
    }
    if (fontFixHandled && FONT_PROBLEM_NOTICE.test(sentence)) continue;
    if (crashFixHandled && CRASH_BOOT_PROBLEM.test(sentence)) continue;
    if (autoHandledFix && CACHE_DATE_NOTICE.test(sentence)) continue;
    if (
      readiness?.requiresChatServer === true &&
      CHAT_SERVER_AVOID_CRASH.test(sentence)
    ) {
      continue;
    }

    const issue = tidyIssue(sentence);
    if (issue && !issues.includes(issue)) issues.push(issue);
  }

  const summaryParts: string[] = [];
  if (languageRestriction) summaryParts.push(`${languageRestriction}.`);
  summaryParts.push(...issues);
  const summary = summaryParts.length > 0 ? summaryParts.join(" ") : null;
  const hasGameplayIssues = issues.length > 0;
  const hasIssues = hasGameplayIssues || languageRestriction !== null;

  return {
    hasIssues,
    badgeLabel: hasGameplayIssues ? "Issues" : languageBadgeLabel,
    summary,
    issues,
    languageRestriction,
  };
}

function isSupplementalPatchLink(link: NoteLink): boolean {
  const href = link.href.trim();
  return /^supplementals\//i.test(href) && SUPPLEMENTAL_PATCH_LINK.test(`${link.text} ${href}`);
}

function isMegaToolsLink(link: NoteLink): boolean {
  try {
    const url = new URL(link.href);
    if (url.protocol !== "https:" || !/(^|\.)mega\.nz$/i.test(url.hostname)) return false;
  } catch {
    return false;
  }
  return /\btools?\b/i.test(link.text);
}

function isHandledUserInstallationLink(link: NoteLink): boolean {
  const label = normalizeNoteText(link.text).toLocaleLowerCase();
  return label === "32-bitstrapper" || label === "instructions on discord";
}

function isPinnedOptionalEnglishPatchLink(entry: CatalogEntry, link: NoteLink): boolean {
  const pinned = PINNED_OPTIONAL_PATCH_LINKS.get(entry.stableId);
  if (!pinned) return false;
  const href = link.href.trim().replaceAll("\\", "/").replace(/^\.\//, "");
  return (
    normalizeNoteText(link.text).toLocaleLowerCase() === "here" &&
    href.toLocaleLowerCase() === pinned.toLocaleLowerCase()
  );
}

/** Resolve the archive's relative supplemental links to its public asset host. */
export function resolveArchiveNoteHref(href: string): string {
  const trimmed = href.trim();
  if (/^supplementals\//i.test(trimmed)) {
    return new URL(trimmed, ABOUT_OPENWF_ORIGIN).href;
  }
  return trimmed;
}

/**
 * Archive-note links that still need a human. Links whose fixes OpenWF already
 * applies (or is about to apply through a pinned one-click patch) stay hidden.
 */
export function archiveNoteLinksFor(
  entry: CatalogEntry,
  readiness: ReadinessEntry | null | undefined,
): NoteLink[] {
  const readyUserInstall =
    entry.kind === "userInstallation" && readiness?.status === "ready";
  return entry.noteLinks
    .filter((link) => {
      if (readiness?.hasBuiltInFix === true && isSupplementalPatchLink(link)) {
        return false;
      }
      if (readiness?.requiresToolsBundle === true && isMegaToolsLink(link)) {
        return false;
      }
      if (readyUserInstall && isHandledUserInstallationLink(link)) {
        return false;
      }
      if (isPinnedOptionalEnglishPatchLink(entry, link)) {
        return false;
      }
      return true;
    })
    .map((link) => ({ text: link.text, href: resolveArchiveNoteHref(link.href) }));
}

export function findInstalledInstance(
  entry: CatalogEntry,
  installed: InstalledInstance[],
): InstalledInstance | undefined {
  return installed.find(
    (instance) =>
      instance.catalogId === entry.stableId ||
      (instance.catalogId === "" &&
        entry.kind === "updatePatch" &&
        instance.id === entry.versionText &&
        instance.version === entry.versionText),
  );
}

function isLocallyInstalled(entry: CatalogEntry, installed: InstalledInstance[]): boolean {
  return findInstalledInstance(entry, installed) !== undefined;
}

export function blockerReason(readiness: ReadinessEntry | null | undefined): string {
  const blocker = readiness?.blockers[0];
  if (!blocker) return "This version isn’t supported for automatic installation yet.";
  if (blocker.code.startsWith("userInstall")) {
    return blocker.message || BLOCKER_COPY[blocker.code];
  }
  return BLOCKER_COPY[blocker.code] ?? blocker.message ?? "This version isn’t supported for automatic installation yet.";
}

/**
 * Summarize what a Versions row can do right now. Installed and prepared
 * states take precedence over readiness because they are already local facts.
 */
export function installabilityFor(
  entry: CatalogEntry,
  readiness: ReadinessEntry | null | undefined,
  installed: InstalledInstance[],
  prepared: ReadonlySet<string>,
): Installability {
  if (isLocallyInstalled(entry, installed)) {
    return {
      status: "installed",
      label: "Installed",
      title: "Already installed locally. Play or manage it from Play.",
    };
  }
  if (entry.kind === "userInstallation") {
    if (!readiness) {
      return {
        status: "checking",
        label: "Checking…",
        title: "Checking whether this user installation can be imported.",
      };
    }
    if (readiness.status === "blocked") {
      return {
        status: "unsupported",
        label: "Unsupported",
        title: blockerReason(readiness),
      };
    }
    return {
      status: "userInstall",
      label: "Magnet",
      title: "Download with your torrent client, then import the completed folder.",
    };
  }
  if (entry.kind === "cafeRelease") {
    return {
      status: "unsupported",
      label: "Unsupported",
      title:
        readiness?.status === "blocked"
          ? blockerReason(readiness)
          : BLOCKER_COPY.cafeLayoutUnverified,
    };
  }
  if (prepared.has(entry.stableId)) {
    const hasFix = readiness?.hasBuiltInFix === true;
    const summary = readiness?.legacyFixSummary;
    return {
      status: "prepared",
      label: hasFix ? "Ready (fix)" : "Ready",
      title: `${hasFix && summary ? `${summary}. ` : ""}Install the cached plan without downloading the build again.`,
    };
  }
  if (!readiness) {
    return {
      status: "checking",
      label: "Checking…",
      title: "Checking whether this version can be installed automatically.",
    };
  }
  if (
    readiness.status === "ready" &&
    (entry.kind === "steamRelease" || entry.kind === "updatePatch")
  ) {
    if (readiness.hasBuiltInFix) {
      const chat =
        readiness.requiresChatServer === true
          ? " This build can crash without the optional local Chat server."
          : "";
      return {
        status: "oneClickFix",
        label: "One-click (fix)",
        title: `Ready for one-click installation with built-in compatibility fixes: ${readiness.legacyFixSummary ?? "historical build fixes"}.${chat}`,
      };
    }
    return {
      status: "oneClick",
      label: "One-click",
      title: "Ready for one-click installation.",
    };
  }
  if (readiness.hasBuiltInFix || readiness.requiresToolsBundle) {
    const summary = readiness.legacyFixSummary ?? blockerReason(readiness);
    const tools =
      readiness.requiresToolsBundle && !readiness.toolsBundleReady
        ? " OpenWF downloads the Tools bundle automatically during installation."
        : "";
    const chat =
      readiness.requiresChatServer === true
        ? " The Chat server is also recommended to avoid random crashes."
        : "";
    return {
      status: "specialFix",
      label: "Special fix",
      title: `${summary}. ${blockerReason(readiness)}${tools}${chat}`,
    };
  }
  return {
    status: "unsupported",
    label: "Unsupported",
    title: blockerReason(readiness),
  };
}

export function countByKind(entries: CatalogEntry[]): Record<CatalogKind, number> {
  const counts: Record<CatalogKind, number> = {
    steamRelease: 0,
    updatePatch: 0,
    userInstallation: 0,
    cafeRelease: 0,
  };
  for (const entry of entries) {
    counts[entry.kind] += 1;
  }
  return counts;
}

export function filterEntries(
  entries: CatalogEntry[],
  kindFilter: KindFilter,
  query: string,
): CatalogEntry[] {
  const needle = query.trim().toLocaleLowerCase();
  return entries.filter((entry) => {
    if (kindFilter !== "all" && entry.kind !== kindFilter) {
      return false;
    }
    if (!needle) {
      return true;
    }
    return [
      entry.versionLabel,
      entry.versionText,
      entry.title,
      entry.buildLabel ?? "",
      entry.archiveId,
      entry.baseManifestId ?? "",
    ].some((value) => value.toLocaleLowerCase().includes(needle));
  });
}

export function formatTimestamp(value: string | null, fallback = "Not yet"): string {
  if (!value) {
    return fallback;
  }
  const date = new Date(value);
  if (Number.isNaN(date.valueOf())) {
    return value;
  }
  return new Intl.DateTimeFormat(undefined, {
    dateStyle: "medium",
    timeStyle: "short",
  }).format(date);
}
