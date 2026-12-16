// The browser's identity in remote sessions: the certificate its DTLS
// presents, whose fingerprint the Agent checks against the ones it was told
// to refuse (docs/transport-security.md). It is kept in IndexedDB, like the
// native viewer's on disk, so that refusing it refuses this browser. A
// browser that can't keep one uses a new certificate for each connection.

const DATABASE = "meshrmm-remote";
const STORE = "identity";
const KEY = "certificate";
// A certificate this close to expiring is replaced.
const RENEW_BEFORE_MS = 7 * 24 * 60 * 60 * 1_000;
const LIFETIME_MS = 365 * 24 * 60 * 60 * 1_000;

function request<T>(open: () => IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    const pending = open();
    pending.onsuccess = () => resolve(pending.result);
    pending.onerror = () => reject(pending.error ?? new Error("IndexedDB failed"));
  });
}

function openDatabase(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const opening = indexedDB.open(DATABASE, 1);
    opening.onupgradeneeded = () => opening.result.createObjectStore(STORE);
    opening.onsuccess = () => resolve(opening.result);
    opening.onerror = () => reject(opening.error ?? new Error("IndexedDB failed"));
    opening.onblocked = () => reject(new Error("IndexedDB is blocked"));
  });
}

async function stored(database: IDBDatabase): Promise<RTCCertificate | null> {
  const value: unknown = await request(() => database.transaction(STORE).objectStore(STORE).get(KEY));
  return value instanceof RTCCertificate ? value : null;
}

async function store(database: IDBDatabase, certificate: RTCCertificate) {
  await request(() => database.transaction(STORE, "readwrite").objectStore(STORE).put(certificate, KEY));
}

// The certificate for this browser's sessions, or null to let the browser
// make one.
export async function viewerCertificate(): Promise<RTCCertificate | null> {
  const database = await openDatabase().catch(() => null);
  try {
    const kept = database ? await stored(database).catch(() => null) : null;
    if (kept && kept.expires - Date.now() > RENEW_BEFORE_MS) return kept;
    const keygen: EcKeyGenParams & { expires: number } = { name: "ECDSA", namedCurve: "P-256", expires: LIFETIME_MS };
    const certificate = await RTCPeerConnection.generateCertificate(keygen);
    // Without storage, a new certificate each time.
    if (database) await store(database, certificate).catch(() => undefined);
    return certificate;
  } catch {
    return null;
  } finally {
    database?.close();
  }
}
