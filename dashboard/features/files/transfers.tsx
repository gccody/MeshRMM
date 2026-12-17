import { ArrowDownToLine, ArrowUpFromLine, CircleAlert, CircleCheck, Copy, LoaderCircle, Pause, RotateCw, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import type { AuthorizedFetch } from "../../lib/http";
import { sha256OfBlob } from "../../lib/sha256";
import type { DevicePlatform } from "../agents/types";
import { formatBytes } from "../metrics/model";
import { cancelUpload, createFolder, createUpload, downloadProgress, finishUpload, sendUpload, startBrowserDownload, uploadStatus } from "./files-api";
import { type DownloadView, type FileAccount, joinRelative, percent, rate } from "./model";
import type { Picked } from "./picked";
import { type UploadItem, Uploader, makeEmptyFolders } from "./uploads";

export type { UploadItem, UploadState } from "./uploads";

// Uploads that run at once; the server allows a user six transfers.
const CONCURRENT_UPLOADS = 3;
// Files up to this size are hashed by the browser's own crypto in one go.
const NATIVE_HASH_BYTES = 64 * 1024 * 1024;
// A download the browser hasn't asked for in this long didn't start.
const DOWNLOAD_START_MS = 60_000;

export type DownloadItem = {
  kind: "download";
  key: number;
  id: string;
  name: string;
  archive: boolean;
  size: number;
  files: number;
  state: "starting" | "sending" | "done" | "failed";
  bytes: number;
  offset: number;
  startedAt: number;
  sha256?: string;
  error?: string;
};

export type TransferItem = UploadItem | DownloadItem;

type Options = {
  authorizedFetch: AuthorizedFetch;
  deviceId: string;
  platform: DevicePlatform;
  connected: boolean;
  // A folder changed: an upload landed in it.
  onLanded: (folder: string) => void;
};

const hashOf = async (file: File, onProgress: (bytes: number) => void, signal: AbortSignal) => {
  if (file.size > NATIVE_HASH_BYTES) return sha256OfBlob(file, onProgress, signal);
  const digest = await crypto.subtle.digest("SHA-256", await file.arrayBuffer());
  onProgress(file.size);
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join("");
};

// The queue of uploads and the downloads started from the page, and what
// each is doing.
export function useTransfers({ authorizedFetch, deviceId, platform, connected, onLanded }: Options) {
  const [items, setItems] = useState<TransferItem[]>([]);
  const nextKey = useRef(1);
  const latest = useRef({ authorizedFetch, deviceId, onLanded, connected, items });
  useEffect(() => {
    latest.current = { authorizedFetch, deviceId, onLanded, connected, items };
  });

  const update = useCallback((key: number, change: Partial<UploadItem> | Partial<DownloadItem>) => {
    setItems((current) => current.map((item) => (item.key === key ? ({ ...item, ...change } as TransferItem) : item)));
  }, []);

  // What runs the uploads, made the first time an effect or a click needs
  // it; it reads the page's latest props as it goes.
  const uploaderRef = useRef<Uploader | null>(null);
  const uploader = useCallback(() => {
    uploaderRef.current ??= new Uploader({
      api: () => {
        const { authorizedFetch: fetch, deviceId: device } = latest.current;
        return {
          create: (item) => createUpload(fetch, device, item.account, item.path, item.size, item.overwrite),
          status: (id) => uploadStatus(fetch, id),
          send: sendUpload,
          finish: (id, sha256, overwrite) => finishUpload(fetch, id, sha256, overwrite),
          cancel: (id) => cancelUpload(fetch, id),
        };
      },
      hash: hashOf,
      update,
      connected: () => latest.current.connected,
      landed: (folder) => latest.current.onLanded(folder),
    });
    return uploaderRef.current;
  }, [update]);

  // Starts queued uploads while there's room.
  useEffect(() => {
    const active = items.filter((item) => item.kind === "upload" && ["uploading", "verifying", "finishing"].includes(item.state)).length;
    const room = CONCURRENT_UPLOADS - active;
    if (room <= 0 || !connected) return;
    const uploads = uploader();
    const next = items
      .filter((item): item is UploadItem => item.kind === "upload" && item.state === "queued" && !uploads.running(item.key))
      .slice(0, room);
    for (const item of next) void uploads.run(item);
  }, [items, connected, uploader]);

  // A device back online picks up where its uploads left off.
  const [wasConnected, setWasConnected] = useState(connected);
  if (connected !== wasConnected) {
    setWasConnected(connected);
    if (connected) {
      setItems((current) =>
        current.map((item) => (item.kind === "upload" && item.state === "paused" ? { ...item, state: "queued", error: undefined } : item)),
      );
    }
  }

  // Downloads' progress, which the server follows as it relays them.
  const watching = items.some((item) => item.kind === "download" && (item.state === "starting" || item.state === "sending"));
  useEffect(() => {
    if (!watching) return;
    const timer = window.setInterval(() => {
      for (const item of latest.current.items) {
        if (item.kind !== "download" || (item.state !== "starting" && item.state !== "sending")) continue;
        downloadProgress(latest.current.authorizedFetch, item.id).then(
          ({ progress }) => {
            const state = progress.state === "ready"
              ? Date.now() - item.startedAt > DOWNLOAD_START_MS ? "failed" : "starting"
              : progress.state;
            update(item.key, {
              state,
              bytes: progress.bytes,
              offset: progress.offset,
              sha256: progress.sha256,
              error: state === "failed" ? progress.error ?? "The browser didn’t start the download; it may have blocked it." : undefined,
            });
          },
          () => {},
        );
      }
    }, 1000);
    return () => window.clearInterval(timer);
  }, [watching, update]);

  // Queues what was picked to go into `folder`, after making its empty
  // folders. Returns why any of those couldn't be made.
  const enqueue = useCallback(async (picked: Picked, folder: string, account: FileAccount) => {
    const fetch = latest.current.authorizedFetch;
    const problems = await makeEmptyFolders(picked, (relative) =>
      createFolder(fetch, deviceId, account, joinRelative(platform, folder, relative), true),
    );
    const uploads = uploader();
    const added: UploadItem[] = picked.files.map(({ file, relative }) => {
      const key = nextKey.current++;
      uploads.add(key, file);
      const path = joinRelative(platform, folder, relative);
      const parts = relative.split("/");
      return {
        kind: "upload",
        key,
        name: parts.at(-1) ?? file.name,
        path,
        folder: parts.length > 1 ? joinRelative(platform, folder, parts.slice(0, -1).join("/")) : folder,
        size: file.size,
        account,
        overwrite: false,
        state: "queued",
        sent: 0,
        hashed: 0,
        startedAt: Date.now(),
      };
    });
    setItems((current) => [...current, ...added]);
    if (picked.folders.length && !added.length) latest.current.onLanded(folder);
    return problems;
  }, [deviceId, platform, uploader]);

  const addDownload = useCallback((view: DownloadView) => {
    const key = nextKey.current++;
    setItems((current) => [
      ...current,
      {
        kind: "download",
        key,
        id: view.id,
        name: view.kind === "archive" ? `${view.name}.zip` : view.name,
        archive: view.kind === "archive",
        size: view.size,
        files: view.files,
        state: "starting",
        bytes: 0,
        offset: 0,
        startedAt: Date.now(),
      },
    ]);
    startBrowserDownload(view.url);
  }, []);

  const cancel = useCallback((key: number) => uploader().cancel(key), [uploader]);
  const resume = useCallback((key: number) => uploader().resume(key), [uploader]);
  const replace = useCallback((key: number) => uploader().replace(key), [uploader]);

  const clearFinished = useCallback(() => {
    setItems((current) =>
      current.filter((item) =>
        item.kind === "upload"
          ? !["done", "cancelled", "failed"].includes(item.state)
          : item.state === "starting" || item.state === "sending",
      ),
    );
  }, []);

  // Leaving the page stops uploads, so the browser asks first.
  const busy = items.some((item) => item.kind === "upload" && ["queued", "waiting", "uploading", "verifying", "finishing"].includes(item.state));
  useEffect(() => {
    if (!busy) return;
    const warn = (event: BeforeUnloadEvent) => event.preventDefault();
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  }, [busy]);

  return { items, enqueue, addDownload, cancel, resume, replace, skip: cancel, clearFinished };
}

export type Transfers = ReturnType<typeof useTransfers>;

function uploadStatusText(item: UploadItem, now: number, connected: boolean) {
  switch (item.state) {
    case "queued":
      return connected ? "Waiting" : "Waiting for the device to come back online";
    case "waiting":
      return "Waiting for other transfers to finish";
    case "uploading": {
      const speed = rate(item.sent, item.startedAt, now);
      return `Uploading ${percent(item.sent, item.size).toFixed(0)}%${speed ? ` · ${formatBytes(speed)}/s` : ""}`;
    }
    case "verifying":
      return `Checking ${percent(item.hashed, item.size).toFixed(0)}%`;
    case "finishing":
      return "Checking on the device";
    case "done":
      return "Uploaded and checked";
    case "conflict":
      return "A file with this name is there already";
    case "paused":
      return item.error ?? "Paused";
    case "cancelled":
      return "Cancelled";
    case "failed":
      return item.error ?? "Failed";
  }
}

function downloadStatusText(item: DownloadItem, now: number) {
  switch (item.state) {
    case "starting":
      return "Starting in your browser";
    case "sending": {
      const speed = rate(item.bytes, item.startedAt, now);
      const total = item.archive ? `${formatBytes(item.bytes)} sent` : `${percent(item.offset + item.bytes, item.size).toFixed(0)}%`;
      return `Downloading ${total}${speed ? ` · ${formatBytes(speed)}/s` : ""}`;
    }
    case "done":
      return item.offset > 0 ? "Resumed and finished" : "Downloaded and checked";
    case "failed":
      return item.error ?? "Failed";
  }
}

// The list of transfers under the folder.
export function TransfersPanel({ transfers, platformLabel, connected }: { transfers: Transfers; platformLabel: string; connected: boolean }) {
  const { items, cancel, resume, replace, skip, clearFinished } = transfers;
  const [now, setNow] = useState(() => Date.now());
  const [copied, setCopied] = useState<number | null>(null);
  const moving = items.some((item) => item.state === "uploading" || item.state === "sending");
  useEffect(() => {
    if (!moving) return;
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [moving]);
  if (!items.length) return null;
  const active = items.filter((item) => ["queued", "waiting", "uploading", "verifying", "finishing", "starting", "sending"].includes(item.state)).length;
  const finished = items.length - active - items.filter((item) => item.state === "paused" || item.state === "conflict").length;
  const copy = (item: TransferItem) => {
    if (!item.sha256) return;
    void navigator.clipboard?.writeText(item.sha256).then(() => setCopied(item.key), () => {});
  };

  return (
    <section className="file-transfers" aria-labelledby="file-transfers-title">
      <header>
        <h2 id="file-transfers-title">Transfers</h2>
        <span role="status">{active ? `${active} in progress` : "All done"}</span>
        {finished > 0 && <button type="button" className="link-button" onClick={clearFinished}>Clear finished</button>}
      </header>
      <ul>
        {items.map((item) => {
          const upload = item.kind === "upload";
          const bytes = upload ? item.sent : item.offset + item.bytes;
          const progress = upload
            ? item.state === "verifying" ? percent(item.hashed, item.size) : item.state === "finishing" ? null : percent(item.sent, item.size)
            : item.archive ? null : percent(bytes, item.size);
          const working = ["uploading", "verifying", "finishing", "sending", "starting"].includes(item.state);
          const status = upload ? uploadStatusText(item, now, connected) : downloadStatusText(item, now);
          const failed = item.state === "failed";
          const done = item.state === "done";
          return (
            <li key={item.key} className={`file-transfer ${item.state}`}>
              <span className="file-transfer-icon" aria-hidden="true">
                {done ? <CircleCheck size={16} /> : failed ? <CircleAlert size={16} /> : item.state === "paused" ? <Pause size={16} /> : upload ? <ArrowUpFromLine size={16} /> : <ArrowDownToLine size={16} />}
              </span>
              <div className="file-transfer-body">
                <p>
                  <strong title={upload ? item.path : item.name}>{item.name}</strong>
                  <small>{upload ? `to ${platformLabel}` : `from ${platformLabel}`} · {formatBytes(item.size)}{!upload && item.archive ? ` in ${item.files} files` : ""}</small>
                </p>
                {(working || item.state === "queued" || item.state === "waiting") && (
                  progress === null
                    ? <progress aria-label={`${item.name}: ${status}`} />
                    : <progress aria-label={`${item.name}: ${status}`} max={100} value={progress} />
                )}
                <p className="file-transfer-status">
                  {working && <LoaderCircle size={13} className="spin" aria-hidden="true" />}
                  <span>{status}</span>
                  {item.sha256 && (
                    <button type="button" className="file-digest-button" onClick={() => copy(item)} title="Copy the SHA-256">
                      SHA-256 <code>{item.sha256.slice(0, 16)}…</code><Copy size={12} aria-hidden="true" />
                      {copied === item.key && <span className="sr-only"> copied</span>}
                    </button>
                  )}
                </p>
              </div>
              <span className="file-transfer-actions">
                {upload && item.state === "conflict" && <>
                  <button type="button" className="secondary-button" onClick={() => replace(item.key)}>Replace</button>
                  <button type="button" className="secondary-button" onClick={() => skip(item.key)}>Skip</button>
                </>}
                {upload && (item.state === "paused" || item.state === "failed") && (
                  <button type="button" className="secondary-button" onClick={() => resume(item.key)}><RotateCw size={14} aria-hidden="true" />{item.state === "paused" ? "Resume" : "Retry"}</button>
                )}
                {upload && ["queued", "waiting", "uploading", "verifying", "paused"].includes(item.state) && (
                  <button type="button" className="icon-button ghost" onClick={() => cancel(item.key)} aria-label={`Cancel uploading ${item.name}`} title="Cancel"><X size={15} /></button>
                )}
              </span>
            </li>
          );
        })}
      </ul>
    </section>
  );
}
