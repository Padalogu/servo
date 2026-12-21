/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::mem;
use std::panic::Location;

use malloc_size_of_derive::MallocSizeOf;
use serde::Serialize;

use super::{GenericSender, SendResult};

/// A buffered sender that collects individual messages (`U`) and sends them
/// as a single batched message (`T`) via a user-provided packing closure.
///
/// The buffer is flushed automatically when it reaches `max_buffer` items,
/// when adding a message would exceed or reach an optional `max_weight`
/// (e.g., an IPC file-descriptor budget), or explicitly via
/// [`flush`](GenericBufferedSender::flush).
/// [`send_immediate`](GenericBufferedSender::send_immediate)
/// combines the current buffer contents with the new message into a single
/// packed message when doing so fits within `max_weight`, or flushes the
/// existing buffer first and sends the new message alone to preserve ordering
/// without exceeding the limit.
#[derive(MallocSizeOf)]
pub struct GenericBufferedSender<T, U>
where
    T: Serialize,
{
    sender: GenericSender<T>,
    buffer: RefCell<Vec<U>>,
    buffered_weight: Cell<usize>,
    #[ignore_malloc_size_of = "dyn are difficult to measure"]
    buffering: Box<dyn Fn(Vec<U>) -> T>,
    max_buffer: usize,
    #[ignore_malloc_size_of = "dyn are difficult to measure"]
    weight_fn: Option<Box<dyn Fn(&U) -> usize>>,
    max_weight: Option<usize>,
}

impl<T: Serialize, U> GenericBufferedSender<T, U> {
    /// Create a new buffered sender.
    ///
    /// * `sender` — the underlying `GenericSender<T>` that delivers packed messages.
    /// * `buffering` — closure that packs a `Vec<U>` into a single `T`.
    /// * `max_buffer` — automatic flush is triggered when the buffer reaches this size.
    pub fn new(
        sender: GenericSender<T>,
        buffering: Box<dyn Fn(Vec<U>) -> T>,
        max_buffer: usize,
    ) -> Self {
        Self {
            sender,
            buffer: RefCell::new(Vec::new()),
            buffered_weight: Cell::new(0),
            buffering,
            max_buffer,
            weight_fn: None,
            max_weight: None,
        }
    }

    /// Attach a weight estimator and maximum per-batch weight limit (such as an IPC
    /// file-descriptor budget). Before adding or combining an item that would cause the
    /// buffered weight to exceed `max_weight`, any pending buffered items are flushed first.
    pub fn with_weight_limit(
        mut self,
        max_weight: usize,
        weight_fn: Box<dyn Fn(&U) -> usize>,
    ) -> Self {
        self.max_weight = Some(max_weight);
        self.weight_fn = Some(weight_fn);
        self
    }

    /// Returns `true` if the buffer contains no pending messages.
    pub fn is_empty(&self) -> bool {
        self.buffer.borrow().is_empty()
    }

    /// Returns the number of pending messages in the buffer.
    pub fn len(&self) -> usize {
        self.buffer.borrow().len()
    }

    /// Returns the accumulated weight of pending messages currently in the buffer.
    pub fn buffered_weight(&self) -> usize {
        self.buffered_weight.get()
    }

    fn item_weight(&self, msg: &U) -> usize {
        self.weight_fn.as_ref().map_or(0, |weight_fn| weight_fn(msg))
    }

    /// Buffer a message for later batched delivery.
    ///
    /// If adding `msg` would exceed `max_weight` while the buffer is non-empty,
    /// the existing buffer is flushed first. If the buffer then reaches `max_buffer`
    /// items or `max_weight`, an automatic flush is triggered.
    pub fn send(&self, msg: U) -> SendResult {
        let weight = self.item_weight(&msg);
        if let Some(max_weight) = self.max_weight &&
            !self.buffer.borrow().is_empty() &&
            self.buffered_weight.get().saturating_add(weight) > max_weight
        {
            self.flush()?;
        }
        let next_len = self.buffer.borrow().len() + 1;
        let next_weight = self.buffered_weight.get().saturating_add(weight);
        let reached_max_buffer = next_len >= self.max_buffer;
        let reached_max_weight = self
            .max_weight
            .is_some_and(|max_weight| next_weight >= max_weight);
        if reached_max_buffer || reached_max_weight {
            self.send_immediate(msg)
        } else {
            self.buffer.borrow_mut().push(msg);
            self.buffered_weight.set(next_weight);
            Ok(())
        }
    }

    #[inline]
    #[track_caller]
    /// Buffer a message for later batched delivery.
    ///
    /// If the buffer reaches `max_buffer` items an automatic flush is triggered.
    /// Errors on automatic flush are logged.
    pub fn send_or_warn(&self, msg: U) {
        if let Err(error) = self.send(msg) {
            let location = Location::caller();
            log::warn!("Failed to send buffered messages due to `{error}` at {location:?}");
        }
    }

    /// Deliver a message immediately, combining it with any buffered messages into a
    /// single packed `T` when doing so stays within `max_weight`. If combining would
    /// exceed `max_weight`, the existing buffer is flushed first and `msg` is sent alone.
    pub fn send_immediate(&self, msg: U) -> SendResult {
        let weight = self.item_weight(&msg);
        if let Some(max_weight) = self.max_weight &&
            !self.buffer.borrow().is_empty() &&
            self.buffered_weight.get().saturating_add(weight) > max_weight
        {
            self.flush()?;
        }
        let mut buffer = self.buffer.borrow_mut();
        buffer.push(msg);
        let msgs = mem::take(&mut *buffer);
        self.buffered_weight.set(0);
        drop(buffer);
        let packed = (self.buffering)(msgs);
        self.sender.send(packed)
    }

    #[inline]
    #[track_caller]
    /// Deliver a message immediately, combining it with any
    /// buffered messages into a single packed `T`.
    ///
    /// Errors are logged.
    pub fn send_immediate_or_warn(&self, msg: U) {
        if let Err(error) = self.send_immediate(msg) {
            let location = Location::caller();
            log::warn!(
                "Failed to send (immediate) buffered messages due to `{error}` at {location:?}"
            );
        }
    }

    /// Flush all buffered messages by packing them into a single `T` and
    /// sending it.
    pub fn flush(&self) -> SendResult {
        let mut buffer = self.buffer.borrow_mut();
        if buffer.is_empty() {
            self.buffered_weight.set(0);
            return Ok(());
        }
        let msgs = mem::take(&mut *buffer);
        self.buffered_weight.set(0);
        drop(buffer);
        let packed = (self.buffering)(msgs);
        self.sender.send(packed)
    }

    #[inline]
    #[track_caller]
    /// Flush all buffered messages by packing them into a single `T` and sending it.
    /// Errors are logged
    pub fn flush_or_warn(&self) {
        if let Err(error) = self.flush() {
            let location = Location::caller();
            log::warn!("Failed to flush buffered messages due to `{error}` at {location:?}");
        }
    }

    /// Discard all buffered messages without sending them.
    pub fn discard(&self) {
        self.buffer.borrow_mut().clear();
        self.buffered_weight.set(0);
    }
}

impl<T: Serialize, U> Drop for GenericBufferedSender<T, U> {
    fn drop(&mut self) {
        // Best-effort flush on drop. Ignore send failures.
        let _ = self.flush();
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::GenericBufferedSender;
    use crate::generic_channel::{self, SAFE_MAX_IPC_FDS};

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    struct WeightedItem {
        id: usize,
        fds: usize,
    }

    #[test]
    fn buffered_sender_splits_batches_at_safe_max_ipc_fds() {
        let (tx, rx) = generic_channel::channel::<Vec<WeightedItem>>().unwrap();
        let buffered = GenericBufferedSender::new(tx, Box::new(|items| items), 128)
            .with_weight_limit(SAFE_MAX_IPC_FDS, Box::new(|item: &WeightedItem| item.fds));

        // 100 items with varying FD counts (0, 1, 5, 10, 32) -> total well over 64 FDs.
        let weights = [1usize, 5, 0, 10, 7, 15, 32, 3, 12, 9];
        let mut expected = Vec::new();
        for id in 0..100 {
            let item = WeightedItem {
                id,
                fds: weights[id % weights.len()],
            };
            expected.push(item.clone());
            buffered.send(item).unwrap();
        }
        buffered.flush().unwrap();

        let mut received = Vec::new();
        let mut batch_count = 0usize;
        while let Ok(batch) = rx.try_recv() {
            let batch_fds: usize = batch.iter().map(|item| item.fds).sum();
            assert!(
                batch_fds <= SAFE_MAX_IPC_FDS,
                "batch {batch_count} exceeded SAFE_MAX_IPC_FDS: {batch_fds} > {SAFE_MAX_IPC_FDS}"
            );
            batch_count += 1;
            received.extend(batch);
        }
        assert!(batch_count > 1);
        assert_eq!(received, expected);
    }

    #[test]
    fn buffered_sender_send_immediate_flushes_first_if_combining_exceeds_limit() {
        let (tx, rx) = generic_channel::channel::<Vec<WeightedItem>>().unwrap();
        let buffered = GenericBufferedSender::new(tx, Box::new(|items| items), 64)
            .with_weight_limit(SAFE_MAX_IPC_FDS, Box::new(|item: &WeightedItem| item.fds));

        // Buffer 25 FDs, then send_immediate 10 FDs -> must split into [25] then [10].
        buffered.send(WeightedItem { id: 1, fds: 25 }).unwrap();
        assert_eq!(buffered.buffered_weight(), 25);
        buffered
            .send_immediate(WeightedItem { id: 2, fds: 10 })
            .unwrap();
        assert_eq!(buffered.buffered_weight(), 0);

        let first = rx.recv().unwrap();
        let second = rx.recv().unwrap();
        assert_eq!(first, vec![WeightedItem { id: 1, fds: 25 }]);
        assert_eq!(second, vec![WeightedItem { id: 2, fds: 10 }]);

        // Buffer 20 FDs, then send_immediate 12 FDs -> 20 + 12 == 32 fits in one batch.
        buffered.send(WeightedItem { id: 3, fds: 20 }).unwrap();
        buffered
            .send_immediate(WeightedItem { id: 4, fds: 12 })
            .unwrap();
        let combined = rx.recv().unwrap();
        assert_eq!(
            combined,
            vec![
                WeightedItem { id: 3, fds: 20 },
                WeightedItem { id: 4, fds: 12 },
            ]
        );
    }

    #[test]
    fn buffered_sender_discard_resets_weight() {
        let (tx, rx) = generic_channel::channel::<Vec<WeightedItem>>().unwrap();
        let buffered = GenericBufferedSender::new(tx, Box::new(|items| items), 64)
            .with_weight_limit(SAFE_MAX_IPC_FDS, Box::new(|item: &WeightedItem| item.fds));

        buffered.send(WeightedItem { id: 1, fds: 30 }).unwrap();
        assert_eq!(buffered.buffered_weight(), 30);
        buffered.discard();
        assert_eq!(buffered.buffered_weight(), 0);
        assert!(buffered.is_empty());

        buffered.send(WeightedItem { id: 2, fds: 20 }).unwrap();
        buffered
            .send_immediate(WeightedItem { id: 3, fds: 12 })
            .unwrap();
        let combined = rx.recv().unwrap();
        assert_eq!(
            combined,
            vec![
                WeightedItem { id: 2, fds: 20 },
                WeightedItem { id: 3, fds: 12 },
            ]
        );
    }
}
