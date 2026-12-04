use std::time::{Duration, Instant};

use super::count;
use super::motion::{Blend, EASE, EASE_OUT, OVERSHOOT, SPRING, Timing, Tween};
use crate::session::{LEVEL_INTERVAL, OverlayEvent, whole_seconds};

pub(super) const BARS: usize = 24;
pub(super) const HEIGHT: f64 = 44.0;
pub(super) const PADDING: f64 = 16.0;
/// The right padding once a text stands beside the wave.
pub(super) const PADDING_BESIDE_TEXT: f64 = 18.0;
pub(super) const GAP: f64 = 12.0;
pub(super) const BAR_WIDTH: f64 = 2.0;
pub(super) const BAR_PITCH: f64 = 4.0;
pub(super) const WAVE_WIDTH: f64 = 94.0;
pub(super) const LOWEST_BAR: f64 = 2.0;
pub(super) const TALLEST_BAR: f64 = 24.0;
const QUIET_DBFS: f64 = -60.0;
const LOUD_DBFS: f64 = -10.0;
/// While the microphone is off, the wave moves on at the pace the levels came at.
const TICK: Duration = LEVEL_INTERVAL;
/// The ticks it takes a flattening wave to cross every bar; ticks missed beyond them change nothing.
const CATCH_UP: Duration = Duration::from_millis(800);
const PULSE_PERIOD: f64 = 2.0;
/// The share of a pulse's height every bar keeps.
const PULSE_FLOOR: f64 = 0.04;

pub(super) const WHITE: Rgb = Rgb::new(252.0, 252.0, 252.0);
pub(super) const ORANGE: Rgb = Rgb::new(246.0, 116.0, 0.0);
pub(super) const BLUE: Rgb = Rgb::new(61.0, 174.0, 233.0);
pub(super) const RED: Rgb = Rgb::new(218.0, 68.0, 83.0);
pub(super) const HINT: Rgb = Rgb::new(160.0, 164.0, 168.0);

/// The widest the card grows, its padding included.
pub(super) const CARD_WIDTH: f64 = 720.0;
/// The room beside the live text.
pub(super) const CARD_PADDING: f64 = 18.0;
/// The room above the live text.
pub(super) const CARD_TOP: f64 = 12.0;
pub(super) const CARD_RADIUS: f64 = 18.0;
pub(super) const LIVE_SIZE: f64 = 16.0;
pub(super) const LINE_HEIGHT: f64 = 1.45 * LIVE_SIZE;
/// The lines of live text the card shows at most.
const LINES: u8 = 3;
/// The height the live text adds to the pill at most.
pub(super) const CARD_ROOM: f64 = CARD_TOP + LINES as f64 * LINE_HEIGHT;
const TEXT_WIDTH: f64 = CARD_WIDTH - 2.0 * CARD_PADDING;

const HEIGHT_MOTION: Timing = Timing::new(120, EASE_OUT);
const COLOUR_MOTION: Timing = Timing::new(450, EASE);
/// When the outermost bars' colour and line start to change after the middle ones'.
const COLOUR_SWEEP: Duration = Duration::from_millis(220);
const FADE: Timing = Timing::new(180, EASE);
const WIDTH_MOTION: Timing = Timing::new(400, OVERSHOOT);
const PADDING_MOTION: Timing = Timing::new(250, EASE);
const OPACITY_MOTION: Timing = Timing::new(300, EASE);
const LIFT_MOTION: Timing = Timing::new(350, SPRING);
const CARD_MOTION: Timing = Timing::new(250, EASE);

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Rgb {
    pub(super) red: f64,
    pub(super) green: f64,
    pub(super) blue: f64,
}

impl Rgb {
    pub(super) const fn new(red: f64, green: f64, blue: f64) -> Self {
        Self {
            red: red / 255.0,
            green: green / 255.0,
            blue: blue / 255.0,
        }
    }
}

impl Blend for Rgb {
    fn blend(self, other: Self, share: f64) -> Self {
        Self {
            red: self.red.blend(other.red, share),
            green: self.green.blend(other.green, share),
            blue: self.blue.blend(other.blue, share),
        }
    }
}

/// A stretch of text in one style: the hint's is grey and regular; the rest is the typeface's.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Span {
    pub(super) text: String,
    pub(super) hint: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Typeface {
    /// The label beside the wave: medium, its hint regular.
    Label,
    /// The live text above the wave: larger and regular, the tentative words as the hint.
    Live,
}

impl Span {
    fn plain(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            hint: false,
        }
    }
}

/// What a frame of the overlay shows, in logical pixels.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Look {
    pub(super) opacity: f64,
    /// From 0, sunk in, to 1, risen.
    pub(super) lift: f64,
    /// The pill's width, or the card's once live text shows.
    pub(super) width: f64,
    pub(super) height: f64,
    /// The width of the row of the wave and the label, at the bottom.
    pub(super) row: f64,
    pub(super) bars: [Bar; BARS],
    pub(super) label: Option<LabelLook>,
    pub(super) live: Option<LiveLook>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct LiveLook {
    /// The newest line at the bottom, each in the live typeface.
    pub(super) lines: Vec<Vec<Span>>,
    pub(super) opacity: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Bar {
    pub(super) height: f64,
    pub(super) colour: Rgb,
    /// How opaque the line across the gap to the next bar is, from 0, open, to 1, closed.
    pub(super) joined: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Stroke {
    colour: Rgb,
    joined: f64,
}

impl Blend for Stroke {
    fn blend(self, other: Self, share: f64) -> Self {
        Self {
            colour: self.colour.blend(other.colour, share),
            joined: self.joined.blend(other.joined, share),
        }
    }
}

impl Stroke {
    const OPEN_WHITE: Self = Self {
        colour: WHITE,
        joined: 0.0,
    };
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct LabelLook {
    pub(super) spans: Vec<Span>,
    pub(super) colour: Rgb,
    pub(super) opacity: f64,
    /// How much of the text shows: the room beside the wave less the gap.
    pub(super) visible: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Content {
    Nothing,
    Countdown { until: Instant },
    LimitReached,
    FinalTextFollows,
}

impl Content {
    fn spans(self, now: Instant) -> Vec<Span> {
        match self {
            Self::Nothing => Vec::new(),
            Self::Countdown { until } => vec![Span::plain(&time_left(until, now))],
            Self::LimitReached => vec![
                Span::plain("Limit reached "),
                Span {
                    text: "toggle to insert, cancel to discard".to_owned(),
                    hint: true,
                },
            ],
            Self::FinalTextFollows => vec![Span::plain("Final text follows")],
        }
    }

    fn colour(self) -> Rgb {
        match self {
            Self::Countdown { .. } => ORANGE,
            Self::Nothing | Self::LimitReached | Self::FinalTextFollows => WHITE,
        }
    }

    fn same_kind(self, other: Self) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }
}

/// The texts the label can show at their widest, for the room the surface leaves the pill.
pub(super) fn widest_labels(now: Instant) -> [Vec<Span>; 3] {
    [
        Content::Countdown {
            until: now + Duration::from_secs(60),
        }
        .spans(now),
        Content::LimitReached.spans(now),
        Content::FinalTextFollows.spans(now),
    ]
}

/// The time left as minutes and seconds, the seconds rounded up.
fn time_left(until: Instant, now: Instant) -> String {
    let seconds = whole_seconds(until.saturating_duration_since(now));
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    /// The bars follow the microphone's loudness.
    Voice,
    /// The bars flatten and join into a line: the microphone is off.
    Flat,
    /// The bars swell from the middle outward.
    Pulse { since: Instant },
}

impl Mode {
    fn joined(self) -> f64 {
        match self {
            Self::Flat => 1.0,
            Self::Voice | Self::Pulse { .. } => 0.0,
        }
    }
}

struct Label {
    content: Content,
    /// The content that replaces this one once it has faded out.
    next: Option<(Content, Instant)>,
    opacity: Tween<f64>,
    /// The room beside the wave, the gap included.
    room: Tween<f64>,
    padding: Tween<f64>,
    colour: Tween<Rgb>,
}

impl Label {
    fn new(now: Instant) -> Self {
        Self {
            content: Content::Nothing,
            next: None,
            opacity: Tween::still(0.0, FADE, now),
            room: Tween::still(0.0, WIDTH_MOTION, now),
            padding: Tween::still(PADDING, PADDING_MOTION, now),
            colour: Tween::still(WHITE, COLOUR_MOTION, now),
        }
    }

    fn set(
        &mut self,
        content: Content,
        now: Instant,
        measure: &mut dyn FnMut(Typeface, &[Span]) -> f64,
    ) {
        self.next = None;
        let showing = self.content != Content::Nothing && self.opacity.target() > 0.0;
        if content == Content::Nothing {
            self.opacity.to(0.0, now);
            self.room.to(0.0, now);
            self.padding.to(PADDING, now);
        } else if !showing || self.content.same_kind(content) {
            self.show(content, now, measure);
        } else {
            self.opacity.to(0.0, now);
            self.next = Some((content, now + FADE.duration));
        }
    }

    fn show(
        &mut self,
        content: Content,
        now: Instant,
        measure: &mut dyn FnMut(Typeface, &[Span]) -> f64,
    ) {
        self.content = content;
        self.opacity.to(1.0, now);
        self.room
            .to(GAP + measure(Typeface::Label, &content.spans(now)), now);
        self.padding.to(PADDING_BESIDE_TEXT, now);
        self.colour.to(content.colour(), now);
    }

    fn advance(&mut self, now: Instant, measure: &mut dyn FnMut(Typeface, &[Span]) -> f64) {
        if let Some((content, at)) = self.next
            && now >= at
        {
            self.next = None;
            self.show(content, at, measure);
        }
        if self.content != Content::Nothing && self.opacity.target() > 0.0 {
            self.room.to(
                GAP + measure(Typeface::Label, &self.content.spans(now)),
                now,
            );
        }
    }

    fn next_change(&self, now: Instant) -> Option<Instant> {
        let moving = !(self.opacity.settled(now)
            && self.room.settled(now)
            && self.padding.settled(now)
            && self.colour.settled(now));
        if moving {
            return Some(now);
        }
        if let Some((_, at)) = self.next {
            return Some(at.max(now));
        }
        match self.content {
            Content::Countdown { until } if self.opacity.target() > 0.0 => {
                let shown = whole_seconds(until.saturating_duration_since(now));
                let next = shown.checked_sub(1)?;
                until.checked_sub(Duration::from_secs(next))
            }
            _ => None,
        }
    }

    fn look(&self, now: Instant) -> Option<LabelLook> {
        (self.content != Content::Nothing).then(|| LabelLook {
            spans: self.content.spans(now),
            colour: self.colour.value(now),
            opacity: self.opacity.value(now),
            visible: (self.room.value(now) - GAP).max(0.0),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Word {
    text: String,
    tentative: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Line {
    words: Vec<Word>,
    width: f64,
}

impl Line {
    /// The words as spans: the tentative ones as the hint, a space before each but the first.
    fn spans(words: &[Word]) -> Vec<Span> {
        let mut spans: Vec<Span> = Vec::new();
        for word in words {
            match spans.last_mut() {
                Some(last) if last.hint == word.tentative => {
                    last.text.push(' ');
                    last.text.push_str(&word.text);
                }
                last => {
                    if let Some(last) = last {
                        last.text.push(' ');
                    }
                    spans.push(Span {
                        text: word.text.clone(),
                        hint: word.tentative,
                    });
                }
            }
        }
        spans
    }
}

/// The live text in lines as wide as the card's text, each filled with as many words as fit.
struct Live {
    /// The full lines of agreed words before the last line, which later words no longer change.
    agreed_lines: Vec<Line>,
    /// The newest at the bottom.
    shown: Vec<Line>,
    width: Tween<f64>,
    /// What the lines add to the pill's height.
    height: Tween<f64>,
    opacity: Tween<f64>,
}

impl Live {
    fn new(now: Instant) -> Self {
        Self {
            agreed_lines: Vec::new(),
            shown: Vec::new(),
            width: Tween::still(0.0, CARD_MOTION, now),
            height: Tween::still(0.0, CARD_MOTION, now),
            opacity: Tween::still(0.0, FADE, now),
        }
    }

    fn set(
        &mut self,
        agreed: &str,
        tentative: &str,
        now: Instant,
        measure: &mut dyn FnMut(Typeface, &[Span]) -> f64,
    ) {
        let agreed: Vec<&str> = agreed.split_whitespace().collect();
        let after_agreed_lines = self.after_agreed_lines(&agreed);
        let words = agreed[after_agreed_lines..]
            .iter()
            .map(|text| Word {
                text: (*text).to_owned(),
                tentative: false,
            })
            .chain(tentative.split_whitespace().map(|text| Word {
                text: text.to_owned(),
                tentative: true,
            }));
        let lines = wrap(words, measure);
        let agreeing = lines[..lines.len().saturating_sub(1)]
            .iter()
            .take_while(|line| line.words.iter().all(|word| !word.tentative))
            .count();
        self.agreed_lines.extend_from_slice(&lines[..agreeing]);
        let kept = self.agreed_lines.len().saturating_sub(usize::from(LINES));
        self.agreed_lines.drain(..kept);
        let mut shown: Vec<Line> = self.agreed_lines.clone();
        shown.extend_from_slice(&lines[agreeing..]);
        let hidden = shown.len().saturating_sub(usize::from(LINES));
        shown.drain(..hidden);
        self.shown = shown;
        let widest = self
            .shown
            .iter()
            .map(|line| line.width)
            .fold(0.0, f64::max)
            .min(TEXT_WIDTH);
        self.width.to(widest, now);
        self.height.to(
            if self.shown.is_empty() {
                0.0
            } else {
                CARD_TOP + LINE_HEIGHT * count(self.shown.len())
            },
            now,
        );
        self.opacity
            .to(if self.shown.is_empty() { 0.0 } else { 1.0 }, now);
    }

    /// Where the agreed words after the agreed lines begin. The agreed text may start inside
    /// the agreed lines, its front cut off; when it does not overlap them, no line is kept.
    fn after_agreed_lines(&mut self, agreed: &[&str]) -> usize {
        let kept_words: Vec<&str> = self
            .agreed_lines
            .iter()
            .flat_map(|line| line.words.iter().map(|word| word.text.as_str()))
            .collect();
        if kept_words.is_empty() {
            return 0;
        }
        let found = (1..=agreed.len()).rev().find(|&end| {
            let overlap = kept_words.len().min(end);
            agreed[end - overlap..end] == kept_words[kept_words.len() - overlap..]
        });
        if found.is_none() {
            self.agreed_lines.clear();
        }
        found.unwrap_or(0)
    }

    fn settled_at(&self, now: Instant) -> bool {
        self.width.settled(now) && self.height.settled(now) && self.opacity.settled(now)
    }

    fn look(&self, now: Instant) -> Option<LiveLook> {
        (!self.shown.is_empty()).then(|| LiveLook {
            lines: self
                .shown
                .iter()
                .map(|line| Line::spans(&line.words))
                .collect(),
            opacity: self.opacity.value(now),
        })
    }
}

fn wrap(
    words: impl IntoIterator<Item = Word>,
    measure: &mut dyn FnMut(Typeface, &[Span]) -> f64,
) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut line = Line {
        words: Vec::new(),
        width: 0.0,
    };
    for word in words {
        let mut longer = line.words.clone();
        longer.push(word.clone());
        let width = measure(Typeface::Live, &Line::spans(&longer));
        if width <= TEXT_WIDTH || line.words.is_empty() {
            line = Line {
                words: longer,
                width,
            };
        } else {
            let width = measure(Typeface::Live, &Line::spans(std::slice::from_ref(&word)));
            lines.push(std::mem::replace(
                &mut line,
                Line {
                    words: vec![word],
                    width,
                },
            ));
        }
    }
    if !line.words.is_empty() {
        lines.push(line);
    }
    lines
}

/// The overlay's state: which events came, and how far each transition has moved.
pub(super) struct Scene {
    shown: bool,
    opacity: Tween<f64>,
    lift: Tween<f64>,
    mode: Mode,
    ticked: Instant,
    /// The wave's heights as shares of the tallest bar, the newest on the right.
    shares: [f64; BARS],
    heights: [Tween<f64>; BARS],
    strokes: [Tween<Stroke>; BARS],
    label: Label,
    live: Live,
}

impl Scene {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            shown: false,
            opacity: Tween::still(0.0, OPACITY_MOTION, now),
            lift: Tween::still(0.0, LIFT_MOTION, now),
            mode: Mode::Voice,
            ticked: now,
            shares: [0.0; BARS],
            heights: [Tween::still(LOWEST_BAR, HEIGHT_MOTION, now); BARS],
            strokes: std::array::from_fn(|bar| {
                Tween::still(
                    Stroke::OPEN_WHITE,
                    COLOUR_MOTION.delayed(sweep_delay(bar)),
                    now,
                )
            }),
            label: Label::new(now),
            live: Live::new(now),
        }
    }

    pub(super) fn apply(
        &mut self,
        event: OverlayEvent,
        now: Instant,
        measure: &mut dyn FnMut(Typeface, &[Span]) -> f64,
    ) {
        self.advance(now, measure);
        let (mode, colour, content) = match event {
            OverlayEvent::Level { dbfs } => {
                if self.shown && self.mode == Mode::Voice {
                    self.push(share_of(dbfs), now);
                }
                return;
            }
            OverlayEvent::LiveText { agreed, tentative } => {
                self.live.set(&agreed, &tentative, now, measure);
                return;
            }
            OverlayEvent::Done | OverlayEvent::Cancelled | OverlayEvent::Failed => {
                self.shown = false;
                self.opacity.to(0.0, now);
                self.lift.to(0.0, now);
                return;
            }
            OverlayEvent::Recording => {
                self.live.set("", "", now, measure);
                (Mode::Voice, WHITE, Content::Nothing)
            }
            OverlayEvent::LimitNear { seconds } => (
                Mode::Voice,
                ORANGE,
                Content::Countdown {
                    until: now + Duration::from_secs(seconds),
                },
            ),
            OverlayEvent::AtLimit => (Mode::Flat, RED, Content::LimitReached),
            OverlayEvent::Transcribing => {
                (Mode::Pulse { since: now }, BLUE, Content::FinalTextFollows)
            }
        };
        self.appear(now);
        if self.mode != mode {
            self.mode = mode;
            self.ticked = now;
        }
        let stroke = Stroke {
            colour,
            joined: mode.joined(),
        };
        for tween in &mut self.strokes {
            tween.to(stroke, now);
        }
        self.label.set(content, now, measure);
    }

    pub(super) fn look(
        &mut self,
        now: Instant,
        measure: &mut dyn FnMut(Typeface, &[Span]) -> f64,
    ) -> Look {
        self.advance(now, measure);
        let label = self.label.look(now);
        let room = self.label.room.value(now);
        let row = PADDING + WAVE_WIDTH + room + self.label.padding.value(now);
        Look {
            opacity: self.opacity.value(now),
            lift: self.lift.value(now),
            width: row.max(self.live.width.value(now) + 2.0 * CARD_PADDING),
            height: HEIGHT + self.live.height.value(now),
            row,
            bars: std::array::from_fn(|bar| {
                let stroke = self.strokes[bar].value(now);
                Bar {
                    height: self.heights[bar].value(now),
                    colour: stroke.colour,
                    joined: stroke.joined,
                }
            }),
            label,
            live: self.live.look(now),
        }
    }

    pub(super) fn shown(&self) -> bool {
        self.shown
    }

    /// When the look changes next without another event: `now` while something moves, `None`
    /// while it stays as it is.
    pub(super) fn next_change(&self, now: Instant) -> Option<Instant> {
        if self.gone(now) {
            return None;
        }
        let moving = !self.opacity.settled(now)
            || !self.lift.settled(now)
            || self.heights.iter().any(|height| !height.settled(now))
            || self.strokes.iter().any(|stroke| !stroke.settled(now))
            || !self.live.settled_at(now)
            || self.ticks();
        if moving {
            return Some(now);
        }
        self.label.next_change(now)
    }

    /// Whether the overlay has sunk out completely.
    pub(super) fn gone(&self, now: Instant) -> bool {
        !self.shown && self.opacity.settled(now) && self.lift.settled(now)
    }

    fn appear(&mut self, now: Instant) {
        if self.shown {
            return;
        }
        if self.gone(now) {
            self.shares = [0.0; BARS];
            for height in &mut self.heights {
                height.jump(LOWEST_BAR, now);
            }
            for stroke in &mut self.strokes {
                stroke.jump(Stroke::OPEN_WHITE, now);
            }
            self.label = Label::new(now);
            self.live = Live::new(now);
            self.mode = Mode::Voice;
        }
        self.shown = true;
        self.opacity.to(1.0, now);
        self.lift.to(1.0, now);
    }

    fn advance(&mut self, now: Instant, measure: &mut dyn FnMut(Typeface, &[Span]) -> f64) {
        self.label.advance(now, measure);
        if self.mode == Mode::Voice {
            return;
        }
        if now.saturating_duration_since(self.ticked) > CATCH_UP {
            self.ticked = now.checked_sub(CATCH_UP).unwrap_or(now);
        }
        while self.ticked + TICK <= now {
            self.ticked += TICK;
            self.tick(self.ticked);
        }
    }

    /// Whether a tick changes the wave; a tick runs only then.
    fn ticks(&self) -> bool {
        match self.mode {
            Mode::Voice => false,
            Mode::Flat => self.shares.iter().any(|share| *share > 0.0),
            Mode::Pulse { .. } => true,
        }
    }

    fn tick(&mut self, at: Instant) {
        if !self.ticks() {
            return;
        }
        match self.mode {
            Mode::Voice => {}
            Mode::Flat => self.push(0.0, at),
            Mode::Pulse { since } => {
                let seconds = at.saturating_duration_since(since).as_secs_f64();
                for (bar, height) in self.heights.iter_mut().enumerate() {
                    height.to(height_of(PULSE_FLOOR + pulse(distance(bar), seconds)), at);
                }
            }
        }
    }

    fn push(&mut self, share: f64, at: Instant) {
        self.shares.rotate_left(1);
        self.shares[BARS - 1] = share;
        for (height, share) in self.heights.iter_mut().zip(self.shares) {
            height.to(height_of(share), at);
        }
    }
}

pub(super) fn share_of(dbfs: f64) -> f64 {
    ((dbfs - QUIET_DBFS) / (LOUD_DBFS - QUIET_DBFS)).clamp(0.0, 1.0)
}

fn height_of(share: f64) -> f64 {
    LOWEST_BAR + (TALLEST_BAR - LOWEST_BAR) * share
}

/// How far the bar stands from the middle of the wave, from 0 there to 1 at either end.
fn distance(bar: usize) -> f64 {
    let middle = (count(BARS) - 1.0) / 2.0;
    (count(bar) - middle).abs() / middle
}

fn sweep_delay(bar: usize) -> Duration {
    COLOUR_SWEEP.mul_f64(distance(bar))
}

/// The middle swells, spreads out and settles, once a period.
fn pulse(distance: f64, seconds: f64) -> f64 {
    let phase = (seconds % PULSE_PERIOD) / PULSE_PERIOD;
    let spread = 0.14 + phase * 1.3 * 0.8;
    let strength = (1.0 - phase * 0.95).max(0.0).powf(0.8);
    0.96 * strength * (-(distance / spread).powi(2)).exp()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        BARS, BLUE, CARD_WIDTH, LOWEST_BAR, Look, ORANGE, RED, Rgb, Scene, Span, TALLEST_BAR,
        Typeface, WHITE, share_of, time_left,
    };
    use crate::session::OverlayEvent;

    /// 7 logical pixels a character of the label, 10 of the live text.
    fn measure(typeface: Typeface, spans: &[Span]) -> f64 {
        let pitch = match typeface {
            Typeface::Label => 7.0,
            Typeface::Live => 10.0,
        };
        spans
            .iter()
            .map(|span| pitch * f64::from(u32::try_from(span.text.chars().count()).unwrap()))
            .sum()
    }

    fn live(agreed: &str, tentative: &str) -> OverlayEvent {
        OverlayEvent::LiveText {
            agreed: agreed.to_owned(),
            tentative: tentative.to_owned(),
        }
    }

    /// The words `w{from}` up to but without `w{to}`; 17 of them fill a line of live text.
    fn words(from: usize, to: usize) -> String {
        (from..to)
            .map(|word| format!("w{word:02}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn lines(look: &Look) -> Vec<String> {
        look.live
            .iter()
            .flat_map(|live| &live.lines)
            .map(|line| line.iter().map(|span| span.text.as_str()).collect())
            .collect()
    }

    fn near(value: f64, wanted: f64) -> bool {
        (value - wanted).abs() < 1e-9
    }

    fn ms(milliseconds: u64) -> Duration {
        Duration::from_millis(milliseconds)
    }

    struct Watched {
        scene: Scene,
        start: Instant,
    }

    impl Watched {
        fn new() -> Self {
            let start = Instant::now();
            Self {
                scene: Scene::new(start),
                start,
            }
        }

        fn at(&mut self, milliseconds: u64, event: OverlayEvent) {
            self.scene
                .apply(event, self.start + ms(milliseconds), &mut measure);
        }

        fn look(&mut self, milliseconds: u64) -> Look {
            self.scene.look(self.start + ms(milliseconds), &mut measure)
        }

        fn gone(&self, milliseconds: u64) -> bool {
            self.scene.gone(self.start + ms(milliseconds))
        }

        /// The next change after the look at `milliseconds`, in milliseconds from the start.
        fn next_change(&mut self, milliseconds: u64) -> Option<u128> {
            self.look(milliseconds);
            self.scene
                .next_change(self.start + ms(milliseconds))
                .map(|at| (at - self.start).as_millis())
        }
    }

    fn texts(look: &Look) -> Vec<(String, bool)> {
        look.label
            .iter()
            .flat_map(|label| {
                label
                    .spans
                    .iter()
                    .map(|span| (span.text.clone(), span.hint))
            })
            .collect()
    }

    fn close(colour: Rgb, wanted: Rgb) -> bool {
        (colour.red - wanted.red).abs() < 1e-6
            && (colour.green - wanted.green).abs() < 1e-6
            && (colour.blue - wanted.blue).abs() < 1e-6
    }

    #[test]
    fn the_overlay_is_hidden_until_a_dictation_starts() {
        let mut watched = Watched::new();

        assert_eq!(watched.look(0).opacity, 0.0);
        assert!(watched.gone(0));
        assert!(!watched.scene.shown());
    }

    #[test]
    fn a_recording_rises_in_as_a_bare_pill_of_white_bars() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);

        let rising = watched.look(150);
        let risen = watched.look(1000);

        assert!(watched.scene.shown());
        assert!(
            rising.opacity > 0.0 && rising.opacity < 1.0,
            "{}",
            rising.opacity
        );
        assert!((risen.opacity - 1.0).abs() < 1e-9);
        assert!((risen.lift - 1.0).abs() < 1e-9);
        assert!((risen.width - 126.0).abs() < 1e-9, "{}", risen.width);
        assert!(risen.bars.iter().all(|bar| close(bar.colour, WHITE)));
        assert_eq!(risen.label, None);
    }

    #[test]
    fn the_rise_springs_past_its_place_before_it_settles() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);

        let highest = (0..350)
            .map(|milliseconds| watched.look(milliseconds).lift)
            .fold(0.0, f64::max);

        assert!(highest > 1.0, "{highest}");
    }

    #[test]
    fn the_newest_loudness_is_the_rightmost_bar_on_a_decibel_scale() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(10, OverlayEvent::Level { dbfs: -10.0 });
        watched.at(20, OverlayEvent::Level { dbfs: -35.0 });
        watched.at(30, OverlayEvent::Level { dbfs: -80.0 });

        let bars = watched.look(500).bars;

        let heights: Vec<f64> = bars[BARS - 4..].iter().map(|bar| bar.height).collect();
        assert_eq!(heights, [LOWEST_BAR, TALLEST_BAR, 13.0, LOWEST_BAR]);
    }

    #[test]
    fn the_bar_height_follows_the_loudness_from_60_to_10_decibels_below_full_scale() {
        assert_eq!(share_of(-90.0), 0.0);
        assert_eq!(share_of(-60.0), 0.0);
        assert_eq!(share_of(-35.0), 0.5);
        assert_eq!(share_of(-10.0), 1.0);
        assert_eq!(share_of(0.0), 1.0);
    }

    #[test]
    fn near_the_limit_the_bars_turn_orange_and_the_time_left_counts_down() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(1000, OverlayEvent::LimitNear { seconds: 60 });

        let first = watched.look(1000);
        let later = watched.look(3500);

        assert_eq!(texts(&first), [("1:00".to_owned(), false)]);
        assert_eq!(texts(&later), [("0:58".to_owned(), false)]);
        assert!(later.bars.iter().all(|bar| close(bar.colour, ORANGE)));
        assert!(close(later.label.unwrap().colour, ORANGE));
    }

    #[test]
    fn the_time_left_is_shown_in_minutes_and_seconds_rounded_up() {
        let now = Instant::now();

        assert_eq!(time_left(now + Duration::from_secs(60), now), "1:00");
        assert_eq!(time_left(now + ms(59_200), now), "1:00");
        assert_eq!(time_left(now + Duration::from_secs(59), now), "0:59");
        assert_eq!(time_left(now, now + ms(10)), "0:00");
    }

    #[test]
    fn the_colour_sweeps_from_the_middle_bars_outward() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(1000, OverlayEvent::LimitNear { seconds: 60 });

        let bars = watched.look(1200).bars;

        let orange_share = |colour: Rgb| (WHITE.blue - colour.blue) / (WHITE.blue - ORANGE.blue);
        let middle = orange_share(bars[BARS / 2].colour);
        let edge = orange_share(bars[0].colour);
        assert!(middle > edge, "{middle} {edge}");
        assert!(close(watched.look(1700).bars[0].colour, ORANGE));
    }

    #[test]
    fn at_the_limit_a_solid_red_line_replaces_the_wave_and_the_label_says_so_with_the_hint() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        for step in 1..=30 {
            watched.at(step * 33, OverlayEvent::Level { dbfs: -10.0 });
        }
        watched.at(1000, OverlayEvent::AtLimit);

        let halfway = watched.look(1400);
        let look = (1400..=2000)
            .step_by(16)
            .map(|frame| watched.look(frame))
            .last()
            .unwrap();

        assert!((halfway.bars[BARS - 1].height - LOWEST_BAR).abs() < 1e-9);
        assert!((halfway.bars[0].height - TALLEST_BAR).abs() < 1e-9);
        assert!(
            look.bars
                .iter()
                .all(|bar| (bar.height - LOWEST_BAR).abs() < 1e-9)
        );
        assert!(look.bars.iter().all(|bar| close(bar.colour, RED)));
        assert!(look.bars.iter().all(|bar| (bar.joined - 1.0).abs() < 1e-9));
        assert_eq!(
            texts(&look),
            [
                ("Limit reached ".to_owned(), false),
                ("toggle to insert, cancel to discard".to_owned(), true)
            ]
        );
    }

    #[test]
    fn the_line_closes_from_the_middle_outward() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(1000, OverlayEvent::AtLimit);

        let bars = watched.look(1200).bars;

        let middle = bars[BARS / 2].joined;
        let edge = bars[0].joined;
        assert!(middle > edge && middle < 1.0, "{middle} {edge}");
        assert!((watched.look(1700).bars[0].joined - 1.0).abs() < 1e-9);
    }

    #[test]
    fn the_line_opens_into_bars_again_when_the_final_text_follows() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(10, OverlayEvent::AtLimit);
        watched.at(1000, OverlayEvent::Transcribing);

        let look = watched.look(2000);

        assert!(look.bars.iter().all(|bar| bar.joined == 0.0));
        assert!(look.bars.iter().all(|bar| close(bar.colour, BLUE)));
    }

    #[test]
    fn the_next_dictation_starts_without_the_line() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(10, OverlayEvent::AtLimit);
        watched.at(1000, OverlayEvent::Cancelled);

        watched.at(3000, OverlayEvent::Recording);
        let look = watched.look(3000);

        assert!(look.bars.iter().all(|bar| bar.joined == 0.0));
        assert!(look.bars.iter().all(|bar| close(bar.colour, WHITE)));
    }

    #[test]
    fn a_level_after_the_limit_moves_no_bar() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(10, OverlayEvent::AtLimit);
        watched.at(2000, OverlayEvent::Level { dbfs: -10.0 });

        let look = watched.look(2500);

        assert!(
            look.bars
                .iter()
                .all(|bar| (bar.height - LOWEST_BAR).abs() < 1e-9)
        );
    }

    #[test]
    fn while_the_final_text_is_on_the_way_blue_bars_swell_from_the_middle() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(1000, OverlayEvent::Transcribing);

        let early = watched.look(1300);
        let settled = watched.look(2900);

        let middle = early.bars[BARS / 2].height;
        let edge = early.bars[0].height;
        assert!(middle > edge + 10.0, "{middle} {edge}");
        assert!(early.bars.iter().all(|bar| bar.height <= TALLEST_BAR));
        assert!(settled.bars[BARS / 2].height < middle);
        assert!(settled.bars.iter().all(|bar| close(bar.colour, BLUE)));
        assert_eq!(texts(&settled), [("Final text follows".to_owned(), false)]);
    }

    #[test]
    fn the_pulse_comes_again_every_two_seconds() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Transcribing);

        let first = watched.look(300).bars[BARS / 2].height;
        let second = watched.look(2300).bars[BARS / 2].height;

        assert!((first - second).abs() < 0.5, "{first} {second}");
    }

    #[test]
    fn one_text_fades_out_before_the_next_fades_in() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::AtLimit);
        watched.at(1000, OverlayEvent::Transcribing);

        let fading = watched.look(1100);
        let swapped = watched.look(1200);
        let shown = watched.look(1600);

        assert_eq!(texts(&fading)[0].0, "Limit reached ");
        assert!(fading.label.unwrap().opacity < 1.0);
        assert_eq!(texts(&swapped), [("Final text follows".to_owned(), false)]);
        assert!(swapped.label.unwrap().opacity < 1.0);
        assert!((shown.label.unwrap().opacity - 1.0).abs() < 1e-9);
    }

    #[test]
    fn the_width_eases_to_the_text_with_a_slight_overshoot() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(1000, OverlayEvent::Transcribing);
        let text_width = 7.0 * 18.0;
        let wanted = 16.0 + 94.0 + 12.0 + text_width + 18.0;

        let widest = (1000..1400)
            .map(|milliseconds| watched.look(milliseconds).width)
            .fold(0.0, f64::max);
        let settled = watched.look(2000);

        assert!(
            widest > wanted && widest < wanted + 0.1 * text_width,
            "{widest} {wanted}"
        );
        assert!((settled.width - wanted).abs() < 1e-9, "{}", settled.width);
        assert!((settled.label.unwrap().visible - text_width).abs() < 1e-9);
    }

    #[test]
    fn an_ending_event_sinks_the_overlay_out_until_it_is_gone() {
        for end in [
            OverlayEvent::Done,
            OverlayEvent::Cancelled,
            OverlayEvent::Failed,
        ] {
            let mut watched = Watched::new();
            watched.at(0, OverlayEvent::Recording);
            watched.at(1000, end);

            let sinking = watched.look(1150);

            assert!(!watched.scene.shown());
            assert!(sinking.opacity > 0.0 && sinking.opacity < 1.0);
            assert!(!watched.gone(1150));
            assert!(watched.gone(1400));
            assert_eq!(watched.look(1400).opacity, 0.0);
        }
    }

    #[test]
    fn the_next_dictation_starts_from_a_flat_white_wave() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(10, OverlayEvent::Level { dbfs: -10.0 });
        watched.at(20, OverlayEvent::Transcribing);
        watched.at(1000, OverlayEvent::Done);

        watched.at(3000, OverlayEvent::Recording);
        let look = watched.look(3000);

        assert!(
            look.bars
                .iter()
                .all(|bar| (bar.height - LOWEST_BAR).abs() < 1e-9)
        );
        assert!(look.bars.iter().all(|bar| close(bar.colour, WHITE)));
        assert_eq!(look.label, None);
    }

    #[test]
    fn a_still_overlay_waits_for_the_next_event() {
        let mut watched = Watched::new();
        assert_eq!(watched.next_change(0), None);
        watched.at(0, OverlayEvent::Recording);
        assert_eq!(watched.next_change(100), Some(100));
        assert_eq!(watched.next_change(1000), None);

        watched.at(1000, OverlayEvent::Level { dbfs: -10.0 });

        assert_eq!(watched.next_change(1050), Some(1050));
        assert_eq!(watched.next_change(1500), None);
    }

    #[test]
    fn at_the_limit_the_overlay_stands_still_once_the_line_is_solid() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(10, OverlayEvent::Level { dbfs: -10.0 });
        watched.at(1000, OverlayEvent::AtLimit);

        assert_eq!(watched.next_change(1100), Some(1100));
        for frame in (1100..3000).step_by(16) {
            watched.look(frame);
        }
        assert_eq!(watched.next_change(3000), None);
    }

    #[test]
    fn an_overlay_that_waits_for_the_next_event_looks_the_same_until_it_comes() {
        let mut watched = Watched::new();
        let mut events = [
            (0, OverlayEvent::Recording),
            (10, OverlayEvent::Level { dbfs: -10.0 }),
            (1000, OverlayEvent::AtLimit),
            (4000, OverlayEvent::Transcribing),
            (6000, OverlayEvent::Done),
        ]
        .into_iter()
        .peekable();
        let mut still_look = None;
        let mut still_frames = 0;

        for frame in (0..9000).step_by(16) {
            while let Some((at, event)) = events.next_if(|(at, _)| *at <= frame) {
                watched.at(at, event);
                still_look = None;
            }
            let look = watched.look(frame);
            if let Some(still) = still_look.take() {
                assert_eq!(look, still, "{frame}");
            }
            let now = watched.start + ms(frame);
            if !watched.scene.gone(now) && watched.scene.next_change(now).is_none() {
                still_frames += 1;
                still_look = Some(look);
            }
        }

        assert!(still_frames > 50, "{still_frames}");
    }

    #[test]
    fn the_pulse_moves_until_the_overlay_has_sunk_out() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Transcribing);
        assert_eq!(watched.next_change(5000), Some(5000));

        watched.at(5000, OverlayEvent::Done);

        assert_eq!(watched.next_change(5100), Some(5100));
        assert_eq!(watched.next_change(6000), None);
    }

    #[test]
    fn a_still_countdown_changes_at_the_next_second() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(1000, OverlayEvent::LimitNear { seconds: 60 });

        assert_eq!(watched.next_change(2500), Some(3000));
        assert_eq!(watched.next_change(3000), Some(4000));
    }

    #[test]
    fn a_recording_stays_a_pill_until_the_first_live_words_arrive() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(500, live("", ""));

        let pill = watched.look(1000);
        watched.at(1000, live("", "Hallo"));
        let card = watched.look(2000);

        assert_eq!(pill.live, None);
        assert!(near(pill.height, 44.0), "{}", pill.height);
        assert!(near(card.height, 44.0 + 12.0 + 23.2), "{}", card.height);
        assert_eq!(lines(&card), ["Hallo"]);
        assert!(near(card.live.unwrap().opacity, 1.0));
    }

    #[test]
    fn agreed_words_are_white_and_the_newest_ones_not_yet_agreed_grey() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(500, live("Bitte schau", "dir das an"));

        let look = watched.look(1000);

        assert_eq!(
            look.live.unwrap().lines,
            [vec![
                Span {
                    text: "Bitte schau ".to_owned(),
                    hint: false,
                },
                Span {
                    text: "dir das an".to_owned(),
                    hint: true,
                },
            ]]
        );
    }

    #[test]
    fn the_card_shows_the_newest_three_lines_with_the_newest_at_the_bottom() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(500, live(&words(0, 80), ""));

        let look = watched.look(1500);

        assert_eq!(lines(&look), [words(34, 51), words(51, 68), words(68, 80)]);
        assert!(
            near(look.height, 44.0 + 12.0 + 3.0 * 23.2),
            "{}",
            look.height
        );
    }

    #[test]
    fn the_card_grows_with_its_text_to_at_most_720_pixels() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        let pill = watched.look(500).width;

        watched.at(500, live("", "kurz"));
        let short = watched.look(1000);
        watched.at(1000, live("", &"x".repeat(30)));
        let wider = watched.look(1500);
        watched.at(1500, live("", &"x".repeat(100)));
        let widest = watched.look(2000);

        assert!(near(short.width, pill), "{} {pill}", short.width);
        assert!(near(wider.width, 300.0 + 2.0 * 18.0), "{}", wider.width);
        assert!(near(widest.width, CARD_WIDTH), "{}", widest.width);
        assert!(near(widest.row, pill), "{} {pill}", widest.row);
    }

    #[test]
    fn earlier_lines_keep_their_words_when_the_front_of_the_agreed_text_is_cut() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(500, live(&words(0, 40), ""));

        watched.at(1000, live(&words(5, 45), ""));

        assert_eq!(
            lines(&watched.look(1500)),
            [words(0, 17), words(17, 34), words(34, 45)]
        );
    }

    #[test]
    fn the_live_text_stays_until_the_dictation_ends_and_the_next_one_starts_without_it() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        watched.at(500, live("Hallo", "Welt"));
        watched.at(1000, OverlayEvent::LimitNear { seconds: 60 });
        watched.at(1500, OverlayEvent::AtLimit);
        watched.at(2000, OverlayEvent::Transcribing);

        let transcribing = watched.look(2500);
        watched.at(2500, OverlayEvent::Done);
        watched.at(2600, OverlayEvent::Recording);
        let next = watched.look(3600);

        assert_eq!(lines(&transcribing), ["Hallo Welt"]);
        assert_eq!(next.live, None);
        assert!(near(next.height, 44.0), "{}", next.height);
    }

    #[test]
    fn a_card_that_grows_moves_until_it_settles() {
        let mut watched = Watched::new();
        watched.at(0, OverlayEvent::Recording);
        assert_eq!(watched.next_change(1000), None);

        watched.at(1000, live("", "Hallo"));

        assert_eq!(watched.next_change(1100), Some(1100));
        assert_eq!(watched.next_change(1500), None);
    }
}
