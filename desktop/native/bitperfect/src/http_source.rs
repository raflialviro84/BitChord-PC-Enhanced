use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;
use symphonia::core::io::MediaSource;

const BLOCK_SIZE: u64 = 512 * 1024;
/// Compressed audio kept read ahead of the decoder so CDN latency, round trips and short
/// network stalls never reach the playback ring.
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Blocks kept from the listener's cursor onward; the cache never holds more than this, so the
/// prefetcher cannot thrash by evicting the block it just fetched.
const MAX_CACHE_BLOCKS: usize = MAX_CACHE_BYTES / BLOCK_SIZE as usize;
/// Fetch several blocks per upstream request to amortise connection and latency overhead.
const PREFETCH_BATCH_BLOCKS: u64 = 4;

struct Cache {
    blocks: BTreeMap<u64, Arc<Vec<u8>>>,
    bytes: usize,
}

/// Shared state for a seekable loopback stream: the decoder thread reads cached blocks while a
/// background thread keeps fetching ahead of the current read cursor.
struct PrefetchState {
    host_port: String,
    path: String,
    total: u64,
    cursor_block: AtomicU64,
    stop: AtomicBool,
    cache: Mutex<Cache>,
    cv: Condvar,
    active_stream: Mutex<Option<TcpStream>>,
}

impl PrefetchState {
    fn total_blocks(&self) -> u64 {
        if self.total == 0 {
            0
        } else {
            (self.total - 1) / BLOCK_SIZE + 1
        }
    }

    /// Inclusive byte range for a block index, or None when the block lies past EOF.
    fn block_range(&self, index: u64) -> Option<(u64, u64)> {
        let start = index.checked_mul(BLOCK_SIZE)?;
        if start >= self.total {
            return None;
        }
        let end = (start + BLOCK_SIZE).min(self.total) - 1;
        Some((start, end))
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.cv.notify_all();
        if let Some(stream) = self.active_stream.lock().unwrap().take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn reposition(&self, block: u64) {
        self.cursor_block.store(block, Ordering::Release);
        self.cv.notify_all();
    }

    /// Returns block `index`, fetching it synchronously only if the prefetcher has not brought it
    /// in yet (first block after open or immediately after a seek).
    fn wait_for_block(&self, index: u64) -> io::Result<Arc<Vec<u8>>> {
        if let Some(block) = self.cache.lock().unwrap().blocks.get(&index) {
            return Ok(block.clone());
        }
        let Some((start, end)) = self.block_range(index) else {
            return Ok(Arc::new(Vec::new()));
        };
        let mut last_err = None;
        for attempt in 0..4u32 {
            if self.stop.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "playback stopped"));
            }
            match self.fetch_range(start, end) {
                Ok(data) => {
                    let block = Arc::new(data);
                    let mut cache = self.cache.lock().unwrap();
                    if let Some(existing) = cache.blocks.get(&index) {
                        return Ok(existing.clone());
                    }
                    cache.bytes += block.len();
                    cache.blocks.insert(index, block.clone());
                    evict_cache(&mut cache, self.cursor_block.load(Ordering::Relaxed));
                    drop(cache);
                    self.cv.notify_all();
                    return Ok(block);
                }
                Err(err) => {
                    last_err = Some(err);
                    // Ride out brief connection resets instead of ending the track early.
                    thread::sleep(Duration::from_millis(120 * (attempt + 1) as u64));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::Other, "audio range fetch failed")))
    }

    fn fetch_range(&self, start: u64, end: u64) -> io::Result<Vec<u8>> {
        let expected = (end - start + 1) as usize;
        let mut stream = connect(&self.host_port)?;
        match stream.try_clone() {
            Ok(clone) => {
                if self.stop.load(Ordering::Acquire) {
                    let _ = clone.shutdown(Shutdown::Both);
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "playback stopped"));
                }
                *self.active_stream.lock().unwrap() = Some(clone);
            }
            Err(_) => {}
        }

        let result = (|| {
            let req = format!(
                "GET {} HTTP/1.1\r\nHost: {}\r\nRange: bytes={}-{}\r\nConnection: close\r\n\r\n",
                self.path, self.host_port, start, end
            );
            stream.write_all(req.as_bytes())?;
            stream.flush()?;

            let mut reader = BufReader::new(stream);
            let resp = read_headers(&mut reader)?;
            let mut body = BodyReader::new(&mut reader, &resp);
            match resp.status {
                206 => read_body_take(&mut body, expected),
                200 => {
                    // Upstream ignored Range and started the whole file at byte 0.
                    skip_body(&mut body, start)?;
                    read_body_take(&mut body, expected)
                }
                status => Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("HTTP range request failed with status {status}"),
                )),
            }
        })();

        *self.active_stream.lock().unwrap() = None;
        result
    }
}

fn evict_cache(cache: &mut Cache, cursor: u64) {
    let keep_end = cursor.saturating_add(MAX_CACHE_BLOCKS as u64);
    let stale: Vec<u64> = cache
        .blocks
        .keys()
        .copied()
        .filter(|&k| k < cursor || k >= keep_end)
        .collect();
    for k in stale {
        if let Some(block) = cache.blocks.remove(&k) {
            cache.bytes = cache.bytes.saturating_sub(block.len());
        }
    }
    while cache.bytes > MAX_CACHE_BYTES {
        let Some((&last, _)) = cache.blocks.iter().next_back() else {
            break;
        };
        if let Some(block) = cache.blocks.remove(&last) {
            cache.bytes = cache.bytes.saturating_sub(block.len());
        }
    }
}

/// Sequentially fetches the not-yet-cached blocks in the lookahead window ahead of the decoder.
fn prefetch_loop(state: Arc<PrefetchState>) {
    while !state.stop.load(Ordering::Acquire) {
        let cursor = state.cursor_block.load(Ordering::Acquire);
        let total_blocks = state.total_blocks();
        let lookahead_end = total_blocks.min(cursor.saturating_add(MAX_CACHE_BLOCKS as u64));

        let cache = state.cache.lock().unwrap();
        let mut start = cursor.saturating_add(1);
        while start < lookahead_end && cache.blocks.contains_key(&start) {
            start += 1;
        }
        if start >= lookahead_end {
            let _ = state
                .cv
                .wait_timeout(cache, Duration::from_millis(50))
                .unwrap();
            continue;
        }
        let mut end = start + 1;
        while end < lookahead_end
            && end < start + PREFETCH_BATCH_BLOCKS
            && !cache.blocks.contains_key(&end)
        {
            end += 1;
        }
        drop(cache);

        let (Some((byte_start, _)), Some((_, byte_end))) =
            (state.block_range(start), state.block_range(end - 1))
        else {
            continue;
        };
        match state.fetch_range(byte_start, byte_end) {
            Ok(data) => {
                let mut cache = state.cache.lock().unwrap();
                let cursor_now = state.cursor_block.load(Ordering::Acquire);
                // Drop the batch if the listener seeked elsewhere while it was in flight.
                if cursor_now == cursor && !state.stop.load(Ordering::Acquire) {
                    let mut offset = 0usize;
                    let mut index = start;
                    while offset < data.len() && index < end {
                        let take = ((data.len() - offset) as u64)
                            .min(BLOCK_SIZE)
                            .min(((end - index) as u64) * BLOCK_SIZE) as usize;
                        if !cache.blocks.contains_key(&index) {
                            let block = Arc::new(data[offset..offset + take].to_vec());
                            cache.bytes += block.len();
                            cache.blocks.insert(index, block);
                        }
                        offset += take;
                        index += 1;
                    }
                    evict_cache(&mut cache, cursor_now);
                }
            }
            Err(_) => {
                let cache = state.cache.lock().unwrap();
                let _ = state
                    .cv
                    .wait_timeout(cache, Duration::from_millis(80))
                    .unwrap();
            }
        }
    }
}

/// Lightweight HTTP/1.1 Range-request MediaSource for BitChord's local loopback proxy
/// (`http://127.0.0.1:<port>/audio`). Probes using `GET` with `Range: bytes=0-<BLOCK_SIZE-1>`
/// instead of `HEAD` so signed CDN URLs that reject `HEAD` still work and are seekable,
/// while pre-warming block 0 in a single round-trip. For seekable responses a background
/// reader keeps a large multi-block window buffered ahead of the decoder so streaming
/// playback is decoupled from CDN round trips and short stalls.
pub struct LoopbackHttpSource {
    host_port: String,
    path: String,
    content_len: Option<u64>,
    seekable: bool,
    pos: u64,
    shared: Option<Arc<PrefetchState>>,
    seq_stream: Option<BufReader<TcpStream>>,
    seq_chunked: bool,
    seq_chunk_rem: usize,
    seq_eof: bool,
}

impl LoopbackHttpSource {
    pub fn open(url: &str) -> Result<Self, String> {
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| "Only plain http:// loopback URLs are supported".to_string())?;
        let (host_port, path) = match rest.find('/') {
            Some(idx) => (rest[..idx].to_string(), rest[idx..].to_string()),
            None => (rest.to_string(), "/".to_string()),
        };

        let mut stream = connect(&host_port)
            .map_err(|e| format!("Failed connecting to local audio proxy: {e}"))?;
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nRange: bytes=0-{}\r\nConnection: close\r\n\r\n",
            path,
            host_port,
            BLOCK_SIZE - 1
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("Failed sending initial HTTP request: {e}"))?;
        let _ = stream.flush();

        let mut reader = BufReader::new(stream);
        let resp = read_headers(&mut reader)
            .map_err(|e| format!("Failed reading initial HTTP response: {e}"))?;

        if resp.status == 206 {
            let content_len = resp.content_range_total.or(resp.content_length);
            let body_len = resp
                .content_length
                .unwrap_or(BLOCK_SIZE)
                .min(BLOCK_SIZE) as usize;
            let block0 = {
                let mut body = BodyReader::new(&mut reader, &resp);
                read_body_take(&mut body, body_len)
                    .map_err(|e| format!("Failed reading initial HTTP audio block: {e}"))?
            };
            let shared = Arc::new(PrefetchState {
                host_port: host_port.clone(),
                path: path.clone(),
                total: content_len.unwrap_or(block0.len() as u64),
                cursor_block: AtomicU64::new(0),
                stop: AtomicBool::new(false),
                cache: Mutex::new(Cache {
                    blocks: BTreeMap::new(),
                    bytes: 0,
                }),
                cv: Condvar::new(),
                active_stream: Mutex::new(None),
            });
            if !block0.is_empty() {
                let mut cache = shared.cache.lock().unwrap();
                cache.bytes = block0.len();
                cache.blocks.insert(0, Arc::new(block0));
            }
            let bg = Arc::clone(&shared);
            let _ = thread::Builder::new()
                .name("bitchord-http-prefetch".to_string())
                .spawn(move || prefetch_loop(bg));
            return Ok(Self {
                host_port,
                path,
                content_len,
                seekable: content_len.is_some(),
                pos: 0,
                shared: Some(shared),
                seq_stream: None,
                seq_chunked: false,
                seq_chunk_rem: 0,
                seq_eof: false,
            });
        }

        if resp.status >= 200 && resp.status < 300 {
            return Ok(Self {
                host_port,
                path,
                content_len: resp.content_length,
                seekable: false,
                pos: 0,
                shared: None,
                seq_stream: Some(reader),
                seq_chunked: resp.chunked,
                seq_chunk_rem: 0,
                seq_eof: false,
            });
        }

        Err(format!(
            "Local audio proxy returned HTTP status {}",
            resp.status
        ))
    }

    fn ensure_seq_stream(&mut self) -> io::Result<()> {
        if self.seq_stream.is_some() {
            return Ok(());
        }
        let mut stream = connect(&self.host_port)?;
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.path, self.host_port
        );
        stream.write_all(req.as_bytes())?;
        stream.flush()?;
        let mut reader = BufReader::new(stream);
        let resp = read_headers(&mut reader)?;
        if resp.status < 200 || resp.status >= 300 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("HTTP stream request failed with status {}", resp.status),
            ));
        }
        self.seq_chunked = resp.chunked;
        self.seq_chunk_rem = 0;
        self.seq_eof = false;
        self.seq_stream = Some(reader);
        Ok(())
    }

    fn read_sequential(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.seq_eof {
            return Ok(0);
        }
        self.ensure_seq_stream()?;
        let reader = self.seq_stream.as_mut().unwrap();
        if !self.seq_chunked {
            let n = reader.read(buf)?;
            if n == 0 {
                self.seq_eof = true;
            }
            self.pos += n as u64;
            return Ok(n);
        }
        if self.seq_chunk_rem == 0 {
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line)?;
                if n == 0 {
                    self.seq_eof = true;
                    return Ok(0);
                }
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    let size_hex = trimmed.split(';').next().unwrap_or("0");
                    let size = usize::from_str_radix(size_hex.trim(), 16).unwrap_or(0);
                    if size == 0 {
                        self.seq_eof = true;
                        return Ok(0);
                    }
                    self.seq_chunk_rem = size;
                    break;
                }
            }
        }
        let to_read = buf.len().min(self.seq_chunk_rem);
        let n = reader.read(&mut buf[..to_read])?;
        if n == 0 {
            self.seq_eof = true;
            return Ok(0);
        }
        self.seq_chunk_rem -= n;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Drop for LoopbackHttpSource {
    fn drop(&mut self) {
        if let Some(state) = self.shared.take() {
            state.stop();
        }
    }
}

impl Read for LoopbackHttpSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let Some(shared) = self.shared.as_ref() else {
            return self.read_sequential(buf);
        };
        let total = self.content_len.unwrap_or(0);
        if self.pos >= total {
            return Ok(0);
        }
        let block_idx = self.pos / BLOCK_SIZE;
        let offset = (self.pos % BLOCK_SIZE) as usize;
        shared.cursor_block.store(block_idx, Ordering::Release);
        shared.cv.notify_all();
        let block = shared.wait_for_block(block_idx)?;
        if offset >= block.len() {
            return Ok(0);
        }
        let n = (block.len() - offset).min(buf.len());
        buf[..n].copy_from_slice(&block[offset..offset + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for LoopbackHttpSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if !self.seekable {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "HTTP stream is not seekable",
            ));
        }
        let total = self.content_len.unwrap_or(0) as i64;
        let next = match pos {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::End(d) => total + d,
            SeekFrom::Current(d) => self.pos as i64 + d,
        };
        if next < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Seek before start of stream",
            ));
        }
        self.pos = (next as u64).min(total as u64);
        if let Some(shared) = self.shared.as_ref() {
            shared.reposition(self.pos / BLOCK_SIZE);
        }
        Ok(self.pos)
    }
}

impl MediaSource for LoopbackHttpSource {
    fn is_seekable(&self) -> bool {
        self.seekable
    }

    fn byte_len(&self) -> Option<u64> {
        self.content_len
    }
}

struct HttpHead {
    status: u16,
    content_length: Option<u64>,
    content_range_total: Option<u64>,
    chunked: bool,
}

/// Decodes a response body with either Content-Length framing, chunked framing or close-delimited.
struct BodyReader<'a> {
    reader: &'a mut BufReader<TcpStream>,
    chunked: bool,
    content_left: Option<u64>,
    chunk_left: usize,
    eof: bool,
}

impl<'a> BodyReader<'a> {
    fn new(reader: &'a mut BufReader<TcpStream>, resp: &HttpHead) -> Self {
        Self {
            reader,
            chunked: resp.chunked,
            content_left: if resp.chunked { None } else { resp.content_length },
            chunk_left: 0,
            eof: false,
        }
    }
}

impl Read for BodyReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.eof || buf.is_empty() {
            return Ok(0);
        }
        if self.chunked {
            if self.chunk_left == 0 {
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = self.reader.read_line(&mut line)?;
                    if n == 0 {
                        self.eof = true;
                        return Ok(0);
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let size_hex = trimmed.split(';').next().unwrap_or("0");
                    let size = usize::from_str_radix(size_hex.trim(), 16).unwrap_or(0);
                    if size == 0 {
                        self.eof = true;
                        return Ok(0);
                    }
                    self.chunk_left = size;
                    break;
                }
            }
            let take = buf.len().min(self.chunk_left);
            let n = self.reader.read(&mut buf[..take])?;
            if n == 0 {
                self.eof = true;
                return Ok(0);
            }
            self.chunk_left -= n;
            if self.chunk_left == 0 {
                let mut crlf = [0u8; 2];
                let _ = self.reader.read_exact(&mut crlf);
            }
            return Ok(n);
        }
        if let Some(left) = self.content_left {
            if left == 0 {
                self.eof = true;
                return Ok(0);
            }
            let take = (buf.len() as u64).min(left) as usize;
            let n = self.reader.read(&mut buf[..take])?;
            if n == 0 {
                self.eof = true;
            } else {
                self.content_left = Some(left - n as u64);
            }
            return Ok(n);
        }
        let n = self.reader.read(buf)?;
        if n == 0 {
            self.eof = true;
        }
        Ok(n)
    }
}

fn read_body_take(body: &mut BodyReader<'_>, limit: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(limit.min(256 * 1024));
    let mut remaining = limit;
    let mut tmp = [0u8; 64 * 1024];
    while remaining > 0 {
        let want = remaining.min(tmp.len());
        let n = body.read(&mut tmp[..want])?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&tmp[..n]);
        remaining -= n;
    }
    Ok(out)
}

fn skip_body(body: &mut BodyReader<'_>, mut skip: u64) -> io::Result<()> {
    let mut tmp = [0u8; 64 * 1024];
    while skip > 0 {
        let want = (skip as usize).min(tmp.len());
        let n = body.read(&mut tmp[..want])?;
        if n == 0 {
            break;
        }
        skip -= n as u64;
    }
    Ok(())
}

fn connect(host_port: &str) -> io::Result<TcpStream> {
    let stream = TcpStream::connect(host_port)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

fn parse_content_range_total(val: &str) -> Option<u64> {
    let (_, total_str) = val.rsplit_once('/')?;
    total_str.trim().parse::<u64>().ok()
}

fn read_headers(reader: &mut BufReader<TcpStream>) -> io::Result<HttpHead> {
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Empty HTTP response",
        ));
    }
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    let mut content_length = None;
    let mut content_range_total = None;
    let mut chunked = false;

    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                if let Ok(len) = val.parse::<u64>() {
                    content_length = Some(len);
                }
            } else if key == "content-range" {
                content_range_total = parse_content_range_total(val);
            } else if key == "transfer-encoding" {
                if val.to_ascii_lowercase().contains("chunked") {
                    chunked = true;
                }
            }
        }
    }

    Ok(HttpHead {
        status,
        content_length,
        content_range_total,
        chunked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicU64;

    /// In-process Range-capable HTTP server standing in for the loopback proxy.
    fn spawn_range_server(body: Vec<u8>) -> (String, Arc<AtomicU64>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let max_end = Arc::new(AtomicU64::new(0));
        let max_end_bg = Arc::clone(&max_end);
        let shared_body = Arc::new(body);
        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut stream) = incoming else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).unwrap_or(0) == 0 {
                    continue;
                }
                let mut range: Option<(u64, u64)> = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("range: bytes=") {
                        let v = v.trim();
                        if let Some((a, b)) = v.split_once('-') {
                            let start = a.parse::<u64>().unwrap_or(0);
                            let end = b
                                .parse::<u64>()
                                .unwrap_or(shared_body.len() as u64 - 1)
                                .min(shared_body.len() as u64 - 1);
                            range = Some((start, end));
                        }
                    }
                }
                let (start, end) = range.unwrap_or((0, shared_body.len() as u64 - 1));
                let end = end.min(shared_body.len() as u64 - 1);
                max_end_bg.fetch_max(end, Ordering::AcqRel);
                let slice = &shared_body[start as usize..=end as usize];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/flac\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    start,
                    end,
                    shared_body.len(),
                    slice.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(slice);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}/audio"), max_end, handle)
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| ((i * 31 + (i >> 9) * 7 + 13) & 0xff) as u8)
            .collect()
    }

    #[test]
    fn streams_and_seeks_across_cached_blocks() {
        let body = pattern(512 * 1024 * 3 + 12345);
        let (url, _max_end, _server) = spawn_range_server(body.clone());
        let mut src = LoopbackHttpSource::open(&url).unwrap();
        assert!(src.is_seekable());
        assert_eq!(src.byte_len(), Some(body.len() as u64));

        // Read the whole file in odd-sized chunks; block boundaries and prefetched batches must
        // line up exactly with the source bytes.
        let mut got = Vec::new();
        let mut buf = [0u8; 7919];
        loop {
            let n = src.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, body);

        // Seek into the middle block, read a slice, then back to the start.
        let mid = (512 * 1024 * 2 + 777) as u64;
        assert_eq!(src.seek(SeekFrom::Start(mid)).unwrap(), mid);
        let mut slice = vec![0u8; 5000];
        src.read_exact(&mut slice).unwrap();
        assert_eq!(slice, body[mid as usize..mid as usize + 5000]);

        assert_eq!(src.seek(SeekFrom::Start(10)).unwrap(), 10);
        let mut head = [0u8; 64];
        src.read_exact(&mut head).unwrap();
        assert_eq!(&head[..], &body[10..74]);
    }

    #[test]
    fn prefetches_ahead_of_the_listener() {
        let body = pattern(512 * 1024 * 6);
        let (url, max_end, _server) = spawn_range_server(body);
        let mut src = LoopbackHttpSource::open(&url).unwrap();
        let mut head = [0u8; 128];
        src.read_exact(&mut head).unwrap();
        // Wait for the background reader to fetch blocks beyond the first.
        let mut ahead = false;
        for _ in 0..100 {
            if max_end.load(Ordering::Acquire) >= 512 * 1024 * 2 {
                ahead = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ahead, "prefetcher did not read ahead (max_end={})", max_end.load(Ordering::Acquire));
    }
}
