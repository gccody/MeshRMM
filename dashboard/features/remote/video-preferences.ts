import { readPreference, writePreference } from "../../lib/preferences.ts";
import { BANDWIDTH_LIMITS, QUALITY_ORDER } from "./model.ts";
import type { ChromaMode, Display, DisplayId, QualityPreset, VideoQuality } from "./protocol.ts";

// The negotiated display must belong to the console, even if an old
// monitor's ID now points to a different desktop.
export function consoleMonitor(displays: readonly Display[], id: DisplayId | null) {
  return displays.some((display) => display.id === id && display.session === "Console") ? id : null;
}

export type VideoChoice = { monitor: DisplayId | null; quality: VideoQuality; chroma: ChromaMode };

export function readVideoChoice(key: string | null): VideoChoice {
  const saved = key ? readPreference(`video.${key}`) : null;
  let value: Partial<VideoChoice> | null = null;
  if (saved) {
    try {
      value = JSON.parse(saved);
    } catch {
      // Ignore corrupted settings.
    }
  }
  const monitor = value?.monitor;
  const preset = value?.quality?.preset;
  const limit = value?.quality?.bandwidth_limit_bits_per_second;
  return {
    monitor: typeof monitor === "number" && Number.isInteger(monitor) && monitor >= 0 && monitor <= 0xffff_ffff ? monitor : null,
    quality: {
      preset: QUALITY_ORDER.includes(preset as QualityPreset) ? preset as QualityPreset : "Auto",
      bandwidth_limit_bits_per_second: limit !== undefined && BANDWIDTH_LIMITS.includes(limit) ? limit : null,
    },
    chroma: value?.chroma === "Yuv444" ? "Yuv444" : "Yuv420",
  };
}

export function saveVideoChoice(key: string | null, choice: VideoChoice) {
  if (key) writePreference(`video.${key}`, JSON.stringify(choice));
}
