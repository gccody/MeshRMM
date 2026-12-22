import { SelfServiceSection } from "./items-section";
import { TraySettingsSection } from "./settings-section";
import "./tray.css";

// `/tray`: what MeshRMM's icon on each device offers its users. See
// docs/request-help.md.
export function TrayPage() {
  return (
    <div className="card-stack">
      <TraySettingsSection />
      <SelfServiceSection />
    </div>
  );
}
