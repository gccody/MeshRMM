import { useCallback, useEffect, useMemo, useState } from "react";
import { isOpeningExternalLink } from "../session/viewer-launch";
import {
  type GeneralSettings,
  type SettingsDraft as Draft,
  type SettingsTab,
  type SettingName,
  changedSettings,
  draftFromSettings,
  rebaseDraft,
} from "./general-settings";

export type SettingsDraft = ReturnType<typeof useSettingsDraft>;

// Unsaved settings. The workspace shell owns them, so an edit survives moving
// to another page and back; only closing or reloading the tab loses it.
export function useSettingsDraft(settings: GeneralSettings | null) {
  const [settingsTab, setSettingsTab] = useState<SettingsTab>("general");
  const [draft, setDraft] = useState(() => draftFromSettings(settings));
  const [draftSource, setDraftSource] = useState(settings);

  // Edited settings someone else changed since, until they are saved or put
  // back.
  const [conflicts, setConflicts] = useState<readonly SettingName[]>([]);

  // Newer settings show where the user edited nothing, and never drop an
  // edit.
  if (settings !== draftSource) {
    setDraftSource(settings);
    if (settings && draftSource) {
      const rebased = rebaseDraft(draft, draftSource, settings);
      setDraft(rebased.draft);
      setConflicts([...new Set([...conflicts, ...rebased.conflicts])]);
    } else {
      setDraft(draftFromSettings(settings));
      setConflicts([]);
    }
  }

  const updateDraft = useCallback(
    (change: Partial<Draft>) => setDraft((current) => ({ ...current, ...change })),
    [],
  );
  const discardDraft = useCallback(() => setDraft(draftFromSettings(settings)), [settings]);
  const changed = useMemo(() => (settings ? changedSettings(draft, settings) : []), [draft, settings]);
  const isDirty = changed.length > 0;
  // One saved or put back is settled: editing it again is no conflict.
  const overwrites = conflicts.filter((name) => changed.includes(name));
  if (settings === draftSource && overwrites.length < conflicts.length) setConflicts(overwrites);

  useEffect(() => {
    if (!isDirty) return;
    const warnBeforeUnload = (event: BeforeUnloadEvent) => {
      // Opening the remote viewer's link fires beforeunload but keeps the page.
      if (!isOpeningExternalLink()) event.preventDefault();
    };
    window.addEventListener("beforeunload", warnBeforeUnload);
    return () => window.removeEventListener("beforeunload", warnBeforeUnload);
  }, [isDirty]);

  return useMemo(() => ({ draft, updateDraft, discardDraft, isDirty, overwrites: conflicts, settingsTab, setSettingsTab }), [draft, updateDraft, discardDraft, isDirty, conflicts, settingsTab]);
}
