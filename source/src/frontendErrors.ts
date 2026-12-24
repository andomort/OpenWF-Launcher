import { logFrontendError, type FrontendErrorReport } from "./api.ts";

const ENCODER = new TextEncoder();
const FRONTEND_RATE_LIMIT = 12;
const FRONTEND_RATE_WINDOW_MS = 10_000;

/** Fit text to a UTF-8 byte budget without splitting a surrogate pair. */
export function truncateUtf8(text: string, maxBytes: number): string {
  const limit = Math.max(0, Math.floor(maxBytes));
  if (ENCODER.encode(text).length <= limit) return text;
  const suffix = "...[truncated]";
  if (limit <= suffix.length) return suffix.slice(0, limit);
  const budget = limit - suffix.length;
  let used = 0;
  let output = "";
  for (const character of text) {
    const size = ENCODER.encode(character).length;
    if (used + size > budget) break;
    output += character;
    used += size;
  }
  return `${output}${suffix}`;
}

/** Remove common personal/credential values and cap the remaining diagnostic text. */
export function sanitizeFrontendErrorText(value: unknown, maxBytes = 2048): string {
  let text = typeof value === "string" ? value : value == null ? "" : String(value);
  text = text
    .replace(/\r\n?/g, "\n")
    .replace(/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/g, " ")
    .replace(/\bBearer\s+[A-Za-z0-9._~+/=-]+/gi, "Bearer [REDACTED]")
    .replace(
      /\b(password|passwd|secret|token|api[_-]?key|apikey|authorization|cookie|autologin_(?:password|email)|email)\b(\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,;]+)/gi,
      (_match, key: string, separator: string) => `${key}${separator}[REDACTED]`,
    )
    .replace(/\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}\b/gi, "[REDACTED_EMAIL]")
    .replace(/([A-Za-z]:\\Users\\)[^\\\s]+/gi, "$1[user]");
  return truncateUtf8(text, maxBytes);
}

export function sanitizeFrontendErrorReport(input: FrontendErrorReport): FrontendErrorReport {
  const kind = sanitizeFrontendErrorText(input.kind, 48).replace(/\s+/g, " ").trim() || "error";
  const message =
    sanitizeFrontendErrorText(input.message, 512).trim() || "Unknown frontend error";
  const stack = input.stack
    ? sanitizeFrontendErrorText(input.stack, 1100).trim() || null
    : null;
  const source = input.source
    ? sanitizeFrontendErrorText(input.source, 160).trim() || null
    : null;
  const line =
    typeof input.line === "number" && Number.isSafeInteger(input.line) && input.line > 0
      ? input.line
      : null;
  const column =
    typeof input.column === "number" && Number.isSafeInteger(input.column) && input.column > 0
      ? input.column
      : null;
  return { kind, message, stack, source, line, column };
}

export class FrontendErrorRateLimiter {
  private readonly timestamps: number[] = [];
  private readonly limit: number;
  private readonly windowMs: number;

  constructor(limit = FRONTEND_RATE_LIMIT, windowMs = FRONTEND_RATE_WINDOW_MS) {
    this.limit = limit;
    this.windowMs = windowMs;
  }

  allow(now = Date.now()): boolean {
    while (
      this.timestamps.length > 0 &&
      now - (this.timestamps[0] ?? 0) >= this.windowMs
    ) {
      this.timestamps.shift();
    }
    if (this.timestamps.length >= this.limit) return false;
    this.timestamps.push(now);
    return true;
  }
}

const defaultRateLimiter = new FrontendErrorRateLimiter();

/**
 * Best-effort evidence reporting. Recovery UI must keep working when invoke
 * is unavailable, the command fails, or an error flood is rate-limited.
 */
export function reportFrontendError(
  input: FrontendErrorReport,
  rateLimiter = defaultRateLimiter,
  now = Date.now(),
): boolean {
  const report = sanitizeFrontendErrorReport(input);
  if (!rateLimiter.allow(now)) return false;
  try {
    void logFrontendError(report).catch(() => undefined);
    return true;
  } catch {
    return false;
  }
}
