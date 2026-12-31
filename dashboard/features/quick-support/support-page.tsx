import { CircleAlert, Download, LoaderCircle } from "lucide-react";
import { type FormEvent, useState, useSyncExternalStore } from "react";
import { NOT_A_LOGIN_FIELD } from "../../lib/autofill";
import { useHashParameter } from "../../lib/use-hash-token";
import { AuthCard, FormError, Pending } from "../auth/public-layout";
import { useDocumentTitle, useSession } from "../auth/session";
import { CopyField } from "../authentication/copy-field";
import { INSTALLER_ASSETS, enrolledInstaller, fetchPublishedBuild, installerBuild, saveBuild } from "../enrollment/installer";
import {
  CODE_DIGITS,
  LINUX_BUILDS,
  LINUX_FILE,
  LINUX_RUN_COMMAND,
  SUPPORT_PLATFORMS,
  type SupportPlatform,
  WINDOWS_FILE,
  detectSupportPlatform,
  groupedCode,
  isLinux,
  macSupportCommand,
  parseCode,
  supportPayload,
} from "./model";
import "./quick-support.css";

const never = () => () => {};

// `/support`: where someone a technician helps gets the support program for
// their computer. The technician's link carries the code in its fragment.
export function SupportPage() {
  useDocumentTitle("Get help");
  const { instance, state } = useSession();
  const linked = useHashParameter("code");
  if (!instance || linked === undefined) {
    return (
      <AuthCard title="Get help with this computer">
        {state.status === "unavailable" ? <FormError message={state.message} /> : <Pending label="Loading…" />}
      </AuthCard>
    );
  }
  if (!instance.quick_support) {
    return (
      <AuthCard eyebrow={instance.name} title="Support sessions are turned off">
        <p>{instance.name} doesn&apos;t give help through this page. If someone sent you here, they may not be who they say they are.</p>
      </AuthCard>
    );
  }
  return <SupportDownload key={linked} name={instance.name} linkedCode={parseCode(linked ?? "")} />;
}

function SupportDownload({ name, linkedCode }: { name: string; linkedCode: string | null }) {
  const detected = useSyncExternalStore(never, () => detectSupportPlatform(navigator), () => null);
  const [chosen, setChosen] = useState<SupportPlatform | null>(null);
  const platform = chosen ?? detected;
  const [text, setText] = useState(linkedCode ? groupedCode(linkedCode) : "");
  const code = parseCode(text);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // What was made ready: the steps to follow, for the platform and code.
  const [ready, setReady] = useState<{ platform: SupportPlatform; code: string } | null>(null);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setError(null);
    if (!platform || !code) {
      setError(!platform ? "Choose this computer's operating system." : `Enter the ${CODE_DIGITS} digits of the code.`);
      return;
    }
    setBusy(true);
    try {
      const payload = supportPayload(window.location.origin, code);
      if (isLinux(platform)) {
        const bytes = new Uint8Array(await fetchPublishedBuild(LINUX_BUILDS[platform]));
        saveBuild(enrolledInstaller({ bytes, slot: null }, payload), LINUX_FILE);
      } else if (platform !== "macos") {
        const build = installerBuild(await fetchPublishedBuild(INSTALLER_ASSETS[platform]));
        saveBuild(enrolledInstaller(build, payload), WINDOWS_FILE);
      }
      setReady({ platform, code });
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : "The support program could not be downloaded.");
    } finally {
      setBusy(false);
    }
  };

  return (
    <AuthCard eyebrow={name} title="Get help with this computer" wide>
      <div className="support-warning">
        <CircleAlert size={18} aria-hidden="true" />
        <p>
          <strong>Go on only if you asked {name} for help, or know the person helping you.</strong>{" "}
          They will see your screen and can use your computer. Nobody from Microsoft, Apple, your bank or the police helps
          this way. If someone called or messaged you out of the blue, hang up and close this page.
        </p>
      </div>
      <form className="form-stack" onSubmit={(event) => void submit(event)}>
        <label htmlFor="support-code">Code from the person helping you
          <input id="support-code" className="support-code-input" inputMode="numeric" {...NOT_A_LOGIN_FIELD} spellCheck={false} maxLength={32} placeholder="123 456 789" value={text} onChange={(event) => { setText(event.target.value); setReady(null); }} />
        </label>
        <label htmlFor="support-platform">This computer
          <select id="support-platform" value={platform ?? ""} onChange={(event) => { setChosen(event.target.value as SupportPlatform); setReady(null); }}>
            {!platform && <option value="" disabled>Choose its operating system</option>}
            {(Object.keys(SUPPORT_PLATFORMS) as SupportPlatform[]).map((option) => <option key={option} value={option}>{SUPPORT_PLATFORMS[option]}</option>)}
          </select>
        </label>
        <FormError message={error} />
        {(ready === null || ready.platform !== "macos") && (
          <button className="primary-button" disabled={busy}>
            {busy ? <LoaderCircle size={16} className="spin" /> : platform !== "macos" && <Download size={16} />}
            {busy ? "Preparing the program…" : platform === "macos" ? "Continue" : ready ? "Download again" : "Download the support program"}
          </button>
        )}
      </form>
      {ready && <Steps platform={ready.platform} code={ready.code} />}
      <p className="support-note">Nothing is installed. The program asks you before anyone can see your screen, you can end the session at any time, and it removes itself afterwards.</p>
    </AuthCard>
  );
}

function Steps({ platform, code }: { platform: SupportPlatform; code: string }) {
  const last = <li>Check that the number the program shows is the one the person helping you reads out, then allow them to connect.</li>;
  return (
    <div className="support-steps" role="status">
      <h2>Next</h2>
      {platform === "macos" ? (
        <ol>
          <li>Open Terminal: press ⌘ and Space, type <strong>Terminal</strong>, and press Return.</li>
          <li>
            Copy this line, paste it there and press Return.
            <CopyField label="Command" value={macSupportCommand(window.location.origin, code)} />
          </li>
          <li>macOS asks you to allow MeshRMM Agent to record the screen and control this computer. The program says how.</li>
          {last}
        </ol>
      ) : isLinux(platform) ? (
        <ol>
          <li>
            Open a terminal and run the downloaded program:
            <CopyField label="Command" value={LINUX_RUN_COMMAND} />
          </li>
          {last}
        </ol>
      ) : (
        <ol>
          <li>Open <strong>{WINDOWS_FILE}</strong> from your browser&apos;s downloads.</li>
          <li>The browser or Windows may hold it back as a program they don&apos;t know. Keep and run it only if the publisher they name is the company you expect.</li>
          {last}
        </ol>
      )}
    </div>
  );
}
