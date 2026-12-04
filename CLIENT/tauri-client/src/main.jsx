import React from "react";
import ReactDOM from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import App from "./App";
import { I18nProvider } from "./i18n";

// A crash in render or in an effect unmounts the whole tree, which in a release
// build looks like an empty dark window with no console to ask. Mirror every
// uncaught error into the same diagnostics log the Rust side writes, so the next
// blank window can be explained instead of guessed at.
function reportFrontendError(kind, detail) {
  const message = `frontend-${kind}: ${detail}`;
  console.error(message);
  try {
    invoke("write_diagnostic_log", { message }).catch(() => {});
  } catch {
    // The IPC bridge is not up yet; the console copy is all we can do.
  }
}

window.addEventListener(
  "error",
  (event) => {
    const target = event.target;
    // Resource failures (a script or stylesheet that 404s) do not bubble, so
    // this listener runs in the capture phase and has to tell them apart.
    if (target && target !== window && (target.src || target.href)) {
      reportFrontendError("resource", `${target.tagName} ${target.src || target.href}`);
      return;
    }
    const where = `${String(event.filename || "").split("/").pop()}:${event.lineno}:${event.colno}`;
    reportFrontendError("error", `${event.message} @${where}`);
  },
  true,
);

window.addEventListener("unhandledrejection", (event) => {
  const reason = event.reason;
  reportFrontendError(
    "rejection",
    (reason && (reason.stack || reason.message)) || String(reason),
  );
});

ReactDOM.createRoot(document.getElementById("root")).render(
  // <React.StrictMode>
  <I18nProvider>
    <App />
  </I18nProvider>,
  // </React.StrictMode>,
);
