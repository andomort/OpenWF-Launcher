import assert from "node:assert/strict";
import test from "node:test";

import { normalizeError } from "../source/src/api.ts";
import { filterEntries } from "../source/src/catalogDisplay.ts";
import {
  FrontendErrorRateLimiter,
  sanitizeFrontendErrorReport,
  sanitizeFrontendErrorText,
} from "../source/src/frontendErrors.ts";
import {
  missingPrerequisiteIdsFor,
  missingPrerequisiteNamesFor,
  prerequisiteInstallButtonLabel,
} from "../source/src/prerequisiteDisplay.ts";
import { formatByteSize, formatTransferSpeed } from "../source/src/units.ts";

test("byte sizes promote when rounded precision reaches the next unit", () => {
  assert.equal(formatByteSize(999_999, "decimal"), "1.00 MB");
  assert.equal(formatByteSize(999_949, "decimal"), "999.9 KB");
  assert.equal(formatByteSize(999_999, "binary"), "976.6 KiB");
  assert.equal(formatByteSize(1_048_575, "binary"), "1.00 MiB");
  assert.equal(formatByteSize(1_000_000, "decimal"), "1.00 MB");
  assert.equal(formatByteSize(1_048_576, "binary"), "1.00 MiB");
  assert.equal(formatByteSize(0, "binary"), "0 B");
  assert.equal(formatByteSize(-5, "decimal"), "0 B");
  assert.equal(formatByteSize(Number.NaN, "decimal"), "0 B");
});

test("transfer speeds promote rounded decimal and binary rates", () => {
  assert.equal(formatTransferSpeed(999_999, "decimal", "MBps"), "1.00 MB/s");
  assert.equal(formatTransferSpeed(1_048_575, "binary", "MBps"), "1.00 MiB/s");
  assert.equal(formatTransferSpeed(999_999_999, "decimal", "MBps"), "1.00 GB/s");
  assert.equal(formatTransferSpeed(1_073_741_823, "binary", "MBps"), "1.00 GiB/s");
  assert.equal(formatTransferSpeed(1_000_000, "decimal", "MBps"), "1.00 MB/s");
  assert.equal(formatTransferSpeed(1_048_576, "binary", "MBps"), "1.00 MiB/s");
  assert.equal(formatTransferSpeed(1_000_000, "binary", "Mbps"), "8.00 Mbps");
  assert.equal(formatTransferSpeed(Number.POSITIVE_INFINITY, "decimal", "MBps"), "0 B/s");
});

function catalogEntry(stableId, kind, overrides = {}) {
  return {
    stableId,
    archiveId: `archive-${stableId}`,
    kind,
    buildLabel: null,
    versionLabel: `label-${stableId}`,
    versionText: `version-${stableId}`,
    title: `title-${stableId}`,
    baseManifestId: null,
    ...overrides,
  };
}

test("filterEntries combines kind filtering with trimmed case-insensitive search", () => {
  const steam = catalogEntry("steam", "steamRelease", {
    buildLabel: "Orion Build",
    archiveId: "steam-archive-9001",
    baseManifestId: "manifest-orion-base",
    title: "Warframe Atlas",
  });
  const patch = catalogEntry("patch", "updatePatch", {
    versionLabel: "Update 42",
    versionText: "42.0.0",
    title: "Hotfix Aurora",
    archiveId: "patch-archive-7002",
  });
  const user = catalogEntry("user", "userInstallation", {
    title: "Community Gamma",
    buildLabel: "Gamma Legacy",
  });
  const entries = [steam, patch, user];
  const ids = (items) => items.map((entry) => entry.stableId);

  assert.deepEqual(ids(filterEntries(entries, "all", "")), ["steam", "patch", "user"]);
  assert.deepEqual(ids(filterEntries(entries, "all", "  ATLAS  ")), ["steam"]);
  assert.deepEqual(ids(filterEntries(entries, "all", "orion")), ["steam"]);
  assert.deepEqual(ids(filterEntries(entries, "updatePatch", "aurora")), ["patch"]);
  assert.deepEqual(ids(filterEntries(entries, "all", "gamma")), ["user"]);
  assert.deepEqual(ids(filterEntries(entries, "steamRelease", "42")), []);
  assert.deepEqual(ids(filterEntries(entries, "all", "archive-7002")), ["patch"]);
  assert.deepEqual(ids(filterEntries(entries, "all", "manifest-orion-base")), ["steam"]);
  assert.deepEqual(ids(filterEntries(entries, "all", "not present")), []);
});

test("normalizeError preserves structured errors and their optional evidence", () => {
  const portConflict = {
    http: { port: 80, state: "occupied" },
    https: { port: 443, state: "free" },
    suggested: { httpPort: 18080, httpsPort: 18443 },
    sessionActive: false,
  };
  assert.deepEqual(
    normalizeError({
      code: "server_port_in_use",
      message: "A server port is already in use.",
      detail: "bind failed",
      retryable: false,
      requiresElevation: true,
      portConflict,
    }),
    {
      code: "server_port_in_use",
      message: "A server port is already in use.",
      detail: "bind failed",
      retryable: false,
      requiresElevation: true,
      portConflict,
      missingPrerequisites: null,
    },
  );
  assert.deepEqual(normalizeError({ code: "download_paused", message: "Paused." }), {
    code: "download_paused",
    message: "Paused.",
    detail: null,
    retryable: true,
    requiresElevation: false,
    portConflict: null,
    missingPrerequisites: null,
  });
});

test("normalizeError turns malformed and unknown failures into readable errors", () => {
  assert.deepEqual(normalizeError({ code: 42, message: "Odd shape", detail: 7 }), {
    code: "unexpected_error",
    message: "Odd shape",
    detail: null,
    retryable: true,
    requiresElevation: false,
    portConflict: null,
    missingPrerequisites: null,
  });
  assert.deepEqual(normalizeError(new Error("transport closed")), {
    code: "unexpected_error",
    message: "OpenWF-Launcher could not complete that request.",
    detail: "transport closed",
    retryable: true,
    requiresElevation: false,
    portConflict: null,
    missingPrerequisites: null,
  });
  assert.equal(normalizeError("plain failure").detail, "plain failure");
});

test("normalizeError preserves structured missing Windows prerequisites", () => {
  const missingPrerequisites = [
    {
      id: "vc11_x64",
      name: "Visual C++ 2012 (x64)",
      missingDlls: ["msvcp110.dll", "msvcr110.dll"],
      neededBy: ["16.0.2"],
    },
  ];
  const normalized = normalizeError({
    code: "vc_redist_missing",
    message: "Install Visual C++ 2012 (x64).",
    retryable: true,
    missingPrerequisites,
  });
  assert.equal(normalized.code, "vc_redist_missing");
  assert.deepEqual(normalized.missingPrerequisites, missingPrerequisites);
});

const runtimeStatus = {
  installed: false,
  missing: [
    {
      id: "vc11_x64",
      name: "Visual C++ 2012 (x64)",
      missingDlls: ["msvcp110.dll", "msvcr110.dll"],
      neededBy: ["16.0.2"],
    },
    {
      id: "directx_jun2010",
      name: "DirectX End-User Runtime (June 2010)",
      missingDlls: ["xinput1_3.dll"],
      neededBy: ["16.0.2"],
    },
  ],
  builds: [
    {
      instanceId: "steam-16",
      version: "16.0.2",
      architecture: "x64",
      missingPrerequisiteIds: ["vc11_x64", "directx_jun2010"],
      missingDlls: ["msvcp110.dll", "msvcr110.dll", "xinput1_3.dll"],
    },
  ],
  scanWarnings: [],
};

test("runtime banner uses one clear action label for one or many missing packages", () => {
  assert.equal(
    prerequisiteInstallButtonLabel([
      {
        id: "vc14_x86",
        name: "Visual C++ 2015-2022 (x86)",
        missingDlls: ["msvcp140.dll"],
        neededBy: ["16.0.2"],
      },
    ]),
    "Install Visual C++ Runtime",
  );
  assert.equal(
    prerequisiteInstallButtonLabel([
      {
        id: "directx_jun2010",
        name: "DirectX End-User Runtime (June 2010)",
        missingDlls: ["xinput1_3.dll"],
        neededBy: ["16.0.2"],
      },
    ]),
    "Install required runtimes",
  );
  assert.equal(
    prerequisiteInstallButtonLabel(runtimeStatus.missing),
    "Install required runtimes",
  );
});

test("Play blocking and missing-package names follow the selected installed build", () => {
  assert.deepEqual(
    missingPrerequisiteIdsFor(runtimeStatus, "steam-16"),
    ["vc11_x64", "directx_jun2010"],
  );
  assert.deepEqual(missingPrerequisiteNamesFor(runtimeStatus, "steam-16"), [
    "Visual C++ 2012 (x64)",
    "DirectX End-User Runtime (June 2010)",
  ]);
  assert.deepEqual(missingPrerequisiteIdsFor(runtimeStatus, "newer-build"), []);
});

test("a missing base runtime still blocks a build missing from the scan list", () => {
  const baseMissing = {
    installed: false,
    missing: [
      {
        id: "vc14_x64",
        name: "Visual C++ 2015-2022 (x64)",
        missingDlls: ["vcruntime140.dll"],
        neededBy: ["OpenWF server"],
      },
    ],
    builds: [],
    scanWarnings: [],
  };
  assert.deepEqual(missingPrerequisiteIdsFor(baseMissing, "any-build"), ["vc14_x64"]);
  assert.deepEqual(missingPrerequisiteNamesFor(baseMissing, "any-build"), [
    "Visual C++ 2015-2022 (x64)",
  ]);
});

test("frontend error evidence redacts secrets and personal paths and respects byte caps", () => {
  const text = sanitizeFrontendErrorText(
    "Authorization: Bearer top-secret-token password=hunter2 player@example.com at C:\\Users\\andrew\\AppData\\boom.ts",
  );
  for (const secret of ["top-secret-token", "hunter2", "player@example.com", "andrew"]) {
    assert.ok(!text.includes(secret), `frontend error leaked ${secret}`);
  }
  assert.ok(text.includes("[REDACTED]"));
  assert.ok(text.includes("[REDACTED_EMAIL]"));
  assert.ok(text.includes("C:\\Users\\[user]\\AppData"));

  const report = sanitizeFrontendErrorReport({
    kind: "unhandledError",
    message: "m".repeat(2000),
    stack: `Error: boom\n${"s".repeat(5000)}`,
    source: "C:\\Users\\andrew\\app.ts",
    line: 42,
    column: 7,
  });
  assert.ok(new TextEncoder().encode(report.message).length <= 512);
  assert.ok(new TextEncoder().encode(report.stack ?? "").length <= 1100);
  assert.ok(report.stack?.endsWith("...[truncated]"));
  assert.ok(!report.source?.includes("andrew"));
  assert.equal(report.line, 42);
  assert.equal(report.column, 7);
});

test("frontend error rate limiter bounds event bursts and recovers after its window", () => {
  const limiter = new FrontendErrorRateLimiter(2, 1000);
  assert.equal(limiter.allow(0), true);
  assert.equal(limiter.allow(500), true);
  assert.equal(limiter.allow(600), false);
  assert.equal(limiter.allow(1000), true);
  assert.equal(limiter.allow(1001), false);
  assert.equal(limiter.allow(1501), true);
  assert.equal(limiter.allow(1502), false);
});
