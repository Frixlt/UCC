// SPDX-License-Identifier: GPL-2.0-only
//! Fixed-capacity `no_std` WMI event ring buffer for `uwcc-rs`.
//!
//! Designed for zero-allocation use in both kernel-space (`uwcc_rs.rs`)
//! and host unit tests (`cargo test` / `rustc --test`).

/// Fixed capacity of the WMI event ring buffer (matches `UWCC_WMI_RING_CAPACITY`).
pub(crate) const WMI_RING_CAPACITY: usize = 64;
const _: () = assert!(WMI_RING_CAPACITY.is_power_of_two());
const WMI_RING_MASK: usize = WMI_RING_CAPACITY - 1;

/// Binary-compatible representation of `struct uwcc_wmi_event` from `uapi/uwcc.h`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct WmiEvent {
    /// Monotonic kernel timestamp (`CLOCK_MONOTONIC`, nanoseconds).
    pub timestamp_ns: u64,
    /// Firmware WMI event code.
    pub code: u32,
    /// Auxiliary event payload.
    pub payload: u32,
}

const _: () = assert!(core::mem::size_of::<WmiEvent>() == 16);

/// Fixed-size FIFO ring buffer with monotonic sequence numbers and oldest-drop overwrite semantics.
///
/// Supports multiple independent readers via per-fd monotonic `read_seq` cursors
/// (`write_seq() (wrapped by uwcc_rs_wmi_open_cursor)` / `peek_at` / `has_data_at`) as well as legacy destructive `pop`.
pub(crate) struct WmiRingBuffer {
    entries: [WmiEvent; WMI_RING_CAPACITY],
    write_seq: u64,
    len: usize,
    #[cfg(test)]
    dropped: u64,
}

impl WmiRingBuffer {
    /// Creates an empty ring buffer.
    pub(crate) const fn new() -> Self {
        Self {
            entries: [WmiEvent {
                timestamp_ns: 0,
                code: 0,
                payload: 0,
            }; WMI_RING_CAPACITY],
            write_seq: 0,
            len: 0,
            #[cfg(test)]
            dropped: 0,
        }
    }

    /// Returns the monotonic sequence number of the oldest event currently retained.
    #[inline]
    pub(crate) const fn oldest_seq(&self) -> u64 {
        self.write_seq.wrapping_sub(self.len as u64)
    }

    /// Returns the next sequence number that will be assigned on `push()`.
    #[inline]
    pub(crate) const fn write_seq(&self) -> u64 {
        self.write_seq
    }

    /// Appends an event to the ring buffer.
    ///
    /// Returns `true` if inserted without overwriting an unread event, or
    /// `false` if the buffer was full and the oldest entry was overwritten.
    pub(crate) fn push(&mut self, event: WmiEvent) -> bool {
        let mut no_drop = true;
        if self.len == WMI_RING_CAPACITY {
            #[cfg(test)]
            {
                self.dropped = self.dropped.saturating_add(1);
            }
            no_drop = false;
        } else {
            self.len = self.len.saturating_add(1);
        }

        let slot = (self.write_seq as usize) & WMI_RING_MASK;
        self.entries[slot] = event;
        self.write_seq = self.write_seq.wrapping_add(1);
        no_drop
    }

    /// Peeks the next unread event for a reader at monotonic cursor `read_seq`.
    ///
    /// Returns `Some((event, next_seq, skipped))` without mutating the ring buffer.
    /// If `read_seq` fell behind the oldest retained entry, it resyncs to `oldest_seq()`
    /// and reports the number of skipped events in `skipped`.
    pub(crate) fn peek_at(&self, read_seq: u64) -> Option<(WmiEvent, u64, u64)> {
        let behind = self.write_seq.wrapping_sub(read_seq);
        if self.len == 0 || behind == 0 || behind > (1u64 << 63) {
            return None;
        }

        let oldest = self.oldest_seq();
        let len_u64 = self.len as u64;
        let (effective_seq, skipped) = if behind > len_u64 {
            (oldest, behind - len_u64)
        } else {
            (read_seq, 0)
        };

        let slot = (effective_seq as usize) & WMI_RING_MASK;
        Some((self.entries[slot], effective_seq.wrapping_add(1), skipped))
    }

    /// Returns `true` if there is at least one unread event at or after `read_seq`.
    #[cfg(test)]
    #[inline]
    pub(crate) const fn has_data_at(&self, read_seq: u64) -> bool {
        let behind = self.write_seq.wrapping_sub(read_seq);
        self.len > 0 && behind > 0 && behind <= (1u64 << 63)
    }

    /// Removes and returns the oldest event, or `None` if empty.
    #[cfg(test)]
    pub(crate) fn pop(&mut self) -> Option<WmiEvent> {
        if self.len == 0 {
            return None;
        }

        let oldest = self.oldest_seq();
        let slot = (oldest as usize) & WMI_RING_MASK;
        let event = self.entries[slot];
        self.len -= 1;
        Some(event)
    }

    /// Returns `true` when no events are queued.
    #[cfg(test)]
    #[inline]
    pub(crate) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `true` when the buffer is at capacity.
    #[cfg(test)]
    #[inline]
    pub(crate) const fn is_full(&self) -> bool {
        self.len == WMI_RING_CAPACITY
    }

    /// Returns the number of queued unread events.
    #[cfg(test)]
    #[inline]
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    /// Returns the total number of overwritten events since initialization.
    #[cfg(test)]
    #[inline]
    pub(crate) const fn dropped_count(&self) -> u64 {
        self.dropped
    }

    /// Empties all queued events while preserving the dropped counter and monotonic `write_seq`.
    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }
}

impl Default for WmiRingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_order_and_empty_pop() {
        let mut rb = WmiRingBuffer::new();
        assert!(rb.is_empty());
        assert_eq!(rb.pop(), None);

        let e1 = WmiEvent {
            timestamp_ns: 100,
            code: 0x01,
            payload: 0xAA,
        };
        let e2 = WmiEvent {
            timestamp_ns: 200,
            code: 0x02,
            payload: 0xBB,
        };

        assert!(rb.push(e1));
        assert!(rb.push(e2));
        assert_eq!(rb.len(), 2);
        assert_eq!(rb.pop(), Some(e1));
        assert_eq!(rb.pop(), Some(e2));
        assert_eq!(rb.pop(), None);
        assert!(rb.is_empty());
        assert_eq!(rb.dropped_count(), 0);
    }

    #[test]
    fn overflow_drops_oldest_and_tracks_count() {
        let mut rb = WmiRingBuffer::new();
        for i in 0..WMI_RING_CAPACITY {
            assert!(rb.push(WmiEvent {
                timestamp_ns: i as u64,
                code: i as u32,
                payload: 0,
            }));
        }
        assert!(rb.is_full());

        // Push 5 extra events; oldest 5 (0..5) must be dropped.
        for i in WMI_RING_CAPACITY..(WMI_RING_CAPACITY + 5) {
            assert!(!rb.push(WmiEvent {
                timestamp_ns: i as u64,
                code: i as u32,
                payload: 1,
            }));
        }

        assert_eq!(rb.len(), WMI_RING_CAPACITY);
        assert_eq!(rb.dropped_count(), 5);

        let first = rb.pop().expect("ring non-empty");
        assert_eq!(first.code, 5);
        assert_eq!(rb.len(), WMI_RING_CAPACITY - 1);
    }

    #[test]
    fn wrap_around_and_clear() {
        let mut rb = WmiRingBuffer::new();
        for round in 0..4u32 {
            for i in 0..40u32 {
                let code = round * 100 + i;
                assert!(rb.push(WmiEvent {
                    timestamp_ns: code as u64,
                    code,
                    payload: round,
                }));
            }
            for i in 0..40u32 {
                let expected = round * 100 + i;
                assert_eq!(rb.pop().map(|e| e.code), Some(expected));
            }
            assert!(rb.is_empty());
        }

        assert!(rb.push(WmiEvent {
            timestamp_ns: 999,
            code: 42,
            payload: 0,
        }));
        rb.clear();
        assert!(rb.is_empty());
        assert_eq!(rb.pop(), None);
    }

    #[test]
    fn ring_buffer_overflow_three_times_capacity_and_clear_preserves_dropped() {
        let mut rb = WmiRingBuffer::new();
        let total = WMI_RING_CAPACITY * 3;
        let expected_dropped = (WMI_RING_CAPACITY * 2) as u64;

        for i in 0..total {
            let no_drop = rb.push(WmiEvent {
                timestamp_ns: (i as u64) * 10,
                code: i as u32,
                payload: (i as u32) ^ 0xA5A5,
            });
            assert_eq!(no_drop, i < WMI_RING_CAPACITY);
        }

        assert!(rb.is_full());
        assert_eq!(rb.len(), WMI_RING_CAPACITY);
        assert_eq!(rb.dropped_count(), expected_dropped);

        for expected in (WMI_RING_CAPACITY * 2)..total {
            let ev = rb.pop().expect("ring must contain newest events");
            assert_eq!(ev.timestamp_ns, (expected as u64) * 10);
            assert_eq!(ev.code, expected as u32);
            assert_eq!(ev.payload, (expected as u32) ^ 0xA5A5);
        }

        assert!(rb.is_empty());
        assert_eq!(rb.len(), 0);
        assert_eq!(rb.pop(), None);
        assert_eq!(rb.dropped_count(), expected_dropped);

        assert!(rb.push(WmiEvent {
            timestamp_ns: 9_999,
            code: 0xDEAD,
            payload: 0xBEEF,
        }));
        assert_eq!(rb.len(), 1);

        rb.clear();
        assert!(rb.is_empty());
        assert_eq!(rb.len(), 0);
        assert_eq!(rb.pop(), None);
        assert_eq!(rb.dropped_count(), expected_dropped);
    }

    #[test]
    fn multi_reader_independent_cursors_and_overrun_resync() {
        let mut rb = WmiRingBuffer::new();
        let mut cursor_a = rb.oldest_seq();
        let mut cursor_b = rb.oldest_seq();
        assert!(!rb.has_data_at(cursor_a));
        assert_eq!(rb.peek_at(cursor_a), None);

        for i in 0..3u32 {
            assert!(rb.push(WmiEvent {
                timestamp_ns: (i as u64) * 100,
                code: 0x10 + i,
                payload: i,
            }));
        }

        // Reader A reads all 3 events without stealing from Reader B.
        for i in 0..3u32 {
            assert!(rb.has_data_at(cursor_a));
            let (ev, next_seq, skipped) = rb.peek_at(cursor_a).expect("event for A");
            assert_eq!(ev.code, 0x10 + i);
            assert_eq!(skipped, 0);
            // Peek without advancing must return the exact same event (copy_to_user retry safety).
            let (ev_retry, next_retry, skipped_retry) = rb.peek_at(cursor_a).expect("retry for A");
            assert_eq!(ev_retry, ev);
            assert_eq!(next_retry, next_seq);
            assert_eq!(skipped_retry, 0);
            cursor_a = next_seq;
        }
        assert!(!rb.has_data_at(cursor_a));
        assert_eq!(cursor_a, rb.write_seq());

        // Reader B still sees event 0.
        let (ev_b0, next_b0, skipped_b0) = rb.peek_at(cursor_b).expect("event 0 for B");
        assert_eq!(ev_b0.code, 0x10);
        assert_eq!(skipped_b0, 0);
        cursor_b = next_b0;

        // Overflow the ring by pushing WMI_RING_CAPACITY + 5 more events while B stalls.
        for i in 3..(WMI_RING_CAPACITY as u32 + 8) {
            let _ = rb.push(WmiEvent {
                timestamp_ns: (i as u64) * 100,
                code: 0x10 + i,
                payload: i,
            });
        }

        // Reader B must resync to oldest_seq() and report skipped count.
        let expected_oldest = rb.oldest_seq();
        let expected_skipped = expected_oldest - cursor_b;
        assert!(expected_skipped > 0);
        let (ev_resync, next_resync, skipped) = rb.peek_at(cursor_b).expect("resync for B");
        assert_eq!(skipped, expected_skipped);
        assert_eq!(ev_resync.code, 0x10 + expected_oldest as u32);
        assert_eq!(next_resync, expected_oldest + 1);
    }

    #[test]
    fn open_at_tail_skips_historical_events_and_reads_only_new() {
        let mut rb = WmiRingBuffer::new();

        for i in 0..(WMI_RING_CAPACITY as u32 + 10) {
            let _ = rb.push(WmiEvent {
                timestamp_ns: (i as u64) * 50,
                code: 0x100 + i,
                payload: i,
            });
        }

        let mut cursor = rb.write_seq();
        assert!(!rb.has_data_at(cursor));
        assert_eq!(rb.peek_at(cursor), None);

        let ev1 = WmiEvent {
            timestamp_ns: 90_000,
            code: 0x501,
            payload: 0x11,
        };
        let ev2 = WmiEvent {
            timestamp_ns: 90_100,
            code: 0x502,
            payload: 0x22,
        };
        let _ = rb.push(ev1);
        let _ = rb.push(ev2);

        assert!(rb.has_data_at(cursor));
        let (got1, next1, skipped1) = rb.peek_at(cursor).expect("first live event");
        assert_eq!(got1, ev1);
        assert_eq!(skipped1, 0);
        cursor = next1;

        let (got2, next2, skipped2) = rb.peek_at(cursor).expect("second live event");
        assert_eq!(got2, ev2);
        assert_eq!(skipped2, 0);
        cursor = next2;

        assert!(!rb.has_data_at(cursor));
        assert_eq!(rb.peek_at(cursor), None);
        assert_eq!(cursor, rb.write_seq());
    }

    #[test]
    fn wraparound_near_u64_max_preserves_fifo_and_cursors() {
        let mut rb = WmiRingBuffer::new();
        rb.write_seq = u64::MAX - 2;
        let start_cursor = rb.write_seq();

        for i in 0..6u32 {
            assert!(rb.push(WmiEvent {
                timestamp_ns: 1000 + u64::from(i),
                code: 0x10 + i,
                payload: i,
            }));
        }
        assert_eq!(rb.len(), 6);
        assert_eq!(rb.write_seq(), 3);
        assert_eq!(rb.oldest_seq(), u64::MAX - 2);
        assert!(rb.has_data_at(start_cursor));

        let mut cursor = start_cursor;
        for i in 0..6u32 {
            let (ev, next_seq, skipped) = rb.peek_at(cursor).expect("event expected across wrap");
            assert_eq!(ev.code, 0x10 + i);
            assert_eq!(skipped, 0);
            cursor = next_seq;
        }
        assert_eq!(cursor, rb.write_seq());
        assert_eq!(rb.peek_at(cursor), None);
        assert!(!rb.has_data_at(cursor));
    }
}
