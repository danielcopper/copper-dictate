use crate::dictation::LiveText;

/// A window's first word that repeats the last agreed one and starts this soon after the agreed
/// text's end is that word heard again.
const SEAM: f64 = 0.5;

/// A word of the live text, where it lies in the recording in seconds from its start.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Word {
    pub(super) text: String,
    pub(super) start: f64,
    pub(super) end: f64,
}

/// The live text of one dictation as the windows heard it.
#[derive(Debug)]
pub(super) struct Agreement {
    agreed: Vec<Word>,
    /// The end of the last agreed word, or how far a window that left out tentative words agreed
    /// on the recording.
    agreed_until: f64,
    /// The words of the last window after the agreed ones.
    tentative: Vec<Word>,
    /// How much of the recording must follow the last word two windows in a row heard before it
    /// is agreed on, so that a word the speaker may still be saying stays tentative.
    settled_after: f64,
}

impl Agreement {
    pub(super) fn new(settled_after: f64) -> Self {
        Self {
            agreed: Vec::new(),
            agreed_until: 0.0,
            tentative: Vec::new(),
            settled_after,
        }
    }

    /// Agrees on the recording up to `until` as the last answered window heard it, keeping a
    /// tentative word that lies across `until`.
    pub(super) fn leave_out(&mut self, until: f64) {
        let left_out = self
            .tentative
            .iter()
            .take_while(|word| word.end <= until)
            .count();
        let kept_from = self
            .tentative
            .get(left_out)
            .map_or(until, |word| word.start);
        self.agreed.extend(self.tentative.drain(..left_out));
        self.agreed_until = self.agreed_until.max(until.min(kept_from));
    }

    pub(super) fn agree(&mut self, words: Vec<Word>, end: f64) -> LiveText {
        let mut heard: Vec<Word> = words
            .into_iter()
            .filter(|word| f64::midpoint(word.start, word.end) >= self.agreed_until)
            .collect();
        if let (Some(first), Some(last)) = (heard.first(), self.agreed.last())
            && first.start < self.agreed_until + SEAM
            && normalised(&first.text) == normalised(&last.text)
        {
            heard.remove(0);
        }
        let common = heard
            .iter()
            .zip(&self.tentative)
            .take_while(|(word, before)| normalised(&word.text) == normalised(&before.text))
            .count();
        let agreeing = if heard
            .last()
            .is_some_and(|last| end - last.end >= self.settled_after)
        {
            common
        } else {
            common.min(heard.len().saturating_sub(1))
        };
        if agreeing > 0 {
            self.agreed_until = heard[agreeing - 1].end;
            self.agreed.extend(heard.drain(..agreeing));
        }
        self.tentative = heard;
        self.live_text()
    }

    pub(super) fn agreed_until(&self) -> f64 {
        self.agreed_until
    }

    fn live_text(&self) -> LiveText {
        let joined = |words: &[Word]| {
            words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        };
        LiveText {
            agreed: joined(&self.agreed),
            tentative: joined(&self.tentative),
        }
    }
}

/// A word as two windows are compared by: its letters, digits, underscores and ASCII
/// apostrophes in lower case, any other character splitting it.
fn normalised(word: &str) -> Vec<String> {
    word.to_lowercase()
        .chars()
        .map(|char| {
            if char.is_alphanumeric() || matches!(char, '_' | '\'') {
                char
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Agreement, Word, normalised};
    use crate::dictation::LiveText;

    fn live_text(agreed: &str, tentative: &str) -> LiveText {
        LiveText {
            agreed: agreed.to_owned(),
            tentative: tentative.to_owned(),
        }
    }

    fn word(text: &str, start: f64, end: f64) -> Word {
        Word {
            text: text.to_owned(),
            start,
            end,
        }
    }

    #[test]
    fn a_last_word_less_than_a_second_before_the_end_of_the_window_stays_tentative() {
        let mut agreement = Agreement::new(1.0);
        agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.0);

        let agreed = agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.9);

        assert_eq!(agreed, live_text("eins", "zwei"));
    }

    #[test]
    fn windows_agree_up_to_their_first_difference() {
        let mut agreement = Agreement::new(1.0);
        agreement.agree(
            vec![
                word("eins", 0.0, 0.5),
                word("zwei", 0.6, 1.0),
                word("drei", 1.1, 1.5),
                word("vier", 1.6, 2.0),
            ],
            2.0,
        );

        let agreed = agreement.agree(
            vec![
                word("eins", 0.0, 0.5),
                word("zwo", 0.6, 1.0),
                word("drei", 1.1, 1.5),
                word("vier", 1.6, 2.0),
            ],
            2.0,
        );

        assert_eq!(agreed, live_text("eins", "zwo drei vier"));
    }

    #[test]
    fn words_are_compared_without_case_and_punctuation_and_a_hyphen_splits_them() {
        assert_eq!(normalised("Welt,"), normalised("welt"));
        assert_eq!(normalised("Fast-Forward"), normalised("fast forward"));
        assert_eq!(normalised("Grüße!"), ["grüße"]);
        assert_eq!(normalised("geht's"), ["geht's"]);
        assert_eq!(normalised("—"), Vec::<String>::new());
        assert_ne!(normalised("eins"), normalised("zwei"));
    }

    #[test]
    fn a_word_heard_again_at_the_seam_of_the_agreed_text_is_dropped() {
        let mut agreement = Agreement::new(1.0);
        agreement.agree(
            vec![
                word("eins", 0.0, 0.5),
                word("zwei", 0.6, 1.0),
                word("x", 1.2, 1.3),
            ],
            1.5,
        );
        agreement.agree(
            vec![
                word("eins", 0.0, 0.5),
                word("zwei", 0.6, 1.0),
                word("x", 1.2, 1.3),
            ],
            1.5,
        );

        let agreed = agreement.agree(
            vec![
                word("zwei", 1.1, 1.4),
                word("drei", 1.6, 1.8),
                word("vier", 1.9, 2.2),
            ],
            2.2,
        );

        assert_eq!(agreed, live_text("eins zwei", "drei vier"));
    }

    #[test]
    fn a_word_whose_middle_lies_in_the_agreed_text_is_left_out() {
        let mut agreement = Agreement::new(1.0);
        agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.5);
        agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.5);

        let agreed = agreement.agree(vec![word("ein", 0.1, 0.7), word("drei", 0.8, 1.0)], 1.5);

        assert_eq!(agreed, live_text("eins", "drei"));
    }

    #[test]
    fn a_tentative_word_lying_across_the_end_of_a_left_out_stretch_is_kept() {
        let mut agreement = Agreement::new(1.0);
        agreement.agree(
            vec![
                word("eins", 3.0, 3.5),
                word("zwei", 4.0, 4.5),
                word("drei", 4.6, 5.3),
                word("vier", 5.5, 6.0),
                word("fünf", 6.2, 6.6),
            ],
            7.0,
        );
        agreement.leave_out(5.0);

        let agreed = agreement.agree(
            vec![
                word("drei", 4.6, 5.3),
                word("vier", 5.5, 6.0),
                word("fünf", 6.2, 6.6),
            ],
            7.0,
        );

        assert_eq!(agreed, live_text("eins zwei drei vier", "fünf"));
    }
}
