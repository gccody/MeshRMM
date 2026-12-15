import assert from "node:assert/strict";
import test from "node:test";
import {
  antivirusState,
  countsAsEncrypted,
  definitionsAgeDays,
  firewallSummary,
  parseSecurityFilters,
  protects,
  recoveryKeyState,
  securityKey,
  securityPagePath,
  securityParams,
} from "../features/security/model.ts";
import { CONDITIONS, isSecurityCondition, usesDays } from "../features/alerts/model.ts";
import { eventLabel } from "../features/audit/model.ts";

const product = (enabled, realTime) => ({
  name: "Windows Defender",
  enabled,
  real_time_protection: realTime,
  definitions_up_to_date: null,
  definitions_version: null,
  definitions_updated_at_unix_ms: null,
});

test("an antivirus protects when it's on and real-time protection isn't off", () => {
  assert.equal(protects(product(true, true)), true);
  assert.equal(protects(product(true, null)), true, "unknown real-time protection counts");
  assert.equal(protects(product(true, false)), false);
  assert.equal(protects(product(false, null)), false);
  assert.equal(antivirusState(product(true, false)), "Real-time protection off");
  assert.equal(antivirusState(product(false, true)), "Off");
  assert.equal(antivirusState(product(true, true)), "On");
});

test("the firewall is summarized by its profiles", () => {
  const profiles = (states) => ({ product: "Windows Firewall", profiles: Object.entries(states).map(([name, enabled]) => ({ name, enabled })) });
  assert.equal(firewallSummary(profiles({ Domain: true, Private: true, Public: true })), "On");
  assert.equal(firewallSummary(profiles({ Domain: true, Private: true, Public: false })), "Off for Public");
  assert.equal(firewallSummary(profiles({ Domain: false, Public: false })), "Off");
  assert.equal(firewallSummary({ product: null, profiles: [] }), "Off");
});

test("encrypting counts as encrypted, suspended doesn't", () => {
  assert.equal(countsAsEncrypted("encrypted"), true);
  assert.equal(countsAsEncrypted("encrypting"), true);
  assert.equal(countsAsEncrypted("suspended"), false);
  assert.equal(countsAsEncrypted("decrypting"), false);
  assert.equal(countsAsEncrypted("unencrypted"), false);
});

test("definitions' age is in whole days", () => {
  const now = Date.UTC(2026, 11, 14, 12);
  assert.equal(definitionsAgeDays(now - 3 * 86_400_000 - 1, now), 3);
  assert.equal(definitionsAgeDays(now - 1000, now), 0);
  assert.equal(definitionsAgeDays(now + 5000, now), 0, "a clock ahead isn't a negative age");
});

test("the fleet filters round-trip through the address and drop what's invalid", () => {
  const filters = parseSecurityFilters(new URLSearchParams("q=desk&company=c1&antivirus=unprotected&firewall=bogus&encryption=unknown&days=7"));
  assert.deepEqual(filters, {
    query: "desk",
    company: "c1",
    tag: "",
    antivirus: "unprotected",
    firewall: "",
    encryption: "unknown",
    definitionsOlderThanDays: "7",
  });
  assert.equal(securityParams(filters).toString(), "q=desk&company=c1&antivirus=unprotected&encryption=unknown&days=7");
  assert.equal(parseSecurityFilters(new URLSearchParams("days=0")).definitionsOlderThanDays, "");
  assert.equal(parseSecurityFilters(new URLSearchParams("days=366")).definitionsOlderThanDays, "");
  assert.equal(securityKey(parseSecurityFilters(null)), "");
});

test("the API path names the definitions filter as the server does", () => {
  const filters = parseSecurityFilters(new URLSearchParams("firewall=off&days=30"));
  assert.equal(securityPagePath(filters, 0), "/v1/security?firewall=off&definitions_older_than_days=30&limit=100");
  assert.equal(securityPagePath(filters, 200, 0), "/v1/security?firewall=off&definitions_older_than_days=30&limit=0&offset=200");
});

test("alert rules know the security conditions", () => {
  for (const condition of ["antivirus_off", "antivirus_outdated", "disk_unencrypted", "firewall_off"]) {
    assert.ok(CONDITIONS.includes(condition), condition);
    assert.equal(isSecurityCondition(condition), true);
  }
  assert.equal(isSecurityCondition("cpu"), false);
  assert.equal(usesDays("antivirus_outdated"), true);
  assert.equal(usesDays("antivirus_off"), false);
});

test("a recovery key reveal names its volume, never the key", () => {
  assert.equal(eventLabel({ action: "recovery_key.reveal", metadata: { key_id: "{K}", volume: "C:" } }), "Revealed a disk recovery key: C:");
});

test("a volume's recovery key is escrowed when the server holds one in use, or says why not", () => {
  const volume = (extra = {}) => ({ volume: "/", system: true, status: "encrypted", method: "LUKS2", ...extra });
  const key = (key_id, volume, removed_at = null) => ({ key_id, volume, first_reported_at: 1, removed_at });
  assert.deepEqual(recoveryKeyState(volume({ escrowed_key_ids: ["u:1"] }), [key("u:1", "/")]), { escrowed: true, text: "Escrowed" });
  assert.deepEqual(
    recoveryKeyState(volume({ volume: "/home", escrowed_key_ids: ["u:1"] }), [key("u:1", "/")]),
    { escrowed: true, text: "Escrowed" },
    "another volume on the same container",
  );
  assert.deepEqual(recoveryKeyState({ ...volume(), volume: "C:", method: "BitLocker" }, [key("{K}", "C:")]), { escrowed: true, text: "Escrowed" });
  assert.deepEqual(
    recoveryKeyState(volume({ escrow_problem: "No recovery key can be added without a passphrase." }), [key("u:0", "/", 5)]),
    { escrowed: false, text: "No recovery key can be added without a passphrase." },
    "a removed key doesn't count",
  );
  assert.equal(recoveryKeyState(volume({ escrowed_key_ids: ["u:9"] }), []).escrowed, false);
  assert.equal(recoveryKeyState(volume({ status: "unencrypted", method: null }), []), null);
});
