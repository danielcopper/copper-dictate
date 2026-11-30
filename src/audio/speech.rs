use std::ops::Range;

use earshot::{SegmenterOptions, segments};

use crate::session::{Recording, SpeechDetector};

/// Earshot's voice-activity model with its segmenter's default options.
pub(crate) struct EarshotDetector;

impl SpeechDetector for EarshotDetector {
    fn speech(&self, recording: &Recording) -> Option<Range<usize>> {
        let mut segments = segments(recording.samples.as_slice(), &SegmenterOptions::default());
        let first = segments.next()?;
        let last = segments.last().unwrap_or(first);
        Some(first.start_sample()..last.end_sample())
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use super::EarshotDetector;
    use crate::session::{Recording, SpeechDetector};
    use crate::test_support::{DETECTION_SLACK as SLACK, quiet_noise, speech_clip};

    fn speech_in(samples: Vec<i16>) -> Option<Range<usize>> {
        EarshotDetector.speech(&Recording { samples })
    }

    #[test]
    fn the_speech_of_the_clip_spans_the_clip() {
        let clip = speech_clip();

        let speech = speech_in(clip.clone()).unwrap();

        assert!(speech.start < SLACK, "{speech:?}");
        assert!(speech.end > clip.len() - SLACK, "{speech:?}");
    }

    #[test]
    fn the_speech_before_five_seconds_of_silence_ends_with_the_clip() {
        let clip = speech_clip();

        let speech = speech_in([clip.clone(), quiet_noise(5)].concat()).unwrap();

        assert!(speech.start < SLACK, "{speech:?}");
        assert!(
            (clip.len() - SLACK..=clip.len() + SLACK).contains(&speech.end),
            "{speech:?}"
        );
    }

    #[test]
    fn the_speech_after_five_seconds_of_silence_starts_with_the_clip() {
        let clip = speech_clip();
        let silence = quiet_noise(5);

        let speech = speech_in([silence.clone(), clip.clone()].concat()).unwrap();

        assert!(
            (silence.len() - SLACK..silence.len() + SLACK).contains(&speech.start),
            "{speech:?}"
        );
        assert!(
            speech.end > silence.len() + clip.len() - SLACK,
            "{speech:?}"
        );
    }

    #[test]
    fn the_speech_around_a_pause_between_sentences_spans_the_pause() {
        let clip = speech_clip();
        let recording = [clip.clone(), quiet_noise(2), clip.clone()].concat();

        let speech = speech_in(recording.clone()).unwrap();

        assert!(speech.start < SLACK, "{speech:?}");
        assert!(speech.end > recording.len() - SLACK, "{speech:?}");
    }

    #[test]
    fn silence_holds_no_speech() {
        assert_eq!(speech_in(quiet_noise(5)), None);
        assert_eq!(speech_in(vec![0; 5 * 16_000]), None);
        assert_eq!(speech_in(Vec::new()), None);
    }
}
