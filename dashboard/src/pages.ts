// Every page the server serves, with the title its prerendered HTML carries
// before the browser knows the server's name. The build writes each to
// `<path>/index.html` (the root to `index.html`), and an unknown path gets
// `404.html`. The workspace's pages come from its registry.
import { VIEWS, VIEW_LIST } from "../features/workspace/views.ts";

export const PUBLIC_PAGES: readonly { path: string; title: string }[] = [
  { path: "/login", title: "Sign in" },
  { path: "/setup", title: "First-run setup" },
  { path: "/invite", title: "Accept invitation" },
  { path: "/reset", title: "Reset password" },
  { path: "/support", title: "Get help" },
];

export const PAGES: readonly { path: string; title: string }[] = [
  ...VIEW_LIST.map((view) => ({ path: VIEWS[view].path, title: VIEWS[view].title })),
  ...PUBLIC_PAGES,
];

export const NOT_FOUND_TITLE = "Page not found";

// A path no page has, rendered as 404.html.
export const NOT_FOUND_PATH = "/404";
