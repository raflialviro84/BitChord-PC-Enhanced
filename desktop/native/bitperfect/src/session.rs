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
use windows::Win32::System::Threading::{SetEvent, WaitForSingleObject};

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
}

struct SharedState {
    ring: PcmRingBuffer,
    stop_requested: AtomicBool,
    paused: AtomicBool,
    ended: AtomicBool,
    device_lost: AtomicBool,
    frames_rendered: AtomicU64,
    frames_audible: AtomicU64,
    clock_flowing: AtomicBool,
    need_hw_anchor: AtomicBool,
    clock_sample_instant: Mutex<Option<Instant>>,
    seek_mu: Mutex<f64>,
    seek_pending: AtomicBool,
    meta_mu: Mutex<ExclusiveStateSnapshot>,
    wake_handle: Mutex<isize>,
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
            clock_flowing: AtomicBool::new(false),
            need_hw_anchor: AtomicBool::new(true),
            clock_sample_instant: Mutex::new(None),
            seek_mu: Mutex::new(0.0),
            seek_pending: AtomicBool::new(false),
            meta_mu: Mutex::new(ExclusiveStateSnapshot::default()),
            wake_handle: Mutex::new(0),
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
    ) -> Result<(), String> {
        self.stop();

        let shared = &self.shared;
        shared.paused.store(start_paused, Ordering::Relaxed);
        shared.ended.store(false, Ordering::Relaxed);
        shared.device_lost.store(false, Ordering::Relaxed);
        shared.stop_requested.store(false, Ordering::Relaxed);
        shared.seek_pending.store(false, Ordering::Relaxed);
        shared.frames_rendered.store(0, Ordering::Relaxed);
        shared.frames_audible.store(0, Ordering::Relaxed);
        shared.clock_flowing.store(false, Ordering::Relaxed);
        shared.need_hw_anchor.store(true, Ordering::Relaxed);
        *shared.clock_sample_instant.lock().unwrap() = None;
        *shared.meta_mu.lock().unwrap() = ExclusiveStateSnapshot::default();
        *shared.wake_handle.lock().unwrap() = 0;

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

                let mut decoder = match AudioDecoder::open(source) {
                    Ok(d) => d,
                    Err(e) => {
                        finish_init(Err(e));
                        return;
                    }
                };

                let info = decoder.info.clone();
                if start_sec > 0.02 {
                    let target_frames = decoder.seek(start_sec);
                    shared_bg
                        .frames_rendered
                        .store(target_frames, Ordering::Relaxed);
                    shared_bg
                        .frames_audible
                        .store(target_frames, Ordering::Release);
                    shared_bg.clock_flowing.store(false, Ordering::Release);
                    shared_bg.need_hw_anchor.store(true, Ordering::Release);
                }

                let device = match open_output_device(&requested_device_id) {
                    Ok(d) => d,
                    Err(e) => {
                        finish_init(Err(e));
                        return;
                    }
                };
                let (dev_id, dev_name) = read_device_id_and_name(&device);

                let wasapi = match WasapiExclusive::open(
                    &device,
                    info.sample_rate,
                    info.channels,
                    info.source_bits,
                ) {
                    Ok(w) => w,
                    Err(e) => {
                        finish_init(Err(e));
                        return;
                    }
                };

                *shared_bg.wake_handle.lock().unwrap() = wasapi.wake_event.0 as isize;

                // 3-second wire-format ring buffer so decoder absorbs CDN jitter ahead of hardware callbacks.
                let wire_frame_bytes = wasapi.wire_block_align;
                shared_bg
                    .ring
                    .reset(wire_frame_bytes * (info.sample_rate as usize) * 3);

                {
                    let mut meta = shared_bg.meta_mu.lock().unwrap();
                    meta.active = true;
                    meta.device_id = dev_id;
                    meta.device_name = dev_name;
                    meta.duration_sec = info.duration_sec;
                    meta.source_sample_rate_hz = info.sample_rate;
                    meta.source_bit_depth = info.source_bits;
                    meta.source_channels = info.channels;
                    meta.output_sample_rate_hz = info.sample_rate;
                    meta.output_bit_depth = wasapi.output_valid_bits;
                    meta.output_container_bits = wasapi.output_container_bits;
                    meta.buffer_frames = wasapi.buffer_frames;
                    meta.latency_ms =
                        ((wasapi.buffer_frames as f64) * 1000.0) / (info.sample_rate as f64);
                }

                finish_init(Ok(()));

                run_engine_loop(&shared_bg, wasapi, decoder);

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
        let flowing =
            self.shared.clock_flowing.load(Ordering::Acquire) && !snap.paused && !snap.ended;
        snap.clock_flowing = flowing;

        if snap.output_sample_rate_hz > 0 {
            let mut sec = (self.shared.frames_audible.load(Ordering::Acquire) as f64)
                / (snap.output_sample_rate_hz as f64);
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

fn run_engine_loop(
    shared: &Arc<SharedState>,
    wasapi: WasapiExclusive,
    mut decoder: AudioDecoder,
) {
    let sample_rate = decoder.info.sample_rate;
    let wire_bytes_per_sample = wasapi.wire_bytes_per_sample;
    let wire_block_align = wasapi.wire_block_align;
    let buffer_frames = wasapi.buffer_frames;

    let dec_shared = Arc::clone(shared);
    let decoder_thread = thread::Builder::new()
        .name("bitchord-symphonia-decode".to_string())
        .spawn(move || {
            let mut wire_tmp: Vec<u8> = Vec::with_capacity(65536);
            while !dec_shared.stop_requested.load(Ordering::Acquire) {
                if dec_shared.seek_pending.load(Ordering::Acquire) {
                    let target = {
                        let t = *dec_shared.seek_mu.lock().unwrap();
                        dec_shared.seek_pending.store(false, Ordering::Release);
                        t
                    };
                    dec_shared.ring.clear();
                    let target_frames = decoder.seek(target);
                    dec_shared
                        .frames_rendered
                        .store(target_frames, Ordering::Relaxed);
                    dec_shared
                        .frames_audible
                        .store(target_frames, Ordering::Release);
                    dec_shared.clock_flowing.store(false, Ordering::Release);
                    dec_shared.need_hw_anchor.store(true, Ordering::Release);
                }

                if dec_shared.ring.is_drained_and_eof() {
                    thread::sleep(Duration::from_millis(15));
                    continue;
                }

                match decoder.decode_next_into_wire(&mut wire_tmp, wire_bytes_per_sample) {
                    Ok(DecodeStep::Frames {
                        aligned_start_frame,
                    }) => {
                        if let Some(aligned) = aligned_start_frame {
                            dec_shared.frames_rendered.store(aligned, Ordering::Relaxed);
                            dec_shared.frames_audible.store(aligned, Ordering::Release);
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

    // Prefill 2 device buffers or 0.25s before starting the hardware clock.
    let min_prefill = (wire_block_align * (buffer_frames as usize) * 2)
        .min(wire_block_align * ((sample_rate as usize) / 4));
    for _ in 0..400 {
        if shared.stop_requested.load(Ordering::Relaxed) {
            break;
        }
        if shared.ring.available_read() >= min_prefill || shared.ring.is_drained_and_eof() {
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

        if shared.paused.load(Ordering::Relaxed) || shared.seek_pending.load(Ordering::Relaxed) {
            out_slice.fill(0);
            let _ = unsafe {
                wasapi
                    .render_client
                    .ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
            };
            shared.clock_flowing.store(false, Ordering::Release);
            hw_anchor_set = false;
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
