use crate::decode::{AudioDecoder, AudioSource, DecodeStep};
use crate::device::{friendly_error, open_output_device, read_device_id_and_name, ComScope};
use crate::ring::PcmRingBuffer;
use crate::wasapi::{MmcssGuard, WasapiExclusive};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetEvent, SetThreadPriority, WaitForSingleObject,
    THREAD_PRIORITY_ABOVE_NORMAL,
};

#[derive(Clone, Debug, Default)]
pub struct ExclusiveStateSnapshot {
    pub active: bool,
    pub paused: bool,
    pub ended: bool,
    pub device_lost: bool,
    pub clock_flowing: bool,
    pub device_id: String,
    pub device_name: String,
    pub current_time_sec: f64,
    pub duration_sec: f64,
    pub source_sample_rate_hz: u32,
    pub source_bit_depth: u32,
    pub source_channels: u32,
    pub output_sample_rate_hz: u32,
    pub output_bit_depth: u32,
    pub output_container_bits: u32,
    pub buffer_frames: u32,
    pub latency_ms: f64,
    pub error: String,
    pub volume_percent: f64,
    pub volume_supported: bool,
    pub underruns: u64,
    pub gapless_transitions: u64,
    pub track_seq: u64,
    pub current_path: String,
    pub is_dsd: bool,
    /// True when the active DSD stream is raw DoP passthrough (DAC decodes DSD itself).
    pub is_dop: bool,
}

struct PendingNext {
    path: String,
    start_sec: f64,
}

struct SharedState {
    ring: PcmRingBuffer,
    stop_requested: AtomicBool,
    paused: AtomicBool,
    ended: AtomicBool,
    device_lost: AtomicBool,
    frames_rendered: AtomicU64,
    frames_audible: AtomicU64,
    /// Absolute render-frame index where the current track starts (0 for the first track).
    track_start_abs: AtomicU64,
    clock_flowing: AtomicBool,
    need_hw_anchor: AtomicBool,
    clock_sample_instant: Mutex<Option<Instant>>,
    seek_mu: Mutex<f64>,
    seek_pending: AtomicBool,
    /// True while the render thread must hold the DAC in silence and wait for the pipeline to
    /// build a fresh cushion (after a seek, or after a starved ring). Kept separate from
    /// `paused` so intentional buffering is never miscounted as an underrun.
    rebuffering: AtomicBool,
    meta_mu: Mutex<ExclusiveStateSnapshot>,
    wake_handle: Mutex<isize>,
    next_track: Mutex<Option<PendingNext>>,
    next_generation: AtomicU64,
    volume_desired: Mutex<Option<f64>>,
    underruns: AtomicU64,
    gapless_transitions: AtomicU64,
}

impl SharedState {
    fn new() -> Self {
        Self {
            ring: PcmRingBuffer::new(),
            stop_requested: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            device_lost: AtomicBool::new(false),
            frames_rendered: AtomicU64::new(0),
            frames_audible: AtomicU64::new(0),
            track_start_abs: AtomicU64::new(0),
            clock_flowing: AtomicBool::new(false),
            need_hw_anchor: AtomicBool::new(true),
            clock_sample_instant: Mutex::new(None),
            seek_mu: Mutex::new(0.0),
            seek_pending: AtomicBool::new(false),
            rebuffering: AtomicBool::new(false),
            meta_mu: Mutex::new(ExclusiveStateSnapshot::default()),
            wake_handle: Mutex::new(0),
            next_track: Mutex::new(None),
            next_generation: AtomicU64::new(0),
            volume_desired: Mutex::new(None),
            underruns: AtomicU64::new(0),
            gapless_transitions: AtomicU64::new(0),
        }
    }

    fn signal_wake(&self) {
        let raw = *self.wake_handle.lock().unwrap();
        if raw != 0 {
            let _ = unsafe { SetEvent(HANDLE(raw as *mut _)) };
        }
    }
}

pub struct ExclusiveSession {
    shared: Arc<SharedState>,
    engine_thread: Option<JoinHandle<()>>,
}

/// Ring capacity for decoded wire frames: up to 8 seconds of audio, capped around 16 MB for
/// ordinary PCM rates and never below 3 seconds even for megahertz-rate DSD/DoP playback.
/// The extra depth absorbs network stalls and decoder bursts without ever starving the DAC.
fn ring_capacity_frames(sample_rate: u32, wire_block_align: usize) -> u64 {
    const TARGET_BYTES: f64 = 16.0 * 1024.0 * 1024.0;
    let block = wire_block_align.max(1) as f64;
    let bytes_per_sec = block * sample_rate.max(1) as f64;
    let secs = (TARGET_BYTES / bytes_per_sec).clamp(3.0, 8.0);
    (bytes_per_sec * secs / block).round() as u64
}

fn ring_capacity_bytes(sample_rate: u32, wire_block_align: usize) -> usize {
    let frames = ring_capacity_frames(sample_rate, wire_block_align);
    frames.saturating_mul(wire_block_align as u64).min(usize::MAX as u64) as usize
}

/// Positions a (re)opened decoder at `start_sec` and resets the render-clock anchors.
fn reset_start_position(shared: &Arc<SharedState>, decoder: &mut AudioDecoder, start_sec: f64) {
    if start_sec > 0.02 {
        let target_frames = decoder.seek(start_sec);
        shared
            .frames_rendered
            .store(target_frames, Ordering::Relaxed);
        shared
            .frames_audible
            .store(target_frames, Ordering::Release);
        shared.clock_flowing.store(false, Ordering::Release);
        shared.need_hw_anchor.store(true, Ordering::Release);
    }
}

impl ExclusiveSession {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(SharedState::new()),
            engine_thread: None,
        }
    }

    pub fn start(
        &mut self,
        file_path: String,
        memory_bytes: Vec<u8>,
        requested_device_id: String,
        start_sec: f64,
        start_paused: bool,
        dsd_dop: bool,
        initial_volume_percent: Option<f64>,
    ) -> Result<(), String> {
        self.stop();

        if let Some(pct) = initial_volume_percent {
            if pct.is_finite() {
                *self.shared.volume_desired.lock().unwrap() = Some(pct.clamp(0.0, 100.0));
            }
        }

        let shared = &self.shared;
        shared.paused.store(start_paused, Ordering::Relaxed);
        shared.ended.store(false, Ordering::Relaxed);
        shared.device_lost.store(false, Ordering::Relaxed);
        shared.stop_requested.store(false, Ordering::Relaxed);
        shared.seek_pending.store(false, Ordering::Relaxed);
        shared.rebuffering.store(false, Ordering::Relaxed);
        shared.frames_rendered.store(0, Ordering::Relaxed);
        shared.frames_audible.store(0, Ordering::Relaxed);
        shared.track_start_abs.store(0, Ordering::Release);
        shared.clock_flowing.store(false, Ordering::Relaxed);
        shared.need_hw_anchor.store(true, Ordering::Relaxed);
        shared.underruns.store(0, Ordering::Relaxed);
        shared.gapless_transitions.store(0, Ordering::Relaxed);
        shared.next_track.lock().unwrap().take();
        shared.next_generation.fetch_add(1, Ordering::AcqRel);
        *shared.clock_sample_instant.lock().unwrap() = None;
        *shared.meta_mu.lock().unwrap() = ExclusiveStateSnapshot::default();
        *shared.wake_handle.lock().unwrap() = 0;

        let source_label = if !memory_bytes.is_empty() {
            "memory".to_string()
        } else {
            file_path.clone()
        };

        let source = if !memory_bytes.is_empty() {
            AudioSource::Memory(memory_bytes)
        } else if file_path.starts_with("http://") {
            AudioSource::Http(file_path)
        } else if !file_path.is_empty() {
            AudioSource::File(file_path)
        } else {
            return Err("No audio source provided for exclusive playback".to_string());
        };

        let init_pair = Arc::new((Mutex::new(None::<Result<(), String>>), Condvar::new()));
        let init_pair_bg = Arc::clone(&init_pair);
        let shared_bg = Arc::clone(&self.shared);

        let handle = thread::Builder::new()
            .name("bitchord-wasapi-engine".to_string())
            .spawn(move || {
                let _com = ComScope::init();

                let finish_init = |res: Result<(), String>| {
                    let (lock, cv) = &*init_pair_bg;
                    let mut guard = lock.lock().unwrap();
                    *guard = Some(res);
                    cv.notify_one();
                };

                let mut dsd_dop = dsd_dop;
                let mut decoder = match AudioDecoder::open_with_dsd_mode(source.clone(), dsd_dop) {
                    Ok(d) => d,
                    Err(e) => {
                        finish_init(Err(e));
                        return;
                    }
                };

                let mut info = decoder.info.clone();
                reset_start_position(&shared_bg, &mut decoder, start_sec);

                let device = match open_output_device(&requested_device_id) {
                    Ok(d) => d,
                    Err(e) => {
                        finish_init(Err(e));
                        return;
                    }
                };
                let (dev_id, dev_name) = read_device_id_and_name(&device);

                let mut wasapi = loop {
                    let prefer_dop = info.is_dop;
                    let opened = match WasapiExclusive::open(
                        &device,
                        info.sample_rate,
                        info.channels,
                        info.source_bits,
                        prefer_dop,
                    ) {
                        Ok(w) if !prefer_dop || w.wire_bytes_per_sample >= 3 => Ok(w),
                        Ok(_) => Err(
                            "DAC did not accept a 24-bit or 32-bit PCM container for DSD DoP"
                                .to_string(),
                        ),
                        Err(e) => Err(e),
                    };
                    match opened {
                        Ok(w) => break w,
                        Err(e) => {
                            if prefer_dop {
                                // The DAC rejected the DoP rate/container (e.g. DSD256 -> 705.6 kHz
                                // on a 384 kHz DAC): reopen the source as FIR-decoded PCM instead.
                                dsd_dop = false;
                                decoder = match AudioDecoder::open_with_dsd_mode(source.clone(), false)
                                {
                                    Ok(d) => d,
                                    Err(e2) => {
                                        finish_init(Err(e2));
                                        return;
                                    }
                                };
                                info = decoder.info.clone();
                                reset_start_position(&shared_bg, &mut decoder, start_sec);
                                continue;
                            }
                            // Decoded DSD at a very high PCM rate (352.8/705.6 kHz): if the DAC
                            // rejects it, decimate one more step and retry the same device.
                            if decoder.lower_sample_rate() {
                                info = decoder.info.clone();
                                reset_start_position(&shared_bg, &mut decoder, start_sec);
                                continue;
                            }
                            finish_init(Err(e));
                            return;
                        }
                    }
                };

                *shared_bg.wake_handle.lock().unwrap() = wasapi.wake_event.0 as isize;

                // Push the user's last chosen hardware volume into the newly opened endpoint.
                if let Some(pct) = *shared_bg.volume_desired.lock().unwrap() {
                    wasapi.apply_volume(pct);
                }

                // Multi-second ring buffer so the decoder absorbs CDN/disk jitter ahead of callbacks.
                let wire_frame_bytes = wasapi.wire_block_align;
                shared_bg
                    .ring
                    .reset(ring_capacity_bytes(info.sample_rate, wire_frame_bytes));

                {
                    let mut meta = shared_bg.meta_mu.lock().unwrap();
                    meta.active = true;
                    meta.device_id = dev_id;
                    meta.device_name = dev_name;
                    meta.current_path = source_label;
                    meta.duration_sec = info.duration_sec;
                    meta.source_sample_rate_hz = info.sample_rate;
                    meta.source_bit_depth = info.source_bits;
                    meta.source_channels = info.channels;
                    meta.is_dsd = info.is_dsd;
                    meta.is_dop = info.is_dop;
                    meta.output_sample_rate_hz = info.sample_rate;
                    meta.output_bit_depth = wasapi.output_valid_bits;
                    meta.output_container_bits = wasapi.output_container_bits;
                    meta.buffer_frames = wasapi.buffer_frames;
                    meta.latency_ms =
                        ((wasapi.buffer_frames as f64) * 1000.0) / (info.sample_rate as f64);
                    meta.volume_supported = wasapi.volume_supported;
                    meta.volume_percent = wasapi.volume_percent;
                }

                finish_init(Ok(()));

                run_engine_loop(&shared_bg, wasapi, decoder, dsd_dop);

                *shared_bg.wake_handle.lock().unwrap() = 0;
            })
            .map_err(|e| format!("Failed spawning audio engine thread: {e}"))?;

        self.engine_thread = Some(handle);

        let (lock, cv) = &*init_pair;
        let mut guard = lock.lock().unwrap();
        while guard.is_none() {
            guard = cv.wait(guard).unwrap();
        }
        let result = guard.take().unwrap();
        drop(guard);

        if result.is_err() {
            self.stop();
        }
        result
    }

    /// Queues the next local file to continue gaplessly in the same WASAPI stream when the current
    /// track runs out. The decoder pipeline keeps the device open; only the decoder is swapped.
    /// Pass an empty path to cancel a previously queued track.
    pub fn set_next(&self, path: String, start_sec: f64) {
        let trimmed = path.trim().to_string();
        {
            let mut slot = self.shared.next_track.lock().unwrap();
            if trimmed.is_empty() {
                slot.take();
            } else {
                *slot = Some(PendingNext {
                    path: trimmed,
                    start_sec: if start_sec.is_finite() && start_sec > 0.0 {
                        start_sec
                    } else {
                        0.0
                    },
                });
            }
        }
        // Bumping the generation invalidates any decoder the background thread already staged.
        self.shared.next_generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Sets the DAC's hardware/endpoint volume (0..100 %). The render thread applies it on the
    /// WASAPI endpoint so the PCM stream itself stays untouched.
    pub fn set_volume(&self, percent: f64) {
        if !percent.is_finite() {
            return;
        }
        *self.shared.volume_desired.lock().unwrap() = Some(percent.clamp(0.0, 100.0));
        self.shared.signal_wake();
    }

    pub fn pause(&self) {
        self.shared.paused.store(true, Ordering::Relaxed);
    }

    pub fn resume(&self) {
        self.shared.paused.store(false, Ordering::Relaxed);
    }

    pub fn seek(&self, sec: f64) {
        let clamped = if sec.is_finite() && sec > 0.0 { sec } else { 0.0 };
        {
            let mut target = self.shared.seek_mu.lock().unwrap();
            *target = clamped;
            // Hold the DAC in silent buffering before the ring is emptied, so the deliberate
            // refill after a seek is never counted or heard as an underrun.
            self.shared.rebuffering.store(true, Ordering::Release);
            self.shared.seek_pending.store(true, Ordering::Release);
        }
        self.shared.ended.store(false, Ordering::Relaxed);
        self.shared.ring.wake_all();
    }

    pub fn stop(&mut self) {
        self.shared.stop_requested.store(true, Ordering::Release);
        self.shared.ring.wake_all();
        self.shared.signal_wake();
        if let Some(handle) = self.engine_thread.take() {
            let _ = handle.join();
        }
        let mut meta = self.shared.meta_mu.lock().unwrap();
        meta.active = false;
    }

    pub fn state(&self) -> ExclusiveStateSnapshot {
        let mut snap = self.shared.meta_mu.lock().unwrap().clone();
        snap.paused = self.shared.paused.load(Ordering::Relaxed);
        snap.ended = self.shared.ended.load(Ordering::Relaxed);
        snap.device_lost = self.shared.device_lost.load(Ordering::Relaxed);
        snap.underruns = self.shared.underruns.load(Ordering::Relaxed);
        snap.gapless_transitions = self.shared.gapless_transitions.load(Ordering::Relaxed);
        let flowing =
            self.shared.clock_flowing.load(Ordering::Acquire) && !snap.paused && !snap.ended;
        snap.clock_flowing = flowing;

        if snap.output_sample_rate_hz > 0 {
            let rate = snap.output_sample_rate_hz as f64;
            let track_start = self.shared.track_start_abs.load(Ordering::Acquire);
            let audible = self.shared.frames_audible.load(Ordering::Acquire);
            let mut sec = if audible > track_start {
                (audible - track_start) as f64 / rate
            } else {
                0.0
            };
            if flowing {
                if let Some(sample_inst) = *self.shared.clock_sample_instant.lock().unwrap() {
                    let dt = sample_inst.elapsed().as_secs_f64();
                    if dt > 0.0 && dt < 0.25 {
                        sec += dt;
                    }
                }
            }
            if snap.duration_sec > 0.0 && sec > snap.duration_sec {
                sec = snap.duration_sec;
            }
            snap.current_time_sec = sec;
        }
        snap
    }
}

impl Drop for ExclusiveSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Opens the queued next file and checks it can continue in the same WASAPI stream (same rate
/// and channel layout; bit depth must fit the negotiated wire container).
fn open_staged_next(
    current: &AudioDecoder,
    shared: &Arc<SharedState>,
    wire_container_bits: u32,
    dsd_dop: bool,
) -> Option<(AudioDecoder, String, u64)> {
    // Generation is read under the slot lock so a concurrent set_next invalidates this result.
    let (next, generation) = {
        let mut slot = shared.next_track.lock().unwrap();
        let next = slot.take()?;
        (next, shared.next_generation.load(Ordering::Acquire))
    };
    let mut nd =
        AudioDecoder::open_with_dsd_mode(AudioSource::File(next.path.clone()), dsd_dop).ok()?;
    // Never switch transport mid-stream (PCM <-> DoP): the DAC would need to relock its mode.
    let compatible = nd.info.sample_rate == current.info.sample_rate
        && nd.info.channels == current.info.channels
        && nd.info.source_bits <= wire_container_bits
        && nd.info.is_dop == current.info.is_dop;
    if !compatible {
        return None;
    }
    if next.start_sec > 0.02 {
        nd.seek(next.start_sec);
    }
    Some((nd, next.path, generation))
}

fn run_engine_loop(
    shared: &Arc<SharedState>,
    mut wasapi: WasapiExclusive,
    mut decoder: AudioDecoder,
    dsd_dop: bool,
) {
    let sample_rate = decoder.info.sample_rate;
    let wire_bytes_per_sample = wasapi.wire_bytes_per_sample;
    let wire_block_align = wasapi.wire_block_align;
    let buffer_frames = wasapi.buffer_frames;
    let wire_container_bits = wasapi.output_container_bits;
    let capacity_frames = ring_capacity_frames(sample_rate, wire_block_align);
    // Buffer 0.75 s (at most a third of the ring) before starting the hardware clock, so a cold
    // decoder or slow stream never exposes startup gaps to the DAC.
    let startup_frames = ((sample_rate as u64 * 3) / 4)
        .min(capacity_frames / 3)
        .max(buffer_frames as u64 * 2);
    let startup_bytes = startup_frames as usize * wire_block_align;
    // After a seek or a starved ring, hold silent buffering until half a second is queued again.
    let resume_frames = ((sample_rate as u64) / 2)
        .min(capacity_frames / 4)
        .max(buffer_frames as u64 * 2);
    let resume_bytes = resume_frames as usize * wire_block_align;
    // Swap a staged gapless decoder while at least ~100 ms is still queued, so its first packet
    // decode and any disk read never meet an empty ring.
    let low_water_bytes = (wire_block_align * (buffer_frames as usize) * 3)
        .max(wire_block_align * (sample_rate as usize) / 10);

    let dec_shared = Arc::clone(shared);
    let decoder_thread = thread::Builder::new()
        .name("bitchord-symphonia-decode".to_string())
        .spawn(move || {
            // Keep the decoder ahead of the render thread even when the rest of the app is busy.
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
            }
            let mut wire_tmp: Vec<u8> = Vec::with_capacity(65536);
            let mut staged: Option<(AudioDecoder, String, u64)> = None;
            while !dec_shared.stop_requested.load(Ordering::Acquire) {
                // Release the silent buffering hold once enough audio is queued (or the track ended).
                if dec_shared.rebuffering.load(Ordering::Acquire)
                    && !dec_shared.seek_pending.load(Ordering::Acquire)
                    && (dec_shared.ring.available_read() >= resume_bytes
                        || dec_shared.ring.is_eof_marked())
                {
                    dec_shared.rebuffering.store(false, Ordering::Release);
                }

                if dec_shared.seek_pending.load(Ordering::Acquire) {
                    let target = {
                        let t = *dec_shared.seek_mu.lock().unwrap();
                        // Empty the ring and keep the render thread in its silent buffering hold
                        // while the decoder repositions and refills.
                        dec_shared.rebuffering.store(true, Ordering::Release);
                        dec_shared.ring.clear();
                        dec_shared.seek_pending.store(false, Ordering::Release);
                        t
                    };
                    let target_frames = decoder.seek(target);
                    let base = dec_shared.track_start_abs.load(Ordering::Acquire);
                    dec_shared
                        .frames_rendered
                        .store(base + target_frames, Ordering::Relaxed);
                    dec_shared
                        .frames_audible
                        .store(base + target_frames, Ordering::Release);
                    dec_shared.clock_flowing.store(false, Ordering::Release);
                    dec_shared.need_hw_anchor.store(true, Ordering::Release);
                    dec_shared.ended.store(false, Ordering::Release);
                    dec_shared.ring.mark_eof(false);
                    continue;
                }

                if let Some(next_decoder) = staged.take() {
                    // A replaced/cancelled queue invalidates whatever had been opened ahead of time.
                    if next_decoder.2 != dec_shared.next_generation.load(Ordering::Acquire) {
                        continue;
                    }
                    if dec_shared.ring.available_read() > low_water_bytes {
                        staged = Some(next_decoder);
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    let (mut next_decoder, next_path, _) = next_decoder;
                    // Continue the DoP marker alternation across the file boundary so the DAC
                    // never sees a repeated marker and keeps DSD mode locked.
                    if let Some(marker) = decoder.dop_next_marker() {
                        next_decoder.set_dop_next_marker(marker);
                    }
                    decoder = next_decoder;
                    // Frames of the old track still sitting in the ring will be rendered before the
                    // new track begins; that offset is the new track's start in the render clock.
                    // Clearing EOF first keeps the render thread from reporting a false track end
                    // if the ring drains while the swap is in flight.
                    dec_shared.ring.mark_eof(false);
                    let boundary = dec_shared.frames_rendered.load(Ordering::Relaxed)
                        + (dec_shared.ring.available_read() / wire_block_align) as u64;
                    dec_shared.track_start_abs.store(boundary, Ordering::Release);
                    dec_shared.ended.store(false, Ordering::Relaxed);
                    dec_shared
                        .gapless_transitions
                        .fetch_add(1, Ordering::Relaxed);
                    {
                        let mut meta = dec_shared.meta_mu.lock().unwrap();
                        meta.duration_sec = decoder.info.duration_sec;
                        meta.source_sample_rate_hz = decoder.info.sample_rate;
                        meta.source_bit_depth = decoder.info.source_bits;
                        meta.source_channels = decoder.info.channels;
                        meta.is_dsd = decoder.info.is_dsd;
                        meta.is_dop = decoder.info.is_dop;
                        meta.current_path = next_path;
                        meta.track_seq = meta.track_seq.saturating_add(1);
                    }
                    continue;
                }

                if dec_shared.ring.is_drained_and_eof() {
                    // A gapless next track queued after the track already ended wakes the pipeline.
                    if let Some(nd) = open_staged_next(
                        &decoder,
                        &dec_shared,
                        wire_container_bits,
                        dsd_dop,
                    ) {
                        staged = Some(nd);
                        continue;
                    }
                    thread::sleep(Duration::from_millis(15));
                    continue;
                }

                match decoder.decode_next_into_wire(&mut wire_tmp, wire_bytes_per_sample) {
                    Ok(DecodeStep::Frames {
                        aligned_start_frame,
                    }) => {
                        if let Some(aligned) = aligned_start_frame {
                            let base = dec_shared.track_start_abs.load(Ordering::Acquire);
                            dec_shared
                                .frames_rendered
                                .store(base + aligned, Ordering::Relaxed);
                            dec_shared
                                .frames_audible
                                .store(base + aligned, Ordering::Release);
                            dec_shared.need_hw_anchor.store(true, Ordering::Release);
                        }
                        if !wire_tmp.is_empty() {
                            dec_shared.ring.write(
                                &wire_tmp,
                                &dec_shared.stop_requested,
                                &dec_shared.seek_pending,
                            );
                        }
                    }
                    Ok(DecodeStep::Skip) => continue,
                    Ok(DecodeStep::Eof) => {
                        if staged.is_none() {
                            if let Some(nd) = open_staged_next(
                                &decoder,
                                &dec_shared,
                                wire_container_bits,
                                dsd_dop,
                            ) {
                                staged = Some(nd);
                                continue;
                            }
                        }
                        dec_shared.ring.mark_eof(true);
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(err) => {
                        {
                            let mut meta = dec_shared.meta_mu.lock().unwrap();
                            if meta.error.is_empty() {
                                meta.error = err;
                            }
                        }
                        dec_shared.ring.mark_eof(true);
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        })
        .ok();

    // Prefill a real cushion before starting the hardware clock; local files fill this in a few
    // milliseconds, streams while their first blocks decode. Give up waiting after 6 s so a very
    // slow source still starts with whatever it managed to buffer.
    let prefill_deadline = Instant::now() + Duration::from_secs(6);
    while !shared.stop_requested.load(Ordering::Acquire) {
        if shared.ring.available_read() >= startup_bytes
            || shared.ring.is_eof_marked()
            || Instant::now() >= prefill_deadline
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let _mmcss = MmcssGuard::enter_pro_audio();
    wasapi.prime_silence();

    if let Err(e) = unsafe { wasapi.client.Start() } {
        {
            let mut meta = shared.meta_mu.lock().unwrap();
            meta.error = friendly_error(e.code(), "Failed starting WASAPI Exclusive stream");
        }
        shared.stop_requested.store(true, Ordering::Release);
        shared.ring.wake_all();
        if let Some(t) = decoder_thread {
            let _ = t.join();
        }
        return;
    }

    let period_bytes = (buffer_frames as usize) * wire_block_align;
    let mut hw_anchor_set = false;
    let mut hw_anchor_dev_pos: u64 = 0;
    let mut hw_anchor_track_frames: u64 = 0;

    while !shared.stop_requested.load(Ordering::Acquire) {
        let wait_res = unsafe { WaitForSingleObject(wasapi.wake_event, 250) };
        if shared.stop_requested.load(Ordering::Acquire) {
            break;
        }
        if wait_res != WAIT_OBJECT_0 && wait_res != WAIT_TIMEOUT {
            break;
        }

        // Apply a pending hardware volume change on the WASAPI endpoint.
        if wasapi.volume_supported {
            let desired = *shared.volume_desired.lock().unwrap();
            if let Some(pct) = desired {
                if (pct - wasapi.volume_percent).abs() > 0.05 {
                    let ok = wasapi.apply_volume(pct);
                    let mut meta = shared.meta_mu.lock().unwrap();
                    meta.volume_percent = wasapi.volume_percent;
                    meta.volume_supported = ok && wasapi.volume_supported;
                }
            }
        }

        let out_ptr = match unsafe { wasapi.render_client.GetBuffer(buffer_frames) } {
            Ok(ptr) if !ptr.is_null() => ptr,
            Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                shared.device_lost.store(true, Ordering::Relaxed);
                shared.meta_mu.lock().unwrap().error =
                    "External audio device was disconnected".to_string();
                break;
            }
            _ => continue,
        };

        let out_slice = unsafe { std::slice::from_raw_parts_mut(out_ptr, period_bytes) };

        if shared.paused.load(Ordering::Relaxed)
            || shared.seek_pending.load(Ordering::Relaxed)
            || shared.rebuffering.load(Ordering::Acquire)
        {
            out_slice.fill(0);
            let _ = unsafe {
                wasapi
                    .render_client
                    .ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
            };
            shared.clock_flowing.store(false, Ordering::Release);
            hw_anchor_set = false;
            // End the buffering hold once a cushion is queued again (or the track ended).
            if shared.rebuffering.load(Ordering::Acquire)
                && !shared.seek_pending.load(Ordering::Relaxed)
                && !shared.paused.load(Ordering::Relaxed)
            {
                if shared.ring.available_read() >= resume_bytes || shared.ring.is_eof_marked() {
                    shared.rebuffering.store(false, Ordering::Release);
                } else {
                    // Nudge the decoder in case it was waiting for room that now exists.
                    shared.ring.wake_all();
                }
            }
            continue;
        }

        let got_bytes = shared.ring.read(out_slice);
        let got_frames = (got_bytes / wire_block_align) as u32;

        if got_frames == 0 && shared.ring.is_drained_and_eof() {
            out_slice.fill(0);
            let _ = unsafe {
                wasapi
                    .render_client
                    .ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
            };
            shared.clock_flowing.store(false, Ordering::Release);
            shared.ended.store(true, Ordering::Relaxed);
            continue;
        }

        if got_frames < buffer_frames && !shared.ring.is_drained_and_eof() {
            // The render callback asked for a full period but the pipeline ran dry. Count the
            // starvation once, then hold silent buffering until the ring has a cushion again
            // instead of limping through a burst of tiny gaps.
            shared.rebuffering.store(true, Ordering::Release);
            shared.underruns.fetch_add(1, Ordering::Relaxed);
        }

        let filled_bytes = (got_frames as usize) * wire_block_align;
        if filled_bytes < period_bytes {
            out_slice[filled_bytes..].fill(0);
        }

        let flags = if got_frames == 0 {
            AUDCLNT_BUFFERFLAGS_SILENT.0 as u32
        } else {
            0
        };
        if let Err(e) = unsafe { wasapi.render_client.ReleaseBuffer(buffer_frames, flags) } {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                shared.device_lost.store(true, Ordering::Relaxed);
                break;
            }
        }

        if got_frames > 0 {
            let submitted = shared
                .frames_rendered
                .fetch_add(got_frames as u64, Ordering::Relaxed)
                + (got_frames as u64);
            if shared.need_hw_anchor.swap(false, Ordering::Acquire) {
                hw_anchor_set = false;
            }

            if let (Some(ref clock), true) = (&wasapi.audio_clock, wasapi.clock_freq > 0) {
                let mut dev_pos: u64 = 0;
                if unsafe { clock.GetPosition(&mut dev_pos, None) }.is_ok() {
                    let now = Instant::now();
                    if !hw_anchor_set {
                        hw_anchor_set = true;
                        let preroll_dev = (((buffer_frames as f64) / (sample_rate as f64))
                            * (wasapi.clock_freq as f64))
                            as u64;
                        hw_anchor_dev_pos = dev_pos.saturating_add(preroll_dev);
                        hw_anchor_track_frames = shared.frames_audible.load(Ordering::Acquire);
                        shared.clock_flowing.store(false, Ordering::Release);
                    } else if dev_pos >= hw_anchor_dev_pos {
                        let played_delta = ((((dev_pos - hw_anchor_dev_pos) as f64)
                            * (sample_rate as f64))
                            / (wasapi.clock_freq as f64))
                            as u64;
                        let audible = submitted.min(hw_anchor_track_frames + played_delta);
                        shared.frames_audible.store(audible, Ordering::Release);
                        *shared.clock_sample_instant.lock().unwrap() = Some(now);
                        shared.clock_flowing.store(true, Ordering::Release);
                    }
                }
            } else {
                let min_base = shared.frames_audible.load(Ordering::Acquire);
                let fallback_audible = if submitted > (buffer_frames as u64) {
                    min_base.max(submitted - (buffer_frames as u64))
                } else {
                    min_base
                };
                shared
                    .frames_audible
                    .store(fallback_audible, Ordering::Release);
            }
        } else {
            shared.clock_flowing.store(false, Ordering::Release);
        }
    }

    let _ = unsafe { wasapi.client.Stop() };
    shared.stop_requested.store(true, Ordering::Release);
    shared.ring.wake_all();
    wasapi.signal_wake();
    if let Some(t) = decoder_thread {
        let _ = t.join();
    }
}
