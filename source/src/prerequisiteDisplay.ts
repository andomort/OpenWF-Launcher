import type {
  MissingPrerequisite,
  PrerequisiteId,
  WindowsPrerequisiteStatus,
} from "./api";

/** One primary action label for the amber Windows runtime banner. */
export function prerequisiteInstallButtonLabel(
  missing: ReadonlyArray<MissingPrerequisite>,
): string {
  const only = missing.length === 1 ? missing[0] : undefined;
  if (only?.id.startsWith("vc")) {
    return "Install Visual C++ Runtime";
  }
  return "Install required runtimes";
}

/**
 * Prerequisite IDs that block one installed build. The backend includes the
 * always-required base x64 runtime in every build's list.
 */
export function missingPrerequisiteIdsFor(
  status: WindowsPrerequisiteStatus,
  instanceId: string,
): PrerequisiteId[] {
  const build = status.builds.find((entry) => entry.instanceId === instanceId);
  if (build) return build.missingPrerequisiteIds;
  return status.missing.some((entry) => entry.id === "vc14_x64") ? ["vc14_x64"] : [];
}

/** Human-readable package names for a blocked build's Play-button tooltip. */
export function missingPrerequisiteNamesFor(
  status: WindowsPrerequisiteStatus,
  instanceId: string,
): string[] {
  const missingIds = new Set(missingPrerequisiteIdsFor(status, instanceId));
  return status.missing
    .filter((entry) => missingIds.has(entry.id))
    .map((entry) => entry.name);
}
