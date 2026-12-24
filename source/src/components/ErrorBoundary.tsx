import { Component, type ErrorInfo, type ReactNode } from "react";

import { reportFrontendError } from "../frontendErrors";
import { BrandMark } from "./BrandMark";

interface ErrorBoundaryProps {
  children: ReactNode;
}

interface ErrorBoundaryState {
  error: Error | null;
  componentStack: string;
  copyNotice: string;
}

function normalizeCaughtError(value: unknown): Error {
  if (value instanceof Error) return value;
  return new Error(
    typeof value === "string" && value.trim()
      ? value
      : "The interface encountered an unknown error.",
  );
}

async function copyText(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Fall back to a temporary selection when WebView clipboard access is denied.
  }
  const area = document.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.style.position = "fixed";
  area.style.opacity = "0";
  document.body.appendChild(area);
  area.select();
  try {
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    document.body.removeChild(area);
  }
}

/**
 * Last-resort recovery card for render/lifecycle errors. The error is reported
 * once as structured evidence, while the user still gets reload and copy actions.
 */
export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  state: ErrorBoundaryState = {
    error: null,
    componentStack: "",
    copyNotice: "",
  };

  static getDerivedStateFromError(error: unknown): ErrorBoundaryState {
    return {
      error: normalizeCaughtError(error),
      componentStack: "",
      copyNotice: "",
    };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    const componentStack = info.componentStack ?? "";
    this.setState({ componentStack });
    const stack = [
      error.stack ?? `${error.name}: ${error.message}`,
      componentStack ? `Component stack:\n${componentStack}` : "",
    ]
      .filter(Boolean)
      .join("\n");
    reportFrontendError({
      kind: "reactErrorBoundary",
      message: error.message || error.name,
      stack,
      source: null,
      line: null,
      column: null,
    });
  }

  private errorDetails(): string {
    const error = this.state.error;
    if (!error) return "";
    return [
      "OpenWF-Launcher interface error",
      `Name: ${error.name}`,
      `Message: ${error.message}`,
      error.stack ? `Stack:\n${error.stack}` : "",
      this.state.componentStack
        ? `Component stack:\n${this.state.componentStack}`
        : "",
    ]
      .filter(Boolean)
      .join("\n\n");
  }

  private async copyDetails() {
    const copied = await copyText(this.errorDetails());
    this.setState({
      copyNotice: copied
        ? "Copied error details."
        : "Clipboard access is unavailable. Select the details below to copy.",
    });
  }

  render() {
    const error = this.state.error;
    if (!error) return this.props.children;
    const details = this.errorDetails();
    return (
      <div className="center-screen crash-screen" role="alert">
        <div className="setup-card crash-card">
          <BrandMark />
          <span className="crash-eyebrow">OpenWF Launcher</span>
          <h1>Something went wrong in the interface</h1>
          <p className="crash-message">{error.message || error.name}</p>
          <p className="crash-guidance">
            Reload the UI to try again. If this keeps happening, copy the error details and
            include them with a support report.
          </p>
          <div className="crash-actions">
            <button
              type="button"
              className="button primary"
              onClick={() => window.location.reload()}
            >
              Reload UI
            </button>
            <button
              type="button"
              className="button secondary"
              onClick={() => void this.copyDetails()}
            >
              Copy error details
            </button>
          </div>
          <span className="crash-copy-status" role="status" aria-live="polite">
            {this.state.copyNotice}
          </span>
          <details className="crash-details-block">
            <summary>Technical details</summary>
            <pre className="crash-details">{details}</pre>
          </details>
        </div>
      </div>
    );
  }
}
