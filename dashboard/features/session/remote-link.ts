import { Sha256 } from "../../lib/sha256.ts";

// Both viewers store display choices locally. This opaque key keeps them
// separate without putting a technician's identity in the link or the
// names of previously viewed computers in a settings file. It grants no
// access. One-off support and background sessions use no saved choice.
export function videoPreferenceKey(origin: string, userId: string, target: { id: string; support?: boolean }, background: boolean): string | null {
  if (target.support || background) return null;
  const hash = new Sha256();
  hash.update(new TextEncoder().encode(JSON.stringify([origin, userId, target.id])));
  return hash.hex();
}

// The single-use handoff authorizes the session. The device ID lets a
// running viewer for the device end its previous session first.
export function remoteViewerLink(handoffToken: string, apiUrl: string, deviceId: string, videoKey: string | null = null): string {
  const query = new URLSearchParams({ handoff: handoffToken, server: apiUrl, device: deviceId });
  if (videoKey) query.set("video", videoKey);
  return `meshrmm://connect?${query.toString()}`;
}
