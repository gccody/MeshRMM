# MeshRMM website

The website people use to manage a MeshRMM server: devices with their hardware, software, updates, terminals and files, the toolbox, jobs and automation policies, alerts, users,
roles, sign-in policy, settings, the audit log and their own account. It's a
Vite + React + React Router app. The build prerenders every page to HTML, and
the server (`meshrmm-server`) embeds the result and serves it from the same
origin as its API. Nothing runs on Node in production.

## How it fits together

- **Prerendered pages.** `npm run build` builds the browser bundle, then renders
  each page in `src/pages.ts` with `react-dom/server` into `dist/` (`/` is
  `index.html`, `/users` is `users/index.html`, and unknown paths get `404.html`).
  Nobody is signed in at build time, so workspace pages render their heading over
  a loading state, and the browser hydrates them and loads everything from `/v1`.
  Render nothing in the first pass that depends on the browser (the URL's hash,
  storage, the session) or hydration won't match.
- **Content-Security-Policy.** The server sends `default-src 'self'` without
  `'unsafe-inline'`, so pages can't use inline scripts, `<style>` elements or
  `style` attributes in their HTML. `tests/prerender.test.mjs` checks this.
- **Sessions.** Signing in sets an HttpOnly `__Host-meshrmm-session` cookie.
  Every request that changes something sends `X-MeshRMM-Request: 1` (see
  `lib/http.ts`), which the server requires along with its own `Origin`.
  `features/auth/session.tsx` holds who is signed in; a 401 locks the workspace,
  and other tabs hear about sign-in and sign-out through `localStorage`.
- **Permissions.** Pages and controls follow the account's permissions
  (`features/workspace/views.ts`, `features/toolbox/access.ts`); the server
  enforces them regardless.
- **Leaving a page.** A page whose work ends with it, such as uploads, a
  terminal or a remote session, calls `useLeaveWarning`
  (`lib/use-leave-warning.ts`), which asks first both when the tab closes and
  for links and the Back button within the site. The second needs React
  Router's data router, so `src/main.tsx` wraps the app's routes in one.
- **Live devices.** `/v1/events` is a WebSocket authenticated by the cookie. It
  sends a snapshot, then revision-numbered changes (`features/agents/inventory-stream.ts`).
  Revisions restart with the server, so the page compares them only within one
  socket: each new socket's first snapshot applies whatever its revision.
  A lost socket reconnects after a random wait between half and all of a step
  that doubles from 1 s to 30 s, so tabs that lost a restarted server together
  don't all ask for their snapshot at once; the step restarts only once a
  socket delivers its snapshot. A refused socket checks whether the user is
  still signed in at once, then at most about once a minute while the server
  stays unreachable; a socket closed for lost access (4001) always checks.
  A background tab's socket keeps receiving changes, so showing the tab or
  the network returning asks the server for nothing: it only reconnects at
  once when the socket is down, or replaces one that is live but has heard
  nothing for 30 s and may be dead.
- **The device store.** The devices, companies, tags and each online
  device's latest resource reading live outside React
  (`features/agents/device-store.ts`). A change moves only its device in the
  sorted list, and the store tells its subscribers at most once a frame (a
  few times a second in a background tab), however many changes arrive, so
  a fleet reconnecting at once costs one render. Components subscribe to
  what they show (`features/agents/use-devices.ts`): one device, one
  device's reading, the list, the counts, the companies or the tags. A
  device's row in the table, or its tile on the wall, redraws for its own
  device and reading only.
- **One bundle, two lazy chunks.** Every page hydrates from a single entry
  script (kept under 1,250 kB by `tests/prerender.test.mjs`). Only the
  [terminal](../docs/terminal.md)'s xterm.js is split out, loaded with
  `React.lazy` when a terminal opens (`features/terminal/terminal-view.tsx`),
  and the [remote tools](../docs/remote-tools.md)' panels, loaded when their
  page opens (`features/tools/tools-panels.tsx`).
  xterm adds `<style>` elements, which the Content-Security-Policy refuses,
  so while a terminal is open they become inert elements whose rules go into
  constructed stylesheets.
- **Large lists without inline styles.** The [file browser](../docs/files.md),
  the many-device picker and the Devices table and wall draw only the rows on
  screen (`lib/use-windowed-rows.ts`) and set the space of the rest through
  the DOM, which the Content-Security-Policy allows, rather than with `style`
  attributes. The table and the wall scroll with the page: each measures its
  rows, which are all one height, and pads itself for the rows not drawn. Pickers that choose one device search the fleet and list the
  first matches (`features/device-picker/`), so neither puts every device in
  the page. Its uploads hash files with
  an incremental SHA-256 (`lib/sha256.ts`), since `crypto.subtle` needs a
  file whole.

## Building on it

The website is made of a few registries and shared pieces, so a feature is
mostly entries in them and keeps the look of the rest.

- **Pages.** `features/workspace/views.ts` lists every workspace page: its
  path, title, the permissions that open it, and either its place in the
  sidebar (`NAV_SECTIONS`), the page it opens from (`parent`, whose sidebar
  entry it lights up and whose name heads its breadcrumb), or the pages it
  shares tabs with (`group`, like Alerts, Rules and Channels). `src/app.tsx`
  gives each its content and `features/workspace/nav-icons.ts` its icon; both
  are typed over every page, so TypeScript names any a new page is missing.
  `tests/workspace-views.test.mjs` checks every page can be reached.
- **The frame.** The shell draws the sidebar (sections fold away; it narrows
  to icons, or becomes a drawer on small screens), the top bar with the
  device search (Ctrl K or /), the connection state and the account menu,
  and each page's heading. A page puts its buttons beside its heading with
  `HeaderActions`, and its content below. A page of categories, like
  Settings or Authentication, is a `CategoryPage`
  (`features/workspace/category-tabs.tsx`): it lays the categories beside
  whatever panels it's given, however they're grouped in forms.
- **Styles in layers.** `src/styles/index.css` loads the design tokens (every
  color in a light and a dark shade, sizes, radii), then the base, the
  controls, the shared surfaces (panels, tables, menus, dialogs, badges,
  tags, tabs, empty states), the shared sections (detail lists, stat tiles,
  cards) and the shell. A feature keeps only its own rules, beside its
  components (`features/alerts/alerts.css`), imported by the component that
  uses them, and builds them from the tokens and the shared classes. A
  stylesheet imported by a lazy chunk arrives only with it, so the terminal
  and remote tools pages import theirs from the page itself, which every
  visit loads.
- **Themes and choices.** Light and dark follow the system unless the account
  menu picks one. That, the sidebar's state and the Devices page's view and
  columns are per-browser choices in `localStorage` (`lib/preferences.ts`,
  `lib/use-preference.ts`); the theme is applied before hydration in
  `src/main.tsx`.
- **The Devices page.** Its filters and sort live in the URL
  (`features/agents/device-filters.ts`). Its table's optional columns are a
  registry (`features/agents/device-columns.tsx`): users choose them, and
  those a window has no room for drop out, lowest priority first
  (`lib/columns.ts`); a new column is one entry. A device's actions, in its
  row, tile and page alike, come from `features/agents/device-actions.tsx`.
- **The device page.** Its tabs are a registry in
  `features/metrics/device-page.tsx`: a new tab is an entry and its content.
  The Overview, like a company's page, shows its sections as cards
  (`card-stack`, `card-grid`), so a feature that adds a section to a device
  or a company adds one component.
- **Menus.** `lib/use-popover.ts` opens a menu from its button, closes it on
  Escape or a click elsewhere, opens it upward when there's no room below,
  and pins it to the window when a panel or table around it would cut it
  off.
- **Small screens.** Below 860 px the sidebar is a drawer; below 720 px
  tables keep their headings and scroll sideways, and the device table keeps
  each device's name, state and actions.

## Local development

Requires Node.js 22.13 or newer.

Run a server in proxy mode, for example with this `server.toml`:

```toml
public_url = "https://localhost"
data_dir = "/tmp/meshrmm-dev"
tls.mode = "proxy"
turn.enabled = false
```

```bash
cargo run -p meshrmm-server -- -c server.toml   # prints the first-run setup link
cd dashboard
npm install
npm run dev                                      # http://localhost:5173
```

The dev server proxies `/v1`, `/downloads` and `/healthz` to the server
(`MESHRMM_SERVER`, default `http://127.0.0.1:8080`) and presents the server's
public origin (`MESHRMM_PUBLIC_URL`, default `https://localhost`) so its
same-origin checks pass. Open the setup link from the server's log with
`http://localhost:5173` in place of its origin. Chrome, Edge and Firefox treat
`localhost` as secure, so the `__Host-` cookie works over HTTP there; Safari
doesn't.

To try the embedded build instead, run `npm run build` and restart the server:
debug builds read `dist/` when they start, release builds embed it.

## Checks

```bash
npm run verify   # typecheck, lint, build, and the tests in tests/
```

The tests run on Node's test runner with type stripping, so modules they import
carry `.ts` extensions and avoid JSX.
