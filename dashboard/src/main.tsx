import "@fontsource-variable/instrument-sans/standard.css";
import "./styles/index.css";
import { StrictMode } from "react";
import { hydrateRoot } from "react-dom/client";
import { BrowserRouter } from "react-router";
import { applyTheme, parseTheme, readPreference } from "../lib/preferences";
import { App } from "./app";

// The theme the user chose, before the first paint; the system's otherwise.
applyTheme(parseTheme(readPreference("theme")));

// Every page is prerendered, so the browser hydrates rather than renders.
hydrateRoot(
  document.getElementById("root") as HTMLElement,
  <StrictMode>
    <BrowserRouter>
      <App />
    </BrowserRouter>
  </StrictMode>,
);
