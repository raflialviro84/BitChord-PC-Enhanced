import { AudioLines, AudioWaveform, Gauge, ListMusic, MonitorSmartphone, RefreshCw, Speaker, Volume2 } from 'lucide-react';
import { useEffect, useMemo, useState } from 'react';
import { PageHeader } from '@/components/PageHeader';
import { Select } from '@/components/Select';
import { config } from '@/config';
import {
  BIT_PERFECT_HIDDEN,
  isBitPerfectBypassActive,
  isBitPerfectEligibleDevice,
  isBluetoothOutputDevice,
  useDesktopSettings,
  useExclusiveCapabilities,
  useExclusiveDevices,
  useExclusiveSupported,
  useSetDesktopSettings,
  type ExclusiveDeviceFormat,
} from '@/desktop';
import { useParty } from '@/party/listenTogether';
import { AUTOMIX_BARS } from '@/playback/automix/choices';
import { getExclusiveFallbackReason, probeExclusiveDeviceFormats } from '@/playback/exclusiveTransport';
import { useTurnOnAutomix } from '@/shell/AutomixWarning';
import { BitPerfectMark } from '@/shell/QualityBadge';
import { CROSSFADE_CHOICES, usePlayer } from '@/state/player';
import { Toggle } from './IntegrationSettings';
import { settingsUi } from './settingsStyles';

const AUTO_EXTERNAL_VALUE = '__auto__';

/** PCM carrier rates needed for native DSD (DoP): each carries 16 DSD bits per channel per frame. */
const DOP_DSD_CARRIERS: { label: string; pcmRateHz: number }[] = [
  { label: 'DSD64', pcmRateHz: 176400 },
  { label: 'DSD128', pcmRateHz: 352800 },
  { label: 'DSD256', pcmRateHz: 705600 },
  { label: 'DSD512', pcmRateHz: 1411200 },
  { label: 'DSD1024', pcmRateHz: 2822400 },
];

/** DSD rates the DAC can take natively (DoP), from its real 24-bit exclusive PCM formats. */
function nativeDsdRates(formats: ExclusiveDeviceFormat[]): string[] {
  return DOP_DSD_CARRIERS.filter((carrier) =>
    formats.some((f) => f.sampleRateHz === carrier.pcmRateHz && f.bitDepth >= 24),
  ).map((carrier) => carrier.label);
}

function formatRateKhz(hz: number): string {
  if (!hz) return '';
  const khz = hz / 1000;
  return Number.isInteger(khz) ? `${khz} kHz` : `${khz.toFixed(1)} kHz`;
}

function formatRateList(rates: number[]): string {
  return [...new Set(rates)]
    .sort((a, b) => a - b)
    .map((hz) => (hz % 1000 === 0 ? `${hz / 1000}` : `${+(hz / 1000).toFixed(1)}`))
    .join(' / ');
}

/** "24-bit @ 44.1 / 48 / 96 kHz · 32-bit @ 44.1 / 48 kHz" from a real exclusive-mode probe. */
function summarizeFormats(formats: ExclusiveDeviceFormat[]): string {
  const depths = [...new Set(formats.map((f) => f.bitDepth))].sort((a, b) => a - b);
  return depths
    .map((bits) => `${bits}-bit @ ${formatRateList(formats.filter((f) => f.bitDepth === bits).map((f) => f.sampleRateHz))} kHz`)
    .join(' · ');
}

/** Playback settings: autoplay, crossfade, automix, nerd stats, and experimental direct DAC output. */
export default function PlaybackSettingsPage() {
  const autoplay = usePlayer((s) => s.autoplay);
  const crossfadeSec = usePlayer((s) => s.crossfadeSec);
  const automix = usePlayer((s) => s.automix);
  const automixBars = usePlayer((s) => s.automixBars);
  const showNerdStats = usePlayer((s) => s.showNerdStats);
  const syncSong = usePlayer((s) => s.syncSong);
  const normalizeVolume = usePlayer((s) => s.normalizeVolume);
  const { setAutoplay, setCrossfade, setAutomixBars, setShowNerdStats, setSyncSong, setNormalizeVolume } = usePlayer.getState();
  const automixWarning = useTurnOnAutomix();

  const settings = useDesktopSettings();
  const set = useSetDesktopSettings();
  const capabilities = useExclusiveCapabilities();
  const caps = capabilities.data;
  const exclusiveSupported = useExclusiveSupported();
  const exclusiveOn = settings.data?.bitPerfectAudio ?? false;
  const deviceId = settings.data?.bitPerfectDeviceId ?? null;
  const exclusiveState = usePlayer((s) => s.exclusiveState);
  // Windows-only (WASAPI Exclusive): macOS and Linux never see this section.
  const supportsPlatformAudio = !BIT_PERFECT_HIDDEN && config.desktop && caps?.backend === 'wasapi';

  const devices = useExclusiveDevices(Boolean(supportsPlatformAudio && exclusiveSupported.data));

  // The DAC whose real exclusive-mode formats we report: the chosen one, or the first external DAC in Auto.
  const probeDevice = useMemo((): { id: string; name: string } | null => {
    const list = devices.data ?? [];
    if (deviceId) {
      const picked = list.find((d) => d.id === deviceId);
      return picked ? { id: picked.id, name: picked.name } : { id: deviceId, name: 'Selected device' };
    }
    const external = list.filter((d) => d.isExternal && !isBluetoothOutputDevice(d));
    const picked = external.find((d) => /usb/i.test(d.enumerator)) ?? external[0] ?? list.find(isBitPerfectEligibleDevice);
    return picked ? { id: picked.id, name: picked.name } : null;
  }, [deviceId, devices.data]);

  const [formats, setFormats] = useState<ExclusiveDeviceFormat[] | null>(null);
  const [formatsProbing, setFormatsProbing] = useState(false);
  const [probeNonce, setProbeNonce] = useState(0);
  const probeDeviceId = probeDevice?.id ?? '';
  useEffect(() => {
    if (!supportsPlatformAudio || !exclusiveOn || !probeDeviceId) {
      setFormats(null);
      setFormatsProbing(false);
      return;
    }
    let live = true;
    setFormatsProbing(true);
    void probeExclusiveDeviceFormats(probeDeviceId).then((list) => {
      if (!live) return;
      setFormats(list);
      setFormatsProbing(false);
    });
    return () => {
      live = false;
    };
  }, [exclusiveOn, probeDeviceId, probeNonce, supportsPlatformAudio]);

  useEffect(() => {
    if (!supportsPlatformAudio || !exclusiveSupported.data || typeof navigator === 'undefined' || !navigator.mediaDevices) return;
    const onChange = () => void devices.refetch();
    navigator.mediaDevices.addEventListener?.('devicechange', onChange);
    return () => navigator.mediaDevices.removeEventListener?.('devicechange', onChange);
  }, [devices, exclusiveSupported.data, supportsPlatformAudio]);

  const deviceOptions = useMemo(() => {
    const list = devices.data ?? [];
    const options: { value: string; label: string }[] = [
      { value: AUTO_EXTERNAL_VALUE, label: 'Auto (External DAC / Speaker)' },
    ];
    const selectable = list.filter(isBitPerfectEligibleDevice);
    for (const d of selectable) {
      const tags: string[] = [];
      if (d.isExternal) tags.push(/usb/i.test(d.enumerator) ? 'USB' : 'External');
      if (d.isDefault) tags.push('Default');
      const suffix = tags.length ? ` · ${tags.join(', ')}` : '';
      options.push({ value: d.id, label: `${d.name}${suffix}` });
    }
    if (deviceId && !selectable.some((d) => d.id === deviceId)) {
      options.push({ value: deviceId, label: 'Disconnected / unsupported device' });
    }
    return options;
  }, [deviceId, devices.data]);

  const activeSummary = useMemo(() => {
    const fallbackReason = getExclusiveFallbackReason();
    if (caps && !caps.supported) {
      return caps.reason ?? `${caps.backendLabel} unavailable on ${caps.osName}`;
    }
    if (!exclusiveOn) return 'Off — standard system audio mixer';
    if (exclusiveState?.waitingForDevice) {
      return `Waiting for ${exclusiveState.deviceName || 'DAC'} to reconnect — playback resumes automatically`;
    }
    if (exclusiveState?.active) {
      return `Active (${caps?.backendLabel ?? 'Direct'}): ${exclusiveState.deviceName} · ${exclusiveState.outputBitDepth}-bit / ${formatRateKhz(exclusiveState.outputSampleRateHz)}`;
    }
    const list = devices.data ?? [];
    const extCount = list.filter(isBitPerfectEligibleDevice).length;
    if (!deviceId && list.some((d) => d.isDefault && isBluetoothOutputDevice(d)) && extCount === 0) {
      return 'Paused on Bluetooth output — Bit-Perfect is disabled for Bluetooth';
    }
    if (!deviceId && extCount === 0) {
      return 'Waiting for an external speaker or USB DAC (built-in speakers & Bluetooth stay on OS mixer)';
    }
    if (fallbackReason) return `Standby — ${fallbackReason}`;
    return 'Standby — engages automatically on Lossless, Addon, or local audio tracks';
  }, [caps, deviceId, devices.data, exclusiveOn, exclusiveState]);

  const mixerBypassed = isBitPerfectBypassActive({
    bitPerfectAudio: exclusiveOn,
    supported: Boolean(supportsPlatformAudio && exclusiveSupported.data),
    exclusiveActive: Boolean(exclusiveState?.active),
    deviceId,
    devices: devices.data ?? [],
  });

  // In a Listen Together party every track change is a straight cut (state/player.ts, syncPartyMixing).
  const inParty = useParty((state) => !!state.code);
  const mixingHeld = mixerBypassed || inParty;

  const reloadForModeSwitch = () => {
    void import('@/state/player').then((m) => m.rebindAudioOutputMode());
  };

  return (
    <div className={settingsUi.centered}>
      <PageHeader title="Playback" back fallback="/settings" />
      <div className={settingsUi.body}>
        <section className={settingsUi.group}>
          <Toggle
            label="AutoPlay"
            detail="When the queue ends, keep playing similar music."
            icon={<ListMusic size={18} />}
            checked={autoplay}
            onChange={setAutoplay}
          />
          <Toggle
            label="Normalize volume"
            detail="Balance loudness across songs toward -14 LUFS so loud tracks don’t blast suddenly."
            icon={<Volume2 size={18} />}
            checked={normalizeVolume}
            onChange={setNormalizeVolume}
          />
          <label
            className={`${settingsUi.controlRow} ${mixingHeld ? 'cursor-not-allowed opacity-50 hover:bg-transparent' : ''}`}
          >
            <span className={settingsUi.rowIcon} aria-hidden="true">
              <AudioLines size={18} />
            </span>
            <span className={settingsUi.rowText}>
              <span>Crossfade</span>
              {mixerBypassed ? (
                <span className={settingsUi.rowDetail}>Unavailable while Bit-Perfect DAC output is active</span>
              ) : (
                inParty && <span className={settingsUi.rowDetail}>Off during a Listen Together party, so everyone changes track together</span>
              )}
            </span>
            <Select<number | 'automix'>
              label="Crossfade"
              value={automix ? 'automix' : crossfadeSec}
              disabled={mixingHeld}
              options={[
                ...CROSSFADE_CHOICES.map((seconds) => ({ value: seconds, label: seconds === 0 ? 'Off' : `${seconds} seconds` })),
                { value: 'automix', label: 'Automix' },
              ]}
              onChange={(value) => (value === 'automix' ? automixWarning.turnOn() : setCrossfade(value))}
            />
          </label>
          {automixWarning.dialog}
          {automix && (
            <label
              className={`${settingsUi.controlRow} ${mixingHeld ? 'cursor-not-allowed opacity-50 hover:bg-transparent' : ''}`}
            >
              <span className={settingsUi.rowIcon} aria-hidden="true">
                <AudioWaveform size={18} />
              </span>
              <span className={settingsUi.rowText}>
                <span>Blend Length</span>
                {mixerBypassed ? (
                  <span className={settingsUi.rowDetail}>Resumes automatically when switching back to OS mixer</span>
                ) : (
                  inParty && <span className={settingsUi.rowDetail}>Resumes when you leave the party</span>
                )}
              </span>
              <Select
                label="Blend Length"
                value={automixBars}
                disabled={mixingHeld}
                options={AUTOMIX_BARS.map((bars) => ({ value: bars, label: `Up to ${bars} bars` }))}
                onChange={setAutomixBars}
              />
            </label>
          )}
          <Toggle
            label="Show Stats for Nerds"
            detail="Codec, bitrate and sample rate under the artist in the full-screen player, and what Automix is doing."
            icon={<Gauge size={18} />}
            checked={showNerdStats}
            onChange={setShowNerdStats}
          />
          <Toggle
            label="Sync Song"
            detail="Sync your song across Desktop and Mobile Application logged in with same Account"
            icon={<MonitorSmartphone size={18} />}
            checked={syncSong}
            onChange={setSyncSong}
          />
        </section>
        {automix && (
          <p className={`${settingsUi.footer} ${mixingHeld ? 'opacity-50' : ''}`}>
            Automix finds each song’s tempo, key and phrases, then blends on the beat: the next song is time-stretched to match, and
            the bass swaps over halfway. Where it can, it loops a few instrumental bars of each song and ramps the tempo between
            them. Songs it can’t read in time play to the end and crossfade. Based on AutoMix by David Finnegan (AGPL-3.0).
          </p>
        )}

        {supportsPlatformAudio && (
          <div className="mt-5">
            <h2 className={settingsUi.sectionHeader}>
              Experimental · Bit-Perfect Audio ({caps?.osName ?? 'Desktop'})
            </h2>
            <section className={settingsUi.group}>
              <Toggle
                label={`${caps?.backendLabel ?? 'Exclusive'} Pass-Through`}
                detail={
                  'Bypass the Windows audio mixer and send native PCM or raw DSD (DoP) directly to external speakers or USB DACs at the track’s original sample rate.'
                }
                icon={<BitPerfectMark className="h-3 w-[18px]" />}
                checked={exclusiveOn}
                disabled={!exclusiveSupported.data}
                onChange={(on) => {
                  set.mutate({ bitPerfectAudio: on }, { onSuccess: reloadForModeSwitch });
                }}
              />

              {(exclusiveSupported.data || !caps?.supported) && (
                <>
                  {exclusiveSupported.data && (
                    <label className={settingsUi.controlRow}>
                      <span className={settingsUi.rowIcon} aria-hidden="true">
                        <Speaker size={18} />
                      </span>
                      <span className={settingsUi.rowLabel}>Output DAC / Speaker</span>
                      <Select<string>
                        label="Output DAC / Speaker"
                        value={deviceId ?? AUTO_EXTERNAL_VALUE}
                        options={deviceOptions}
                        onChange={(next) => {
                          const normalized = next === AUTO_EXTERNAL_VALUE ? null : next;
                          set.mutate({ bitPerfectDeviceId: normalized }, { onSuccess: reloadForModeSwitch });
                        }}
                      />
                    </label>
                  )}

                  {exclusiveSupported.data && (
                    <label className={settingsUi.controlRow}>
                      <span className={settingsUi.rowIcon} aria-hidden="true">
                        <AudioWaveform size={18} />
                      </span>
                      <span className={settingsUi.rowText}>
                        <span>DSD Output</span>
                        <span className={settingsUi.rowDetail}>
                          DAC Native sends raw DSD to the DAC via DoP so the DAC decodes it in DSD mode
                          (DSD64 → 176.4 kHz, DSD128 → 352.8 kHz, DSD256 → 705.6 kHz, DSD512 → 1.4112 MHz, DSD1024 → 2.8224 MHz).
                          Rates this DAC does not accept are automatically decoded to PCM.
                        </span>
                      </span>
                      <Select<'dop' | 'pcm'>
                        label="DSD Output"
                        value={settings.data?.bitPerfectDsdDop !== false ? 'dop' : 'pcm'}
                        options={[
                          { value: 'dop', label: 'DAC Native (DoP) + PCM fallback' },
                          { value: 'pcm', label: 'Always DSD → PCM' },
                        ]}
                        onChange={(value) =>
                          set.mutate({ bitPerfectDsdDop: value === 'dop' }, { onSuccess: reloadForModeSwitch })
                        }
                      />
                    </label>
                  )}

                  <div className={settingsUi.controlRow}>
                    <span className={settingsUi.rowIcon} aria-hidden="true">
                      <RefreshCw size={18} />
                    </span>
                    <span className={settingsUi.rowLabel}>
                      <span className="block">Status</span>
                      <span className="mt-0.5 block type-caption-1 font-normal text-secondary">{activeSummary}</span>
                    </span>
                    {exclusiveSupported.data && (
                      <button
                        type="button"
                        className="cursor-pointer rounded-[6px] bg-quaternary px-2.5 py-1 type-caption-1 text-primary hover:brightness-125"
                        onClick={() => void devices.refetch()}
                      >
                        Refresh
                      </button>
                    )}
                  </div>

                  {exclusiveOn && probeDevice && (
                    <div className={settingsUi.controlRow}>
                      <span className={settingsUi.rowIcon} aria-hidden="true">
                        <Gauge size={18} />
                      </span>
                      <span className={settingsUi.rowLabel}>
                        <span className="block">DAC Exclusive Formats</span>
                        <span className="mt-0.5 block type-caption-1 font-normal text-secondary">
                          {formatsProbing
                            ? `Probing ${probeDevice.name}…`
                            : formats && formats.length
                              ? summarizeFormats(formats)
                              : `No exclusive PCM formats reported for ${probeDevice.name}`}
                        </span>
                        {!formatsProbing && formats && formats.length > 0 && (
                          <span className="mt-0.5 block type-caption-1 font-normal text-secondary">
                            Native DSD (DAC DoP):{' '}
                            {nativeDsdRates(formats).length
                              ? nativeDsdRates(formats).join(' · ')
                              : 'not supported — DSD automatically decodes to PCM'}
                          </span>
                        )}
                        <span className="mt-0.5 block type-caption-1 font-normal text-tertiary">
                          {exclusiveState?.active
                            ? [
                                exclusiveState.isDsd
                                  ? exclusiveState.isDop
                                    ? 'DSD → DAC (DoP native)'
                                    : 'DSD → PCM decode'
                                  : null,
                                `HW volume: ${
                                  exclusiveState.volumeSupported
                                    ? `supported (${Math.round(exclusiveState.volumePercent ?? 100)}%)`
                                    : 'not exposed by driver'
                                }`,
                                `Underruns: ${exclusiveState.underruns ?? 0}`,
                                `Gapless switches: ${exclusiveState.gaplessTransitions ?? 0}`,
                              ]
                                .filter(Boolean)
                                .join(' · ')
                            : 'DSF/DFF (DSD64–DSD1024) plays in DAC Native mode via DoP when the DAC accepts the carrier rate; otherwise it decodes to high-rate PCM. HW volume rides the DAC endpoint; gapless swaps matching local files without closing the stream.'}
                        </span>
                      </span>
                      <button
                        type="button"
                        className="cursor-pointer rounded-[6px] bg-quaternary px-2.5 py-1 type-caption-1 text-primary hover:brightness-125 disabled:opacity-50"
                        disabled={formatsProbing}
                        onClick={() => {
                          setProbeNonce((n) => n + 1);
                          void devices.refetch();
                        }}
                      >
                        {formatsProbing ? 'Probing…' : 'Probe'}
                      </button>
                    </div>
                  )}
                </>
              )}
            </section>
            <p className={settingsUi.footer}>
              Experimental Windows feature. While WASAPI Exclusive is active, BitChord locks the chosen DAC at the track’s sample rate and
              bypasses app digital volume, Crossfade, and Automix DSP. Other Windows apps cannot play to that exclusive endpoint until
              playback pauses or switches back.
            </p>
          </div>
        )}
      </div>
    </div>
  );
}
