// SPDX-License-Identifier: MIT OR Apache-2.0
//! A release ticket has one logical disposition, even if a DXVK lock call
//! returns after the caller's deadline. Its worker still owns the payload.
use std::{
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Disposition {
    Submitted,
    Failed,
    Cancelled,
}

const DISPOSITION_LIMIT: Duration = Duration::from_secs(10);

pub(crate) struct Ticket {
    deadline: Instant,
    disposition: Mutex<Option<Disposition>>,
    changed: Condvar,
}

impl Ticket {
    pub(crate) fn new() -> Self {
        Self { deadline: Instant::now() + DISPOSITION_LIMIT,
            disposition: Mutex::new(None), changed: Condvar::new() }
    }

    pub(crate) fn disposition(&self) -> Option<Disposition> {
        let mut disposition = self.disposition.lock().unwrap();
        if disposition.is_none() && Instant::now() >= self.deadline {
            *disposition = Some(Disposition::Cancelled);
            self.changed.notify_all();
        }
        *disposition
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.disposition() == Some(Disposition::Cancelled)
    }

    pub(crate) fn finish(&self, result: Disposition) {
        let mut disposition = self.disposition.lock().unwrap();
        if disposition.is_none() {
            *disposition = Some(if Instant::now() >= self.deadline { Disposition::Cancelled } else { result });
            self.changed.notify_all();
        }
    }

    pub(crate) fn wait(&self, deadline: Instant) -> Disposition {
        let deadline = deadline.min(self.deadline);
        let mut disposition = self.disposition.lock().unwrap();
        while disposition.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                *disposition = Some(Disposition::Cancelled);
                self.changed.notify_all();
                break;
            }
            disposition = self.changed.wait_timeout(disposition, remaining).unwrap().0;
        }
        disposition.unwrap()
    }
}

// Called inside the queue lock, and before consuming the sealed batch. If
// cancellation races an in-progress Vulkan submit, its resources remain
// quarantined. Unmap can never treat that ticket as submitted.
pub(crate) fn submit_if_live(ticket: &Ticket, submit: impl FnOnce() -> bool) -> Disposition {
    if ticket.cancelled() {
        Disposition::Cancelled
    } else if submit() {
        Disposition::Submitted
    } else {
        Disposition::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn immediate_unmap_waits_for_release_acceptance_and_unlock() {
        let ticket = Ticket::new();
        let (events, order) = mpsc::channel();
        let (after_flush, producer) = mpsc::channel();
        std::thread::scope(|scope| {
            let ticket = &ticket;
            let worker_events = events.clone();
            scope.spawn(move || {
                producer.recv().unwrap();
                worker_events.send("lock").unwrap();
                let result = submit_if_live(ticket, || {
                    worker_events.send("release+marker").unwrap();
                    true
                });
                worker_events.send("unlock").unwrap();
                ticket.finish(result);
            });
            events.send("flush").unwrap();
            after_flush.send(()).unwrap();
            assert_eq!(ticket.wait(Instant::now() + Duration::from_secs(2)), Disposition::Submitted);
            events.send("acquire").unwrap();
            events.send("later graphics").unwrap();
        });
        drop(events);
        assert_eq!(order.into_iter().collect::<Vec<_>>(),
            ["flush", "lock", "release+marker", "unlock", "acquire", "later graphics"]);
    }

    #[test]
    fn queued_release_holds_payload_until_lock_returns_after_cancellation() {
        use std::sync::Arc;
        let ticket = Ticket::new();
        let (entered, lock_entered) = mpsc::channel();
        let (resume, release_lock) = mpsc::channel();
        let backing = Arc::new(());
        let weak = Arc::downgrade(&backing);
        std::thread::scope(|scope| {
            let ticket = &ticket;
            scope.spawn(move || {
                entered.send(()).unwrap();
                release_lock.recv().unwrap();
                let result = submit_if_live(ticket, || panic!("cancelled work reached Vulkan"));
                drop(backing);
                ticket.finish(result);
            });
            lock_entered.recv().unwrap();
            assert_eq!(ticket.wait(Instant::now()), Disposition::Cancelled);
            assert!(weak.upgrade().is_some());
            resume.send(()).unwrap();
        });
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn delayed_lock_observes_cancellation_and_cannot_submit() {
        let ticket = Ticket::new();
        assert_eq!(ticket.wait(Instant::now()), Disposition::Cancelled);
        let result = submit_if_live(&ticket, || panic!("cancelled job submitted"));
        ticket.finish(result);
        assert_eq!(ticket.wait(Instant::now()), Disposition::Cancelled);
    }

    #[test]
    fn cancel_during_submit_cannot_be_overwritten_by_late_success() {
        let ticket = Ticket::new();
        let result = submit_if_live(&ticket, || {
            assert_eq!(ticket.wait(Instant::now()), Disposition::Cancelled);
            true
        });
        assert_eq!(result, Disposition::Submitted);
        ticket.finish(result);
        assert_eq!(ticket.wait(Instant::now()), Disposition::Cancelled);
    }

    #[test]
    fn device_loss_failure_is_terminal() {
        let ticket = Ticket::new();
        ticket.finish(submit_if_live(&ticket, || false));
        ticket.finish(Disposition::Submitted);
        assert_eq!(ticket.wait(Instant::now()), Disposition::Failed);
    }
}
