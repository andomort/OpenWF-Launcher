import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

import {
  archiveNoteLinksFor,
  installActionForStatus,
  installabilityFor,
  isOneClickReadyStatus,
  knownIssuesFor,
  resolveArchiveNoteHref,
} from "../source/src/catalogDisplay.ts";

const seed = JSON.parse(
  readFileSync(new URL("../source/resources/catalog/seed.json", import.meta.url), "utf8"),
);
const legacyFixes = JSON.parse(
  readFileSync(
    new URL("../source/src-tauri/resources/legacy-fixes.json", import.meta.url),
    "utf8",
  ),
);
const seedEntries = new Map(seed.entries.map((entry) => [entry.stableId, entry]));

function steamEntry(version, stableId) {
  return {
    stableId,
    kind: "steamRelease",
    versionText: version,
    title: `Warframe ${version}`,
    archiveId: version,
  };
}

function readyInspection(version, stableId, overrides = {}) {
  return {
    stableId,
    kind: "steamRelease",
    version: version,
    status: "ready",
    method: "steamDepotMango",
    executionPin: null,
    blockers: [],
    legacyFixSummary: null,
    hasBuiltInFix: false,
    requiresChatServer: false,
    requiresToolsBundle: false,
    toolsBundleReady: false,
    ...overrides,
  };
}

for (const [version, stableId, summary] of [
  ["24.2.0", "steam:174676543101364914", "Includes 24.2.0 font patch"],
  ["11.5.4", "steam:585340885135755161", "Includes 11.5.4 crash fix"],
  ["11.1.3", "steam:2135033526713381905", "Includes 11.1.3 font patch"],
  ["9.5.3", "steam:1806108333186250272", "Includes 9.5.3 crash fix"],
  ["7.3.0", "steam:9176710083987114410", "Uses -webserver launch argument"],
  ["16.5.5", "steam:232461576962714068", "Downloads and applies the 2015.10.21.12.48 Tools bundle automatically"],
]) {
  test(`${version} built-in-fix row exposes the Install action`, () => {
    const entry = steamEntry(version, stableId);
    const readiness = readyInspection(version, stableId, {
      hasBuiltInFix: true,
      legacyFixSummary: summary,
      requiresToolsBundle: version === "16.5.5",
      toolsBundleReady: false,
      requiresChatServer: version === "16.5.5",
    });
    const installability = installabilityFor(entry, readiness, [], new Set());
    assert.equal(installability.status, "oneClickFix");
    assert.equal(installability.label, "One-click (fix)");
    assert.equal(isOneClickReadyStatus(installability.status), true);
    assert.equal(installActionForStatus(installability.status), "download");
  });
}

test("both one-click statuses resolve to download and the filter agrees", () => {
  for (const status of ["oneClick", "oneClickFix"]) {
    assert.equal(installActionForStatus(status), "download");
    assert.equal(isOneClickReadyStatus(status), true);
  }
  const modern = installabilityFor(
    steamEntry("41.0.7", "steam:9000000000000000041"),
    readyInspection("41.0.7", "steam:9000000000000000041"),
    [],
    new Set(),
  );
  assert.equal(modern.status, "oneClick");
  assert.equal(installActionForStatus(modern.status), "download");
});

test("Tools-bundle builds stay 1-click ready before the bundle is cached", () => {
  const entry = steamEntry("16.5.5", "steam:232461576962714068");
  const readiness = readyInspection("16.5.5", entry.stableId, {
    status: "ready",
    hasBuiltInFix: true,
    requiresToolsBundle: true,
    toolsBundleReady: false,
    legacyFixSummary: "Downloads and applies the 2015.10.21.12.48 Tools bundle automatically",
    requiresChatServer: true,
  });
  const installability = installabilityFor(entry, readiness, [], new Set());
  assert.equal(installability.status, "oneClickFix");
  assert.equal(installability.label, "One-click (fix)");
  assert.equal(isOneClickReadyStatus(installability.status), true);
  assert.equal(installActionForStatus(installability.status), "download");
  assert.match(installability.title, /automatically/i);
});

test("local states and unsupported rows never become a download action", () => {
  assert.equal(installActionForStatus("installed"), "installed");
  assert.equal(installActionForStatus("prepared"), "prepared");
  assert.equal(installActionForStatus("userInstall"), "userImport");
  for (const status of ["specialFix", "unsupported", "checking", undefined]) {
    assert.equal(installActionForStatus(status), null);
    assert.equal(isOneClickReadyStatus(status), false);
  }
  assert.equal(isOneClickReadyStatus("prepared"), true);
});

test("concise badge labels keep their original status and action meaning", () => {
  const user = steamEntry("0.0.0", "user:community-build");
  user.kind = "userInstallation";
  const userDownload = installabilityFor(
    user,
    readyInspection("0.0.0", user.stableId, { kind: "userInstallation" }),
    [],
    new Set(),
  );
  assert.equal(userDownload.status, "userInstall");
  assert.equal(userDownload.label, "Magnet");
  assert.equal(installActionForStatus(userDownload.status), "userImport");

  const modern = steamEntry("41.0.7", "steam:9000000000000000041");
  const prepared = installabilityFor(
    modern,
    readyInspection("41.0.7", modern.stableId),
    [],
    new Set([modern.stableId]),
  );
  assert.equal(prepared.status, "prepared");
  assert.equal(prepared.label, "Ready");
  assert.equal(installActionForStatus(prepared.status), "prepared");

  const fixed = steamEntry("24.2.0", "steam:174676543101364914");
  const preparedFix = installabilityFor(
    fixed,
    readyInspection("24.2.0", fixed.stableId, { hasBuiltInFix: true }),
    [],
    new Set([fixed.stableId]),
  );
  assert.equal(preparedFix.status, "prepared");
  assert.equal(preparedFix.label, "Ready (fix)");
  assert.equal(isOneClickReadyStatus(preparedFix.status), true);
});

test("Beta 2 user installs are supported while Cafe 19.0.3 remains unsupported", () => {
  for (const [version, stableId] of [
    ["5.1.0", "user:5.1.0"],
    ["5.2.0", "user:5.2.0"],
  ]) {
    const entry = steamEntry(version, stableId);
    entry.kind = "userInstallation";
    const readiness = readyInspection(version, stableId, {
      kind: "userInstallation",
      method: "userInstallImport",
    });
    const installability = installabilityFor(entry, readiness, [], new Set());
    assert.equal(installability.status, "userInstall");
    assert.equal(installability.label, "Magnet");
    assert.equal(installActionForStatus(installability.status), "userImport");
    assert.equal(isOneClickReadyStatus(installability.status), false);
  }

  const cafe = steamEntry("19.0.3", "cafe:19.0.3");
  cafe.kind = "cafeRelease";
  const unsupported = installabilityFor(
    cafe,
    readyInspection("19.0.3", cafe.stableId, {
      kind: "cafeRelease",
      status: "blocked",
      method: null,
      blockers: [{ code: "cafeLayoutUnverified", message: "Cafe layout is unverified." }],
    }),
    [],
    new Set(),
  );
  assert.equal(unsupported.status, "unsupported");
  assert.equal(unsupported.label, "Unsupported");
  assert.equal(installActionForStatus(unsupported.status), null);
});

function seedEntry(stableId) {
  const entry = seedEntries.get(stableId);
  assert.ok(entry, `missing catalog seed row ${stableId}`);
  return entry;
}

function fullCatalogRow(version, stableId, overrides = {}) {
  return {
    ...steamEntry(version, stableId),
    buildLabel: null,
    versionLabel: `≈ ${version}`,
    versionRelation: "approximate",
    notes: "",
    noteLinks: [],
    baseManifestId: null,
    steamManifestId: stableId.startsWith("steam:") ? stableId.slice("steam:".length) : null,
    megaUrl: null,
    magnetUri: null,
    languages: [],
    graphicsDrivers: [],
    catLabelsMagnet: null,
    discoveryWarnings: [],
    ...overrides,
  };
}

function readinessFor(entry) {
  const fix = legacyFixes.fixes.find((candidate) => candidate.stableId === entry.stableId);
  const summaryParts = [];
  for (const archive of fix?.supplementalArchives ?? []) {
    summaryParts.push(`Includes ${archive.label}`);
  }
  if (fix?.requiresToolsBundle) {
    summaryParts.push(`Downloads and applies the ${fix.requiresToolsBundle.label} automatically`);
  }
  if (fix?.launchMode) {
    summaryParts.push(fix.launchMode.label);
  }
  return readyInspection(entry.versionText, entry.stableId, {
    kind: entry.kind,
    method:
      entry.kind === "userInstallation"
        ? "userInstallImport"
        : entry.kind === "updatePatch"
          ? "directoryPatch7z"
          : "steamDepotMango",
    legacyFixSummary: summaryParts.length > 0 ? summaryParts.join("; ") : null,
    hasBuiltInFix: Boolean(fix),
    requiresChatServer: fix?.requiresChatServer === true,
    requiresToolsBundle: fix?.requiresToolsBundle != null,
    toolsBundleReady: false,
  });
}

test("clean auto-fixed builds have no unresolved known issues", () => {
  for (const [version, stableId] of [
    ["24.2.0", "steam:174676543101364914"],
    ["17.7.1", "steam:7055925076570413672"],
    ["16.0.2", "steam:567734397704178704"],
    ["15.5.0", "steam:7377933404197762308"],
    ["15.0.8", "steam:6368936033089773713"],
    ["15.0.7", "steam:1212629036031221707"],
    ["15.0.6", "steam:1048315274024428186"],
    ["15.0.0", "steam:6636116079410913663"],
    ["11.5.4", "steam:585340885135755161"],
    ["11.1.3", "steam:2135033526713381905"],
    ["9.5.3", "steam:1806108333186250272"],
  ]) {
    const entry = seedEntry(stableId);
    assert.equal(entry.versionText, version);
    const readiness = readinessFor(entry);
    assert.equal(readiness.hasBuiltInFix, true, `${version} fixture should have a built-in fix`);
    assert.deepEqual(
      knownIssuesFor(entry, readiness),
      {
        hasIssues: false,
        badgeLabel: null,
        summary: null,
        issues: [],
        languageRestriction: null,
      },
      `${version} should be clean`,
    );
  }
});

test("auto-fixed builds keep unresolved gameplay warnings and strip handled Tools text", () => {
  const expectedIssues = new Map([
    [
      "steam:8779732662024957928",
      { version: "14.5.0", issues: ["Softlocks when trying to upgrade mods."] },
    ],
    [
      "steam:7091405412400346572",
      {
        version: "14.0.0",
        issues: [
          "Crashes on login if account was used on a newer version before.",
          "Nightmare mods don't drop.",
        ],
      },
    ],
    ["steam:5952644847955190118", { version: "15.14.1", issues: ["Market is broken."] }],
    [
      "steam:232461576962714068",
      {
        version: "16.5.5",
        issues: ["Requires local Chat server to avoid random crashes."],
      },
    ],
    [
      "steam:9176710083987114410",
      {
        version: "7.3.0",
        issues: ["Randomly crashes in Star Chart.", "Foundry is broken."],
      },
    ],
    [
      "steam:1214562332840994196",
      { version: "7.10.2", issues: ["Has some texture issues."] },
    ],
  ]);

  for (const [stableId, { version, issues }] of expectedIssues) {
    const entry = seedEntry(stableId);
    assert.equal(entry.versionText, version);
    const readiness = readinessFor(entry);
    assert.equal(readiness.hasBuiltInFix, true, `${version} should still expose its automatic fix`);
    const result = knownIssuesFor(entry, readiness);
    assert.equal(result.hasIssues, true, version);
    assert.equal(result.badgeLabel, "Issues", version);
    assert.equal(result.languageRestriction, null, version);
    assert.deepEqual(result.issues, issues, version);
    assert.equal(result.summary, issues.join(" "), version);
    assert.doesNotMatch(result.summary, /tools folder|needs tools/i, version);
  }
});

test("standard builds preserve gameplay warnings as Issues", () => {
  const expectedIssues = new Map([
    ["steam:8040761247114336449", { version: "24.1.2", issues: ["Gear wheel is broken."] }],
    [
      "steam:7211838851606425341",
      {
        version: "13.4.1",
        issues: ["Crashes when trying to revive.", "Can't abort missions."],
      },
    ],
    [
      "steam:5876704438298513797",
      {
        version: "13.0.0",
        issues: ["Everyone is A-posing, making enemies non-threats."],
      },
    ],
    [
      "steam:4839307268506097307",
      {
        version: "10.8.0",
        issues: ["Has halloween assets enabled.", "Defense reward screen is broken."],
      },
    ],
  ]);

  for (const [stableId, { version, issues }] of expectedIssues) {
    const entry = seedEntry(stableId);
    assert.equal(entry.versionText, version);
    const readiness = readinessFor(entry);
    assert.equal(readiness.hasBuiltInFix, false, `${version} should not have an automatic fix`);
    assert.deepEqual(knownIssuesFor(entry, readiness), {
      hasIssues: true,
      badgeLabel: "Issues",
      summary: issues.join(" "),
      issues,
      languageRestriction: null,
    });
  }
});

test("other catalog warnings keep their original wording as unresolved issues", () => {
  const expectedIssues = new Map([
    ["steam:5378301586494814297", ["Some fonts are broken."]],
    [
      "steam:5869273198520287595",
      ["This version may require an active voice chat session for audio."],
    ],
    ["steam:1214562332840994196", ["Has some texture issues."]],
    ["steam:4151868779723562813", ["Has some texture issues."]],
    ["steam:588705282697359018", ["Has some texture issues."]],
    ["steam:3767535784967645478", ["Has some texture issues."]],
    ["steam:9176710083987114410", ["Randomly crashes in Star Chart.", "Foundry is broken."]],
    ["user:9.1.0", ["Chat is broken."]],
    ["user:12.1.2", ["Cannot use melee."]],
  ]);

  for (const [stableId, issues] of expectedIssues) {
    const entry = seedEntry(stableId);
    const result = knownIssuesFor(entry, readinessFor(entry));
    assert.equal(result.hasIssues, true, entry.versionText);
    assert.equal(result.badgeLabel, "Issues", entry.versionText);
    assert.deepEqual(result.issues, issues, entry.versionText);
  }
});

test("sole non-English languages are restrictions with stable badges", () => {
  for (const [stableId, expected] of [
    [
      "user:31.0.5",
      {
        languageRestriction: "Russian only",
        badgeLabel: "RU only",
        summary: "Russian only.",
      },
    ],
    [
      "user:19.0.1",
      {
        languageRestriction: "Chinese only",
        badgeLabel: "CN only",
        summary: "Chinese only.",
      },
    ],
    [
      "user:38.0.7",
      {
        languageRestriction: "Spanish only",
        badgeLabel: "ES only",
        summary: "Spanish only.",
      },
    ],
  ]) {
    const entry = seedEntry(stableId);
    assert.deepEqual(knownIssuesFor(entry, readinessFor(entry)), {
      hasIssues: true,
      badgeLabel: expected.badgeLabel,
      summary: expected.summary,
      issues: [],
      languageRestriction: expected.languageRestriction,
    });
  }

  const englishOnly = fullCatalogRow("1.0.0", "user:english-only", {
    kind: "userInstallation",
    languages: ["en"],
  });
  assert.equal(englishOnly.languages.length, 1);
  assert.deepEqual(knownIssuesFor(englishOnly, readinessFor(englishOnly)), {
    hasIssues: false,
    badgeLabel: null,
    summary: null,
    issues: [],
    languageRestriction: null,
  });
});

test("language restrictions combine with gameplay issues without losing either", () => {
  const entry = fullCatalogRow("99.1.0", "user:mixed-issues", {
    kind: "userInstallation",
    languages: ["zh"],
    notes: "Chinese only. Market is broken.",
  });
  assert.deepEqual(knownIssuesFor(entry, readinessFor(entry)), {
    hasIssues: true,
    badgeLabel: "Issues",
    summary: "Chinese only. Market is broken.",
    issues: ["Market is broken."],
    languageRestriction: "Chinese only",
  });
});

test("single-language builds describe bundled and optional English patches clearly", () => {
  const expected = new Map([
    [
      "user:13.1.1",
      {
        portion: "32-Bitstrapper",
        languageRestriction:
          "Chinese client (community English patch included in the torrent)",
        badgeLabel: "CN + EN patch",
      },
    ],
    [
      "user:5.2.0",
      {
        portion: "Not supported by any client patch",
        languageRestriction:
          "Russian client (community English patch included in the torrent)",
        badgeLabel: "RU + EN patch",
      },
    ],
    [
      "user:5.1.0",
      {
        portion: "Not supported by any client patch",
        languageRestriction:
          "Russian client (optional community English patch available — 1-click install after importing)",
        badgeLabel: "RU + EN patch",
      },
    ],
  ]);
  for (const [stableId, want] of expected) {
    const entry = seedEntry(stableId);
    const result = knownIssuesFor(entry, readinessFor(entry));
    assert.doesNotMatch(result.summary, new RegExp(want.portion, "i"), stableId);
    assert.deepEqual(result, {
      hasIssues: true,
      badgeLabel: want.badgeLabel,
      summary: `${want.languageRestriction}.`,
      issues: [],
      languageRestriction: want.languageRestriction,
    });
  }
});

test("English patch descriptions keep the Issues badge when gameplay warnings remain", () => {
  const entry = fullCatalogRow("99.3.0", "user:future-english-patch-warning", {
    kind: "userInstallation",
    languages: ["ru"],
    notes: "Hacky English patch included. Market is broken.",
  });
  const result = knownIssuesFor(entry, readinessFor(entry));
  assert.deepEqual(result, {
    hasIssues: true,
    badgeLabel: "Issues",
    summary:
      "Russian client (community English patch included in the torrent). Market is broken.",
    issues: ["Market is broken."],
    languageRestriction: "Russian client (community English patch included in the torrent)",
  });
});

test("handled archive note links are suppressed across clean auto-fixed and ready user builds", () => {
  for (const stableId of [
    "steam:174676543101364914",
    "steam:7055925076570413672",
    "steam:585340885135755161",
    "steam:2135033526713381905",
    "steam:1806108333186250272",
    "user:13.1.1",
    "user:5.2.0",
    "user:5.1.0",
  ]) {
    const entry = seedEntry(stableId);
    assert.ok(entry.noteLinks.length > 0, `${stableId} fixture should list archive links`);
    const readiness = readinessFor(entry);
    assert.equal(readiness.status, "ready", stableId);
    assert.deepEqual(archiveNoteLinksFor(entry, readiness), [], stableId);
  }
});

test("user-install links are only treated as handled once readiness is ready", () => {
  const entry = seedEntry("user:13.1.1");
  const blocked = readyInspection("13.1.1", entry.stableId, {
    kind: "userInstallation",
    status: "blocked",
    method: null,
    blockers: [{ code: "catalogRecipeInvalid", message: "Checking this build." }],
  });
  assert.deepEqual(archiveNoteLinksFor(entry, blocked), [
    { text: "32-Bitstrapper", href: "https://github.com/Sainan/32-bitstrapper" },
  ]);
});

test("future unhandled supplemental links resolve to the public archive host", () => {
  const future = fullCatalogRow("99.9.0", "steam:future-supplemental-link", {
    notes: "Custom voice patch here.",
    noteLinks: [
      { text: "here", href: "supplementals/99.9.0 hacky voice patch.7z" },
      { text: "release notes", href: "https://example.com/releases/99.9.0" },
    ],
  });
  assert.deepEqual(archiveNoteLinksFor(future, readinessFor(future)), [
    {
      text: "here",
      href: "https://about.openwf.io/supplementals/99.9.0%20hacky%20voice%20patch.7z",
    },
    { text: "release notes", href: "https://example.com/releases/99.9.0" },
  ]);
  assert.equal(
    resolveArchiveNoteHref("supplementals/future patch.7z"),
    "https://about.openwf.io/supplementals/future%20patch.7z",
  );

  const fixedWithoutThatPatch = knownIssuesFor(
    future,
    readyInspection("99.9.0", future.stableId, {
      hasBuiltInFix: true,
      legacyFixSummary: "Includes 99.9.0 font patch",
    }),
  );
  assert.equal(fixedWithoutThatPatch.hasIssues, true);
  assert.equal(
    archiveNoteLinksFor(
      future,
      readyInspection("99.9.0", future.stableId, {
        hasBuiltInFix: true,
        legacyFixSummary: "Includes 99.9.0 font patch",
      }),
    ).length,
    2,
    "only the matching font/crash supplemental links are auto-handled",
  );
});

test("future unknown archive notes are flagged dynamically", () => {
  const future = fullCatalogRow("99.9.0", "steam:future-row", {
    notes: "Opening the new relay occasionally freezes the game.",
  });
  assert.deepEqual(knownIssuesFor(future, readinessFor(future)), {
    hasIssues: true,
    badgeLabel: "Issues",
    summary: "Opening the new relay occasionally freezes the game.",
    issues: ["Opening the new relay occasionally freezes the game."],
    languageRestriction: null,
  });
  assert.equal(knownIssuesFor(future, null).hasIssues, true);
});

test("auto-fix classification follows readiness metadata instead of version numbers", () => {
  const futureFixed = fullCatalogRow("99.0.0", "steam:future-font-fix", {
    notes: "Fonts are broken. Hacky font patch here . The new HUD disappears in the Dojo.",
    noteLinks: [{ text: "here", href: "supplementals/99.0.0 hacky font patch.7z" }],
  });
  const result = knownIssuesFor(
    futureFixed,
    readyInspection("99.0.0", futureFixed.stableId, {
      hasBuiltInFix: true,
      legacyFixSummary: "Includes 99.0.0 font patch",
    }),
  );
  assert.deepEqual(result, {
    hasIssues: true,
    badgeLabel: "Issues",
    summary: "The new HUD disappears in the Dojo.",
    issues: ["The new HUD disappears in the Dojo."],
    languageRestriction: null,
  });

  const unfixed = fullCatalogRow("99.0.0", "steam:future-unfixed", {
    notes: futureFixed.notes,
    noteLinks: futureFixed.noteLinks,
  });
  assert.deepEqual(
    knownIssuesFor(unfixed, readinessFor(unfixed)).issues,
    [
      "Fonts are broken.",
      "Hacky font patch here.",
      "The new HUD disappears in the Dojo.",
    ],
  );
});

test("auto-handled Tools notices preserve additional future warning sentences", () => {
  const futureTools = fullCatalogRow("99.2.0", "steam:future-tools", {
    notes:
      "Needs Tools folder from 2015.10.21.12.48 . A future mission objective cannot be completed.",
  });
  const alone = knownIssuesFor(
    futureTools,
    readyInspection("99.2.0", futureTools.stableId, {
      hasBuiltInFix: true,
      requiresToolsBundle: true,
      legacyFixSummary: "Downloads and applies the Tools bundle automatically",
    }),
  );
  assert.deepEqual(alone.issues, ["A future mission objective cannot be completed."]);
  assert.doesNotMatch(alone.summary, /tools/i);

  const notHandled = knownIssuesFor(futureTools, readinessWithoutFix(futureTools));
  assert.deepEqual(notHandled.issues, [
    "Needs Tools folder from 2015.10.21.12.48.",
    "A future mission objective cannot be completed.",
  ]);
});

function readinessWithoutFix(entry) {
  return readyInspection(entry.versionText, entry.stableId);
}
