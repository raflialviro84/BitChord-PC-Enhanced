import { isLossless } from '@/addons/format';
import type { ResolvedAddonStream } from '@/addons/resolve';
import { desktop, loadDesktopSettings, type ExclusiveAudioState, type ExclusiveDeviceFormat, type ExclusiveStartResult } from '@/desktop';
import { fetchManifestAudio } from '@/playback/manifestFile';

let lastFallbackReason: string | null = null;
let activePlayheadGetter: (() => number | null) | null = null;
let exclusiveVolumeGetter: (() => number | undefined) | null = null;

export function setActiveExclusivePlayhead(getter: (() => number | null) | null): void {
  activePlayheadGetter = getter;
}

export function setExclusiveVolumeProvider(getter: (() => number | undefined) | null): void {
  exclusiveVolumeGetter = getter;
}

export function getActiveExclusivePlayheadSec(): number | null {
  return activePlayheadGetter?.() ?? null;
}

export function getExclusiveFallbackReason(): string | null {
  return lastFallbackReason;
}

export function clearExclusiveFallbackReason(): void {
  lastFallbackReason = null;
}

export async function isExclusiveAudioRequested(): Promise<boolean> {
  if (!desktop?.exclusiveAudio) return false;
  const settings = await loadDesktopSettings();
  if (!settings?.bitPerfectAudio) {
    lastFallbackReason = null;
    return false;
  }
  const supported = await desktop.exclusiveAudio.supported().catch(() => false);
  return supported;
}

export async function releaseExclusiveSession(): Promise<void> {
  await desktop?.exclusiveAudio?.stop().catch(() => {});
}

/** Queues the next local file for gapless playback inside the active WASAPI stream. */
export function queueExclusiveNext(path: string, startSec = 0): void {
  void desktop?.exclusiveAudio?.setNext?.(path, startSec).catch(() => {});
}

/** Clears any queued gapless next track. */
export function clearExclusiveNext(): void {
  void desktop?.exclusiveAudio?.setNext?.('', 0).catch(() => {});
}

/** Drives the DAC's hardware volume without touching the bit-perfect PCM stream. */
export function setExclusiveHardwareVolume(percent: number): void {
  void desktop?.exclusiveAudio?.setVolume?.(percent).catch(() => {});
}

/** Formats the selected endpoint accepts in WASAPI Exclusive mode (for the diagnostics panel). */
export async function probeExclusiveDeviceFormats(deviceId: string): Promise<ExclusiveDeviceFormat[]> {
  const bridge = desktop?.exclusiveAudio;
  if (!bridge?.probeDeviceFormats) return [];
  return bridge.probeDeviceFormats(deviceId).catch(() => []);
}

/** DSD output preference: native DoP (DAC DSD mode) unless the user picked PCM decode. */
async function dsdDopRequested(): Promise<boolean> {
  const settings = await loadDesktopSettings();
  return settings?.bitPerfectDsdDop !== false;
}

export async function startExclusiveForLocal(
  filePath: string,
  startSec: number,
  autoplay: boolean,
): Promise<ExclusiveStartResult | null> {
  if (!desktop?.exclusiveAudio) return null;
  const dsdDop = await dsdDopRequested();
  const volumePercent = exclusiveVolumeGetter?.();
  const result = await desktop.exclusiveAudio.start({
    path: filePath,
    startSec,
    paused: !autoplay,
    dsdDop,
    volumePercent,
  });
  lastFallbackReason = result && !result.ok ? result.fallbackReason || result.error || null : null;
  return result;
}

export function isEligibleAddonStreamForExclusive(resolved: ResolvedAddonStream): boolean {
  return isLossless(resolved.format) === true || resolved.transport === null;
}

export type PreparedExclusiveAddonPayload = { url: string } | { bytes: Uint8Array };

/** Downloads/assembles lossless addon audio without touching WASAPI hardware so current playback stays uninterrupted. */
export async function prepareExclusiveAddonPayload(
  resolved: ResolvedAddonStream,
  signal?: AbortSignal,
): Promise<PreparedExclusiveAddonPayload> {
  if (resolved.transport === null && /^https?:\/\//i.test(resolved.url)) {
    return { url: resolved.url };
  }
  if (resolved.transport === 'dash' || resolved.transport === 'hls') {
    const assembled = await fetchManifestAudio(resolved.url, resolved.transport, resolved.format.codec, () => {}, signal);
    return { bytes: assembled.bytes };
  }
  const response = await fetch(resolved.url, { credentials: 'omit', signal });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return { bytes: new Uint8Array(await response.arrayBuffer()) };
}

export async function openExclusivePreparedPayload(
  payload: PreparedExclusiveAddonPayload,
  startSec: number,
  autoplay: boolean,
  isStillCurrent: () => boolean,
): Promise<ExclusiveStartResult | null> {
  if (!desktop?.exclusiveAudio || !isStillCurrent()) return null;
  const dsdDop = await dsdDopRequested();
  const volumePercent = exclusiveVolumeGetter?.();
  const result = await desktop.exclusiveAudio.start({
    ...payload,
    startSec,
    paused: !autoplay,
    dsdDop,
    volumePercent,
  });
  if (!isStillCurrent()) {
    if (result?.ok) await desktop.exclusiveAudio.stop().catch(() => {});
    return null;
  }
  lastFallbackReason = result && !result.ok ? result.fallbackReason || result.error || null : null;
  return result;
}

export async function startExclusiveForAddon(
  resolved: ResolvedAddonStream,
  startSec: number,
  autoplay: boolean,
  isStillCurrent: () => boolean,
  signal?: AbortSignal,
): Promise<ExclusiveStartResult | null> {
  if (!desktop?.exclusiveAudio || !isEligibleAddonStreamForExclusive(resolved)) return null;
  const payload = await prepareExclusiveAddonPayload(resolved, signal);
  return openExclusivePreparedPayload(payload, startSec, autoplay, isStillCurrent);
}

export function formatExclusiveSummary(state: ExclusiveAudioState): string {
  const khz = state.outputSampleRateHz / 1000;
  const rateLabel = Number.isInteger(khz) ? `${khz} kHz` : `${khz.toFixed(1)} kHz`;
  return `${state.outputBitDepth}-bit / ${rateLabel} WASAPI Exclusive`;
}
