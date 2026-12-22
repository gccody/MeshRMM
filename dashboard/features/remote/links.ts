// What the rest of the website needs of the browser viewer without loading
// it: its page's address, and whether this browser can be a viewer.

// `helpRequestId` is the claimed help request the session answers.
export const remotePagePath = (deviceId: string, background = false, helpRequestId?: string) =>
  `/remote?id=${encodeURIComponent(deviceId)}${background ? "&mode=background" : ""}${helpRequestId ? `&request=${encodeURIComponent(helpRequestId)}` : ""}`;

// The page for the computer of a Quick Support session.
export const supportRemotePath = (supportId: string) => `/support-remote?id=${encodeURIComponent(supportId)}`;

// Why this browser can't be a viewer, or null when it can.
export function unsupportedReason(environment: { RTCPeerConnection?: unknown; VideoDecoder?: unknown; isSecureContext?: boolean }): string | null {
  if (environment.isSecureContext === false) return "The browser viewer needs the website over HTTPS.";
  if (!environment.RTCPeerConnection) return "This browser has no WebRTC, which the browser viewer needs.";
  if (!environment.VideoDecoder) return "This browser can’t decode video for the browser viewer. Use a current Chrome, Edge, Firefox or Safari, or the MeshRMM Remote app.";
  return null;
}
