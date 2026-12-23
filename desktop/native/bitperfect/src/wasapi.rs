use crate::device::friendly_error;
use windows::core::{PCWSTR, w};
use windows::Win32::Foundation::{CloseHandle, HANDLE, S_OK};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    IAudioClient, IAudioClock, IAudioRenderClient, IMMDevice, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
    WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::{
    KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
};

#[derive(Copy, Clone, Debug)]
struct WireFormatCandidate {
    container_bits: u16,
    valid_bits: u16,
    extensible: bool,
}

fn channel_mask_for(channels: u32) -> u32 {
    match channels {
        1 => 0x0000_0004, // SPEAKER_FRONT_CENTER
        2 => 0x0000_0003, // KSAUDIO_SPEAKER_STEREO (FL | FR)
        4 => 0x0000_0033, // KSAUDIO_SPEAKER_QUAD (FL | FR | BL | BR)
        6 => 0x0000_003F, // KSAUDIO_SPEAKER_5POINT1 (FL | FR | FC | LFE | BL | BR)
        8 => 0x0000_063F, // KSAUDIO_SPEAKER_7POINT1_SURROUND (5.1 | SL | SR)
        n => (1u32 << n.min(18)) - 1,
    }
}

fn candidate_wire_formats(source_bits: u32) -> &'static [WireFormatCandidate] {
    if source_bits <= 16 {
        &[
            WireFormatCandidate { container_bits: 16, valid_bits: 16, extensible: true },
            WireFormatCandidate { container_bits: 16, valid_bits: 16, extensible: false },
            WireFormatCandidate { container_bits: 32, valid_bits: 16, extensible: true },
            WireFormatCandidate { container_bits: 24, valid_bits: 16, extensible: true },
            WireFormatCandidate { container_bits: 32, valid_bits: 24, extensible: true },
        ]
    } else if source_bits == 24 {
        &[
            WireFormatCandidate { container_bits: 32, valid_bits: 24, extensible: true },
            WireFormatCandidate { container_bits: 24, valid_bits: 24, extensible: true },
            WireFormatCandidate { container_bits: 24, valid_bits: 24, extensible: false },
            WireFormatCandidate { container_bits: 32, valid_bits: 32, extensible: true },
        ]
    } else {
        &[
            WireFormatCandidate { container_bits: 32, valid_bits: 32, extensible: true },
            WireFormatCandidate { container_bits: 32, valid_bits: 24, extensible: true },
            WireFormatCandidate { container_bits: 24, valid_bits: 24, extensible: true },
        ]
    }
}

/// DoP must ride a 24-bit or 32-bit PCM container so the marker byte survives on the wire.
/// Prefer a true 24-bit container, then the 32-bit/24-valid left-aligned form.
fn candidate_wire_formats_dop() -> &'static [WireFormatCandidate] {
    &[
        WireFormatCandidate { container_bits: 24, valid_bits: 24, extensible: true },
        WireFormatCandidate { container_bits: 24, valid_bits: 24, extensible: false },
        WireFormatCandidate { container_bits: 32, valid_bits: 24, extensible: true },
    ]
}

fn make_pcm_extensible(
    rate: u32,
    channels: u32,
    container_bits: u16,
    valid_bits: u16,
) -> WAVEFORMATEXTENSIBLE {
    let block_align = (channels as u16) * (container_bits / 8);
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels as u16,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * (block_align as u32),
            nBlockAlign: block_align,
            wBitsPerSample: container_bits,
            cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
                - std::mem::size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: valid_bits,
        },
        dwChannelMask: channel_mask_for(channels),
        SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
    }
}

fn make_pcm_simple(rate: u32, channels: u32, container_bits: u16) -> WAVEFORMATEX {
    let block_align = (channels as u16) * (container_bits / 8);
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels as u16,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * (block_align as u32),
        nBlockAlign: block_align,
        wBitsPerSample: container_bits,
        cbSize: 0,
    }
}

pub struct WasapiExclusive {
    pub client: IAudioClient,
    pub render_client: IAudioRenderClient,
    pub audio_clock: Option<IAudioClock>,
    pub clock_freq: u64,
    pub wake_event: HANDLE,
    pub buffer_frames: u32,
    pub wire_bytes_per_sample: usize,
    pub wire_block_align: usize,
    pub output_valid_bits: u32,
    pub output_container_bits: u32,
    /// Hardware/endpoint volume control of the DAC, when the driver exposes it.
    /// This rides the USB Audio feature unit, so it does not touch the PCM bits.
    pub endpoint_volume: Option<IAudioEndpointVolume>,
    pub volume_supported: bool,
    pub volume_percent: f64,
}

#[derive(Clone, Debug, Default)]
pub struct DeviceFormatSupport {
    pub sample_rate_hz: u32,
    pub bit_depth: u32,
    pub channels: u32,
}

/// Reports which PCM formats the endpoint accepts in WASAPI Exclusive mode, so the app can
/// show the DAC's real capabilities instead of guessing. Stereo only; rates from 44.1 to 384 kHz.
pub fn probe_device_formats(device_id: &str) -> Vec<DeviceFormatSupport> {
    let _com = crate::device::ComScope::init();
    let Ok(device) = crate::device::open_output_device(device_id) else {
        return Vec::new();
    };
    let Ok(client) = (unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }) else {
        return Vec::new();
    };
    // PCM rates including the DoP carriers for DSD64 (176.4 kHz), DSD128 (352.8 kHz),
    // DSD256 (705.6 kHz), DSD512 (1.4112 MHz) and DSD1024 (2.8224 MHz), plus the 48 kHz family.
    const RATES: &[u32] = &[
        44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000, 705600, 768000, 1411200,
        1536000, 2822400, 3072000,
    ];
    const BITS: &[u32] = &[16, 24, 32];
    const CHANNELS: u32 = 2;
    let mut out = Vec::new();
    for &rate in RATES {
        for &bits in BITS {
            let mut ok = false;
            let ext = if bits == 16 {
                make_pcm_extensible(rate, CHANNELS, 16, 16)
            } else if bits == 24 {
                make_pcm_extensible(rate, CHANNELS, 32, 24)
            } else {
                make_pcm_extensible(rate, CHANNELS, 32, 32)
            };
            if unsafe { client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &ext.Format, None) }
                == S_OK
            {
                ok = true;
            }
            if !ok && bits == 24 {
                let ext24 = make_pcm_extensible(rate, CHANNELS, 24, 24);
                if unsafe {
                    client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &ext24.Format, None)
                } == S_OK
                {
                    ok = true;
                }
            }
            if !ok {
                let simple = make_pcm_simple(rate, CHANNELS, bits as u16);
                if unsafe {
                    client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &simple, None)
                } == S_OK
                {
                    ok = true;
                }
            }
            if ok {
                out.push(DeviceFormatSupport {
                    sample_rate_hz: rate,
                    bit_depth: bits,
                    channels: CHANNELS,
                });
            }
        }
    }
    out
}

impl WasapiExclusive {
    pub fn apply_volume(&mut self, percent: f64) -> bool {
        let Some(ep) = &self.endpoint_volume else {
            return false;
        };
        let clamped = percent.clamp(0.0, 100.0);
        let level = (clamped / 100.0) as f32;
        match unsafe { ep.SetMasterVolumeLevelScalar(level, std::ptr::null()) } {
            Ok(()) => {
                // Keep the DAC's hardware mute flag aligned with 0% vs audible levels.
                let _ = unsafe { ep.SetMute(clamped <= 0.001, std::ptr::null()) };
                self.volume_percent = clamped;
                true
            }
            Err(_) => {
                self.volume_supported = false;
                false
            }
        }
    }
    pub fn open(
        device: &IMMDevice,
        sample_rate: u32,
        channels: u32,
        source_bits: u32,
        dop_container: bool,
    ) -> Result<Self, String> {
        let mut client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| friendly_error(e.code(), "Failed activating WASAPI audio client"))?;

        let mut chosen_ext = WAVEFORMATEXTENSIBLE::default();
        let mut chosen_simple = WAVEFORMATEX::default();
        let mut use_simple = false;
        let mut matched = false;

        let candidates = if dop_container {
            candidate_wire_formats_dop()
        } else {
            candidate_wire_formats(source_bits)
        };
        for cand in candidates {
            if cand.extensible {
                let wfx = make_pcm_extensible(
                    sample_rate,
                    channels,
                    cand.container_bits,
                    cand.valid_bits,
                );
                let hr = unsafe {
                    client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &wfx.Format, None)
                };
                if hr == S_OK {
                    chosen_ext = wfx;
                    use_simple = false;
                    matched = true;
                    break;
                }
            } else {
                let wfx = make_pcm_simple(sample_rate, channels, cand.container_bits);
                let hr =
                    unsafe { client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &wfx, None) };
                if hr == S_OK {
                    chosen_simple = wfx;
                    use_simple = true;
                    matched = true;
                    break;
                }
            }
        }

        if !matched {
            return Err(format!(
                "DAC rejected {} Hz / {}-bit in WASAPI Exclusive mode",
                sample_rate, source_bits
            ));
        }

        let fmt_ptr: *const WAVEFORMATEX = if use_simple {
            &chosen_simple
        } else {
            &chosen_ext.Format
        };

        let mut def_period: i64 = 0;
        let mut min_period: i64 = 0;
        let _ = unsafe { client.GetDevicePeriod(Some(&mut def_period), Some(&mut min_period)) };
        // The device's default exclusive period (typically 10 ms on USB DACs) is the lowest
        // period with enough scheduling headroom to survive OS jitter without dropouts. A 3 ms
        // minimum period leaves a render callback only 3 ms to run, so prefer at least 10 ms
        // and only fall back to the device minimum if that is rejected, then 20 ms.
        let preferred = def_period.max(100_000);
        let minimum = min_period.max(30_000);
        let mut candidate_periods: Vec<i64> = vec![preferred];
        if minimum != preferred {
            candidate_periods.push(minimum);
        }
        if !candidate_periods.contains(&200_000) {
            candidate_periods.push(200_000);
        }

        let mut init_ok = false;
        let mut last_init_err: Option<windows::core::Error> = None;
        for duration in candidate_periods {
            let mut attempt_dur = duration;
            for _ in 0..2 {
                client = match unsafe { device.Activate(CLSCTX_ALL, None) } {
                    Ok(c) => c,
                    Err(e) => {
                        last_init_err = Some(e);
                        break;
                    }
                };
                let init_res = unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        attempt_dur,
                        attempt_dur,
                        fmt_ptr,
                        None,
                    )
                };
                match init_res {
                    Ok(()) => {
                        init_ok = true;
                        break;
                    }
                    Err(ref e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                        let unaligned_frames = unsafe { client.GetBufferSize() }.unwrap_or(0);
                        if unaligned_frames > 0 {
                            let aligned_dur = ((10_000.0 * 1_000.0 * (unaligned_frames as f64)
                                / (sample_rate as f64))
                                + 0.5) as i64;
                            if aligned_dur > 0 {
                                attempt_dur = aligned_dur;
                                continue;
                            }
                        }
                        last_init_err = Some(e.clone());
                        break;
                    }
                    Err(e) => {
                        last_init_err = Some(e);
                        break;
                    }
                }
            }
            if init_ok {
                break;
            }
        }

        if !init_ok {
            let code = last_init_err.map(|e| e.code()).unwrap_or_default();
            return Err(friendly_error(
                code,
                "WASAPI Exclusive initialization failed",
            ));
        }

        let buffer_frames = unsafe { client.GetBufferSize() }
            .map_err(|e| friendly_error(e.code(), "Failed getting exclusive buffer size"))?;
        if buffer_frames == 0 {
            return Err("Exclusive audio buffer size is zero".to_string());
        }

        let wake_event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|_| "Failed creating audio wait event".to_string())?;

        if let Err(e) = unsafe { client.SetEventHandle(wake_event) } {
            unsafe {
                let _ = CloseHandle(wake_event);
            }
            return Err(friendly_error(
                e.code(),
                "Failed binding exclusive audio event",
            ));
        }

        let render_client: IAudioRenderClient = match unsafe { client.GetService() } {
            Ok(rc) => rc,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(wake_event);
                }
                return Err(friendly_error(
                    e.code(),
                    "Failed acquiring audio render client",
                ));
            }
        };

        let (audio_clock, clock_freq) = match unsafe { client.GetService::<IAudioClock>() } {
            Ok(clock) => match unsafe { clock.GetFrequency() } {
                Ok(freq) if freq > 0 => (Some(clock), freq),
                _ => (None, 0),
            },
            Err(_) => (None, 0),
        };

        // USB Audio class DACs expose their feature-unit volume through IAudioEndpointVolume.
        // That is hardware gain, not a software mixer, so the PCM bits stay untouched.
        let (endpoint_volume, volume_supported, volume_percent) =
            match unsafe { device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) } {
                Ok(ep) => match unsafe { ep.GetMasterVolumeLevelScalar() } {
                    Ok(level) => (Some(ep), true, (level as f64) * 100.0),
                    Err(_) => (None, false, 100.0),
                },
                Err(_) => (None, false, 100.0),
            };

        let (container_bits, valid_bits, block_align) = if use_simple {
            (
                chosen_simple.wBitsPerSample as u32,
                chosen_simple.wBitsPerSample as u32,
                chosen_simple.nBlockAlign as usize,
            )
        } else {
            (
                chosen_ext.Format.wBitsPerSample as u32,
                unsafe { chosen_ext.Samples.wValidBitsPerSample } as u32,
                chosen_ext.Format.nBlockAlign as usize,
            )
        };

        Ok(Self {
            client,
            render_client,
            audio_clock,
            clock_freq,
            wake_event,
            buffer_frames,
            wire_bytes_per_sample: (container_bits / 8) as usize,
            wire_block_align: block_align,
            output_valid_bits: valid_bits,
            output_container_bits: container_bits,
            endpoint_volume,
            volume_supported,
            volume_percent,
        })
    }

    pub fn prime_silence(&self) {
        if let Ok(ptr) = unsafe { self.render_client.GetBuffer(self.buffer_frames) } {
            if !ptr.is_null() {
                unsafe {
                    std::ptr::write_bytes(
                        ptr,
                        0,
                        (self.buffer_frames as usize) * self.wire_block_align,
                    );
                    let _ = self
                        .render_client
                        .ReleaseBuffer(self.buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
                }
            }
        }
    }

    pub fn signal_wake(&self) {
        if !self.wake_event.is_invalid() {
            let _ = unsafe { SetEvent(self.wake_event) };
        }
    }
}

impl Drop for WasapiExclusive {
    fn drop(&mut self) {
        if !self.wake_event.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.wake_event);
            }
            self.wake_event = HANDLE::default();
        }
    }
}

pub struct MmcssGuard {
    handle: Option<HANDLE>,
}

impl MmcssGuard {
    pub fn enter_pro_audio() -> Self {
        let mut task_idx: u32 = 0;
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_idx) }.ok();
        Self { handle }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
        }
    }
}
