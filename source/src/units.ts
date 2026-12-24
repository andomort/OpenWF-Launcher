import type { SizeUnit, SpeedUnit } from "./api";

export interface DisplayUnits {
  sizeUnit: SizeUnit;
  speedUnit: SpeedUnit;
}

export const DEFAULT_DISPLAY_UNITS: DisplayUnits = {
  sizeUnit: "decimal",
  speedUnit: "MBps",
};

const DECIMAL_SIZE_UNITS = ["B", "KB", "MB", "GB", "TB"];
const BINARY_SIZE_UNITS = ["B", "KiB", "MiB", "GiB", "TiB"];
const DECIMAL_SPEED_UNITS = ["B/s", "KB/s", "MB/s", "GB/s"];
const BINARY_SPEED_UNITS = ["B/s", "KiB/s", "MiB/s", "GiB/s"];

function finiteNonNegative(value: number): number {
  return Number.isFinite(value) ? Math.max(0, value) : 0;
}

function formatScaled(
  input: number,
  units: string[],
  base: number,
  decimalsFor: (value: number, index: number) => number,
): string {
  let value = input;
  let index = 0;
  while (value >= base && index < units.length - 1) {
    value /= base;
    index += 1;
  }
  while (index < units.length - 1) {
    const decimals = decimalsFor(value, index);
    // A value such as 999.999 KB displays as 1000.0 KB unless the rounded
    // result, rather than the raw value, is checked against the next unit.
    if (Number(value.toFixed(decimals)) < base) break;
    value /= base;
    index += 1;
  }
  const decimals = decimalsFor(value, index);
  return `${value.toFixed(decimals)} ${units[index]}`;
}

function byteSizeDecimals(value: number, index: number): number {
  if (index === 0) return 0;
  return value >= 100 ? 1 : 2;
}

function transferRateDecimals(value: number, index: number): number {
  if (index === 0) return 0;
  return value >= 100 ? 0 : value >= 10 ? 1 : 2;
}

/** Format byte quantities with one shared decimal or binary unit scale. */
export function formatByteSize(bytes: number, sizeUnit: SizeUnit): string {
  const base = sizeUnit === "binary" ? 1024 : 1000;
  const units = sizeUnit === "binary" ? BINARY_SIZE_UNITS : DECIMAL_SIZE_UNITS;
  return formatScaled(finiteNonNegative(bytes), units, base, byteSizeDecimals);
}

/**
 * Format a transfer rate. Megabit output is always decimal bits; MB/s output
 * follows the chosen size convention, so binary sizes pair with MiB/s.
 */
export function formatTransferSpeed(
  bytesPerSecond: number,
  sizeUnit: SizeUnit,
  speedUnit: SpeedUnit,
): string {
  const rate = finiteNonNegative(bytesPerSecond);
  if (speedUnit === "Mbps") {
    const megabits = (rate * 8) / 1_000_000;
    const decimals = megabits >= 100 ? 0 : megabits >= 10 ? 1 : 2;
    return `${megabits.toFixed(decimals)} Mbps`;
  }
  const base = sizeUnit === "binary" ? 1024 : 1000;
  const units = sizeUnit === "binary" ? BINARY_SPEED_UNITS : DECIMAL_SPEED_UNITS;
  return formatScaled(rate, units, base, transferRateDecimals);
}

/** Compact duration for an ETA already rounded up to whole seconds. */
export function formatEta(seconds: number): string {
  const total = Math.max(0, Math.floor(finiteNonNegative(seconds)));
  if (total === 0) return "<1 sec";
  if (total < 60) return `${total} sec`;
  const minutes = Math.floor(total / 60);
  const remainingSeconds = total % 60;
  if (total < 3600) {
    return remainingSeconds === 0 ? `${minutes} min` : `${minutes} min ${remainingSeconds} sec`;
  }
  const hours = Math.floor(total / 3600);
  const remainingMinutes = Math.floor((total % 3600) / 60);
  if (total < 86400) {
    return remainingMinutes === 0 ? `${hours} hr` : `${hours} hr ${remainingMinutes} min`;
  }
  const days = Math.floor(total / 86400);
  const remainingHours = Math.floor((total % 86400) / 3600);
  const dayLabel = `${days} ${days === 1 ? "day" : "days"}`;
  return remainingHours === 0 ? dayLabel : `${dayLabel} ${remainingHours} hr`;
}
