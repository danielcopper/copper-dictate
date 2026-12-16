use std::ops::Range;

pub(crate) const SENTENCE_ENDS: [char; 4] = ['.', '!', '?', '…'];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Replacement {
    words: Vec<String>,
    to: String,
}

impl Replacement {
    pub(crate) fn new(from: &str, to: &str) -> Option<Self> {
        let words: Vec<String> = from.split_whitespace().map(str::to_owned).collect();
        (!words.is_empty()).then(|| Self {
            words,
            to: to.to_owned(),
        })
    }

    fn matched_end(&self, text: &str, start: usize) -> Option<usize> {
        let mut at = start;
        for (index, word) in self.words.iter().enumerate() {
            if index > 0 {
                let gap = text[at..].len() - text[at..].trim_start().len();
                if gap == 0 {
                    return None;
                }
                at += gap;
            }
            at += prefix_ignoring_case(&text[at..], word)?;
        }
        let followed_by_word = text[at..].chars().next().is_some_and(char::is_alphanumeric);
        (!followed_by_word).then_some(at)
    }
}

fn prefix_ignoring_case(text: &str, word: &str) -> Option<usize> {
    let mut chars = text.chars();
    let mut length = 0;
    for expected in word.chars() {
        let found = chars.next()?;
        if found != expected && !found.to_lowercase().eq(expected.to_lowercase()) {
            return None;
        }
        length += found.len_utf8();
    }
    Some(length)
}

fn replaced(text: &str, replacements: &[Replacement]) -> String {
    let mut result = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(char) = text[at..].chars().next() {
        let preceded_by_word = text[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        let found = if preceded_by_word {
            None
        } else {
            replacements
                .iter()
                .find_map(|replacement| Some((replacement.matched_end(text, at)?, &replacement.to)))
        };
        if let Some((end, to)) = found {
            result.push_str(to);
            at = end;
        } else {
            result.push(char);
            at += char.len_utf8();
        }
    }
    result
}

pub(crate) fn replaced_and_filtered(text: &str, replacements: &[Replacement]) -> String {
    without_repeated_last_sentence(replaced(text, replacements))
}

fn without_repeated_last_sentence(text: String) -> String {
    let sentences = sentences(&text);
    let normalised = |sentence: &Range<usize>| comparable(&text[sentence.clone()]);
    let Some(last) = sentences.last() else {
        return text;
    };
    let last_sentence = normalised(last);
    if last_sentence.is_empty() {
        return text;
    }
    let repeats = sentences
        .iter()
        .rev()
        .take_while(|sentence| normalised(sentence) == last_sentence)
        .count();
    if repeats < 2 {
        return text;
    }
    let kept = sentences[sentences.len() - repeats].end;
    let mut filtered = text[..kept].to_owned();
    filtered.push_str(&text[last.end..]);
    filtered
}

fn sentences(text: &str) -> Vec<Range<usize>> {
    let mut sentences = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, char)) = chars.next() {
        if !SENTENCE_ENDS.contains(&char) {
            continue;
        }
        let end = at + char.len_utf8();
        if chars.peek().is_none_or(|(_, char)| char.is_whitespace()) {
            sentences.push(start..end);
            start = end;
        }
    }
    if !text[start..].trim().is_empty() {
        sentences.push(start..text.len());
    }
    sentences
}

fn comparable(sentence: &str) -> String {
    sentence
        .trim_end_matches(SENTENCE_ENDS)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::{Replacement, replaced, without_repeated_last_sentence};

    fn replacements(pairs: &[(&str, &str)]) -> Vec<Replacement> {
        pairs
            .iter()
            .map(|(from, to)| Replacement::new(from, to).unwrap())
            .collect()
    }

    #[test]
    fn a_last_sentence_three_times_is_cut_to_one() {
        assert_eq!(
            without_repeated_last_sentence("Eins. Zwei. Zwei. Zwei.".to_owned()),
            "Eins. Zwei."
        );
    }

    #[test]
    fn repeats_are_compared_without_whitespace_case_and_closing_punctuation() {
        assert_eq!(
            without_repeated_last_sentence("Das ist gut.  das IST\ngut! Das ist gut".to_owned()),
            "Das ist gut."
        );
    }

    #[test]
    fn every_sentence_end_closes_a_sentence() {
        for end in [".", "!", "?", "…", "...", "?!"] {
            assert_eq!(
                without_repeated_last_sentence(format!("Eins{end} Zwei{end} Zwei{end}")),
                format!("Eins{end} Zwei{end}"),
                "{end}"
            );
        }
    }

    #[test]
    fn whitespace_after_the_repeat_stays() {
        assert_eq!(
            without_repeated_last_sentence("Eins. Eins. \n".to_owned()),
            "Eins. \n"
        );
    }

    #[test]
    fn a_point_inside_a_number_or_word_ends_no_sentence() {
        for kept in ["Wir nehmen Version 1.1", "Siehe example.com.com"] {
            assert_eq!(without_repeated_last_sentence(kept.to_owned()), kept);
        }
        assert_eq!(
            without_repeated_last_sentence("Version 1.5 ist da. Version 1.5 ist da.".to_owned()),
            "Version 1.5 ist da."
        );
    }

    #[test]
    fn a_final_text_without_a_repeat_stays_as_it_is() {
        for kept in [
            "",
            " ",
            "Eins",
            "Eins. Zwei.",
            "Eins. Zwei. Eins.",
            "Gut. … …",
            "? ?",
        ] {
            assert_eq!(
                without_repeated_last_sentence(kept.to_owned()),
                kept,
                "{kept:?}"
            );
        }
    }

    #[test]
    fn a_phrase_is_replaced_wherever_it_stands_whole() {
        let cloud = replacements(&[("Cloud Code", "Claude Code")]);

        assert_eq!(
            replaced("Cloud Code, (Cloud Code) und Cloud Code", &cloud),
            "Claude Code, (Claude Code) und Claude Code"
        );
    }

    #[test]
    fn a_phrase_inside_a_longer_word_is_left_alone() {
        let list = replacements(&[("Code", "Kot"), ("über", "ueber")]);
        for kept in [
            "Codes",
            "Barcode",
            "Code2",
            "2Code",
            "Codeü",
            "überall",
            "gegenüber",
            "über3",
        ] {
            assert_eq!(replaced(kept, &list), kept, "{kept:?}");
        }
    }

    #[test]
    fn a_phrase_between_other_characters_than_letters_and_digits_is_replaced() {
        let list = replacements(&[("Code", "Kot")]);

        assert_eq!(replaced("Code-Review", &list), "Kot-Review");
        assert_eq!(replaced("\"Code\".", &list), "\"Kot\".");
        assert_eq!(replaced("Code_x", &list), "Kot_x");
    }

    #[test]
    fn a_text_without_any_configured_phrase_is_unchanged() {
        let list = replacements(&[("Cloud Code", "Claude Code"), ("Docker", "Podman")]);
        for kept in [
            "",
            " ",
            "Ich nutze Claude Code.",
            "Cloud\nund Code.",
            " Grüße \n",
        ] {
            assert_eq!(replaced(kept, &list), kept, "{kept:?}");
        }
    }

    #[test]
    fn a_phrase_in_another_case_or_with_other_whitespace_between_its_words_is_replaced() {
        let list = replacements(&[("Cloud Code", "Claude Code"), ("Über", "Ueber")]);

        assert_eq!(replaced("cLOUD CODE", &list), "Claude Code");
        assert_eq!(replaced("Cloud \t\n Code", &list), "Claude Code");
        assert_eq!(replaced("ÜBER über", &list), "Ueber Ueber");
    }

    #[test]
    fn whitespace_between_the_words_of_a_configured_phrase_matches_any_run_of_whitespace() {
        let list = replacements(&[(" Cloud \t  Code\n", "Claude  Code")]);

        assert_eq!(replaced("Cloud Code", &list), "Claude  Code");
        assert_eq!(replaced("CloudCode", &list), "CloudCode");
    }

    #[test]
    fn where_two_entries_match_at_the_same_place_the_earlier_one_in_the_list_wins() {
        let shorter_first = replacements(&[("Cloud", "Wolke"), ("Cloud Code", "Claude Code")]);
        let longer_first = replacements(&[("Cloud Code", "Claude Code"), ("Cloud", "Wolke")]);

        assert_eq!(replaced("Cloud Code", &shorter_first), "Wolke Code");
        assert_eq!(replaced("Cloud Codes", &longer_first), "Wolke Codes");
        assert_eq!(replaced("Cloud Code", &longer_first), "Claude Code");
    }

    #[test]
    fn where_two_entries_overlap_the_one_that_starts_first_in_the_text_takes_the_shared_words() {
        let list = replacements(&[
            ("Code Review", "code review"),
            ("Cloud Code", "Claude Code"),
        ]);

        assert_eq!(replaced("Cloud Code Review", &list), "Claude Code Review");
    }

    #[test]
    fn a_replacements_output_is_not_replaced_again() {
        let list = replacements(&[
            ("Cloud Code", "Claude Code"),
            ("Claude", "Anthropic"),
            ("Ja", "Ja Ja"),
        ]);

        assert_eq!(replaced("Cloud Code", &list), "Claude Code");
        assert_eq!(replaced("Ja.", &list), "Ja Ja.");
    }

    #[test]
    fn a_phrase_of_nothing_but_whitespace_makes_no_replacement() {
        assert_eq!(Replacement::new("", "x"), None);
        assert_eq!(Replacement::new(" \t\n", "x"), None);
    }
}
