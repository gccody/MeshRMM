import { POSTPONE_MINUTES, POSTPONE_TIMES, REBOOT_DELAYS, REBOOT_HELP, REBOOT_LABELS, type RebootBehavior, type RestartPostpone, formatDelay } from "./model";

const BEHAVIORS: RebootBehavior[] = ["if_required", "never", "always"];

// The choices offered, with the one made if it isn't among them.
const offered = (choices: readonly number[], chosen: number) => (choices.includes(chosen) ? choices : [...choices, chosen].sort((left, right) => left - right));

// When the device restarts after installing, how long its user is warned
// first, and how often they may postpone it. Used by the install dialogs and
// the policy editor.
export function RebootFields({ name, reboot, delay, postpone, onReboot, onDelay, onPostpone }: {
  // Names the radio group, so two forms on a page don't share one.
  name: string;
  reboot: RebootBehavior;
  delay: number;
  postpone: RestartPostpone;
  onReboot: (reboot: RebootBehavior) => void;
  onDelay: (minutes: number) => void;
  onPostpone: (postpone: RestartPostpone) => void;
}) {
  return (
    <>
      <fieldset className="choice-list">
        <legend>Restart the device</legend>
        {BEHAVIORS.map((behavior) => (
          <label key={behavior}>
            <input type="radio" name={name} checked={reboot === behavior} onChange={() => onReboot(behavior)} />
            <span><strong>{REBOOT_LABELS[behavior]}</strong>{REBOOT_HELP[behavior]}</span>
          </label>
        ))}
      </fieldset>
      {reboot !== "never" && (
        <label htmlFor={`${name}-delay`}>Warn the signed-in user, then restart after
          <select id={`${name}-delay`} value={delay} onChange={(event) => onDelay(Number(event.target.value))}>
            {offered(REBOOT_DELAYS, delay).map((minutes) => <option key={minutes} value={minutes}>{formatDelay(minutes)}</option>)}
          </select>
        </label>
      )}
      {reboot !== "never" && (
        <div className="form-row">
          <label htmlFor={`${name}-postpones`}>They may postpone it
            <select id={`${name}-postpones`} value={postpone.times} onChange={(event) => onPostpone({ ...postpone, times: Number(event.target.value) })}>
              {offered(POSTPONE_TIMES, postpone.times).map((times) => <option key={times} value={times}>{times === 0 ? "Never" : times === 1 ? "Once" : `${times} times`}</option>)}
            </select>
          </label>
          {postpone.times > 0 && (
            <label htmlFor={`${name}-postpone-minutes`}>Each time for
              <select id={`${name}-postpone-minutes`} value={postpone.minutes} onChange={(event) => onPostpone({ ...postpone, minutes: Number(event.target.value) })}>
                {offered(POSTPONE_MINUTES, postpone.minutes).map((minutes) => <option key={minutes} value={minutes}>{formatDelay(minutes)}</option>)}
              </select>
            </label>
          )}
        </div>
      )}
      {reboot !== "never" && <small className="field-help">{postpone.times > 0
        ? "Whoever is signed in at the screen gets a window to restart now or postpone, for at least 5 minutes. After the last time, or with nobody there, the device warns and restarts."
        : "Windows shows a countdown with the warning; Linux and macOS send it to users signed in at a terminal."} Unsaved work in open applications is lost when the time is up.</small>}
    </>
  );
}
