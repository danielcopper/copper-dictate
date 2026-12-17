use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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

/// The agreed words on their way to a connection's client, one per delta: the words of each delta
/// an item's live text hands over go out at even steps within the live interval, with those still
/// held, and none later than one interval after it came.
pub(super) struct HeldWords {
    interval: Duration,
    words: VecDeque<HeldWord>,
}

struct HeldWord {
    item_id: String,
    word: String,
    due: Instant,
    /// One interval after its delta came.
    latest: Instant,
}

impl HeldWords {
    pub(super) fn new(interval: Duration) -> Self {
        Self {
            interval,
            words: VecDeque::new(),
        }
    }

    pub(super) fn hold(&mut self, item_id: &str, delta: &str, now: Instant) {
        let latest = now + self.interval;
        self.words
            .extend(words(delta).into_iter().map(|word| HeldWord {
                item_id: item_id.to_owned(),
                word: word.to_owned(),
                due: now,
                latest,
            }));
        let step = self
            .words
            .iter()
            .enumerate()
            .skip(1)
            .map(|(index, word)| word.latest.saturating_duration_since(now) / times(index))
            .fold(self.interval / times(self.words.len()), Duration::min);
        for (index, word) in self.words.iter_mut().enumerate() {
            word.due = now + step * times(index);
        }
    }

    pub(super) fn next_due(&self) -> Option<Instant> {
        self.words.front().map(|word| word.due)
    }

    /// The deltas due by `now`, as item id and word.
    pub(super) fn due(&mut self, now: Instant) -> Vec<(String, String)> {
        let due = self.words.iter().take_while(|word| word.due <= now).count();
        self.take(due)
    }

    /// Every word held up to the last of the item, whose final text follows.
    pub(super) fn release(&mut self, item_id: &str) -> Vec<(String, String)> {
        let held = self
            .words
            .iter()
            .rposition(|word| word.item_id == item_id)
            .map_or(0, |last| last + 1);
        self.take(held)
    }

    fn take(&mut self, count: usize) -> Vec<(String, String)> {
        self.words
            .drain(..count)
            .map(|word| (word.item_id, word.word))
            .collect()
    }
}

fn times(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// The words of a delta, each with the whitespace before it, so that they join into the delta.
fn words(delta: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut start = 0;
    let mut in_word = false;
    for (index, character) in delta.char_indices() {
        if character.is_whitespace() && in_word {
            words.push(&delta[start..index]);
            start = index;
        }
        in_word = !character.is_whitespace();
    }
    if start < delta.len() {
        words.push(&delta[start..]);
    }
    words
}

/// A connection's items as they go to its live server, one after another.
pub(super) struct Live {
    items: Sender<Arc<LiveItem>>,
    outgoing: Sender<Outgoing>,
    item: Option<Arc<LiveItem>>,
    pub(super) held: HeldWords,
}

impl Live {
    pub(super) fn new(
        items: Sender<Arc<LiveItem>>,
        outgoing: Sender<Outgoing>,
        interval: Duration,
    ) -> Self {
        Self {
            items,
            outgoing,
            item: None,
            held: HeldWords::new(interval),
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

    use super::{HeldWords, Live, LiveItem, Outgoing};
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

    const INTERVAL: Duration = Duration::from_millis(300);

    fn word(item_id: &str, word: &str) -> (String, String) {
        (item_id.to_owned(), word.to_owned())
    }

    fn millis(milliseconds: u64) -> Duration {
        Duration::from_millis(milliseconds)
    }

    #[test]
    fn a_deltas_words_go_out_one_by_one_at_even_steps_within_the_interval() {
        let mut held = HeldWords::new(INTERVAL);
        let start = Instant::now();

        held.hold("item_1", " eins zwei  drei", start);

        assert_eq!(held.due(start), [word("item_1", " eins")]);
        assert_eq!(held.next_due(), Some(start + millis(100)));
        assert_eq!(held.due(start + millis(99)), []);
        assert_eq!(held.due(start + millis(100)), [word("item_1", " zwei")]);
        assert_eq!(held.next_due(), Some(start + millis(200)));
        assert_eq!(held.due(start + millis(250)), [word("item_1", "  drei")]);
        assert_eq!(held.next_due(), None);
    }

    #[test]
    fn the_first_word_of_an_items_first_delta_has_no_space_before_it() {
        let mut held = HeldWords::new(INTERVAL);
        let start = Instant::now();

        held.hold("item_1", "eins zwei", start);

        assert_eq!(
            held.due(start + INTERVAL),
            [word("item_1", "eins"), word("item_1", " zwei")]
        );
    }

    #[test]
    fn words_still_held_share_the_even_steps_of_the_next_delta() {
        let mut held = HeldWords::new(INTERVAL);
        let start = Instant::now();
        held.hold("item_1", "eins zwei", start);
        assert_eq!(held.due(start), [word("item_1", "eins")]);

        held.hold("item_1", " drei vier", start + millis(100));

        assert_eq!(held.next_due(), Some(start + millis(100)));
        assert_eq!(held.due(start + millis(100)), [word("item_1", " zwei")]);
        assert_eq!(held.next_due(), Some(start + millis(200)));
        assert_eq!(held.due(start + millis(200)), [word("item_1", " drei")]);
        assert_eq!(held.next_due(), Some(start + millis(300)));
    }

    #[test]
    fn a_held_word_goes_out_at_most_one_interval_after_its_delta_came() {
        let mut held = HeldWords::new(INTERVAL);
        let start = Instant::now();
        held.hold("item_1", "a b c d e f g h i j", start);
        assert_eq!(held.due(start + millis(225)).len(), 8);

        held.hold("item_1", " k", start + millis(225));

        assert_eq!(held.due(start + millis(225)), [word("item_1", " i")]);
        assert_eq!(held.next_due(), Some(start + INTERVAL), "j came at start");
        assert_eq!(held.due(start + INTERVAL), [word("item_1", " j")]);
        assert_eq!(held.next_due(), Some(start + millis(375)));
    }

    #[test]
    fn an_items_final_text_releases_its_held_words_and_those_before_them() {
        let mut held = HeldWords::new(INTERVAL);
        let start = Instant::now();
        held.hold("item_1", "eins zwei", start);
        held.hold("item_2", "drei vier", start);
        held.hold("item_3", "fünf", start);
        assert_eq!(held.due(start), [word("item_1", "eins")]);

        assert_eq!(
            held.release("item_2"),
            [
                word("item_1", " zwei"),
                word("item_2", "drei"),
                word("item_2", " vier")
            ]
        );
        assert_eq!(held.release("item_9"), []);
        assert_eq!(held.due(start + INTERVAL), [word("item_3", "fünf")]);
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
        let mut live = Live::new(items, sender, Duration::ZERO);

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
