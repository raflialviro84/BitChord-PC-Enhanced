mod decode;
mod device;
mod dsd;
mod http_source;
mod ring;
mod session;
mod wasapi;

use crate::decode::{AudioDecoder, AudioSource};
use crate::device::{enumerate_output_devices, OutputDeviceInfo};
use crate::session::{ExclusiveSession, ExclusiveStateSnapshot};
use napi::bindgen_prelude::{AsyncTask, Uint8Array};
use napi::{Env, Result as NapiResult, Task};
use napi_derive::napi;
use std::sync::{Mutex, OnceLock};

fn global_session() -> &'static Mutex<ExclusiveSession> {
    static SESSION: OnceLock<Mutex<ExclusiveSession>> = OnceLock::new();
    SESSION.get_or_init(|| Mutex::new(ExclusiveSession::new()))
}

#[napi(object)]
pub struct JsOutputDevice {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub enumerator: String,
    pub is_default: bool,
    pub is_external: bool,
    pub is_bluetooth: bool,
    pub default_sample_rate_hz: u32,
    pub default_channels: u32,
    pub default_bit_depth: u32,
}

impl From<OutputDeviceInfo> for JsOutputDevice {
    fn from(d: OutputDeviceInfo) -> Self {
        Self {
            id: d.id,
            name: d.name,
            kind: d.kind,
            enumerator: d.enumerator,
            is_default: d.is_default,
            is_external: d.is_external,
            is_bluetooth: d.is_bluetooth,
            default_sample_rate_hz: d.default_sample_rate_hz,
            default_channels: d.default_channels,
            default_bit_depth: d.default_bit_depth,
        }
    }
}

#[napi(object)]
pub struct JsExclusiveState {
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
    pub underruns: u32,
    pub gapless_transitions: u32,
    pub track_seq: u32,
    pub current_path: String,
    pub is_dsd: bool,
    pub is_dop: bool,
}

#[napi(object)]
pub struct JsDeviceFormat {
    pub sample_rate_hz: u32,
    pub bit_depth: u32,
    pub channels: u32,
}

impl From<ExclusiveStateSnapshot> for JsExclusiveState {
    fn from(s: ExclusiveStateSnapshot) -> Self {
        Self {
            active: s.active,
            paused: s.paused,
            ended: s.ended,
            device_lost: s.device_lost,
            clock_flowing: s.clock_flowing,
            device_id: s.device_id,
            device_name: s.device_name,
            current_time_sec: s.current_time_sec,
            duration_sec: s.duration_sec,
            source_sample_rate_hz: s.source_sample_rate_hz,
            source_bit_depth: s.source_bit_depth,
            source_channels: s.source_channels,
            output_sample_rate_hz: s.output_sample_rate_hz,
            output_bit_depth: s.output_bit_depth,
            output_container_bits: s.output_container_bits,
            buffer_frames: s.buffer_frames,
            latency_ms: s.latency_ms,
            error: s.error,
            volume_percent: s.volume_percent,
            volume_supported: s.volume_supported,
            underruns: s.underruns.min(u32::MAX as u64) as u32,
            gapless_transitions: s.gapless_transitions.min(u32::MAX as u64) as u32,
            track_seq: s.track_seq.min(u32::MAX as u64) as u32,
            current_path: s.current_path,
            is_dsd: s.is_dsd,
            is_dop: s.is_dop,
        }
    }
}

#[napi(object)]
pub struct JsStartOptions {
    pub path: Option<String>,
    pub bytes: Option<Uint8Array>,
    pub device_id: Option<String>,
    pub start_sec: Option<f64>,
    pub paused: Option<bool>,
    /// True: send DSF/DFF as native DoP (DAC decodes DSD); false: decode to PCM. Default true.
    pub dsd_dop: Option<bool>,
    /// Initial DAC hardware volume (0..100 %), applied before WASAPI Start() to prevent spikes.
    pub volume_percent: Option<f64>,
}

#[napi(object)]
pub struct JsStartResult {
    pub ok: bool,
    pub error: String,
    pub state: JsExclusiveState,
}

#[napi(object)]
pub struct JsAudioProbe {
    pub ok: bool,
    pub error: String,
    pub sample_rate_hz: u32,
    pub bit_depth: u32,
    pub channels: u32,
    pub duration_sec: f64,
    pub is_dsd: bool,
}

/// Reads native container/codec parameters of a local audio file without playing it.
#[napi]
pub fn probe_file(path: String) -> JsAudioProbe {
    match AudioDecoder::open(AudioSource::File(path)) {
        Ok(decoder) => JsAudioProbe {
            ok: true,
            error: String::new(),
            sample_rate_hz: decoder.info.sample_rate,
            bit_depth: decoder.info.source_bits,
            channels: decoder.info.channels,
            duration_sec: decoder.info.duration_sec,
            is_dsd: decoder.info.is_dsd,
        },
        Err(error) => JsAudioProbe {
            ok: false,
            error,
            sample_rate_hz: 0,
            bit_depth: 0,
            channels: 0,
            duration_sec: 0.0,
            is_dsd: false,
        },
    }
}

#[napi]
pub fn list_devices() -> Vec<JsOutputDevice> {
    enumerate_output_devices()
        .into_iter()
        .map(JsOutputDevice::from)
        .collect()
}

fn run_start(
    path: String,
    bytes: Vec<u8>,
    device_id: String,
    start_sec: f64,
    paused: bool,
    dsd_dop: bool,
    volume_percent: Option<f64>,
) -> (bool, String, ExclusiveStateSnapshot) {
    let mut session = global_session().lock().unwrap();
    match session.start(
        path,
        bytes,
        device_id,
        start_sec,
        paused,
        dsd_dop,
        volume_percent,
    ) {
        Ok(()) => (true, String::new(), session.state()),
        Err(err) => (false, err, session.state()),
    }
}

#[napi]
pub fn start(options: JsStartOptions) -> JsStartResult {
    let path = options.path.unwrap_or_default();
    let bytes = options.bytes.map(|b| b.to_vec()).unwrap_or_default();
    let device_id = options.device_id.unwrap_or_default();
    let start_sec = options.start_sec.unwrap_or(0.0);
    let paused = options.paused.unwrap_or(false);
    let dsd_dop = options.dsd_dop.unwrap_or(true);
    let volume_percent = options.volume_percent;

    let (ok, error, state) = run_start(
        path,
        bytes,
        device_id,
        start_sec,
        paused,
        dsd_dop,
        volume_percent,
    );
    JsStartResult {
        ok,
        error,
        state: JsExclusiveState::from(state),
    }
}

pub struct StartTask {
    path: String,
    bytes: Vec<u8>,
    device_id: String,
    start_sec: f64,
    paused: bool,
    dsd_dop: bool,
    volume_percent: Option<f64>,
}

impl Task for StartTask {
    type Output = (bool, String, ExclusiveStateSnapshot);
    type JsValue = JsStartResult;

    fn compute(&mut self) -> NapiResult<Self::Output> {
        let path = std::mem::take(&mut self.path);
        let bytes = std::mem::take(&mut self.bytes);
        let device_id = std::mem::take(&mut self.device_id);
        Ok(run_start(
            path,
            bytes,
            device_id,
            self.start_sec,
            self.paused,
            self.dsd_dop,
            self.volume_percent,
        ))
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> NapiResult<Self::JsValue> {
        Ok(JsStartResult {
            ok: output.0,
            error: output.1,
            state: JsExclusiveState::from(output.2),
        })
    }
}

#[napi]
pub fn start_async(options: JsStartOptions) -> AsyncTask<StartTask> {
    let task = StartTask {
        path: options.path.unwrap_or_default(),
        bytes: options.bytes.map(|b| b.to_vec()).unwrap_or_default(),
        device_id: options.device_id.unwrap_or_default(),
        start_sec: options.start_sec.unwrap_or(0.0),
        paused: options.paused.unwrap_or(false),
        dsd_dop: options.dsd_dop.unwrap_or(true),
        volume_percent: options.volume_percent,
    };
    AsyncTask::new(task)
}

pub struct StopTask;

impl Task for StopTask {
    type Output = ();
    type JsValue = ();

    fn compute(&mut self) -> NapiResult<Self::Output> {
        global_session().lock().unwrap().stop();
        Ok(())
    }

    fn resolve(&mut self, _env: Env, _output: Self::Output) -> NapiResult<Self::JsValue> {
        Ok(())
    }
}

#[napi]
pub fn stop_async() -> AsyncTask<StopTask> {
    AsyncTask::new(StopTask)
}

#[napi]
pub fn pause() {
    global_session().lock().unwrap().pause();
}

#[napi]
pub fn resume() {
    global_session().lock().unwrap().resume();
}

#[napi]
pub fn seek(sec: f64) {
    global_session().lock().unwrap().seek(sec);
}

#[napi]
pub fn stop() {
    global_session().lock().unwrap().stop();
}

#[napi]
pub fn get_state() -> JsExclusiveState {
    let state = global_session().lock().unwrap().state();
    JsExclusiveState::from(state)
}

/// Queues the next local file for seamless gapless continuation in the same WASAPI stream.
/// Empty path cancels a previously queued track.
#[napi]
pub fn set_next(path: String, start_sec: Option<f64>) {
    global_session()
        .lock()
        .unwrap()
        .set_next(path, start_sec.unwrap_or(0.0));
}

/// Sets the DAC endpoint's hardware volume in percent (0..100).
#[napi]
pub fn set_volume(percent: f64) {
    global_session().lock().unwrap().set_volume(percent);
}

/// Lists PCM formats the endpoint accepts in WASAPI Exclusive mode.
#[napi]
pub fn probe_device_formats(device_id: String) -> Vec<JsDeviceFormat> {
    wasapi::probe_device_formats(&device_id)
        .into_iter()
        .map(|f| JsDeviceFormat {
            sample_rate_hz: f.sample_rate_hz,
            bit_depth: f.bit_depth,
            channels: f.channels,
        })
        .collect()
}
