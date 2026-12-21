//! Bounded scrollback with absolute byte sequence numbers (`Host/Ring.cs`).
//!
//! `end()` is the sequence just past the newest byte; a viewer that last saw sequence N asks for
//! everything after N and gets exactly that when the ring still holds it, or the whole ring (and a
//! new start) when it doesn't.

use std::sync::{Mutex, MutexGuard};

struct Inner {
    buf: Vec<u8>,
    head: usize,
    count: usize,
    base: i64,
}

pub struct Ring {
    inner: Mutex<Inner>,
}

impl Ring {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                buf: vec![0; capacity.max(1)],
                head: 0,
                count: 0,
                base: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn capacity(&self) -> usize {
        self.lock().buf.len()
    }

    pub fn start(&self) -> i64 {
        self.lock().base
    }

    pub fn end(&self) -> i64 {
        let r = self.lock();
        r.base + r.count as i64
    }

    pub fn append(&self, data: &[u8]) {
        let mut guard = self.lock();
        let r = &mut *guard;
        let cap = r.buf.len();
        if data.len() >= cap {
            r.buf.copy_from_slice(&data[data.len() - cap..]);
            r.base += (r.count + data.len() - cap) as i64;
            r.head = 0;
            r.count = cap;
            return;
        }
        let overflow = (r.count + data.len()).saturating_sub(cap);
        if overflow > 0 {
            r.head = (r.head + overflow) % cap;
            r.count -= overflow;
            r.base += overflow as i64;
        }
        let tail = (r.head + r.count) % cap;
        let first = data.len().min(cap - tail);
        r.buf[tail..tail + first].copy_from_slice(&data[..first]);
        r.buf[..data.len() - first].copy_from_slice(&data[first..]);
        r.count += data.len();
    }

    /// Drops everything held. Sequence numbers go on from where they were, so a viewer that asks
    /// for what follows the last byte it saw is answered from here; returns that place.
    pub fn clear(&self) -> i64 {
        let mut r = self.lock();
        r.base += r.count as i64;
        r.count = 0;
        r.head = 0;
        r.base
    }

    /// Bytes from sequence `after` to the end, clamped to what is held.
    pub fn since(&self, after: i64) -> (i64, Vec<u8>) {
        let r = self.lock();
        let cap = r.buf.len();
        let from = after.clamp(r.base, r.base + r.count as i64);
        let skip = (from - r.base) as usize;
        let len = r.count - skip;
        let mut out = Vec::with_capacity(len);
        let idx = (r.head + skip) % cap;
        let first = len.min(cap - idx);
        out.extend_from_slice(&r.buf[idx..idx + first]);
        out.extend_from_slice(&r.buf[..len - first]);
        (from, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_emptied_scrollback_goes_on_counting_from_where_it_was() {
        let ring = Ring::new(64);
        ring.append(b"0123456789");
        assert_eq!(ring.clear(), 10);
        assert_eq!((ring.start(), ring.end()), (10, 10));
        assert_eq!(ring.since(10), (10, Vec::new()));
        assert_eq!(ring.since(4), (10, Vec::new()));
        ring.append(b"abc");
        assert_eq!(ring.since(0), (10, b"abc".to_vec()));
        assert_eq!(ring.end(), 13);
        ring.append(&[0u8; 100]);
        assert_eq!(ring.clear(), 113);
        ring.append(b"xy");
        assert_eq!(ring.since(50), (113, b"xy".to_vec()));
    }

    #[test]
    fn a_viewer_gets_exactly_what_follows_what_it_saw_while_the_ring_holds_it() {
        let ring = Ring::new(8);
        ring.append(b"abcde");
        assert_eq!(ring.since(2), (2, b"cde".to_vec()));
        assert_eq!(ring.since(5), (5, Vec::new()));
        assert_eq!(ring.since(99), (5, Vec::new()));
        assert_eq!(ring.since(-3), (0, b"abcde".to_vec()));
    }

    #[test]
    fn appends_that_wrap_keep_the_newest_bytes_in_order() {
        let ring = Ring::new(8);
        ring.append(b"abcdef");
        ring.append(b"ghij");
        assert_eq!((ring.start(), ring.end()), (2, 10));
        assert_eq!(ring.since(0), (2, b"cdefghij".to_vec()));
        assert_eq!(ring.since(7), (7, b"hij".to_vec()));
        ring.append(b"k");
        assert_eq!(ring.since(0), (3, b"defghijk".to_vec()));
    }

    #[test]
    fn an_append_larger_than_the_ring_keeps_only_its_tail() {
        let ring = Ring::new(4);
        ring.append(b"xy");
        ring.append(b"0123456789");
        assert_eq!((ring.start(), ring.end()), (8, 12));
        assert_eq!(ring.since(0), (8, b"6789".to_vec()));
        ring.append(b"0123");
        assert_eq!(ring.since(0), (12, b"0123".to_vec()));
    }

    #[test]
    fn the_ring_is_shared_across_threads() {
        let ring = std::sync::Arc::new(Ring::new(1024));
        let writers: Vec<_> = (0..4)
            .map(|_| {
                let ring = ring.clone();
                std::thread::spawn(move || {
                    for _ in 0..100 {
                        ring.append(b"ab");
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        assert_eq!(ring.end(), 800);
        assert_eq!(ring.since(0).1.len(), 800);
    }
}
