import React from "react";
import ReactDOM from "react-dom/client";
import { getCurrentWindow } from "@tauri-apps/api/window";
import App from "./App";

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
);

// The window starts hidden (tauri.conf.json) so launch never shows a blank
// frame; show it once the first render has painted.
requestAnimationFrame(() => requestAnimationFrame(() => getCurrentWindow().show().catch(() => {})));
