use std::ops::Range;

use earshot::{SegmenterOptions, segments};

use crate::session::SpeechDetector;

pub(crate) struct EarshotDetector;

impl SpeechDetector for EarshotDetector {
    fn segments(&self, samples: &[i16]) -> Vec<Range<usize>> {
        segments(samples, &SegmenterOptions::default())
            .map(|segment| segment.as_sample_range())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use super::EarshotDetector;
    use crate::session::{Recording, SpeechDetector};
    use crate::test_support::{DETECTION_SLACK as SLACK, quiet_noise, speech_clip};

    /// The mean level of a quiet microphone in dBFS.
    const QUIET_MICROPHONE: f64 = -41.0;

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

    fn mean_level(samples: &[i16]) -> f64 {
        let full_scale = f64::from(i16::MAX) + 1.0;
        let power = samples
            .iter()
            .map(|sample| (f64::from(*sample) / full_scale).powi(2))
            .sum::<f64>()
            / f64::from(u32::try_from(samples.len()).unwrap());
        10.0 * power.log10()
    }

    /// The samples divided down to a mean level of at most `dbfs`.
    fn at_most(samples: &[i16], dbfs: f64) -> Vec<i16> {
        (1..=i16::MAX)
            .map(|divisor| {
                samples
                    .iter()
                    .map(|sample| sample / divisor)
                    .collect::<Vec<_>>()
            })
            .find(|quieter| mean_level(quieter) <= dbfs)
            .unwrap()
    }

    #[test]
    fn the_speech_of_a_quiet_microphone_is_found_on_both_sides_of_a_pause_and_not_in_it() {
        let clip = at_most(&speech_clip(), QUIET_MICROPHONE);
        let pause = quiet_noise(2);
        let recording = [clip.clone(), pause.clone(), clip.clone()].concat();

        let segments = EarshotDetector.segments(&recording);

        assert!(segments.first().unwrap().start < SLACK, "{segments:?}");
        assert!(
            segments.last().unwrap().end > recording.len() - SLACK,
            "{segments:?}"
        );
        assert!(
            segments
                .iter()
                .all(|segment| segment.end <= clip.len() + SLACK
                    || segment.start >= clip.len() + pause.len() - SLACK),
            "{segments:?}"
        );
    }

    #[test]
    fn silence_holds_no_speech() {
        assert_eq!(speech_in(quiet_noise(5)), None);
        assert_eq!(speech_in(vec![0; 5 * 16_000]), None);
        assert_eq!(speech_in(Vec::new()), None);
    }
}
