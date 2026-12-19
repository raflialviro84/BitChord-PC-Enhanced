use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::time::Duration;
use symphonia::core::io::MediaSource;

const BLOCK_SIZE: u64 = 512 * 1024;
const MAX_CACHED_BLOCKS: usize = 16;

struct CachedBlock {
    index: u64,
    data: Vec<u8>,
}

/// Lightweight HTTP/1.1 Range-request MediaSource for BitChord's local loopback proxy
/// (`http://127.0.0.1:<port>/audio`). Probes using `GET` with `Range: bytes=0-<BLOCK_SIZE-1>`
/// instead of `HEAD` so signed CDN URLs that reject `HEAD` still work and are seekable,
/// while pre-warming block 0 in a single round-trip.
pub struct LoopbackHttpSource {
    host_port: String,
    path: String,
    content_len: Option<u64>,
    seekable: bool,
    pos: u64,
    cache: VecDeque<CachedBlock>,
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
            let mut block0 = Vec::with_capacity(
                resp.content_length
                    .unwrap_or(BLOCK_SIZE)
                    .min(BLOCK_SIZE) as usize,
            );
            read_body(&mut reader, &resp, &mut block0)
                .map_err(|e| format!("Failed reading initial HTTP audio block: {e}"))?;

            let mut cache = VecDeque::with_capacity(MAX_CACHED_BLOCKS);
            cache.push_back(CachedBlock {
                index: 0,
                data: block0,
            });
            return Ok(Self {
                host_port,
                path,
                content_len,
                seekable: content_len.is_some(),
                pos: 0,
                cache,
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
                cache: VecDeque::new(),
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

    fn fetch_block(&mut self, block_index: u64) -> io::Result<&[u8]> {
        if let Some(pos) = self.cache.iter().position(|b| b.index == block_index) {
            let block = self.cache.remove(pos).unwrap();
            self.cache.push_back(block);
            return Ok(&self.cache.back().unwrap().data);
        }

        let total = self.content_len.unwrap_or(0);
        let start = block_index * BLOCK_SIZE;
        if start >= total {
            return Ok(&[]);
        }
        let end = ((start + BLOCK_SIZE).min(total)).saturating_sub(1);
        let expected = (end - start + 1) as usize;

        let mut stream = connect(&self.host_port)?;
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nRange: bytes={}-{}\r\nConnection: close\r\n\r\n",
            self.path, self.host_port, start, end
        );
        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let resp = read_headers(&mut reader)?;
        if resp.status != 206 && resp.status != 200 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("HTTP range request failed with status {}", resp.status),
            ));
        }

        let mut data = Vec::with_capacity(expected);
        read_body(&mut reader, &resp, &mut data)?;

        if resp.status == 200 && start > 0 {
            let s = (start as usize).min(data.len());
            let e = (end as usize + 1).min(data.len());
            data = data[s..e].to_vec();
        }

        if self.cache.len() >= MAX_CACHED_BLOCKS {
            self.cache.pop_front();
        }
        self.cache.push_back(CachedBlock {
            index: block_index,
            data,
        });
        Ok(&self.cache.back().unwrap().data)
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

impl Read for LoopbackHttpSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if !self.seekable {
            return self.read_sequential(buf);
        }
        let total = self.content_len.unwrap_or(0);
        if self.pos >= total {
            return Ok(0);
        }
        let block_idx = self.pos / BLOCK_SIZE;
        let offset = (self.pos % BLOCK_SIZE) as usize;
        let block = self.fetch_block(block_idx)?;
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

fn read_body(
    reader: &mut BufReader<TcpStream>,
    resp: &HttpHead,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    if resp.chunked {
        read_chunked_all(reader, out)
    } else if let Some(len) = resp.content_length {
        let mut limited = reader.take(len);
        limited.read_to_end(out)?;
        Ok(())
    } else {
        reader.read_to_end(out)?;
        Ok(())
    }
}

fn read_chunked_all(reader: &mut BufReader<TcpStream>, out: &mut Vec<u8>) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let size_hex = trimmed.split(';').next().unwrap_or("0");
        let size = usize::from_str_radix(size_hex.trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let start = out.len();
        out.resize(start + size, 0);
        reader.read_exact(&mut out[start..start + size])?;
    }
    Ok(())
}
