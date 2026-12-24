import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import App from "./App";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { reportFrontendError } from "./frontendErrors";
import "./styles.css";

window.addEventListener("error", (event) => {
  const error = event.error instanceof Error ? event.error : null;
  reportFrontendError({
    kind: "unhandledError",
    message: event.message || error?.message || "Unknown window error",
    stack: error?.stack ?? null,
    source: event.filename || null,
    line: event.lineno || null,
    column: event.colno || null,
  });
});

window.addEventListener("unhandledrejection", (event) => {
  const reason: unknown = event.reason;
  const error = reason instanceof Error ? reason : null;
  reportFrontendError({
    kind: "unhandledRejection",
    message:
      error?.message ??
      (typeof reason === "string" && reason.trim()
        ? reason
        : "Unhandled promise rejection"),
    stack: error?.stack ?? null,
    source: null,
    line: null,
    column: null,
  });
});

const root = document.getElementById("root");
if (!root) {
  throw new Error("The application root element is missing from index.html.");
}

createRoot(root).render(
  <StrictMode>
    <ErrorBoundary>
      <App />
    </ErrorBoundary>
  </StrictMode>,
);
