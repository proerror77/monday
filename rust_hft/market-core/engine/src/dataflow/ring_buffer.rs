//! Lock-free SPSC (Single Producer Single Consumer) ring buffer backed by `rtrb`.
//!
//! Soundness is enforced statically by Rust's type system:
//! - [`SpscProducer`] and [`SpscConsumer`] are `!Clone` and require `&mut self`
//!   for mutation (`send` / `recv`), eliminating safe-Rust data races.
//! - Zero custom `unsafe` code is used in this module.

/// Single-producer handle for the bounded lock-free SPSC ring buffer.
pub struct SpscProducer<T> {
    inner: rtrb::Producer<T>,
}

impl<T> SpscProducer<T> {
    /// Attempt to push an item without blocking. Returns `Err(item)` if the ring is full.
    #[inline]
    pub fn send(&mut self, item: T) -> Result<(), T> {
        self.inner
            .push(item)
            .map_err(|rtrb::PushError::Full(item)| item)
    }

    /// Return `true` if no free slots are currently available.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.inner.is_full()
    }

    /// Return `true` if the paired consumer has been dropped.
    #[inline]
    pub fn is_abandoned(&self) -> bool {
        self.inner.is_abandoned()
    }

    /// Return current fill ratio in `[0.0, 1.0]`.
    #[inline]
    pub fn utilization(&self) -> f64 {
        let capacity = self.inner.buffer().capacity();
        if capacity == 0 {
            return 0.0;
        }
        let used = capacity.saturating_sub(self.inner.slots());
        used as f64 / capacity as f64
    }

    /// Return the usable capacity of the underlying ring buffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.buffer().capacity()
    }
}

/// Single-consumer handle for the bounded lock-free SPSC ring buffer.
pub struct SpscConsumer<T> {
    inner: rtrb::Consumer<T>,
}

impl<T> SpscConsumer<T> {
    /// Attempt to pop the oldest item without blocking.
    #[inline]
    pub fn recv(&mut self) -> Option<T> {
        self.inner.pop().ok()
    }

    /// Return `true` if no items are currently available to read.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Capture the published FIFO prefix while the caller owns the sole consumer.
    /// Later producer appends do not extend this prefix.
    #[inline]
    pub(crate) fn pending_len(&self) -> usize {
        self.inner.slots()
    }

    /// Return current fill ratio in `[0.0, 1.0]`.
    #[inline]
    pub fn utilization(&self) -> f64 {
        let capacity = self.inner.buffer().capacity();
        if capacity == 0 {
            return 0.0;
        }
        let used = self.inner.slots();
        used as f64 / capacity as f64
    }

    /// Return the usable capacity of the underlying ring buffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.buffer().capacity()
    }
}

/// Create a bounded lock-free SPSC ring buffer pair.
///
/// Rounds `capacity.max(2)` up to a power of two and reserves one sentinel slot
/// (`next_power_of_two() - 1` usable slots) to preserve existing queue sizing contracts.
pub fn spsc_ring_buffer<T>(capacity: usize) -> (SpscProducer<T>, SpscConsumer<T>) {
    let usable_capacity = capacity.max(2).next_power_of_two() - 1;
    let (producer, consumer) = rtrb::RingBuffer::new(usable_capacity);
    (
        SpscProducer { inner: producer },
        SpscConsumer { inner: consumer },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_push_pop_and_capacity() {
        let (mut producer, mut consumer) = spsc_ring_buffer(4); // usable = 3
        assert!(producer.send(1).is_ok());
        assert!(producer.send(2).is_ok());
        assert!(producer.send(3).is_ok());
        assert!(producer.is_full());
        assert_eq!(producer.send(4), Err(4));

        assert_eq!(consumer.recv(), Some(1));
        assert_eq!(consumer.recv(), Some(2));
        assert_eq!(consumer.recv(), Some(3));
        assert_eq!(consumer.recv(), None);
        assert!(consumer.is_empty());

        // Push again after draining
        assert!(producer.send(5).is_ok());
        assert_eq!(consumer.recv(), Some(5));
    }

    #[test]
    fn test_wraparound() {
        let (mut producer, mut consumer) = spsc_ring_buffer(4); // usable = 3

        for iteration in 0..3 {
            for i in 0..3 {
                let value = iteration * 3 + i + 1;
                assert!(
                    producer.send(value).is_ok(),
                    "Failed to send {value} in iteration {iteration}"
                );
            }

            for i in 0..3 {
                let expected = iteration * 3 + i + 1;
                assert_eq!(
                    consumer.recv(),
                    Some(expected),
                    "Failed to recv in iteration {iteration}"
                );
            }

            assert!(
                consumer.recv().is_none(),
                "Buffer should be empty after consuming all"
            );
        }
    }

    #[test]
    fn pending_len_captures_wrapped_non_power_of_two_queue() {
        let (mut producer, mut consumer) = spsc_ring_buffer(5);
        for value in 0..7 {
            producer.send(value).unwrap();
        }
        assert_eq!(consumer.pending_len(), 7);
        for value in 0..4 {
            assert_eq!(consumer.recv(), Some(value));
        }
        assert_eq!(consumer.pending_len(), 3);
        for value in 7..11 {
            producer.send(value).unwrap();
        }
        assert_eq!(consumer.pending_len(), 7);
        for value in 4..11 {
            assert_eq!(consumer.recv(), Some(value));
        }
        producer.send(11).unwrap();
        assert_eq!(consumer.pending_len(), 1);
        assert_eq!(consumer.recv(), Some(11));
        assert_eq!(consumer.pending_len(), 0);
    }

    #[test]
    fn test_utilization_metrics() {
        let (mut producer, mut consumer) = spsc_ring_buffer(8);

        assert_eq!(
            producer.utilization(),
            0.0,
            "Empty buffer should have 0% utilization"
        );

        // Fill 3 out of 7 usable slots (~42.9%)
        for i in 0..3 {
            assert!(producer.send(i).is_ok());
        }
        let util = producer.utilization();
        assert!(
            util > 0.4 && util < 0.5,
            "Expected ~43% utilization, got {util}"
        );

        // Consume one (2 out of 7 usable slots, ~28.6%)
        assert_eq!(consumer.recv(), Some(0));
        let util_after = consumer.utilization();
        assert!(
            util_after > 0.25 && util_after < 0.35,
            "Expected ~29% utilization, got {util_after}"
        );
    }

    #[test]
    fn concurrent_spsc_preserves_fifo_order_across_threads() {
        fn assert_send<T: Send>() {}
        assert_send::<SpscProducer<u64>>();
        assert_send::<SpscConsumer<u64>>();

        const COUNT: u64 = 10_000;
        let (mut producer, mut consumer) = spsc_ring_buffer::<u64>(64);

        let prod_handle = std::thread::spawn(move || {
            for value in 0..COUNT {
                let mut pending = value;
                while let Err(rejected) = producer.send(pending) {
                    pending = rejected;
                    std::hint::spin_loop();
                }
            }
        });

        let cons_handle = std::thread::spawn(move || {
            let mut expected = 0u64;
            while expected < COUNT {
                if let Some(value) = consumer.recv() {
                    assert_eq!(value, expected, "FIFO order violated");
                    expected += 1;
                } else {
                    std::hint::spin_loop();
                }
            }
        });

        prod_handle.join().unwrap();
        cons_handle.join().unwrap();
    }
}
