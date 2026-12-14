use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::Notify;

use crate::protocol::{ClosingReason, Service, WatchEvent};

#[derive(Debug, Clone)]
enum DirtyEntry {
    Updated(Service),
    Removed,
}

#[derive(Default)]
struct SubscriberState {
    dirty: BTreeMap<String, DirtyEntry>,
    closing: Option<ClosingReason>,
}

struct SubscriberSlot {
    state: Arc<Mutex<SubscriberState>>,
    notify: Arc<Notify>,
}

/// State-based coalescing broadcast hub for `watch` subscribers.
///
/// Memory per subscriber is bounded by O(N) managed services: repeated updates
/// for the same service overwrite the pending slot with the latest snapshot so
/// slow subscribers never cause OOM, never block the manager, and are never
/// kicked for falling behind.
#[derive(Clone, Default)]
pub(super) struct WatchHub {
    next_id: Arc<AtomicU64>,
    subscribers: Arc<Mutex<HashMap<u64, SubscriberSlot>>>,
}

pub(super) struct WatchSubscription {
    id: u64,
    state: Arc<Mutex<SubscriberState>>,
    notify: Arc<Notify>,
    subscribers: Weak<Mutex<HashMap<u64, SubscriberSlot>>>,
}

impl WatchHub {
    pub(super) fn subscribe(&self) -> WatchSubscription {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let state = Arc::new(Mutex::new(SubscriberState::default()));
        let notify = Arc::new(Notify::new());
        {
            let mut guard = self.subscribers.lock().expect("watch hub mutex poisoned");
            guard.insert(
                id,
                SubscriberSlot {
                    state: state.clone(),
                    notify: notify.clone(),
                },
            );
        }
        WatchSubscription {
            id,
            state,
            notify,
            subscribers: Arc::downgrade(&self.subscribers),
        }
    }

    pub(super) fn publish_updated(&self, service: Service) {
        let guard = self.subscribers.lock().expect("watch hub mutex poisoned");
        for slot in guard.values() {
            let mut state = slot.state.lock().expect("subscriber mutex poisoned");
            state
                .dirty
                .insert(service.name.clone(), DirtyEntry::Updated(service.clone()));
            slot.notify.notify_one();
        }
    }

    pub(super) fn publish_removed(&self, name: &str) {
        let guard = self.subscribers.lock().expect("watch hub mutex poisoned");
        for slot in guard.values() {
            let mut state = slot.state.lock().expect("subscriber mutex poisoned");
            state.dirty.insert(name.to_owned(), DirtyEntry::Removed);
            slot.notify.notify_one();
        }
    }

    pub(super) fn broadcast_closing(&self, reason: ClosingReason) {
        let guard = self.subscribers.lock().expect("watch hub mutex poisoned");
        for slot in guard.values() {
            let mut state = slot.state.lock().expect("subscriber mutex poisoned");
            state.closing = Some(reason);
            slot.notify.notify_one();
        }
    }
}

impl WatchSubscription {
    /// Wait until at least one coalesced update or a manager closing signal is ready.
    pub(super) async fn next_batch(&self) -> (Vec<WatchEvent>, Option<ClosingReason>) {
        loop {
            let notified = self.notify.notified();
            let (dirty, closing) = {
                let mut state = self.state.lock().expect("subscriber mutex poisoned");
                let dirty = std::mem::take(&mut state.dirty);
                let closing = state.closing;
                (dirty, closing)
            };
            if !dirty.is_empty() || closing.is_some() {
                let events = dirty
                    .into_iter()
                    .map(|(name, entry)| match entry {
                        DirtyEntry::Updated(service) => WatchEvent::ServiceUpdated { service },
                        DirtyEntry::Removed => WatchEvent::ServiceRemoved { name },
                    })
                    .collect();
                return (events, closing);
            }
            notified.await;
        }
    }
}

impl Drop for WatchSubscription {
    fn drop(&mut self) {
        if let Some(subscribers) = self.subscribers.upgrade() {
            if let Ok(mut guard) = subscribers.lock() {
                guard.remove(&self.id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::RestartPolicy, protocol::ServiceState};

    fn sample_service(name: &str, tail: &str) -> Service {
        Service {
            name: name.to_owned(),
            directory: format!("/srv/{name}"),
            config_file: Some(format!("/srv/{name}/.served.json5")),
            state: ServiceState::Running,
            pid: Some(100),
            tty: false,
            restart: RestartPolicy::Never,
            persist_logs: false,
            attach_active: false,
            output_tail: tail.to_owned(),
        }
    }

    #[tokio::test]
    async fn coalesces_repeated_updates_and_preserves_removal_and_closing() {
        let hub = WatchHub::default();
        let sub = hub.subscribe();
        for index in 0..500 {
            hub.publish_updated(sample_service("api", &format!("line-{index}")));
        }
        hub.publish_updated(sample_service("worker", "started"));
        hub.publish_removed("worker");

        let (events, closing) = sub.next_batch().await;
        assert!(closing.is_none());
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            WatchEvent::ServiceUpdated {
                service: sample_service("api", "line-499"),
            }
        );
        assert_eq!(
            events[1],
            WatchEvent::ServiceRemoved {
                name: "worker".to_owned(),
            }
        );

        hub.broadcast_closing(ClosingReason::Handoff);
        let (events, closing) = sub.next_batch().await;
        assert!(events.is_empty());
        assert_eq!(closing, Some(ClosingReason::Handoff));
    }
}
