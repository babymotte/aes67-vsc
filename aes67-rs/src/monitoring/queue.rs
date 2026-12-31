/*
 *  Copyright (C) 2026 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

//! The queue that carries monitoring events from real-time threads to the monitoring tasks.
//!
//! The channels of async runtimes and of the standard library are not suited for that: sending to a
//! waiting task takes a lock of the runtime and may allocate memory, and both can make a real-time thread
//! wait for a normal one that was preempted. Sending to this queue never waits for another thread, never
//! allocates and makes no system call. The price is that nothing wakes the reader, so it has to look for
//! new events periodically.

use std::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// How often a waiting [`EventReceiver`] looks for new events.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Create a queue that holds up to `capacity` events, which must be a power of two.
pub(crate) fn event_queue<T>(capacity: usize) -> (EventSender<T>, EventReceiver<T>) {
    assert!(
        capacity.is_power_of_two() && capacity > 1,
        "the capacity must be a power of two"
    );
    let queue = Arc::new(Queue {
        slots: (0..capacity)
            .map(|i| Slot {
                turn: AtomicUsize::new(i),
                event: UnsafeCell::new(MaybeUninit::uninit()),
            })
            .collect(),
        tail: AtomicUsize::new(0),
    });
    (EventSender(queue.clone()), EventReceiver { queue, head: 0 })
}

struct Slot<T> {
    /// Whose turn it is to access the event: the sender's of the event with this number, or, if it is one
    /// more than the number of an event, the receiver's of that event.
    turn: AtomicUsize,
    event: UnsafeCell<MaybeUninit<T>>,
}

/// A bounded queue for many senders and one receiver, after Dmitry Vyukov's bounded MPMC queue. Events are
/// numbered in the order they are sent; event `n` goes into slot `n % capacity`.
struct Queue<T> {
    slots: Box<[Slot<T>]>,
    /// The number of the next event to be sent.
    tail: AtomicUsize,
}

// SAFETY: events are moved from one thread to another, but never accessed by two at the same time: only the
// one whose turn it is accesses a slot's event.
unsafe impl<T: Send> Sync for Queue<T> {}

impl<T> Queue<T> {
    fn slot(&self, number: usize) -> &Slot<T> {
        &self.slots[number & (self.slots.len() - 1)]
    }
}

impl<T> Drop for Queue<T> {
    fn drop(&mut self) {
        let mask = self.slots.len() - 1;
        for (i, slot) in self.slots.iter_mut().enumerate() {
            // after event `n` was sent it is turn `n + 1`, after it was received turn `n + capacity`
            if *slot.turn.get_mut() & mask == (i + 1) & mask {
                // SAFETY: it is the receiver's turn, so the slot holds an event that was not received
                unsafe { slot.event.get_mut().assume_init_drop() };
            }
        }
    }
}

/// The queue is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Full;

pub(crate) struct EventSender<T>(Arc<Queue<T>>);

impl<T> Clone for EventSender<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> std::fmt::Debug for EventSender<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventSender").finish_non_exhaustive()
    }
}

impl<T> EventSender<T> {
    /// Send an event. If the queue is full, the event is dropped. This only ever repeats an attempt if
    /// another sender has succeeded in the meantime, so it never waits for a thread that is not running.
    pub(crate) fn send(&self, event: T) -> Result<(), Full> {
        let queue = &*self.0;
        let mut number = queue.tail.load(Ordering::Relaxed);
        loop {
            let slot = queue.slot(number);
            let turn = slot.turn.load(Ordering::Acquire);
            if turn == number {
                match queue.tail.compare_exchange_weak(
                    number,
                    number.wrapping_add(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        // SAFETY: it is the turn of the sender of event `number`, which only this thread
                        // is after advancing the tail. The slot holds no event that would have to be
                        // dropped, the receiver has moved it out before passing on the turn.
                        unsafe { (*slot.event.get()).write(event) };
                        slot.turn.store(number.wrapping_add(1), Ordering::Release);
                        return Ok(());
                    }
                    Err(current) => number = current,
                }
            } else if (turn.wrapping_sub(number) as isize) < 0 {
                // the receiver has not taken the event sent one round earlier yet
                return Err(Full);
            } else {
                // another sender was faster
                number = queue.tail.load(Ordering::Relaxed);
            }
        }
    }
}

pub(crate) struct EventReceiver<T> {
    queue: Arc<Queue<T>>,
    /// The number of the next event to be received.
    head: usize,
}

impl<T> EventReceiver<T> {
    /// The next event, if there is one.
    pub(crate) fn try_recv(&mut self) -> Option<T> {
        let slot = self.queue.slot(self.head);
        if slot.turn.load(Ordering::Acquire) != self.head.wrapping_add(1) {
            return None;
        }
        // SAFETY: it is the receiver's turn, so the sender has written the event and no one else accesses
        // it. It is moved out only once, as the turn is passed on to the sender of the next round.
        let event = unsafe { (*slot.event.get()).assume_init_read() };
        slot.turn.store(
            self.head.wrapping_add(self.queue.slots.len()),
            Ordering::Release,
        );
        self.head = self.head.wrapping_add(1);
        Some(event)
    }

    /// Wait for the next event. Returns `None` once all senders are gone and all events were received.
    /// Cancel safe.
    pub(crate) async fn recv(&mut self) -> Option<T> {
        loop {
            // checked first, so that events sent right before the last sender was dropped are not missed
            let closed = Arc::get_mut(&mut self.queue).is_some();
            if let Some(event) = self.try_recv() {
                return Some(event);
            }
            if closed {
                return None;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::thread;

    #[test]
    fn events_are_received_in_order_until_the_queue_is_full() {
        let (tx, mut rx) = event_queue(4);
        // several rounds through the slots
        for round in 0..5 {
            for i in 0..4 {
                assert_eq!(tx.send(round * 10 + i), Ok(()));
            }
            assert_eq!(tx.send(99), Err(Full));
            for i in 0..4 {
                assert_eq!(rx.try_recv(), Some(round * 10 + i));
            }
            assert_eq!(rx.try_recv(), None);
        }
    }

    #[test]
    fn events_of_many_senders_arrive_exactly_once() {
        const SENDERS: usize = 4;
        const EVENTS: usize = 50_000;
        let (tx, mut rx) = event_queue(64);
        let threads: Vec<_> = (0..SENDERS)
            .map(|sender| {
                let tx = tx.clone();
                thread::spawn(move || {
                    for i in 0..EVENTS {
                        // on the heap, so that a lost or duplicated event is a leak or a double free
                        while tx.send(Box::new((sender, i))).is_err() {
                            thread::yield_now();
                        }
                    }
                })
            })
            .collect();

        let mut next = [0; SENDERS];
        while next.iter().sum::<usize>() < SENDERS * EVENTS {
            match rx.try_recv() {
                Some(event) => {
                    let (sender, i) = *event;
                    assert_eq!(i, next[sender]);
                    next[sender] += 1;
                }
                None => thread::yield_now(),
            }
        }
        for thread in threads {
            thread.join().expect("sender finished");
        }
        assert!(rx.try_recv().is_none());
    }

    #[test]
    fn events_left_in_the_queue_are_dropped_with_it() {
        let event = Arc::new(());
        let (tx, mut rx) = event_queue(4);
        for _ in 0..4 {
            tx.send(event.clone()).expect("space");
        }
        for _ in 0..3 {
            rx.try_recv().expect("event");
        }
        tx.send(event.clone()).expect("space");
        assert_eq!(Arc::strong_count(&event), 3);
        drop(rx);
        // also what is sent when no one receives it any more
        tx.send(event.clone()).expect("space");
        drop(tx);
        assert_eq!(Arc::strong_count(&event), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_queue_ends_after_the_last_event_of_the_last_sender() {
        let (tx, mut rx) = event_queue(4);
        let other = tx.clone();
        drop(tx);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            other.send(1).expect("space");
            other.send(2).expect("space");
        });
        assert_eq!(rx.recv().await, Some(1));
        assert_eq!(rx.recv().await, Some(2));
        assert_eq!(rx.recv().await, None);
    }
}
