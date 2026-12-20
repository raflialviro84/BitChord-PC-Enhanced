use crate::decode::{push_left_aligned_i32, DecodeStep, StreamInfo};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

/// Bits read from the DSD stream per channel per decode call. Must be a multiple of every
/// supported decimation factor (16, 32, 64, 128).
const DFF_CHUNK_BITS: usize = 32768;
/// FIR taps used for the DSD -> PCM low-pass before decimation.
const TAPS_LEN: usize = 384;
/// Maximum PCM frames returned per wire submission.
const MAX_OUT_FRAMES: usize = 4096;
/// DoP marker bytes, alternating every 24-bit sample frame (both channels share a frame's marker).
pub const DOP_MARKER_A: u8 = 0x05;
pub const DOP_MARKER_B: u8 = 0xFA;

/// Packs temporal-order DSD bits into 16-bit words per channel (first bit -> bit 15), one word
/// per DoP frame. The marker byte is added at wire-emission time so gapless swaps can keep its
/// alternation continuous across files.
fn pack_dop_words(bits: &[Vec<f32>], nbits: usize, channels: usize) -> Vec<i32> {
    let frames = nbits / 16;
    let mut out = vec![0i32; frames * channels];
    for c in 0..channels.min(bits.len()) {
        let src = &bits[c];
        for f in 0..frames {
            let base = f * 16;
            let mut word = 0i32;
            for j in 0..16 {
                if src[base + j] > 0.0 {
                    word |= 1 << (15 - j);
                }
            }
            out[f * channels + c] = word;
        }
    }
    out
}

/// Writes one channel of a DoP frame: 16 MSB bits of DSD payload, then the marker byte in the
/// low byte of the 24-bit sample. `wire_bytes` is the container (3 = 24-bit, 4 = 32-bit).
fn push_dop_sample(dst: &mut Vec<u8>, word16: i32, marker: u8, wire_bytes: usize) {
    let sample24 = (word16 << 8) | (marker as i32);
    push_left_aligned_i32(dst, sample24 << 8, wire_bytes);
}

fn make_taps(decim: usize, dsd_rate: u32) -> Vec<f32> {
    // Keep everything up to 30 kHz (or 90% of the output Nyquist when the output rate is lower),
    // and push the DSD noise-shaping above the audio band down.
    let out_nyquist = (dsd_rate as f64) / (2.0 * decim as f64);
    let cutoff_hz = 30_000.0f64.min(0.90 * out_nyquist);
    let fc = (cutoff_hz / (dsd_rate as f64)).min(0.45 / decim as f64);
    let n = TAPS_LEN;
    let mid = (n - 1) as f64 / 2.0;
    let mut h = vec![0.0f64; n];
    let mut sum = 0.0;
    for k in 0..n {
        let x = k as f64 - mid;
        let sinc = if x.abs() < 1e-9 {
            1.0
        } else {
            let a = std::f64::consts::PI * 2.0 * fc * x;
            a.sin() / a
        };
        let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * k as f64 / (n - 1) as f64).cos()
            + 0.08 * (4.0 * std::f64::consts::PI * k as f64 / (n - 1) as f64).cos();
        h[k] = 2.0 * fc * sinc * w;
        sum += h[k];
    }
    if sum.abs() > 1e-12 {
        for v in &mut h {
            *v /= sum;
        }
    }
    h.iter().map(|v| *v as f32).collect()
}

/// Windowed-sinc FIR low-pass + decimation for one channel of +/-1.0 DSD samples.
/// `tail` holds the previous `taps.len() - 1` input samples and is updated in place.
fn fir_decimate(taps: &[f32], decim: usize, tail: &mut [f32], input: &[f32]) -> Vec<i32> {
    let taps_len = taps.len();
    let hist = taps_len - 1;
    let usable = (input.len() / decim) * decim;
    let out_frames = usable / decim;
    let mut out = vec![0i32; out_frames];
    if out_frames == 0 {
        return out;
    }
    // 8388607 = 2^23 - 1, so the result is a signed 24-bit sample.
    const FULL_SCALE: f32 = 8_388_607.0;
    let mut seq: Vec<f32> = Vec::with_capacity(hist + usable);
    seq.extend_from_slice(tail);
    seq.extend_from_slice(&input[..usable]);
    for (m, slot) in out.iter_mut().enumerate() {
        let end = hist + m * decim + (decim - 1);
        let window = &seq[end + 1 - taps_len..=end];
        let mut acc = 0.0f32;
        for k in 0..taps_len {
            acc += taps[k] * window[taps_len - 1 - k];
        }
        let v = (acc * FULL_SCALE).round();
        *slot = v.max(-8_388_608.0).min(FULL_SCALE) as i32;
    }
    if seq.len() >= hist {
        tail.copy_from_slice(&seq[seq.len() - hist..]);
    }
    out
}

fn read_exact_or_eof(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn read_u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn read_u64_le(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

fn read_u32_be(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn read_u64_be(b: &[u8]) -> u64 {
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

pub struct DsdReader {
    file: File,
    data_start: u64,
    data_len: u64,
    bytes_remaining: u64,
    channels: usize,
    dsd_rate: u32,
    /// DSF: block-interleaved and LSB-first. DFF: byte-interleaved and MSB-first.
    dsf_layout: bool,
    lsb_first: bool,
    block_size: usize,
    total_bits: u64,
    decim: usize,
    pcm_rate: u32,
    /// True: raw DSD passthrough in DoP frames (DAC decodes DSD). False: FIR-decimate to PCM.
    dop: bool,
    dop_next_marker: u8,
    taps: Vec<f32>,
    tail: Vec<Vec<f32>>,
    pending: Vec<i32>,
    pending_frames: usize,
    pending_read: usize,
    skip_out_frames: u64,
    aligned_after_seek: Option<u64>,
    read_done: bool,
}

impl DsdReader {
    pub fn open(path: &str, dop: bool) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|e| format!("Failed to open DSD file: {e}"))?;
        let mut magic = [0u8; 4];
        file.read_exact(&mut magic)
            .map_err(|e| format!("Failed to read DSD header: {e}"))?;

        if &magic == b"DSD " {
            Self::open_dsf(file, dop)
        } else if &magic == b"FRM8" {
            Self::open_dff(file, dop)
        } else {
            Err("Unsupported or unreadable audio stream (not a DSF/DFF DSD file)".to_string())
        }
    }

    fn open_dsf(mut file: File, dop: bool) -> Result<Self, String> {
        let mut hdr = [0u8; 76];
        file.seek(SeekFrom::Start(4)).ok();
        if read_exact_or_eof(&mut file, &mut hdr).map_err(|e| e.to_string())? < 76 {
            return Err("Truncated DSF header".to_string());
        }
        // hdr[0..] is file bytes 4..
        let _chunk_size = read_u64_le(&hdr[0..8]);
        let fmt_id = &hdr[24..28];
        if fmt_id != b"fmt " {
            return Err("DSF file is missing its fmt chunk".to_string());
        }
        let channels = read_u32_le(&hdr[48..52]) as usize;
        let dsd_rate = read_u32_le(&hdr[52..56]);
        let bits_per_sample = read_u32_le(&hdr[56..60]);
        let sample_count = read_u64_le(&hdr[60..68]);
        let block_size = read_u32_le(&hdr[68..72]) as usize;
        let mut data_hdr = [0u8; 12];
        file.read_exact(&mut data_hdr)
            .map_err(|_| "DSF file is missing its data chunk".to_string())?;
        if &data_hdr[0..4] != b"data" {
            return Err("DSF data chunk not found".to_string());
        }
        let data_chunk_size = read_u64_le(&data_hdr[4..12]);
        let data_len = data_chunk_size.saturating_sub(12);
        let channels = channels.max(1);
        let block_size = if block_size == 0 { 4096 } else { block_size };
        let mut total_bits = data_len.saturating_mul(8) / channels as u64;
        if sample_count > 0 && sample_count < total_bits {
            total_bits = sample_count;
        }
        if channels == 0 || dsd_rate == 0 || total_bits == 0 || block_size == 0 {
            return Err("DSF stream has invalid format parameters".to_string());
        }

        let decim = 16usize;
        let pcm_rate = (dsd_rate / decim as u32).max(1);
        let taps = make_taps(decim, dsd_rate);
        Ok(Self {
            data_start: 92,
            data_len,
            bytes_remaining: data_len,
            channels,
            dsd_rate,
            dsf_layout: true,
            lsb_first: bits_per_sample != 8,
            block_size,
            total_bits,
            decim,
            pcm_rate,
            dop,
            dop_next_marker: DOP_MARKER_A,
            taps,
            tail: vec![vec![0.0; TAPS_LEN - 1]; channels],
            pending: Vec::new(),
            pending_frames: 0,
            pending_read: 0,
            skip_out_frames: 0,
            aligned_after_seek: None,
            read_done: false,
            file,
        })
    }

    fn open_dff(mut file: File, dop: bool) -> Result<Self, String> {
        let mut form_hdr = [0u8; 8];
        file.read_exact(&mut form_hdr)
            .map_err(|e| e.to_string())?;
        let _form_size = read_u64_be(&form_hdr);
        let mut form_type = [0u8; 4];
        file.read_exact(&mut form_type)
            .map_err(|e| e.to_string())?;
        if &form_type != b"DSD " {
            return Err("Unsupported DSDIFF form type".to_string());
        }

        let mut channels: usize = 0;
        let mut dsd_rate: u32 = 0;
        let mut data_start: u64 = 0;
        let mut data_len: u64 = 0;

        loop {
            let mut ch = [0u8; 12];
            let got = read_exact_or_eof(&mut file, &mut ch).map_err(|e| e.to_string())?;
            if got < 12 {
                break;
            }
            let id = &ch[0..4];
            let size = read_u64_be(&ch[4..12]);
            let body_pos = file.stream_position().unwrap_or(0);
            if id == b"DSD " {
                data_start = body_pos;
                data_len = size;
                break;
            }
            if id == b"PROP" {
                let prop_end = body_pos.saturating_add(size);
                let mut form = [0u8; 4];
                file.read_exact(&mut form).map_err(|e| e.to_string())?;
                loop {
                    let pos = file.stream_position().unwrap_or(0);
                    if pos + 12 > prop_end {
                        break;
                    }
                    let mut sh = [0u8; 12];
                    if read_exact_or_eof(&mut file, &mut sh).map_err(|e| e.to_string())? < 12 {
                        break;
                    }
                    let sid = &sh[0..4];
                    let ssize = read_u64_be(&sh[4..12]);
                    let sbody = file.stream_position().unwrap_or(0);
                    if sid == b"FS  " && ssize >= 4 {
                        let mut b = [0u8; 4];
                        file.read_exact(&mut b).map_err(|e| e.to_string())?;
                        dsd_rate = read_u32_be(&b);
                    } else if sid == b"CHNL" && ssize >= 2 {
                        let mut b = [0u8; 2];
                        file.read_exact(&mut b).map_err(|e| e.to_string())?;
                        channels = u16::from_be_bytes([b[0], b[1]]) as usize;
                    } else if sid == b"CMPR" && ssize >= 4 {
                        let mut b = [0u8; 4];
                        file.read_exact(&mut b).map_err(|e| e.to_string())?;
                        if &b != b"DSD " {
                            return Err(
                                "Compressed DST DSD is not supported; only uncompressed DSDIFF"
                                    .to_string(),
                            );
                        }
                    }
                    let next = sbody.saturating_add(ssize).saturating_add(ssize & 1);
                    if file.seek(SeekFrom::Start(next)).is_err() {
                        break;
                    }
                }
                if file.seek(SeekFrom::Start(prop_end)).is_err() {
                    break;
                }
                continue;
            }
            let next = body_pos.saturating_add(size).saturating_add(size & 1);
            if file.seek(SeekFrom::Start(next)).is_err() {
                break;
            }
        }

        if data_start == 0 || data_len == 0 || dsd_rate == 0 {
            return Err("DSDIFF stream is missing its DSD data chunk".to_string());
        }
        let channels = channels.max(1);
        let total_bits = data_len.saturating_mul(8) / channels as u64;
        if total_bits == 0 {
            return Err("DSDIFF stream is empty".to_string());
        }
        let decim = 16usize;
        let pcm_rate = (dsd_rate / decim as u32).max(1);
        let taps = make_taps(decim, dsd_rate);
        if file.seek(SeekFrom::Start(data_start)).is_err() {
            return Err("Failed seeking DSDIFF data chunk".to_string());
        }
        Ok(Self {
            file,
            data_start,
            data_len,
            bytes_remaining: data_len,
            channels,
            dsd_rate,
            dsf_layout: false,
            lsb_first: false,
            block_size: 4096,
            total_bits,
            decim,
            pcm_rate,
            dop,
            dop_next_marker: DOP_MARKER_A,
            taps,
            tail: vec![vec![0.0; TAPS_LEN - 1]; channels],
            pending: Vec::new(),
            pending_frames: 0,
            pending_read: 0,
            skip_out_frames: 0,
            aligned_after_seek: None,
            read_done: false,
        })
    }

    pub fn stream_info(&self) -> StreamInfo {
        let duration_sec = self.total_bits as f64 / self.dsd_rate as f64;
        StreamInfo {
            sample_rate: self.pcm_rate,
            channels: self.channels as u32,
            source_bits: 24,
            duration_sec,
            is_dsd: true,
            is_dop: self.dop,
        }
    }

    pub fn is_dop(&self) -> bool {
        self.dop
    }

    pub fn dop_next_marker(&self) -> u8 {
        self.dop_next_marker
    }

    pub fn set_dop_next_marker(&mut self, marker: u8) {
        self.dop_next_marker = if marker == DOP_MARKER_B {
            DOP_MARKER_B
        } else {
            DOP_MARKER_A
        };
    }

    /// Halves the PCM output rate by doubling the decimation factor. Returns false once the
    /// output would drop below 44.1 kHz, the lowest rate every PCM DAC accepts. DoP does not
    /// use this: its rate is fixed by the DSD rate and must fall back to PCM decode instead.
    pub fn lower_sample_rate(&mut self) -> bool {
        if self.dop
            || self.decim >= 2048
            || self.dsd_rate / (self.decim as u32 * 2) < 44_100
        {
            return false;
        }
        self.decim *= 2;
        self.pcm_rate = (self.dsd_rate / self.decim as u32).max(1);
        self.taps = make_taps(self.decim, self.dsd_rate);
        self.reset_filter();
        self.pending.clear();
        self.pending_frames = 0;
        self.pending_read = 0;
        self.skip_out_frames = 0;
        self.aligned_after_seek = None;
        self.read_done = false;
        true
    }

    fn chunk_bits(&self) -> usize {
        if self.dsf_layout {
            self.block_size * 8
        } else {
            DFF_CHUNK_BITS
        }
    }

    fn byte_offset_for_bits(&self, bits: u64) -> u64 {
        if self.dsf_layout {
            let block_bits = (self.block_size as u64) * 8;
            (bits / block_bits) * (self.block_size as u64) * (self.channels as u64)
        } else {
            let chunk_bits = DFF_CHUNK_BITS as u64;
            (bits / chunk_bits) * ((chunk_bits / 8) * self.channels as u64)
        }
    }

    fn reset_filter(&mut self) {
        for t in &mut self.tail {
            for v in t.iter_mut() {
                *v = 0.0;
            }
        }
    }

    pub fn seek(&mut self, target_sec: f64) -> u64 {
        let total_frames = self.total_bits / self.decim as u64;
        let target_out = ((target_sec.max(0.0) * self.pcm_rate as f64).round() as u64)
            .min(total_frames);
        let target_bits = target_out.saturating_mul(self.decim as u64);
        let chunk_bits = self.chunk_bits() as u64;
        let aligned_bits = (target_bits / chunk_bits) * chunk_bits;
        let byte_off = self.byte_offset_for_bits(aligned_bits).min(self.data_len);
        let _ = self.file.seek(SeekFrom::Start(self.data_start + byte_off));
        self.bytes_remaining = self.data_len - byte_off;
        self.reset_filter();
        self.pending.clear();
        self.pending_frames = 0;
        self.pending_read = 0;
        self.read_done = false;
        let aligned_out = aligned_bits / self.decim as u64;
        self.skip_out_frames = target_out.saturating_sub(aligned_out);
        self.aligned_after_seek = Some(target_out);
        self.dop_next_marker = DOP_MARKER_A;
        target_out
    }

    /// Reads one block/chunk of DSD bits per channel, converted to +/-1.0 floats.
    fn read_bits_chunk(&mut self) -> Result<Option<Vec<Vec<f32>>>, String> {
        if self.bytes_remaining == 0 {
            return Ok(None);
        }
        if self.dsf_layout {
            self.read_dsf_block()
        } else {
            self.read_dff_chunk()
        }
    }

    fn read_dsf_block(&mut self) -> Result<Option<Vec<Vec<f32>>>, String> {
        let block = self.block_size;
        let ch = self.channels;
        let want = (block * ch) as u64;
        let read_len = want.min(self.bytes_remaining) as usize;
        let mut buf = vec![0u8; read_len];
        let got = read_exact_or_eof(&mut self.file, &mut buf).map_err(|e| e.to_string())?;
        self.bytes_remaining = self.bytes_remaining.saturating_sub(got as u64);
        if got == 0 {
            return Ok(None);
        }
        // Bytes available for each channel in this (possibly truncated) block.
        let mut per_ch = vec![0usize; ch];
        let mut min_bytes = usize::MAX;
        for c in 0..ch {
            let start = c * block;
            let avail = if got > start {
                (got - start).min(block)
            } else {
                0
            };
            per_ch[c] = avail;
            min_bytes = min_bytes.min(avail);
        }
        if min_bytes == 0 || min_bytes == usize::MAX {
            return Ok(None);
        }
        let bits = min_bytes * 8;
        let mut out = vec![vec![0.0f32; bits]; ch];
        for c in 0..ch {
            let base = c * block;
            let dst = &mut out[c];
            for (bi, &byte) in buf[base..base + min_bytes].iter().enumerate() {
                let mut b = byte;
                if !self.lsb_first {
                    b = byte.reverse_bits();
                }
                let o = bi * 8;
                for bit in 0..8 {
                    dst[o + bit] = if (b >> bit) & 1 != 0 { 1.0 } else { -1.0 };
                }
            }
        }
        Ok(Some(out))
    }

    fn read_dff_chunk(&mut self) -> Result<Option<Vec<Vec<f32>>>, String> {
        let ch = self.channels;
        let bytes_per_ch = DFF_CHUNK_BITS / 8;
        let want = (bytes_per_ch * ch) as u64;
        let read_len = want.min(self.bytes_remaining) as usize;
        let mut buf = vec![0u8; read_len];
        let got = read_exact_or_eof(&mut self.file, &mut buf).map_err(|e| e.to_string())?;
        self.bytes_remaining = self.bytes_remaining.saturating_sub(got as u64);
        if got == 0 {
            return Ok(None);
        }
        let frames_bytes = got / ch;
        if frames_bytes == 0 {
            return Ok(None);
        }
        let bits = frames_bytes * 8;
        let mut out = vec![vec![0.0f32; bits]; ch];
        for fb in 0..frames_bytes {
            for c in 0..ch {
                let byte = buf[fb * ch + c];
                let dst = &mut out[c];
                let o = fb * 8;
                for bit in 0..8 {
                    let set = (byte >> (7 - bit)) & 1 != 0;
                    dst[o + bit] = if set { 1.0 } else { -1.0 };
                }
            }
        }
        Ok(Some(out))
    }

    /// Applies the windowed-sinc low-pass per channel and decimates to 24-bit PCM samples.
    fn feed(&mut self, bits: &[Vec<f32>], nbits: usize) -> Vec<i32> {
        let mut out = Vec::new();
        for c in 0..self.channels {
            let mut tail = std::mem::take(&mut self.tail[c]);
            let pcm = fir_decimate(&self.taps, self.decim, &mut tail, &bits[c][..nbits]);
            self.tail[c] = tail;
            if c == 0 {
                out = Vec::with_capacity(pcm.len() * self.channels);
            }
            if out.len() < pcm.len() * self.channels {
                out.resize(pcm.len() * self.channels, 0);
            }
            for (i, &v) in pcm.iter().enumerate() {
                out[i * self.channels + c] = v;
            }
        }
        out
    }

    /// DoP passthrough: every 16 DSD bits per channel become one 24-bit PCM sample whose 8 LSBs
    /// are the alternating 0x05/0xFA marker. The DAC recognizes DoP and decodes the DSD itself.
    pub fn decode_next_into_wire(
        &mut self,
        dst: &mut Vec<u8>,
        wire_bytes_per_sample: usize,
    ) -> Result<DecodeStep, String> {
        if self.dop {
            return self.decode_next_into_wire_dop(dst, wire_bytes_per_sample);
        }
        dst.clear();
        loop {
            if self.pending_read < self.pending_frames {
                let skip = self
                    .skip_out_frames
                    .min((self.pending_frames - self.pending_read) as u64)
                    as usize;
                if skip > 0 {
                    self.pending_read += skip;
                    self.skip_out_frames -= skip as u64;
                    if self.pending_read >= self.pending_frames {
                        continue;
                    }
                }
                let take = (self.pending_frames - self.pending_read).min(MAX_OUT_FRAMES);
                let start = self.pending_read;
                let ch = self.channels;
                for i in start..start + take {
                    for c in 0..ch {
                        // 24-bit signed sample -> left-aligned 32-bit wire value.
                        let v = self.pending[i * ch + c] << 8;
                        push_left_aligned_i32(dst, v, wire_bytes_per_sample);
                    }
                }
                self.pending_read += take;
                let aligned = if self.aligned_after_seek.is_some() && self.skip_out_frames == 0 {
                    self.aligned_after_seek.take()
                } else {
                    None
                };
                return Ok(DecodeStep::Frames {
                    aligned_start_frame: aligned,
                });
            }

            if self.read_done {
                return Ok(DecodeStep::Eof);
            }
            let chunk = match self.read_bits_chunk()? {
                Some(c) => c,
                None => {
                    self.read_done = true;
                    return Ok(DecodeStep::Eof);
                }
            };
            let nbits = chunk[0].len();
            if nbits == 0 {
                self.read_done = true;
                return Ok(DecodeStep::Eof);
            }
            let pcm = self.feed(&chunk, nbits);
            self.pending = pcm;
            self.pending_frames = self.pending.len() / self.channels;
            self.pending_read = 0;
            if self.pending_frames == 0 && self.bytes_remaining == 0 {
                self.read_done = true;
                return Ok(DecodeStep::Eof);
            }
        }
    }

    fn decode_next_into_wire_dop(
        &mut self,
        dst: &mut Vec<u8>,
        wire_bytes_per_sample: usize,
    ) -> Result<DecodeStep, String> {
        dst.clear();
        loop {
            if self.pending_read < self.pending_frames {
                let skip = self
                    .skip_out_frames
                    .min((self.pending_frames - self.pending_read) as u64)
                    as usize;
                if skip > 0 {
                    self.pending_read += skip;
                    self.skip_out_frames -= skip as u64;
                    if self.pending_read >= self.pending_frames {
                        continue;
                    }
                }
                let take = (self.pending_frames - self.pending_read).min(MAX_OUT_FRAMES);
                let start = self.pending_read;
                let ch = self.channels;
                for i in start..start + take {
                    let marker = self.dop_next_marker;
                    for c in 0..ch {
                        push_dop_sample(
                            dst,
                            self.pending[i * ch + c],
                            marker,
                            wire_bytes_per_sample,
                        );
                    }
                    self.dop_next_marker = if marker == DOP_MARKER_A {
                        DOP_MARKER_B
                    } else {
                        DOP_MARKER_A
                    };
                }
                self.pending_read += take;
                let aligned = if self.aligned_after_seek.is_some() && self.skip_out_frames == 0 {
                    self.aligned_after_seek.take()
                } else {
                    None
                };
                return Ok(DecodeStep::Frames {
                    aligned_start_frame: aligned,
                });
            }

            if self.read_done {
                return Ok(DecodeStep::Eof);
            }
            let chunk = match self.read_bits_chunk()? {
                Some(c) => c,
                None => {
                    self.read_done = true;
                    return Ok(DecodeStep::Eof);
                }
            };
            let nbits = chunk[0].len();
            if nbits < 16 {
                self.read_done = true;
                return Ok(DecodeStep::Eof);
            }
            self.pending = pack_dop_words(&chunk, nbits, self.channels);
            self.pending_frames = self.pending.len() / self.channels;
            self.pending_read = 0;
            if self.pending_frames == 0 {
                if self.bytes_remaining == 0 {
                    self.read_done = true;
                    return Ok(DecodeStep::Eof);
                }
                continue;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels(word: u16) -> Vec<f32> {
        (0..16)
            .map(|j| {
                if (word >> (15 - j)) & 1 != 0 {
                    1.0
                } else {
                    -1.0
                }
            })
            .collect()
    }

    #[test]
    fn dop_packs_bits_markers_and_container_width() {
        let mut ch0 = levels(0xABCD);
        ch0.extend(levels(0x1234));
        let mut ch1 = levels(0x00FF);
        ch1.extend(levels(0xFF00));
        let bits = vec![ch0, ch1];
        let words = pack_dop_words(&bits, 32, 2);
        assert_eq!(words, vec![0xABCD, 0x00FF, 0x1234, 0xFF00]);

        // Two 24-bit stereo frames: marker, word low byte, word high byte. 0x05/0xFA alternate.
        let markers = [DOP_MARKER_A, DOP_MARKER_B];
        let mut out = Vec::new();
        for (f, marker) in markers.iter().enumerate() {
            for c in 0..2 {
                push_dop_sample(&mut out, words[f * 2 + c], *marker, 3);
            }
        }
        assert_eq!(
            out,
            vec![
                0x05, 0xCD, 0xAB, 0x05, 0xFF, 0x00, 0xFA, 0x34, 0x12, 0xFA, 0x00, 0xFF
            ]
        );

        // 32-bit container keeps the 24 valid bits left-aligned with a zero padding byte.
        let mut out4 = Vec::new();
        push_dop_sample(&mut out4, 0xABCD, 0x05, 4);
        assert_eq!(out4, vec![0x00, 0x05, 0xCD, 0xAB]);
    }

    #[test]
    fn taps_are_normalised() {
        let taps = make_taps(16, 2_822_400);
        let sum: f32 = taps.iter().sum();
        assert!((sum - 1.0).abs() < 1e-4, "tap sum was {sum}");
    }

    #[test]
    fn low_pass_passes_dc_and_music_band_tone() {
        let decim = 16;
        let rate = 2_822_400u32;
        let taps = make_taps(decim, rate);
        let mut tail = vec![0.0f32; taps.len() - 1];

        // DC: constant +1 DSD bits should come out as full positive scale.
        let dc = vec![1.0f32; 4096];
        let out = fir_decimate(&taps, decim, &mut tail, &dc);
        let last = *out.last().unwrap();
        assert!(last > 8_000_000, "DC output was {last}");

        // 1 kHz square/bitstream at DSD rate: demodulated RMS must stay well above noise floor.
        let mut tail = vec![0.0f32; taps.len() - 1];
        let mut tone = vec![0.0f32; 32768];
        for (i, v) in tone.iter_mut().enumerate() {
            let phase = (i as f64) * 2.0 * std::f64::consts::PI * 1000.0 / rate as f64;
            *v = if phase.sin() >= 0.0 { 1.0 } else { -1.0 };
        }
        let out = fir_decimate(&taps, decim, &mut tail, &tone);
        let peak = out.iter().map(|v| v.abs()).max().unwrap_or(0);
        assert!(peak > 5_000_000, "1 kHz tone peak was {peak}");
    }
}
