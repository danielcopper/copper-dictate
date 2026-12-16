use std::ops::Range;
use std::time::Duration;

use crate::config::LiveServerConfig;
use crate::dictation::{Recording, SpeechDetector};

/// The recorded sound a window keeps before and after each stretch of speech, so that a pause in
/// it lasts at most twice as long.
const PAD: usize = Recording::SAMPLE_RATE as usize / 5;
/// The least of the context a window keeps when the context and the longest window do not both fit.
const SHORTEST_CONTEXT: usize = 2 * Recording::SAMPLE_RATE as usize;

/// The configuration's lengths in samples.
pub(super) struct Lengths {
    pub(super) context: usize,
    pub(super) longest_window: usize,
    pub(super) settled_after: usize,
}

impl Lengths {
    pub(super) fn of(config: &LiveServerConfig) -> Self {
        Self {
            context: samples_in(config.context),
            longest_window: samples_in(config.longest_window),
            settled_after: samples_in(config.settled_after),
        }
    }
}

/// The recording of a dictation as far as the live client took it, and the speech found in it.
#[derive(Default)]
pub(super) struct Speech {
    /// The samples from `kept_from` on.
    samples: Vec<i16>,
    kept_from: usize,
    /// The stretches of speech the detection no longer changes.
    settled: Vec<Range<usize>>,
    /// The stretches of speech after the settled ones, which the next look may still change.
    recent: Vec<Range<usize>>,
    /// Where the next look starts: in a pause after the settled speech.
    detect_from: usize,
    /// Where the last window started.
    window_from: Option<usize>,
}

impl Speech {
    pub(super) fn len(&self) -> usize {
        self.kept_from + self.samples.len()
    }

    pub(super) fn take(&mut self, samples: Vec<i16>, detector: &dyn SpeechDetector) {
        self.samples.extend(samples);
        let from = self.detect_from;
        let length = self.len();
        let found: Vec<Range<usize>> = detector
            .segments(
                self.samples
                    .get(from.saturating_sub(self.kept_from)..)
                    .unwrap_or_default(),
            )
            .into_iter()
            .map(|segment| from + segment.start..(from + segment.end).min(length))
            .filter(|segment| !segment.is_empty())
            .collect();
        let settling = length.saturating_sub(detector.lag());
        let settled = found
            .iter()
            .take_while(|segment| segment.end <= settling)
            .count();
        let (settled, recent) = found.split_at(settled);
        self.settled.extend_from_slice(settled);
        self.recent = recent.to_vec();
        self.detect_from = if self.recent.is_empty() {
            settling.max(from)
        } else {
            self.settled
                .last()
                .map_or(from, |segment| segment.end.max(from))
        };
        let needed = self.window_from.unwrap_or_else(|| {
            self.settled
                .first()
                .or(self.recent.first())
                .map_or(self.detect_from, |segment| segment.start)
        });
        self.keep_from(needed.min(self.detect_from).saturating_sub(PAD));
    }

    fn keep_from(&mut self, from: usize) {
        if from > self.kept_from {
            self.samples
                .drain(..(from - self.kept_from).min(self.samples.len()));
            self.kept_from = from;
        }
    }

    pub(super) fn last_end(&self) -> Option<usize> {
        self.recent
            .last()
            .or(self.settled.last())
            .map(|segment| segment.end)
    }

    /// The speech with the recorded sound around each stretch of it, merged where they meet.
    fn spans(&self) -> Vec<Range<usize>> {
        let length = self.len();
        let mut spans: Vec<Range<usize>> = Vec::new();
        for segment in self.settled.iter().chain(&self.recent) {
            let start = segment.start.saturating_sub(PAD);
            let end = (segment.end + PAD).min(length);
            match spans.last_mut() {
                Some(span) if start <= span.end => span.end = span.end.max(end),
                _ => spans.push(start..end),
            }
        }
        spans
    }

    /// How much of the speech, with the sound kept around it, lies in `between`.
    pub(super) fn speech_between(&self, between: Range<usize>) -> usize {
        speech_between(&self.spans(), between)
    }

    /// The speech up to its end, its pauses shortened, from `context` of it before `agreed_until`
    /// (the end of the agreed text, in seconds) but at most `longest_window` of it; when both do
    /// not fit, the context shrinks down to [`SHORTEST_CONTEXT`], or to all of `context` when that
    /// is shorter, and the window leaves out the tentative words that, with that much before them,
    /// no longer fit in it.
    pub(super) fn window(&mut self, agreed_until: f64, lengths: &Lengths) -> Option<Window> {
        let spans = self.spans();
        let end = spans.last()?.end;
        let longest = back(&spans, end, lengths.longest_window);
        let agreed_until = sample_at(agreed_until);
        let context_start = back(&spans, agreed_until, lengths.context);
        let shortest_context = lengths.context.min(SHORTEST_CONTEXT);
        let leaves_out = (speech_between(&spans, 0..longest) > 0
            && speech_between(&spans, longest..agreed_until) < shortest_context)
            .then(|| seconds(forward(&spans, longest, shortest_context)));
        let start = context_start.max(longest).max(self.kept_from);
        let pieces: Vec<Range<usize>> = spans
            .iter()
            .map(|span| span.start.max(start)..span.end)
            .filter(|piece| !piece.is_empty())
            .collect();
        self.window_from = Some(pieces.first()?.start);
        let samples = pieces
            .iter()
            .flat_map(|piece| {
                self.samples
                    .get(piece.start - self.kept_from..piece.end - self.kept_from)
                    .unwrap_or_default()
            })
            .copied()
            .collect();
        Some(Window {
            samples,
            pieces,
            end: self.len(),
            leaves_out,
        })
    }
}

/// The point `amount` samples of the spans before `to`, or the start of the first span when they
/// hold less.
fn back(spans: &[Range<usize>], to: usize, amount: usize) -> usize {
    let mut left = amount;
    for span in spans.iter().rev().filter(|span| span.start < to) {
        let end = span.end.min(to);
        if end - span.start >= left {
            return end - left;
        }
        left -= end - span.start;
    }
    spans.first().map_or(to, |span| span.start.min(to))
}

/// The point `amount` samples of the spans after `from`, or the end of the last span when they
/// hold less.
fn forward(spans: &[Range<usize>], from: usize, amount: usize) -> usize {
    let mut left = amount;
    for span in spans.iter().filter(|span| span.end > from) {
        let start = span.start.max(from);
        if span.end - start >= left {
            return start + left;
        }
        left -= span.end - start;
    }
    spans.last().map_or(from, |span| span.end.max(from))
}

fn speech_between(spans: &[Range<usize>], between: Range<usize>) -> usize {
    spans
        .iter()
        .map(|span| {
            span.end
                .min(between.end)
                .saturating_sub(span.start.max(between.start))
        })
        .sum()
}

/// The speech of the recording one request sends, its pauses shortened.
pub(super) struct Window {
    pub(super) samples: Vec<i16>,
    /// The stretches of the recording the samples hold, in order.
    pieces: Vec<Range<usize>>,
    /// The recording's length when the window was cut.
    pub(super) end: usize,
    /// Where in the recording, in seconds, the tentative words end that must be agreed on for the
    /// window to keep [`SHORTEST_CONTEXT`] of context, or all of the context when that is shorter.
    pub(super) leaves_out: Option<f64>,
}

impl Window {
    /// Where in the recording the window's first speech starts, in samples.
    pub(super) fn start(&self) -> usize {
        self.pieces.first().map_or(self.end, |piece| piece.start)
    }

    /// Where a time in the window lies in the recording, both in seconds.
    pub(super) fn in_recording(&self, time: f64) -> f64 {
        let mut left = time.max(0.0);
        for piece in &self.pieces {
            let length = seconds(piece.len());
            if left <= length {
                return seconds(piece.start) + left;
            }
            left -= length;
        }
        self.pieces.last().map_or(0.0, |piece| seconds(piece.end))
    }
}

pub(super) fn seconds(samples: usize) -> f64 {
    u32::try_from(samples).map_or(f64::MAX, f64::from) / f64::from(Recording::SAMPLE_RATE)
}

fn samples_in(duration: Duration) -> usize {
    sample_at(duration.as_secs_f64())
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the seconds are clamped to zero and lie within a recording of at most hours"
)]
fn sample_at(seconds: f64) -> usize {
    (seconds.max(0.0) * f64::from(Recording::SAMPLE_RATE)).round() as usize
}

#[cfg(test)]
mod tests {
    use super::{Speech, Window};
    use crate::audio::speech::EarshotDetector;
    use crate::dictation::SpeechDetector;
    use crate::test_support::{DETECTION_SLACK as SLACK, quiet_noise, quiet_speech_clip};

    const SECOND: usize = 16_000;

    #[test]
    fn the_speech_found_a_second_at_a_time_is_the_speech_found_at_once() {
        let clip = quiet_speech_clip();
        let recording = [clip.clone(), quiet_noise(2), clip].concat();
        let mut speech = Speech::default();

        for second in recording.chunks(SECOND) {
            speech.take(second.to_vec(), &EarshotDetector);
        }

        let found: Vec<_> = speech.settled.iter().chain(&speech.recent).collect();
        let at_once = EarshotDetector.segments(&recording);
        assert_eq!(found.len(), at_once.len(), "{found:?} {at_once:?}");
        assert!(
            found.iter().zip(&at_once).all(|(found, at_once)| {
                found.start.abs_diff(at_once.start) <= SLACK
                    && found.end.abs_diff(at_once.end) <= SLACK
            }),
            "{found:?} {at_once:?}"
        );
    }

    #[test]
    fn a_time_in_the_window_lies_where_its_piece_lies_in_the_recording() {
        let window = Window {
            samples: Vec::new(),
            pieces: vec![0..SECOND, 5 * SECOND..6 * SECOND],
            end: 6 * SECOND,
            leaves_out: None,
        };

        assert!((window.in_recording(0.5) - 0.5).abs() < 1e-9);
        assert!((window.in_recording(1.0) - 1.0).abs() < 1e-9);
        assert!((window.in_recording(1.25) - 5.25).abs() < 1e-9);
        assert!((window.in_recording(3.0) - 6.0).abs() < 1e-9);
    }
}
