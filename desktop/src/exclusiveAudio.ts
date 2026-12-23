import { app, net } from 'electron';
import { existsSync } from 'node:fs';
import { createServer, type IncomingMessage, type Server, type ServerResponse } from 'node:http';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';

/** Bit-Perfect is Windows-only (WASAPI Exclusive); macOS and Linux keep the shared Chromium output. */
export type ExclusiveBackend = 'wasapi' | 'none';

export interface ExclusiveCapabilities {
  platform: NodeJS.Platform;
  osName: string;
  backend: ExclusiveBackend;
  backendLabel: string;
  decoderLabel: string;
  supported: boolean;
  reason?: string;
}

export interface ExclusiveOutputDevice {
  id: string;
  name: string;
  kind: string;
  enumerator: string;
  isDefault: boolean;
  isExternal: boolean;
  isBluetooth?: boolean;
  defaultSampleRateHz: number;
  defaultChannels: number;
  defaultBitDepth: number;
}

export interface ExclusiveState {
  active: boolean;
  paused: boolean;
  ended: boolean;
  deviceLost: boolean;
  clockFlowing?: boolean;
  deviceId: string;
  deviceName: string;
  currentTimeSec: number;
  durationSec: number;
  sourceSampleRateHz: number;
  sourceBitDepth: number;
  sourceChannels: number;
  outputSampleRateHz: number;
  outputBitDepth: number;
  outputContainerBits: number;
  bufferFrames: number;
  latencyMs: number;
  error: string;
  volumePercent?: number;
  volumeSupported?: boolean;
  underruns?: number;
  gaplessTransitions?: number;
  trackSeq?: number;
  currentPath?: string;
  isDsd?: boolean;
  /** True when DSD is sent to the DAC as native DoP; false when decoded to PCM. */
  isDop?: boolean;
  /** Set while the endpoint is gone and the engine is waiting for the same DAC to return. */
  waitingForDevice?: boolean;
}

export interface ExclusiveAudioProbe {
  ok: boolean;
  error: string;
  sampleRateHz: number;
  bitDepth: number;
  channels: number;
  durationSec: number;
  isDsd?: boolean;
}

export interface ExclusiveDeviceFormat {
  sampleRateHz: number;
  bitDepth: number;
  channels: number;
}

export interface ExclusiveStartOptions {
  path?: string;
  url?: string;
  bytes?: Uint8Array;
  deviceId?: string | null;
  autoExternalOnly?: boolean;
  startSec?: number;
  paused?: boolean;
  /** Send DSF/DFF as native DoP (default true); false decodes DSD to PCM. */
  dsdDop?: boolean;
  /** Initial DAC hardware volume (0..100 %), applied before WASAPI Start() to prevent volume spikes. */
  volumePercent?: number;
}

export interface ExclusiveStartResult {
  ok: boolean;
  error: string;
  fallbackReason?: string;
  state: ExclusiveState;
}

export interface ExclusiveAudioProbe {
  ok: boolean;
  error: string;
  sampleRateHz: number;
  bitDepth: number;
  channels: number;
  durationSec: number;
}

interface NativeWasapiModule {
  listDevices(): ExclusiveOutputDevice[];
  start(options: {
    path?: string;
    bytes?: Uint8Array;
    deviceId?: string;
    startSec?: number;
    paused?: boolean;
    dsdDop?: boolean;
    volumePercent?: number;
  }): { ok: boolean; error: string; state: ExclusiveState };
  startAsync(options: {
    path?: string;
    bytes?: Uint8Array;
    deviceId?: string;
    startSec?: number;
    paused?: boolean;
    dsdDop?: boolean;
    volumePercent?: number;
  }): Promise<{ ok: boolean; error: string; state: ExclusiveState }>;
  pause(): void;
  resume(): void;
  seek(sec: number): void;
  stop(): void;
  stopAsync(): Promise<void>;
  getState(): ExclusiveState;
  setNext?(path: string, startSec?: number): void;
  setVolume?(percent: number): void;
  probeDeviceFormats?(deviceId: string): ExclusiveDeviceFormat[];
  probeFile?(path: string): {
    ok: boolean;
    error: string;
    sampleRateHz: number;
    bitDepth: number;
    channels: number;
    durationSec: number;
    isDsd?: boolean;
  };
}

export const EMPTY_EXCLUSIVE_STATE: ExclusiveState = {
  active: false,
  paused: false,
  ended: false,
  deviceLost: false,
  clockFlowing: false,
  deviceId: '',
  deviceName: '',
  currentTimeSec: 0,
  durationSec: 0,
  sourceSampleRateHz: 0,
  sourceBitDepth: 0,
  sourceChannels: 0,
  outputSampleRateHz: 0,
  outputBitDepth: 0,
  outputContainerBits: 0,
  bufferFrames: 0,
  latencyMs: 0,
  error: '',
  volumePercent: 100,
  volumeSupported: false,
  underruns: 0,
  gaplessTransitions: 0,
  trackSeq: 0,
  currentPath: '',
  isDsd: false,
  isDop: false,
  waitingForDevice: false,
};

let nativeCache: NativeWasapiModule | null | undefined;
let capabilitiesCache: ExclusiveCapabilities | null = null;
let pollTimer: NodeJS.Timeout | null = null;
let stateListener: ((state: ExclusiveState) => void) | null = null;
let activeStreamProxy: Server | null = null;
let opSeq = 0;
let lastVolumePercent: number | null = null;

/** How long a disconnected DAC may be replugged before Bit-Perfect falls back to system audio. */
const RESUME_GRACE_MS = 10_000;
const RESUME_POLL_MS = 400;

interface ResumeContext {
  options: ExclusiveStartOptions;
  lastState: ExclusiveState;
  deviceId: string;
  atSec: number;
  paused: boolean;
  deadlineMs: number;
  timer: NodeJS.Timeout | null;
  cancelled: boolean;
  seq: number;
}

let resumeCtx: ResumeContext | null = null;

function cancelAutoResume(): void {
  const ctx = resumeCtx;
  if (!ctx) return;
  ctx.cancelled = true;
  if (ctx.timer) clearTimeout(ctx.timer);
  resumeCtx = null;
}

function nativeFilenameForPlatform(platform: NodeJS.Platform): string | null {
  return platform === 'win32' ? 'wasapi_exclusive.node' : null;
}

function loadNativeAddon(): NativeWasapiModule | null {
  if (nativeCache !== undefined) return nativeCache;
  const addonFile = nativeFilenameForPlatform(process.platform);
  if (!addonFile) {
    nativeCache = null;
    return null;
  }

  const candidates = [join(__dirname, addonFile), join(__dirname, '..', 'out', addonFile)].map((p) =>
    p.includes('app.asar') ? p.replace('app.asar', 'app.asar.unpacked') : p,
  );

  const target = candidates.find((p) => existsSync(p));
  if (!target) {
    nativeCache = null;
    return null;
  }

  try {
    const req = createRequire(typeof __filename !== 'undefined' ? __filename : import.meta.url);
    nativeCache = req(target) as NativeWasapiModule;
    return nativeCache;
  } catch (error) {
    console.warn(`BitChord: failed to load native audio addon at ${target}:`, error);
    nativeCache = null;
    return null;
  }
}

export function detectExclusiveCapabilities(
  platform: NodeJS.Platform = process.platform,
  nativeAvailable = platform === process.platform ? loadNativeAddon() !== null : false,
): ExclusiveCapabilities {
  switch (platform) {
    case 'win32':
      return {
        platform,
        osName: 'Windows',
        backend: 'wasapi',
        backendLabel: 'WASAPI Exclusive',
        decoderLabel: 'Symphonia (Rust, Native)',
        supported: nativeAvailable,
        ...(nativeAvailable ? {} : { reason: 'Native WASAPI Exclusive module (wasapi_exclusive.node) is not built' }),
      };
    default:
      return {
        platform,
        osName: platform,
        backend: 'none',
        backendLabel: 'Unsupported OS',
        decoderLabel: 'Unavailable',
        supported: false,
        reason: 'Bit-Perfect output is only available on Windows (WASAPI Exclusive)',
      };
  }
}

/** Auto-detects the OS native bit-perfect backend once and caches it in main-process memory. */
export function getExclusiveCapabilities(): ExclusiveCapabilities {
  if (!capabilitiesCache) {
    capabilitiesCache = detectExclusiveCapabilities(process.platform, loadNativeAddon() !== null);
  }
  return capabilitiesCache;
}

export function isExclusiveSupported(): boolean {
  return getExclusiveCapabilities().supported;
}

export function listExclusiveDevices(): ExclusiveOutputDevice[] {
  const mod = loadNativeAddon();
  if (!mod) return [];
  try {
    return mod.listDevices();
  } catch (error) {
    console.warn('BitChord: listExclusiveDevices failed:', error);
    return [];
  }
}

export function isBluetoothAudioDevice(
  device: Pick<ExclusiveOutputDevice, 'name' | 'enumerator' | 'isBluetooth'>,
): boolean {
  if (device.isBluetooth) return true;
  const enumerator = device.enumerator ?? '';
  const name = device.name ?? '';
  return /^bth/i.test(enumerator) || /bluetooth/i.test(enumerator) || /\bbluetooth\b/i.test(name) || /hands-free ag/i.test(name);
}

export function isBitPerfectEligibleDevice(
  device: Pick<ExclusiveOutputDevice, 'name' | 'enumerator' | 'isExternal' | 'isBluetooth'>,
): boolean {
  return Boolean(device.isExternal) && !isBluetoothAudioDevice(device);
}

/**
 * Chooses the best active external audio output (USB DAC, SPDIF, line out, external headphones).
 * Excludes built-in/laptop speakers and Bluetooth endpoints.
 * Prefers the active default device if it is external, otherwise selects the first external DAC/USB device.
 */
export function pickAutoExternalDevice(devices: ExclusiveOutputDevice[]): ExclusiveOutputDevice | null {
  const eligible = devices.filter(isBitPerfectEligibleDevice);
  const defaultExt = eligible.find((d) => d.isDefault);
  if (defaultExt) return defaultExt;
  const usbExt = eligible.find((d) => /usb/i.test(d.enumerator));
  if (usbExt) return usbExt;
  return eligible[0] ?? null;
}

/** Resolves the WASAPI endpoint to open, honoring [requestedId], Auto-External gating, and built-in/Bluetooth exclusion. */
export function resolveExclusiveTargetDevice(
  devices: ExclusiveOutputDevice[],
  requestedId: string | null | undefined,
  autoExternalOnly: boolean,
): { device: ExclusiveOutputDevice | null; reason?: string } {
  if (devices.length === 0) return { device: null, reason: 'No active Windows audio output devices found' };
  const cleanId = typeof requestedId === 'string' && requestedId.trim() ? requestedId.trim() : null;
  if (cleanId) {
    const exact = devices.find((d) => d.id === cleanId);
    if (!exact) return { device: null, reason: 'Selected external DAC / audio device is disconnected' };
    if (isBluetoothAudioDevice(exact)) {
      return { device: null, reason: 'Bit-Perfect output is not available on Bluetooth devices' };
    }
    if (!exact.isExternal) {
      return { device: null, reason: 'Bit-Perfect output is not available on built-in speakers' };
    }
    return { device: exact };
  }
  const defaultDev = devices.find((d) => d.isDefault);
  if (autoExternalOnly) {
    const ext = pickAutoExternalDevice(devices);
    if (!ext) {
      return {
        device: null,
        reason: defaultDev && isBluetoothAudioDevice(defaultDev)
          ? 'Bit-Perfect output is not available on Bluetooth devices'
          : 'No external speaker or USB DAC connected',
      };
    }
    return { device: ext };
  }
  if (defaultDev) {
    if (isBluetoothAudioDevice(defaultDev)) {
      return { device: null, reason: 'Bit-Perfect output is not available on Bluetooth devices' };
    }
    if (!defaultDev.isExternal) {
      return { device: null, reason: 'Bit-Perfect output is not available on built-in speakers' };
    }
    return { device: defaultDev };
  }
  const candidate = pickAutoExternalDevice(devices);
  if (!candidate) {
    return { device: null, reason: 'Bit-Perfect output is not available on built-in speakers' };
  }
  return { device: candidate };
}

function stopPolling(): void {
  if (pollTimer) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
}

function closeStreamProxy(): void {
  if (!activeStreamProxy) return;
  const server = activeStreamProxy;
  activeStreamProxy = null;
  try {
    server.closeAllConnections?.();
    server.close();
  } catch {
    // Ignore close errors.
  }
}

async function openLoopbackHttpProxy(remoteUrl: string): Promise<string> {
  closeStreamProxy();
  const userAgent = `BitChord/v${app.getVersion()} (desktop; ${process.platform})`;
  const server = createServer(async (req: IncomingMessage, res: ServerResponse) => {
    const abort = new AbortController();
    res.on('close', () => {
      if (!res.writableEnded) abort.abort();
    });
    try {
      const headers: Record<string, string> = { 'User-Agent': userAgent };
      if (typeof req.headers.range === 'string') headers.Range = req.headers.range;
      const method = req.method === 'HEAD' ? 'HEAD' : 'GET';
      const upstream = await net.fetch(remoteUrl, {
        method,
        headers,
        credentials: 'omit',
        signal: abort.signal,
        bypassCustomProtocolHandlers: true,
      });
      const outHeaders: Record<string, string> = {};
      for (const name of ['content-type', 'content-length', 'content-range', 'accept-ranges']) {
        const v = upstream.headers.get(name);
        if (v) outHeaders[name] = v;
      }
      res.writeHead(upstream.status, outHeaders);
      if (method === 'HEAD' || !upstream.body) {
        void upstream.body?.cancel().catch(() => {});
        res.end();
        return;
      }
      const bodyStream = Readable.fromWeb(upstream.body as Parameters<typeof Readable.fromWeb>[0]);
      await pipeline(bodyStream, res);
    } catch {
      if (!res.headersSent) {
        try {
          res.writeHead(502);
        } catch {
          // Ignore writeHead errors on already-closed sockets.
        }
      }
      if (!res.writableEnded) {
        try {
          res.end();
        } catch {
          // Ignore end errors on already-closed sockets.
        }
      }
    }
  });

  await new Promise<void>((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      server.removeListener('error', reject);
      resolve();
    });
  });
  activeStreamProxy = server;
  const addr = server.address();
  if (!addr || typeof addr === 'string') {
    closeStreamProxy();
    throw new Error('Failed starting local exclusive media proxy');
  }
  return `http://127.0.0.1:${addr.port}/audio`;
}

function startPolling(mod: NativeWasapiModule, options: ExclusiveStartOptions): void {
  stopPolling();
  pollTimer = setInterval(() => {
    try {
      const state = mod.getState();
      if (state.deviceLost) {
        stopPolling();
        beginAutoResume(mod, state, options);
        return;
      }
      stateListener?.(state);
      if (!state.active || state.ended) {
        if (state.ended) {
          mod.stop();
          closeStreamProxy();
        }
        stopPolling();
      }
    } catch {
      stopPolling();
    }
  }, 50);
}

/**
 * DAC unplugged mid-track: hold the session in a "waiting" state for a short grace period and
 * reopen the same device at the last audible position when it comes back (hot-plug auto-resume).
 * Only after the grace expires does playback fall back to shared system output.
 */
function beginAutoResume(mod: NativeWasapiModule, state: ExclusiveState, options: ExclusiveStartOptions): void {
  cancelAutoResume();
  const ctx: ResumeContext = {
    options,
    lastState: state,
    deviceId: state.deviceId,
    atSec: Number.isFinite(state.currentTimeSec) ? Math.max(0, state.currentTimeSec) : 0,
    paused: Boolean(state.paused),
    deadlineMs: Date.now() + RESUME_GRACE_MS,
    timer: null,
    cancelled: false,
    seq: opSeq,
  };
  resumeCtx = ctx;
  stateListener?.({
    ...state,
    active: true,
    paused: true,
    deviceLost: false,
    clockFlowing: false,
    waitingForDevice: true,
    error: '',
  });
  void resumeTick(mod, ctx);
}

async function resumeTick(mod: NativeWasapiModule, ctx: ResumeContext): Promise<void> {
  if (ctx.cancelled || resumeCtx !== ctx || ctx.seq !== opSeq) return;
  if (Date.now() > ctx.deadlineMs) {
    finishAutoResume(mod, ctx);
    return;
  }
  const devices = listExclusiveDevices();
  const back = devices.find((d) => d.id === ctx.deviceId);
  if (!back) {
    ctx.timer = setTimeout(() => void resumeTick(mod, ctx), RESUME_POLL_MS);
    return;
  }
  const resumed = await attemptResume(mod, ctx);
  if (ctx.cancelled || resumeCtx !== ctx) {
    if (resumed) {
      try {
        mod.stop();
      } catch {
        // The session was cancelled while reopening the DAC.
      }
      closeStreamProxy();
    }
    return;
  }
  if (resumed) {
    resumeCtx = null;
    stateListener?.(resumed);
    startPolling(mod, ctx.options);
  } else {
    ctx.timer = setTimeout(() => void resumeTick(mod, ctx), RESUME_POLL_MS);
  }
}

async function attemptResume(mod: NativeWasapiModule, ctx: ResumeContext): Promise<ExclusiveState | null> {
  const o = ctx.options;
  try {
    let sourcePath = typeof o.path === 'string' ? o.path : undefined;
    if (!sourcePath && !o.bytes && typeof o.url === 'string' && /^https?:\/\//i.test(o.url)) {
      sourcePath = await openLoopbackHttpProxy(o.url);
    }
    if (ctx.cancelled || resumeCtx !== ctx) {
      closeStreamProxy();
      return null;
    }
    const resumeVol =
      lastVolumePercent ??
      (typeof o.volumePercent === 'number' && Number.isFinite(o.volumePercent)
        ? Math.min(100, Math.max(0, o.volumePercent))
        : undefined);
    const res = await mod.startAsync({
      path: sourcePath,
      bytes: o.bytes,
      deviceId: ctx.deviceId,
      startSec: ctx.atSec,
      paused: ctx.paused,
      dsdDop: o.dsdDop !== false,
      volumePercent: resumeVol,
    });
    if (res.ok) return res.state;
    mod.stop();
    closeStreamProxy();
    return null;
  } catch {
    closeStreamProxy();
    return null;
  }
}

function finishAutoResume(mod: NativeWasapiModule, ctx: ResumeContext): void {
  if (ctx.timer) clearTimeout(ctx.timer);
  if (resumeCtx === ctx) resumeCtx = null;
  try {
    mod.stop();
  } catch {
    // Ignore stop errors after a lost endpoint.
  }
  closeStreamProxy();
  stateListener?.({ ...ctx.lastState, active: false, deviceLost: true, clockFlowing: false });
}

export function onExclusiveState(listener: (state: ExclusiveState) => void): void {
  stateListener = listener;
}

export async function startExclusivePlayback(options: ExclusiveStartOptions): Promise<ExclusiveStartResult> {
  const mySeq = ++opSeq;
  cancelAutoResume();
  const mod = loadNativeAddon();
  const caps = getExclusiveCapabilities();
  if (!mod || !caps.supported) {
    return {
      ok: false,
      error: caps.reason ?? `Bit-Perfect output is unavailable on ${caps.osName}`,
      state: { ...EMPTY_EXCLUSIVE_STATE },
    };
  }

  const devices = listExclusiveDevices();
  const target = resolveExclusiveTargetDevice(devices, options.deviceId, options.autoExternalOnly !== false);
  if (!target.device) {
    await mod.stopAsync().catch(() => mod.stop());
    closeStreamProxy();
    stopPolling();
    const empty = { ...EMPTY_EXCLUSIVE_STATE };
    stateListener?.(empty);
    return {
      ok: false,
      error: target.reason ?? 'Target audio output unavailable',
      fallbackReason: target.reason,
      state: empty,
    };
  }

  let bytes: Uint8Array | undefined;
  if (options.bytes instanceof Uint8Array) bytes = options.bytes;
  else if (ArrayBuffer.isView(options.bytes)) {
    const view = options.bytes as ArrayBufferView;
    bytes = new Uint8Array(view.buffer, view.byteOffset, view.byteLength);
  }

  await mod.stopAsync().catch(() => mod.stop());
  closeStreamProxy();
  if (mySeq !== opSeq) {
    return { ok: false, error: 'Cancelled by newer playback request', state: { ...EMPTY_EXCLUSIVE_STATE } };
  }

  let sourcePath = typeof options.path === 'string' ? options.path : undefined;
  if (!sourcePath && !bytes && typeof options.url === 'string' && /^https?:\/\//i.test(options.url)) {
    sourcePath = await openLoopbackHttpProxy(options.url);
    if (mySeq !== opSeq) {
      closeStreamProxy();
      return { ok: false, error: 'Cancelled by newer playback request', state: { ...EMPTY_EXCLUSIVE_STATE } };
    }
  }

  let initialVolumePercent = lastVolumePercent ?? undefined;
  if (typeof options.volumePercent === 'number' && Number.isFinite(options.volumePercent)) {
    initialVolumePercent = Math.min(100, Math.max(0, options.volumePercent));
    lastVolumePercent = initialVolumePercent;
  }

  const res = await mod.startAsync({
    path: sourcePath,
    bytes,
    deviceId: target.device.id,
    startSec: typeof options.startSec === 'number' && Number.isFinite(options.startSec) ? options.startSec : 0,
    paused: Boolean(options.paused),
    dsdDop: options.dsdDop !== false,
    volumePercent: initialVolumePercent,
  });

  if (mySeq !== opSeq) {
    await mod.stopAsync().catch(() => mod.stop());
    closeStreamProxy();
    stopPolling();
    return { ok: false, error: 'Cancelled by newer playback request', state: { ...EMPTY_EXCLUSIVE_STATE } };
  }

  if (!res.ok) closeStreamProxy();
  stateListener?.(res.state);
  if (res.ok) startPolling(mod, options);
  else stopPolling();
  return res;
}

export function pauseExclusivePlayback(): void {
  if (resumeCtx) {
    resumeCtx.paused = true;
    return;
  }
  const mod = loadNativeAddon();
  if (!mod) return;
  mod.pause();
  stateListener?.(mod.getState());
}

export function resumeExclusivePlayback(): void {
  if (resumeCtx) {
    resumeCtx.paused = false;
    return;
  }
  const mod = loadNativeAddon();
  if (!mod) return;
  mod.resume();
  stateListener?.(mod.getState());
}

export function seekExclusivePlayback(sec: number): void {
  const clamped = Number.isFinite(sec) ? Math.max(0, sec) : 0;
  if (resumeCtx) {
    resumeCtx.atSec = clamped;
  }
  const mod = loadNativeAddon();
  if (!mod) return;
  mod.seek(clamped);
  if (!resumeCtx) stateListener?.(mod.getState());
}

export async function stopExclusivePlayback(): Promise<void> {
  opSeq++;
  cancelAutoResume();
  stopPolling();
  const mod = loadNativeAddon();
  if (mod) await mod.stopAsync().catch(() => mod.stop());
  closeStreamProxy();
  stateListener?.({ ...EMPTY_EXCLUSIVE_STATE });
}

export function disposeExclusiveSync(): void {
  opSeq++;
  cancelAutoResume();
  stopPolling();
  const mod = loadNativeAddon();
  if (mod) mod.stop();
  closeStreamProxy();
}

export function getExclusivePlaybackState(): ExclusiveState {
  const mod = loadNativeAddon();
  if (!mod) return { ...EMPTY_EXCLUSIVE_STATE };
  return mod.getState();
}

/** Reads real container codec parameters (rate/depth/channels) from a local audio file. */
export function probeExclusiveAudioFile(path: string): ExclusiveAudioProbe | null {
  const mod = loadNativeAddon();
  if (!mod?.probeFile) return null;
  try {
    const probe = mod.probeFile(path);
    return {
      ok: Boolean(probe.ok),
      error: probe.error ?? '',
      sampleRateHz: Number(probe.sampleRateHz) || 0,
      bitDepth: Number(probe.bitDepth) || 0,
      channels: Number(probe.channels) || 0,
      durationSec: Number(probe.durationSec) || 0,
      isDsd: Boolean(probe.isDsd),
    };
  } catch {
    return null;
  }
}

/** Queues the next local file for gapless continuation in the active WASAPI stream ('' clears). */
export function setExclusiveNext(path: string, startSec = 0): void {
  const mod = loadNativeAddon();
  mod?.setNext?.(path, Number.isFinite(startSec) ? Math.max(0, startSec) : 0);
}

/** Sets the DAC endpoint's hardware volume (0..100), leaving the PCM stream untouched. */
export function setExclusiveVolume(percent: number): void {
  const v = Number.isFinite(percent) ? Math.min(100, Math.max(0, percent)) : 100;
  lastVolumePercent = v;
  const mod = loadNativeAddon();
  if (!mod?.setVolume) return;
  mod.setVolume(v);
}

/** Lists PCM formats the endpoint accepts in WASAPI Exclusive mode (44.1–384 kHz, 16/24/32-bit). */
export function probeExclusiveDeviceFormats(deviceId: string): ExclusiveDeviceFormat[] {
  const mod = loadNativeAddon();
  if (!mod?.probeDeviceFormats) return [];
  try {
    return (mod.probeDeviceFormats(deviceId) ?? []).map((f) => ({
      sampleRateHz: Number(f.sampleRateHz) || 0,
      bitDepth: Number(f.bitDepth) || 0,
      channels: Number(f.channels) || 0,
    }));
  } catch {
    return [];
  }
}
