/// Whisper keeps only the last 223 tokens of a prompt and drops the rest without a word.
const TOKEN_LIMIT: usize = 223;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VocabularyPrompt {
    sentence: Option<String>,
    terms: usize,
    left_out: usize,
}

impl VocabularyPrompt {
    pub(crate) fn new(terms: &[String]) -> Self {
        let mut kept = terms.len();
        loop {
            let sentence = sentence(&terms[..kept]);
            if sentence
                .as_deref()
                .is_none_or(|sentence| estimated_tokens(sentence) <= TOKEN_LIMIT)
            {
                return Self {
                    sentence,
                    terms: terms.len(),
                    left_out: terms.len() - kept,
                };
            }
            kept -= 1;
        }
    }

    pub(crate) fn sentence(&self) -> Option<&str> {
        self.sentence.as_deref()
    }

    pub(crate) fn left_out(&self) -> usize {
        self.left_out
    }

    pub(crate) fn left_out_note(&self) -> Option<String> {
        (self.left_out() > 0).then(|| {
            format!(
                "the vocabulary prompt leaves out the last {} of the {} terms, as Whisper keeps only \
                 {TOKEN_LIMIT} tokens of a prompt",
                self.left_out(),
                self.terms
            )
        })
    }
}

fn sentence(terms: &[String]) -> Option<String> {
    let (last, others) = terms.split_last()?;
    let listed = if others.is_empty() {
        last.clone()
    } else {
        format!("{} and {last}", others.join(", "))
    };
    Some(format!("This dictation may mention {listed}."))
}

/// An estimate without Whisper's tokenizer; above Whisper's count for most text, not all.
fn estimated_tokens(prompt: &str) -> usize {
    prompt.len().div_ceil(2)
}

#[cfg(test)]
mod tests {
    use super::{TOKEN_LIMIT, VocabularyPrompt, estimated_tokens};

    fn prompt(terms: &[&str]) -> VocabularyPrompt {
        let terms: Vec<String> = terms.iter().map(|term| (*term).to_owned()).collect();
        VocabularyPrompt::new(&terms)
    }

    #[test]
    fn the_vocabulary_prompt_is_one_sentence_listing_the_terms_in_their_order() {
        assert_eq!(
            prompt(&["Claude Code"]).sentence(),
            Some("This dictation may mention Claude Code.")
        );
        assert_eq!(
            prompt(&["Claude Code", "Whisper"]).sentence(),
            Some("This dictation may mention Claude Code and Whisper.")
        );
        assert_eq!(
            prompt(&["Claude Code", "copper-dictate", "Whisper", "Grüße"]).sentence(),
            Some("This dictation may mention Claude Code, copper-dictate, Whisper and Grüße.")
        );
    }

    #[test]
    fn without_terms_there_is_no_vocabulary_prompt() {
        let empty = prompt(&[]);

        assert_eq!(empty.sentence(), None);
        assert_eq!(empty.left_out(), 0);
    }

    #[test]
    fn only_a_prompt_that_leaves_out_terms_has_a_note_naming_how_many_of_how_many() {
        assert_eq!(prompt(&["Whisper"]).left_out_note(), None);

        let terms: Vec<String> = (0..60).map(|n| format!("Term {n}")).collect();
        let terms: Vec<&str> = terms.iter().map(String::as_str).collect();
        assert_eq!(
            prompt(&terms).left_out_note().as_deref(),
            Some(
                "the vocabulary prompt leaves out the last 13 of the 60 terms, as Whisper keeps \
                 only 223 tokens of a prompt"
            )
        );
    }

    #[test]
    fn a_term_list_within_the_limit_goes_into_the_prompt_whole() {
        let frame = "This dictation may mention .".len();
        let fitting = "x".repeat(2 * TOKEN_LIMIT - frame);

        let whole = prompt(&[&fitting]);

        assert_eq!(whole.left_out(), 0);
        assert_eq!(
            whole.sentence(),
            Some(format!("This dictation may mention {fitting}.").as_str())
        );
    }

    #[test]
    fn a_term_list_over_the_limit_keeps_the_first_terms_that_fit_and_counts_the_rest() {
        let terms: Vec<String> = (0..60).map(|n| format!("Term {n}")).collect();
        let terms: Vec<&str> = terms.iter().map(String::as_str).collect();

        let fitted = prompt(&terms);

        let sentence = fitted.sentence().unwrap();
        assert!(estimated_tokens(sentence) <= TOKEN_LIMIT, "{sentence}");
        let kept = terms.len() - fitted.left_out();
        assert!(fitted.left_out() > 0);
        let expected = format!(
            "This dictation may mention {} and {}.",
            terms[..kept - 1].join(", "),
            terms[kept - 1]
        );
        assert_eq!(sentence, expected);
        let one_more = format!(
            "This dictation may mention {} and {}.",
            terms[..kept].join(", "),
            terms[kept]
        );
        assert!(estimated_tokens(&one_more) > TOKEN_LIMIT, "{one_more}");
    }

    #[test]
    fn a_first_term_over_the_limit_leaves_no_prompt() {
        let frame = "This dictation may mention .".len();
        let too_long = "x".repeat(2 * TOKEN_LIMIT - frame + 1);

        let fitted = prompt(&[&too_long, "Whisper"]);

        assert_eq!(fitted.sentence(), None);
        assert_eq!(fitted.left_out(), 2);
    }

    #[test]
    fn the_prompt_length_counts_two_utf8_bytes_as_a_token_rounded_up() {
        assert_eq!(estimated_tokens(""), 0);
        assert_eq!(estimated_tokens("ab"), 1);
        assert_eq!(estimated_tokens("abc"), 2);
        assert_eq!(estimated_tokens("ü"), 1);
        assert_eq!(estimated_tokens("…"), 2);
    }
}
