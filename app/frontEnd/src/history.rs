//! Fixed-size sample history for the Performance tab graphs.

use shared::SystemStats;
use std::collections::VecDeque;

/// Number of samples kept per series (the graphs show "the last 60 samples").
pub const HISTORY_LEN: usize = 60;

/// A fixed-capacity FIFO: pushing onto a full buffer drops the oldest value.
#[derive(Debug, Clone)]
pub struct RingBuffer<T> {
    buf: VecDeque<T>,
    capacity: usize,
}

impl<T: Copy> RingBuffer<T> {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "RingBuffer capacity must be > 0");
        Self {
            buf: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn push(&mut self, value: T) {
        if self.buf.len() == self.capacity {
            self.buf.pop_front();
        }
        self.buf.push_back(value);
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Most recent value, if any.
    #[cfg(test)]
    pub fn latest(&self) -> Option<T> {
        self.buf.back().copied()
    }

    /// Values from oldest to newest.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = T> + '_ {
        self.buf.iter().copied()
    }
}

impl RingBuffer<f32> {
    /// Largest value in the buffer (0 when empty).
    pub fn max(&self) -> f32 {
        self.iter().fold(0.0, f32::max)
    }
}

/// Rolling history of the whole-machine numbers.
#[derive(Debug, Clone)]
pub struct History {
    /// Average CPU %, 0..=100.
    pub cpu: RingBuffer<f32>,
    /// Memory used %, 0..=100.
    pub memory: RingBuffer<f32>,
    /// Bytes per second.
    pub disk_read: RingBuffer<f32>,
    pub disk_write: RingBuffer<f32>,
    pub net_rx: RingBuffer<f32>,
    pub net_tx: RingBuffer<f32>,
}

impl Default for History {
    fn default() -> Self {
        Self::new(HISTORY_LEN)
    }
}

impl History {
    pub fn new(capacity: usize) -> Self {
        Self {
            cpu: RingBuffer::new(capacity),
            memory: RingBuffer::new(capacity),
            disk_read: RingBuffer::new(capacity),
            disk_write: RingBuffer::new(capacity),
            net_rx: RingBuffer::new(capacity),
            net_tx: RingBuffer::new(capacity),
        }
    }

    pub fn push(&mut self, stats: &SystemStats, interval_secs: f32) {
        self.cpu.push(stats.cpu_percent.clamp(0.0, 100.0));
        self.memory
            .push(percent(stats.memory_used_bytes, stats.memory_total_bytes));
        self.disk_read
            .push(rate(stats.disk_read_bytes, interval_secs));
        self.disk_write
            .push(rate(stats.disk_write_bytes, interval_secs));
        self.net_rx.push(rate(stats.net_rx_bytes, interval_secs));
        self.net_tx.push(rate(stats.net_tx_bytes, interval_secs));
    }
}

/// `part / whole` as a percentage, 0 when `whole` is 0.
pub fn percent(part: u64, whole: u64) -> f32 {
    if whole == 0 {
        0.0
    } else {
        (part as f64 / whole as f64 * 100.0) as f32
    }
}

/// Bytes over `secs` as bytes/second, 0 for a non-positive interval.
pub fn rate(bytes: u64, secs: f32) -> f32 {
    if secs <= 0.0 {
        0.0
    } else {
        (bytes as f64 / secs as f64) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_drops_oldest() {
        let mut rb = RingBuffer::new(3);
        assert!(rb.is_empty());
        assert_eq!(rb.latest(), None);
        for v in 1..=5 {
            rb.push(v);
        }
        assert_eq!(rb.len(), 3);
        assert_eq!(rb.capacity(), 3);
        assert_eq!(rb.iter().collect::<Vec<_>>(), vec![3, 4, 5]);
        assert_eq!(rb.latest(), Some(5));
    }

    #[test]
    fn ring_buffer_max() {
        let mut rb = RingBuffer::new(4);
        assert_eq!(rb.max(), 0.0);
        rb.push(2.0);
        rb.push(7.5);
        rb.push(1.0);
        assert_eq!(rb.max(), 7.5);
    }

    #[test]
    fn history_push_converts_to_rates_and_percent() {
        let mut h = History::new(2);
        let stats = SystemStats {
            cpu_percent: 150.0, // clamped
            memory_used_bytes: 25,
            memory_total_bytes: 100,
            disk_read_bytes: 2048,
            disk_write_bytes: 1024,
            net_rx_bytes: 500,
            net_tx_bytes: 0,
            ..Default::default()
        };
        h.push(&stats, 2.0);
        assert_eq!(h.cpu.latest(), Some(100.0));
        assert_eq!(h.memory.latest(), Some(25.0));
        assert_eq!(h.disk_read.latest(), Some(1024.0));
        assert_eq!(h.disk_write.latest(), Some(512.0));
        assert_eq!(h.net_rx.latest(), Some(250.0));
        assert_eq!(h.net_tx.latest(), Some(0.0));
    }

    #[test]
    fn helpers_handle_zero() {
        assert_eq!(percent(5, 0), 0.0);
        assert_eq!(rate(5, 0.0), 0.0);
        assert_eq!(rate(5, -1.0), 0.0);
    }
}
