import assert from "node:assert/strict";
import test from "node:test";
import {
  NEW_OUTPUT, addressChanges, addressDraft, addressProblem, auditOutputs, backupsChanges, backupsDraft, backupsProblem, changedOnly, defaultMegabytes, defaultText,
  isLastingOrigin, isWorking, limitsChanges, limitsDraft, macosChanges, macosDraft, macosProblem, normalizeAddress, outputChanges, outputProblem, parseList, relayChanges, relayDraft,
  windowsChanges, windowsDraft, windowsProblem,
} from "../features/server/model.ts";

const UPLOADED = { uploaded: true };

const page = (settings = {}, { locked = {}, connection = {} } = {}) => ({
  revision: "1",
  settings,
  locked,
  defaults: { "turn.enabled": true, "turn.listen": "0.0.0.0:3478", "turn.relay_port_min": 49160, "remote.idle_timeout_seconds": 300, "toolbox.max_file_bytes": 100 * 1024 * 1024 },
  status: { connection: { host: "rmm.example.com", tls: true, proxy: null, ...connection } },
});

test("a new server's address form starts with what the visit suggests", () => {
  const direct = addressDraft(page(), "https://rmm.example.com");
  assert.equal(direct.publicUrl, "https://rmm.example.com");
  assert.equal(direct.mode, "acme");
  assert.deepEqual(changedOnly(addressChanges(direct), page()), { public_url: "https://rmm.example.com", tls: { mode: "acme" } });

  const proxied = addressDraft(page({}, { connection: { tls: false, proxy: "172.17.0.0/16" } }), "https://rmm.example.com");
  assert.equal(proxied.mode, "proxy");
  assert.deepEqual(parseList(proxied.proxies), ["127.0.0.1/32", "::1/128", "172.17.0.0/16"]);

  // An IP address isn't one to keep.
  assert.equal(addressDraft(page(), "https://192.0.2.7:8443").publicUrl, "");
});

test("only a name can be a lasting address", () => {
  for (const origin of ["https://rmm.example.com", "https://rmm.example.com:8443"]) assert.equal(isLastingOrigin(origin), true, origin);
  for (const origin of ["http://rmm.example.com", "https://192.0.2.7", "https://[::1]", "https://localhost", "nonsense"]) assert.equal(isLastingOrigin(origin), false, origin);
});

test("a server that has an address keeps its own certificate unless told otherwise", () => {
  const saved = page({ public_url: "https://rmm.example.com/" });
  const draft = addressDraft(saved, "https://192.0.2.7");
  assert.equal(draft.publicUrl, "https://rmm.example.com");
  assert.equal(draft.mode, "self_signed");
  assert.equal(addressChanges(draft).tls, null);
});

test("an address without a scheme is https", () => {
  assert.equal(normalizeAddress(" rmm.example.com/ "), "https://rmm.example.com");
  assert.equal(normalizeAddress("http://rmm.example.com"), "http://rmm.example.com");
  assert.equal(normalizeAddress(""), "");
});

test("the address form says what is missing", () => {
  const draft = addressDraft(page(), "https://rmm.example.com");
  assert.equal(addressProblem(draft), null);
  assert.match(addressProblem({ ...draft, publicUrl: "" }), /Enter the server's address/);
  assert.equal(addressProblem({ ...draft, publicUrl: "", mode: "self_signed" }), null);
  assert.match(addressProblem({ ...draft, mode: "files" }), /Choose the certificate/);
  assert.match(addressProblem({ ...draft, mode: "proxy", proxies: " " }), /reverse proxy/);
});

test("only what differs from the saved settings is sent", () => {
  const saved = page({ tls: { trusted_proxies: ["10.0.0.1"], mode: "proxy" }, public_url: "https://rmm.example.com" });
  const draft = addressDraft(saved, "https://rmm.example.com");
  assert.deepEqual(changedOnly(addressChanges(draft), saved), {});
  assert.deepEqual(changedOnly(addressChanges({ ...draft, publicUrl: "https://new.example.com" }), saved), { public_url: "https://new.example.com" });
  // Nor what is set elsewhere.
  const locked = page(saved.settings, { locked: { public_url: "/etc/meshrmm/server.toml" } });
  assert.deepEqual(changedOnly(addressChanges({ ...draft, publicUrl: "https://new.example.com" }), locked), {});
});

test("an untouched form changes nothing, whatever is saved", () => {
  const saved = page({
    "turn.enabled": false, "turn.blocked_peers": ["10.0.0.0/8"], "turn.relay_port_min": 50000, "remote.idle_timeout_seconds": 90,
    backups: { passphrase_file: UPLOADED, s3: { bucket: "b", access_key_id: "id", secret_access_key_file: UPLOADED, endpoint: "https://s3.example.com" } },
    "downloads.windows_signing": { trusted_signing: { endpoint: "https://eus.codesigning.azure.net", account: "a", certificate_profile: "p", tenant_id: "t", client_id: "c", client_secret_file: "/run/secret" } },
    "downloads.macos_signing": { certificate: UPLOADED, certificate_password_file: UPLOADED },
    "toolbox.max_file_bytes": 1_500_000, "log.level": "debug", "log.format": "json",
  });
  for (const changes of [
    relayChanges(relayDraft(saved)), backupsChanges(backupsDraft(saved)), windowsChanges(windowsDraft(saved)), macosChanges(macosDraft(saved)),
  ]) assert.deepEqual(changedOnly(changes, saved), {});
  // The file limit is shown in rounded megabytes.
  assert.equal(limitsDraft(saved).fileMegabytes, "1.431");
});

test("emptied fields go back to their defaults", () => {
  const saved = page({ "turn.host": "relay.example.com", "turn.enabled": false, "remote.idle_timeout_seconds": 120, "log.format": "json" });
  const relay = { ...relayDraft(saved), host: "", enabled: true, idleMinutes: "" };
  assert.deepEqual(changedOnly(relayChanges(relay), saved), { "turn.host": null, "turn.enabled": null, "remote.idle_timeout_seconds": null });
  assert.deepEqual(changedOnly(limitsChanges({ ...limitsDraft(saved), logFormat: "text", fileMegabytes: "2" }), saved), { "log.format": null, "toolbox.max_file_bytes": 2 * 1024 * 1024 });
});

test("fields show the defaults they have", () => {
  assert.equal(defaultText(page(), "turn.listen"), "0.0.0.0:3478");
  assert.equal(defaultText(page(), "remote.idle_timeout_seconds", 60), "5");
  assert.equal(defaultText(page(), "turn.public_ip"), "");
  assert.equal(defaultMegabytes(page()), "100");
});

test("backups need somewhere to go and a passphrase", () => {
  const off = backupsDraft({ settings: {} });
  assert.equal(off.enabled, false);
  assert.equal(backupsProblem(off), null);
  assert.deepEqual(backupsChanges(off), { backups: null });
  const on = { ...off, enabled: true };
  assert.match(backupsProblem({ ...on, toBucket: false }), /where backups go/);
  assert.match(backupsProblem(on), /bucket/);
  const folder = { ...on, toBucket: false, toDirectory: true, directory: "/srv/backups" };
  assert.match(backupsProblem({ ...folder, directory: "backups" }), /full path/);
  assert.match(backupsProblem(folder), /Enter a passphrase/);
  assert.match(backupsProblem({ ...folder, passphrase: { text: "short" } }), /at least 12/);
  const passphrase = { text: "correct horse battery" };
  assert.equal(backupsProblem({ ...folder, passphrase }), null);
  assert.deepEqual(backupsChanges({ ...folder, passphrase }), { backups: { passphrase_file: passphrase, directory: "/srv/backups" } });
});

test("audit log outputs are listed and added by name", () => {
  const settings = { "log.level": "info", "audit_export.siem": { syslog: "tls://logs.example.com:6514" } };
  assert.deepEqual(auditOutputs(settings).map(({ name, setting }) => [name, setting]), [["siem", "audit_export.siem"]]);
  const draft = { ...NEW_OUTPUT, name: "collector", target: "logs.example.com:6514", ca: { text: "pem" } };
  assert.equal(outputProblem(draft, ["siem"]), null);
  assert.deepEqual(outputChanges(draft), { "audit_export.collector": { syslog: "tls://logs.example.com:6514", ca_file: { text: "pem" } } });
  // Fields of another choice aren't sent.
  assert.deepEqual(outputChanges({ ...draft, protocol: "udp", framing: "newline" }), { "audit_export.collector": { syslog: "udp://logs.example.com:6514" } });
  assert.deepEqual(outputChanges({ ...draft, kind: "file", file: "/var/log/audit.jsonl" }), { "audit_export.collector": { file: "/var/log/audit.jsonl" } });
  assert.match(outputProblem({ ...draft, name: "My SIEM" }, []), /lowercase/);
  assert.match(outputProblem({ ...draft, name: "siem" }, ["siem"]), /Another output/);
  assert.match(outputProblem({ ...draft, target: "" }, []), /collector's address/);
  assert.match(outputProblem({ ...draft, certificate: UPLOADED }, []), /private key/);
});

test("Windows signing takes a certificate or Trusted Signing", () => {
  const none = windowsDraft({ settings: {} });
  assert.deepEqual(windowsChanges(none), { "downloads.windows_signing": null });
  assert.match(windowsProblem({ ...none, method: "certificate" }), /certificate/);
  const file = { ...none, method: "certificate", certificate: { base64: "AAAA" }, password: { text: "secret" }, account: "left over" };
  assert.equal(windowsProblem(file), null);
  assert.deepEqual(windowsChanges(file), { "downloads.windows_signing": { certificate: { base64: "AAAA" }, certificate_password_file: { text: "secret" } } });
  assert.match(windowsProblem({ ...none, method: "trusted_signing" }), /Trusted Signing/);
  const trusted = { ...none, method: "trusted_signing", endpoint: "https://e", account: "a", profile: "p", tenantId: "t", clientId: "c", clientSecret: { text: "s" } };
  assert.equal(windowsProblem(trusted), null);
  assert.deepEqual(windowsChanges(trusted)["downloads.windows_signing"].trusted_signing.client_secret_file, { text: "s" });
});

test("macOS signing needs a certificate and its password", () => {
  const off = macosDraft({ settings: {} });
  assert.equal(macosProblem(off), null);
  assert.deepEqual(macosChanges(off), { "downloads.macos_signing": null });
  assert.match(macosProblem({ ...off, enabled: true }), /Developer ID/);
  const on = { ...off, enabled: true, certificate: { base64: "AAAA" }, password: { text: "secret" } };
  assert.deepEqual(macosChanges(on), { "downloads.macos_signing": { certificate: { base64: "AAAA" }, certificate_password_file: { text: "secret" } } });
});

test("the page follows what the server is still working on", () => {
  const status = { certificate: { self_signed: true }, turn: { state: "needs_address" }, windows_signing: null, macos_signing: { state: "signed" } };
  assert.equal(isWorking({ settings: {}, status }), false);
  assert.equal(isWorking({ settings: { tls: { mode: "acme" } }, status }), true);
  assert.equal(isWorking({ settings: { tls: { mode: "acme" } }, status: { ...status, certificate: { self_signed: false } } }), false);
  assert.equal(isWorking({ settings: {}, status: { ...status, windows_signing: { state: "running" } } }), true);
  assert.equal(isWorking({ settings: {}, status: { ...status, turn: { state: "failed", error: "" } } }), true);
});
