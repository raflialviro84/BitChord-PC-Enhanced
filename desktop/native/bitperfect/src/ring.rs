use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

struct RingInner {
    buf: Vec<u8>,
    head: usize,
    tail: usize,
    size: usize,
    eof: bool,
}

pub struct PcmRingBuffer {
    inner: Mutex<RingInner>,
    cv_write: Condvar,
    cv_read: Condvar,
}

impl PcmRingBuffer {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(RingInner {
                buf: Vec::new(),
                head: 0,
                tail: 0,
                size: 0,
                eof: false,
            }),
            cv_write: Condvar::new(),
            cv_read: Condvar::new(),
        }
    }

    pub fn reset(&self, capacity_bytes: usize) {
        let mut inner = self.inner.lock().unwrap();
        inner.buf.clear();
        inner.buf.resize(capacity_bytes, 0);
        inner.head = 0;
        inner.tail = 0;
        inner.size = 0;
        inner.eof = false;
        self.cv_write.notify_all();
        self.cv_read.notify_all();
    }

    pub fn wake_all(&self) {
        let _guard = self.inner.lock().unwrap();
        self.cv_write.notify_all();
        self.cv_read.notify_all();
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.head = 0;
        inner.tail = 0;
        inner.size = 0;
        inner.eof = false;
        self.cv_write.notify_all();
    }

    pub fn available_read(&self) -> usize {
        self.inner.lock().unwrap().size
    }

    pub fn write(&self, data: &[u8], stop_flag: &AtomicBool, seek_flag: &AtomicBool) -> usize {
        let mut written = 0;
        while written < data.len()
            && !stop_flag.load(Ordering::Relaxed)
            && !seek_flag.load(Ordering::Relaxed)
        {
            let mut inner = self.inner.lock().unwrap();
            let cap = inner.buf.len();
            if cap == 0 {
                break;
            }
            let free = cap - inner.size;
            if free == 0 {
                let _ = self
                    .cv_write
                    .wait_timeout(inner, Duration::from_millis(15))
                    .unwrap();
                continue;
            }
            let chunk = (data.len() - written).min(free);
            let tail = inner.tail;
            let first = chunk.min(cap - tail);
            inner.buf[tail..tail + first].copy_from_slice(&data[written..written + first]);
            if chunk > first {
                inner.buf[..chunk - first]
                    .copy_from_slice(&data[written + first..written + chunk]);
            }
            inner.tail = (tail + chunk) % cap;
            inner.size += chunk;
            written += chunk;
            self.cv_read.notify_all();
        }
        written
    }

    pub fn read(&self, out: &mut [u8]) -> usize {
        let mut inner = self.inner.lock().unwrap();
        if inner.size == 0 || out.is_empty() {
            return 0;
        }
        let cap = inner.buf.len();
        let chunk = out.len().min(inner.size);
        let head = inner.head;
        let first = chunk.min(cap - head);
        out[..first].copy_from_slice(&inner.buf[head..head + first]);
        if chunk > first {
            out[first..chunk].copy_from_slice(&inner.buf[..chunk - first]);
        }
        inner.head = (head + chunk) % cap;
        inner.size -= chunk;
        self.cv_write.notify_all();
        chunk
    }

    pub fn mark_eof(&self, eof: bool) {
        let mut inner = self.inner.lock().unwrap();
        inner.eof = eof;
        self.cv_read.notify_all();
    }

    pub fn is_drained_and_eof(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.eof && inner.size == 0
    }

    /// True once the decoder has reached the end of its last source (data may still be buffered).
    pub fn is_eof_marked(&self) -> bool {
        self.inner.lock().unwrap().eof
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_wraps_cleanly() {
        let ring = PcmRingBuffer::new();
        ring.reset(8);
        let stop = AtomicBool::new(false);
        let seek = AtomicBool::new(false);

        assert_eq!(ring.write(&[1, 2, 3, 4, 5], &stop, &seek), 5);
        let mut out = [0u8; 3];
        assert_eq!(ring.read(&mut out), 3);
        assert_eq!(out, [1, 2, 3]);

        assert_eq!(ring.write(&[6, 7, 8, 9, 10], &stop, &seek), 5);
        let mut out2 = [0u8; 7];
        assert_eq!(ring.read(&mut out2), 7);
        assert_eq!(out2, [4, 5, 6, 7, 8, 9, 10]);
    }
}
