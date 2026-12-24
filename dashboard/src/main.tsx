import "@fontsource-variable/instrument-sans/standard.css";
import "./styles/index.css";
import { StrictMode } from "react";
import { hydrateRoot } from "react-dom/client";
import { createBrowserRouter } from "react-router";
import { RouterProvider } from "react-router/dom";
import { sweepStages } from "../features/remote/staging";
import { applyTheme, parseTheme, readPreference } from "../lib/preferences";
import { App } from "./app";

// The theme the user chose, before the first paint; the system's otherwise.
applyTheme(parseTheme(readPreference("theme")));

// What an earlier page received and was closed before removing.
void sweepStages();

// The app has its own routes. This router is around them because only one of
// its kind lets a page ask before it is left.
const router = createBrowserRouter([{ path: "*", element: <App /> }]);

// Every page is prerendered, so the browser hydrates rather than renders.
hydrateRoot(
  document.getElementById("root") as HTMLElement,
  <StrictMode>
    <RouterProvider router={router} />
  </StrictMode>,
);
