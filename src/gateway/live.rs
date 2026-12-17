use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::dictation::{LiveRecording, LiveText, NotTranscribed};

/// What a connection's workers hand its socket, in the order they handed it.
pub(super) enum Outgoing {
    /// The words of an item's live text agreed on since its last delta.
    Delta { item_id: String, delta: String },
    Final {
        item_id: String,
        result: Result<String, NotTranscribed>,
    },
}

/// A connection's items as they go to its live server, one after another.
pub(super) struct Live {
    items: Sender<Arc<LiveItem>>,
    outgoing: Sender<Outgoing>,
    item: Option<Arc<LiveItem>>,
}

impl Live {
    pub(super) fn new(items: Sender<Arc<LiveItem>>, outgoing: Sender<Outgoing>) -> Self {
        Self {
            items,
            outgoing,
            item: None,
        }
    }

    /// Hands the live server the audio of the item it is for, or ends the item when none is.
    pub(super) fn hear(&mut self, heard: Option<(String, &[i16])>) {
        let Some((item_id, samples)) = heard else {
            self.end();
            return;
        };
        if self.item.is_none() {
            let item = Arc::new(LiveItem::new(item_id, self.outgoing.clone()));
            let _ = self.items.send(Arc::clone(&item));
            self.item = Some(item);
        }
        if let Some(item) = &self.item {
            item.hear(samples);
        }
    }

    fn end(&mut self) {
        if let Some(item) = self.item.take() {
            item.end();
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.end();
    }
}

/// The audio of one item as the live server follows it, until the item's commit.
pub(super) struct LiveItem {
    item_id: String,
    state: Mutex<ItemState>,
    changed: Condvar,
    outgoing: Sender<Outgoing>,
}

struct ItemState {
    /// The samples from `kept_from` on, which the live server has not taken yet.
    samples: Vec<i16>,
    kept_from: usize,
    open: bool,
    /// The bytes of the agreed text that went out as deltas.
    sent: usize,
}

impl LiveItem {
    fn new(item_id: String, outgoing: Sender<Outgoing>) -> Self {
        Self {
            item_id,
            state: Mutex::new(ItemState {
                samples: Vec::new(),
                kept_from: 0,
                open: true,
                sent: 0,
            }),
            changed: Condvar::new(),
            outgoing,
        }
    }

    pub(super) fn item_id(&self) -> &str {
        &self.item_id
    }

    fn hear(&self, samples: &[i16]) {
        self.lock().samples.extend_from_slice(samples);
    }

    fn end(&self) {
        self.lock().open = false;
        self.changed.notify_all();
    }

    fn lock(&self) -> MutexGuard<'_, ItemState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl LiveRecording for LiveItem {
    fn recorded(&self, from: usize) -> Option<Vec<i16>> {
        let mut state = self.lock();
        if !state.open {
            return None;
        }
        let mut samples = std::mem::take(&mut state.samples);
        let skipped = from.saturating_sub(state.kept_from).min(samples.len());
        state.kept_from += samples.len();
        Some(samples.split_off(skipped))
    }

    fn records_until(&self, until: Instant) -> bool {
        let state = self.lock();
        let timeout = until.saturating_duration_since(Instant::now());
        self.changed
            .wait_timeout_while(state, timeout, |state| state.open)
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .open
    }

    /// Sends the words agreed on since the last delta; a delta after the first starts with the
    /// space before its first word, as a client appends each.
    fn show(&self, live_text: &LiveText) {
        let mut state = self.lock();
        if !state.open {
            return;
        }
        let Some(delta) = live_text
            .agreed
            .get(state.sent..)
            .filter(|delta| !delta.is_empty())
        else {
            return;
        };
        let _ = self.outgoing.send(Outgoing::Delta {
            item_id: self.item_id.clone(),
            delta: delta.to_owned(),
        });
        state.sent = live_text.agreed.len();
    }

    fn rest(&self, _from: usize) -> Option<Vec<i16>> {
        // The final server's text ends every item, so no last window goes out after its commit.
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc::{self, Receiver};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{Live, LiveItem, Outgoing};
    use crate::dictation::{LiveRecording, LiveText};

    fn live_text(agreed: &str, tentative: &str) -> LiveText {
        LiveText {
            agreed: agreed.to_owned(),
            tentative: tentative.to_owned(),
        }
    }

    fn deltas(outgoing: &Receiver<Outgoing>) -> Vec<(String, String)> {
        outgoing
            .try_iter()
            .map(|outgoing| match outgoing {
                Outgoing::Delta { item_id, delta } => (item_id, delta),
                Outgoing::Final { .. } => panic!("a final text"),
            })
            .collect()
    }

    fn item() -> (LiveItem, Receiver<Outgoing>) {
        let (sender, outgoing) = mpsc::channel();
        (LiveItem::new("item_1".to_owned(), sender), outgoing)
    }

    #[test]
    fn a_delta_holds_the_words_agreed_since_the_last_with_the_space_before_them() {
        let (item, outgoing) = item();

        item.show(&live_text("", "eins"));
        item.show(&live_text("eins", "zwei"));
        item.show(&live_text("eins", "zwo drei"));
        item.show(&live_text("eins zwo drei", ""));

        assert_eq!(
            deltas(&outgoing),
            [
                ("item_1".to_owned(), "eins".to_owned()),
                ("item_1".to_owned(), " zwo drei".to_owned())
            ]
        );
    }

    #[test]
    fn no_delta_goes_out_once_the_item_ended() {
        let (item, outgoing) = item();
        item.show(&live_text("eins", ""));

        item.end();
        item.show(&live_text("eins zwei", ""));

        assert_eq!(
            deltas(&outgoing),
            [("item_1".to_owned(), "eins".to_owned())]
        );
    }

    #[test]
    fn the_live_server_takes_the_audio_from_where_it_stopped_until_the_item_ends() {
        let (item, _outgoing) = item();
        item.hear(&[1, 2, 3]);
        assert_eq!(item.recorded(0), Some(vec![1, 2, 3]));
        item.hear(&[4, 5]);
        assert_eq!(item.recorded(3), Some(vec![4, 5]));
        assert!(item.records_until(Instant::now()));

        item.end();

        assert_eq!(item.recorded(5), None);
        assert!(!item.records_until(Instant::now() + Duration::from_secs(60)));
        assert_eq!(item.rest(5), None);
    }

    #[test]
    fn an_open_item_waits_out_the_interval_and_its_end_stops_the_wait_at_once() {
        let (item, _outgoing) = item();
        let interval = Duration::from_millis(200);

        let started = Instant::now();
        assert!(item.records_until(started + interval));
        let waited = started.elapsed();
        let started = Instant::now();
        let ended = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(50));
                item.end();
            });
            item.records_until(started + Duration::from_secs(60))
        });
        let waited_for_end = started.elapsed();

        assert!(waited >= interval, "{waited:?}");
        assert!(!ended, "the item ended");
        assert!(
            waited_for_end < Duration::from_secs(10),
            "{waited_for_end:?}"
        );
    }

    #[test]
    fn an_item_ends_when_no_audio_is_for_it_and_new_audio_queues_a_new_one() {
        let (items, queued) = mpsc::channel::<Arc<LiveItem>>();
        let (sender, _outgoing) = mpsc::channel();
        let mut live = Live::new(items, sender);

        live.hear(Some(("item_1".to_owned(), &[1, 2])));
        live.hear(Some(("item_1".to_owned(), &[3])));
        let first = queued.try_recv().unwrap();
        assert_eq!(first.recorded(0), Some(vec![1, 2, 3]));
        live.hear(None);
        assert_eq!(first.recorded(3), None, "no audio for an item ends it");
        live.hear(Some(("item_1".to_owned(), &[4])));
        let queued: Vec<Arc<LiveItem>> = queued.try_iter().collect();

        assert_eq!(
            queued.len(),
            1,
            "the same item id after an end is a new item"
        );
        assert_eq!(queued[0].recorded(0), Some(vec![4]));
        drop(live);
        assert_eq!(
            queued[0].recorded(1),
            None,
            "the connection's end ends its item"
        );
    }
}
