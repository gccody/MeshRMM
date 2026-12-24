type Place = { pathname: string; search: string };

// Whether going from `from` to `to` leaves a device's page: for another page
// or another device. A change of folder or tab in the address stays on it.
export function leavesDevicePage(from: Place, to: Place) {
  return from.pathname !== to.pathname || new URLSearchParams(from.search).get("id") !== new URLSearchParams(to.search).get("id");
}
