use crate::http_source::LoopbackHttpSource;
use std::fs::File;
use std::io::Cursor;
use std::path::Path;
use symphonia::core::audio::AudioBufferRef;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_ALAC, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

pub enum AudioSource {
    File(String),
    Memory(Vec<u8>),
    Http(String),
}

#[derive(Clone, Debug)]
pub struct StreamInfo {
    pub sample_rate: u32,
    pub channels: u32,
    pub source_bits: u32,
    pub duration_sec: f64,
}

pub enum DecodeStep {
    Frames {
        aligned_start_frame: Option<u64>,
    },
    Skip,
    Eof,
}

pub struct AudioDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    time_base: TimeBase,
    pub info: StreamInfo,
    skip_until_frame: Option<u64>,
    need_align_after_seek: bool,
    cur_frame_cursor: u64,
    first_packet_aligned: bool,
}

fn parse_alac_cookie(extra: &[u8]) -> Option<(u32, u32, u32)> {
    if extra.len() != 24 && extra.len() != 48 {
        return None;
    }
    let bit_depth = extra[5] as u32;
    let channels = extra[9] as u32;
    let sample_rate = u32::from_be_bytes([extra[20], extra[21], extra[22], extra[23]]);
    Some((sample_rate, channels, bit_depth))
}

impl AudioDecoder {
    pub fn open(source: AudioSource) -> Result<Self, String> {
        let mut hint = Hint::new();
        let media_source: Box<dyn MediaSource> = match source {
            AudioSource::Memory(bytes) => Box::new(Cursor::new(bytes)),
            AudioSource::Http(url) => Box::new(LoopbackHttpSource::open(&url)?),
            AudioSource::File(path) => {
                if let Some(ext) = Path::new(&path).extension().and_then(|e| e.to_str()) {
                    hint.with_extension(ext);
                }
                let file = File::open(&path)
                    .map_err(|e| format!("Failed to open audio file: {e}"))?;
                Box::new(file)
            }
        };

        let mss = MediaSourceStream::new(media_source, Default::default());
        let format_opts = FormatOptions {
            enable_gapless: true,
            ..Default::default()
        };
        let meta_opts = MetadataOptions::default();

        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &format_opts, &meta_opts)
            .map_err(|e| format!("Unsupported or unreadable audio stream ({e})"))?;

        let format = probed.format;

        let track = format
            .default_track()
            .filter(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .or_else(|| {
                format
                    .tracks()
                    .iter()
                    .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            })
            .ok_or_else(|| "No supported audio track found in stream".to_string())?;

        let track_id = track.id;
        let params = track.codec_params.clone();

        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| format!("No native Rust decoder available for this codec ({e})"))?;

        let mut sample_rate = params.sample_rate.unwrap_or(0);
        let mut channels = params.channels.map(|c| c.count() as u32).unwrap_or(0);
        let mut source_bits = params.bits_per_sample.unwrap_or(0);

        if params.codec == CODEC_TYPE_ALAC {
            if let Some(extra) = params.extra_data.as_deref() {
                if let Some((sr, ch, bd)) = parse_alac_cookie(extra) {
                    if sample_rate == 0 {
                        sample_rate = sr;
                    }
                    if channels == 0 {
                        channels = ch;
                    }
                    if source_bits == 0 {
                        source_bits = bd;
                    }
                }
            }
        }

        if sample_rate == 0 || channels == 0 {
            return Err("Audio stream is missing sample rate or channel count".to_string());
        }

        if source_bits == 0 {
            source_bits = 16;
        }

        let time_base = params
            .time_base
            .unwrap_or_else(|| TimeBase::new(1, sample_rate));

        let duration_sec = match params.n_frames {
            Some(n_frames) if n_frames > 0 => {
                let t = time_base.calc_time(n_frames);
                (t.seconds as f64) + t.frac
            }
            _ => 0.0,
        };

        Ok(Self {
            format,
            decoder,
            track_id,
            time_base,
            info: StreamInfo {
                sample_rate,
                channels,
                source_bits,
                duration_sec,
            },
            skip_until_frame: None,
            need_align_after_seek: false,
            cur_frame_cursor: 0,
            first_packet_aligned: false,
        })
    }

    pub fn ts_to_frame(&self, ts: u64) -> u64 {
        if self.time_base.numer == 1 && self.time_base.denom == self.info.sample_rate {
            ts
        } else {
            let t = self.time_base.calc_time(ts);
            let sec = (t.seconds as f64) + t.frac;
            (sec * (self.info.sample_rate as f64)).round().max(0.0) as u64
        }
    }

    pub fn seek(&mut self, target_sec: f64) -> u64 {
        let clamped = target_sec.max(0.0);
        let target_frame = (clamped * (self.info.sample_rate as f64)).round() as u64;

        let res = self.format.seek(
            SeekMode::Coarse,
            SeekTo::Time {
                time: Time::from(clamped),
                track_id: Some(self.track_id),
            },
        );
        self.decoder.reset();

        match res {
            Ok(seeked) => {
                let actual_frame = self.ts_to_frame(seeked.actual_ts);
                self.cur_frame_cursor = actual_frame;
                if clamped > 0.02 && target_frame > actual_frame {
                    self.skip_until_frame = Some(target_frame);
                } else {
                    self.skip_until_frame = None;
                }
                self.need_align_after_seek = true;
                self.first_packet_aligned = true;
                target_frame
            }
            Err(_) => {
                self.skip_until_frame = None;
                self.need_align_after_seek = false;
                self.cur_frame_cursor
            }
        }
    }

    pub fn decode_next_into_wire(
        &mut self,
        dst: &mut Vec<u8>,
        wire_bytes_per_sample: usize,
    ) -> Result<DecodeStep, String> {
        dst.clear();

        let packet = loop {
            match self.format.next_packet() {
                Ok(p) => {
                    if p.track_id() != self.track_id {
                        continue;
                    }
                    break p;
                }
                Err(SymphError::IoError(ref e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(DecodeStep::Eof);
                }
                Err(SymphError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(_) => return Ok(DecodeStep::Eof),
            }
        };

        let pkt_frame_start = self.ts_to_frame(packet.ts());
        let trim_start = packet.trim_start() as usize;
        let trim_end = packet.trim_end() as usize;

        let audio_buf = match self.decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphError::DecodeError(_)) => return Ok(DecodeStep::Skip),
            Err(SymphError::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                return Ok(DecodeStep::Eof);
            }
            Err(SymphError::ResetRequired) => {
                self.decoder.reset();
                return Ok(DecodeStep::Skip);
            }
            Err(e) => return Err(format!("Native audio decode failed: {e}")),
        };

        let spec = *audio_buf.spec();
        if spec.rate != self.info.sample_rate {
            return Err("Decoder sample rate changed mid-stream; refusing hidden resampling".to_string());
        }

        let total_frames = audio_buf.frames();
        if total_frames == 0 {
            return Ok(DecodeStep::Skip);
        }

        let mut start = trim_start.min(total_frames);
        let end = total_frames.saturating_sub(trim_end).max(start);
        let valid_frames = end - start;
        if valid_frames == 0 {
            return Ok(DecodeStep::Skip);
        }

        let mut aligned_start_frame = None;
        if let Some(target_frame) = self.skip_until_frame {
            let pkt_end_frame = pkt_frame_start + (valid_frames as u64);
            if pkt_end_frame <= target_frame {
                self.cur_frame_cursor = pkt_end_frame;
                return Ok(DecodeStep::Skip);
            }
            if pkt_frame_start < target_frame {
                let extra_skip = (target_frame - pkt_frame_start) as usize;
                start = (start + extra_skip).min(end);
                aligned_start_frame = Some(target_frame);
            } else {
                aligned_start_frame = Some(pkt_frame_start);
            }
            self.skip_until_frame = None;
            self.need_align_after_seek = false;
        } else if self.need_align_after_seek {
            aligned_start_frame = Some(pkt_frame_start);
            self.need_align_after_seek = false;
        } else if !self.first_packet_aligned {
            self.first_packet_aligned = true;
            if pkt_frame_start > 0 && pkt_frame_start < (self.info.sample_rate as u64) * 5 {
                aligned_start_frame = Some(pkt_frame_start);
            }
        }

        let out_frames = end - start;
        if out_frames == 0 {
            return Ok(DecodeStep::Skip);
        }

        let channels = (self.info.channels as usize).min(spec.channels.count());
        encode_audio_buffer_to_wire(&audio_buf, start, end, channels, wire_bytes_per_sample, dst);
        self.cur_frame_cursor = pkt_frame_start + (valid_frames as u64);

        Ok(DecodeStep::Frames {
            aligned_start_frame,
        })
    }
}

#[inline(always)]
fn push_left_aligned_i32(dst: &mut Vec<u8>, sample: i32, wire_bytes: usize) {
    let b = (sample as u32).to_le_bytes();
    match wire_bytes {
        4 => dst.extend_from_slice(&b),
        3 => dst.extend_from_slice(&[b[1], b[2], b[3]]),
        2 => dst.extend_from_slice(&[b[2], b[3]]),
        _ => dst.extend_from_slice(&b),
    }
}

/// Bit-exact interleaving and wire packing from Symphonia's planar AudioBufferRef
/// into WASAPI's left-aligned signed little-endian integer PCM wire format.
pub fn encode_audio_buffer_to_wire(
    buf: &AudioBufferRef<'_>,
    start_frame: usize,
    end_frame: usize,
    channels: usize,
    wire_bytes: usize,
    dst: &mut Vec<u8>,
) {
    let frames = end_frame.saturating_sub(start_frame);
    dst.reserve(frames * channels * wire_bytes);

    match buf {
        AudioBufferRef::S32(b) => {
            let planes = b.planes();
            let ch_planes = planes.planes();
            for f in start_frame..end_frame {
                for ch in 0..channels {
                    push_left_aligned_i32(dst, ch_planes[ch][f], wire_bytes);
                }
            }
        }
        AudioBufferRef::S24(b) => {
            let planes = b.planes();
            let ch_planes = planes.planes();
            for f in start_frame..end_frame {
                for ch in 0..channels {
                    push_left_aligned_i32(dst, ch_planes[ch][f].inner() << 8, wire_bytes);
                }
            }
        }
        AudioBufferRef::S16(b) => {
            let planes = b.planes();
            let ch_planes = planes.planes();
            for f in start_frame..end_frame {
                for ch in 0..channels {
                    push_left_aligned_i32(dst, (ch_planes[ch][f] as i32) << 16, wire_bytes);
                }
            }
        }
        AudioBufferRef::S8(b) => {
            let planes = b.planes();
            let ch_planes = planes.planes();
            for f in start_frame..end_frame {
                for ch in 0..channels {
                    push_left_aligned_i32(dst, (ch_planes[ch][f] as i32) << 24, wire_bytes);
                }
            }
        }
        AudioBufferRef::U32(b) => {
            let planes = b.planes();
            let ch_planes = planes.planes();
            for f in start_frame..end_frame {
                for ch in 0..channels {
                    let v = ch_planes[ch][f].wrapping_sub(0x8000_0000) as i32;
                    push_left_aligned_i32(dst, v, wire_bytes);
                }
            }
        }
        AudioBufferRef::U24(b) => {
            let planes = b.planes();
            let ch_planes = planes.planes();
            for f in start_frame..end_frame {
                for ch in 0..channels {
                    let v = (ch_planes[ch][f].inner().wrapping_sub(0x0080_0000) as i32) << 8;
                    push_left_aligned_i32(dst, v, wire_bytes);
                }
            }
        }
        AudioBufferRef::U16(b) => {
            let planes = b.planes();
            let ch_planes = planes.planes();
            for f in start_frame..end_frame {
                for ch in 0..channels {
                    let v = (ch_planes[ch][f].wrapping_sub(0x8000) as i16 as i32) << 16;
                    push_left_aligned_i32(dst, v, wire_bytes);
                }
            }
        }
        AudioBufferRef::U8(b) => {
            let planes = b.planes();
            let ch_planes = planes.planes();
            for f in start_frame..end_frame {
                for ch in 0..channels {
                    let v = (ch_planes[ch][f].wrapping_sub(0x80) as i8 as i32) << 24;
                    push_left_aligned_i32(dst, v, wire_bytes);
                }
            }
        }
        AudioBufferRef::F32(b) => {
            let planes = b.planes();
            let ch_planes = planes.planes();
            for f in start_frame..end_frame {
                for ch in 0..channels {
                    let clamped = ch_planes[ch][f].clamp(-1.0, 1.0) as f64;
                    let v = (clamped * 2_147_483_647.0).round() as i32;
                    push_left_aligned_i32(dst, v, wire_bytes);
                }
            }
        }
        AudioBufferRef::F64(b) => {
            let planes = b.planes();
            let ch_planes = planes.planes();
            for f in start_frame..end_frame {
                for ch in 0..channels {
                    let clamped = ch_planes[ch][f].clamp(-1.0, 1.0);
                    let v = (clamped * 2_147_483_647.0).round() as i32;
                    push_left_aligned_i32(dst, v, wire_bytes);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_exact_wire_packing() {
        // 16-bit FLAC sample 0x1234 is stored by Symphonia as 0x1234_0000 in i32.
        let mut out16 = Vec::new();
        push_left_aligned_i32(&mut out16, 0x1234_0000u32 as i32, 2);
        assert_eq!(out16, [0x34, 0x12]);

        let mut out32 = Vec::new();
        push_left_aligned_i32(&mut out32, 0x1234_0000u32 as i32, 4);
        assert_eq!(out32, [0x00, 0x00, 0x34, 0x12]);

        // 24-bit FLAC sample 0x123456 is stored as 0x1234_5600 in i32.
        let mut out24 = Vec::new();
        push_left_aligned_i32(&mut out24, 0x1234_5600u32 as i32, 3);
        assert_eq!(out24, [0x56, 0x34, 0x12]);
    }
}
