use std::ops::Range;

use super::motion::Blend;
use super::scene::{
    BAR_PITCH, BAR_WIDTH, CARD_PADDING, CARD_RADIUS, CARD_TOP, GAP, HEIGHT, HINT, LINE_HEIGHT,
    LOWEST_BAR, LabelLook, LiveLook, Look, PADDING, Rgb, WAVE_WIDTH, WHITE,
};
use super::{count, whole};

/// How far the pill's bottom edge stands above the surface's, the panel's top edge.
pub(super) const ABOVE_PANEL: f64 = 24.0;
/// The room above the pill for its shadow and the overshoot as it rises.
pub(super) const ROOM_ABOVE: f64 = 16.0;
pub(super) const SURFACE_HEIGHT: f64 = ABOVE_PANEL + HEIGHT + ROOM_ABOVE;
/// The room beside the pill for its shadow.
pub(super) const ROOM_BESIDE: f64 = 20.0;
const SINK: f64 = 14.0;
const SUNK_SCALE: f64 = 0.9;
const RADIUS: f64 = HEIGHT / 2.0;
const FILL: Rgb = Rgb::new(32.0, 35.0, 38.0);
const SHADOW_COLOUR: Rgb = Rgb::new(0.0, 0.0, 0.0);
const RING_COLOUR: Rgb = Rgb::new(255.0, 255.0, 255.0);
const FILL_ALPHA: f64 = 0.86;
const RING_ALPHA: f64 = 0.08;
const SHADOW_ALPHA: f64 = 0.35;
const SHADOW_DROP: f64 = 6.0;
/// The standard deviation of the shadow's blur, half its blur radius.
const SHADOW_SIGMA: f64 = 9.0;
const LABEL_LEFT: f64 = PADDING + WAVE_WIDTH + GAP;
/// How far beyond the pill or card its shadow reaches.
const SHADOW_ROOM: f64 = 40.0;

/// A buffer of premultiplied ARGB pixels, little-endian, `scale` device pixels to a logical one.
pub(super) struct Canvas<'a> {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) scale: u32,
    pub(super) pixels: &'a mut [u8],
}

/// Text as coverage, one byte a device pixel for the text and one for the hint, its top edge
/// `top` logical pixels below the top of what it is placed in.
pub(super) struct Mask {
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) top: f64,
    pub(super) text: Vec<u8>,
    pub(super) hint: Vec<u8>,
}

impl Mask {
    pub(super) fn new(width: usize, height: usize, top: f64) -> Self {
        Self {
            width,
            height,
            top,
            text: vec![0; width * height],
            hint: vec![0; width * height],
        }
    }

    fn sample(&self, x: f64, y: f64) -> (f64, f64) {
        let (x, y) = (x - 0.5, y - 0.5);
        let (left, top) = (x.floor(), y.floor());
        let (right_share, bottom_share) = (x - left, y - top);
        let mut text = 0.0;
        let mut hint = 0.0;
        for (dx, dy, share) in [
            (0.0, 0.0, (1.0 - right_share) * (1.0 - bottom_share)),
            (1.0, 0.0, right_share * (1.0 - bottom_share)),
            (0.0, 1.0, (1.0 - right_share) * bottom_share),
            (1.0, 1.0, right_share * bottom_share),
        ] {
            if let Some(at) = self.index(left + dx, top + dy) {
                text += share * f64::from(self.text[at]) / 255.0;
                hint += share * f64::from(self.hint[at]) / 255.0;
            }
        }
        (text, hint)
    }

    pub(super) fn index(&self, x: f64, y: f64) -> Option<usize> {
        let inside = x >= 0.0 && y >= 0.0 && x < count(self.width) && y < count(self.height);
        inside.then(|| whole(y) * self.width + whole(x))
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Premultiplied {
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
}

impl Premultiplied {
    const CLEAR: Self = Self {
        red: 0.0,
        green: 0.0,
        blue: 0.0,
        alpha: 0.0,
    };

    fn of(colour: Rgb, alpha: f64) -> Self {
        Self {
            red: colour.red * alpha,
            green: colour.green * alpha,
            blue: colour.blue * alpha,
            alpha,
        }
    }

    fn under(self, top: Self) -> Self {
        let rest = 1.0 - top.alpha;
        Self {
            red: top.red + self.red * rest,
            green: top.green + self.green * rest,
            blue: top.blue + self.blue * rest,
            alpha: top.alpha + self.alpha * rest,
        }
    }

    /// This over a background already painted at `opacity`, as if both were painted whole first
    /// and faded together.
    fn faded_over(self, background: Self, opacity: f64) -> Self {
        let rest = 1.0 - self.alpha;
        Self {
            red: self.red * opacity + background.red * rest,
            green: self.green * opacity + background.green * rest,
            blue: self.blue * opacity + background.blue * rest,
            alpha: self.alpha * opacity + background.alpha * rest,
        }
    }

    fn times(self, share: f64) -> Self {
        Self {
            red: self.red * share,
            green: self.green * share,
            blue: self.blue * share,
            alpha: self.alpha * share,
        }
    }

    fn read(bytes: [u8; 4]) -> Self {
        let [blue, green, red, alpha] = bytes.map(|channel| f64::from(channel) / 255.0);
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }

    fn write(self, bytes: &mut [u8; 4]) {
        *bytes = [
            byte(self.blue),
            byte(self.green),
            byte(self.red),
            byte(self.alpha),
        ];
    }
}

/// Where the pill or card stands on the canvas, and how a device pixel maps into it.
struct Placement {
    scale: f64,
    /// The centre on the surface, in logical pixels, before the sink moves it.
    centre: (f64, f64),
    width: f64,
    height: f64,
    sink: f64,
    size: f64,
}

impl Placement {
    fn new(look: &Look, canvas: &Canvas<'_>) -> Self {
        let scale = f64::from(canvas.scale);
        let surface_width = f64::from(canvas.width) / scale;
        let surface_height = f64::from(canvas.height) / scale;
        Self {
            scale,
            centre: (
                surface_width / 2.0,
                surface_height - ABOVE_PANEL - look.height / 2.0,
            ),
            width: look.width,
            height: look.height,
            sink: SINK * (1.0 - look.lift),
            size: SUNK_SCALE + (1.0 - SUNK_SCALE) * look.lift,
        }
    }

    /// The point in the pill, from its top left corner, that the device pixel shows.
    fn in_pill(&self, x: u32, y: u32) -> (f64, f64) {
        let surface_x = (f64::from(x) + 0.5) / self.scale;
        let surface_y = (f64::from(y) + 0.5) / self.scale;
        let unscaled_x = self.centre.0 + (surface_x - self.centre.0) / self.size;
        let unscaled_y = self.centre.1 + (surface_y - self.centre.1 - self.sink) / self.size;
        (
            unscaled_x - (self.centre.0 - self.width / 2.0),
            unscaled_y - (self.centre.1 - self.height / 2.0),
        )
    }

    /// The device pixels the pill or card and its shadow can reach, as columns and rows.
    fn reach(&self, canvas_width: u32, canvas_height: u32) -> (Range<u32>, Range<u32>) {
        let half_width = (self.width / 2.0 * self.size + SHADOW_ROOM) * self.scale;
        let half_height = (self.height / 2.0 * self.size + SHADOW_ROOM) * self.scale;
        let centre_x = self.centre.0 * self.scale;
        let centre_y = (self.centre.1 + self.sink) * self.scale;
        let span = |from: f64, to: f64, limit: u32| {
            device(from.floor()).min(limit)..device(to.ceil()).min(limit)
        };
        (
            span(centre_x - half_width, centre_x + half_width, canvas_width),
            span(
                centre_y - half_height,
                centre_y + half_height,
                canvas_height,
            ),
        )
    }

    /// One device pixel's width in the pill's logical pixels.
    fn pixel(&self) -> f64 {
        1.0 / (self.scale * self.size)
    }
}

/// Paints looks, keeping the pill and its shadow while they do not change.
#[derive(Default)]
pub(super) struct Painter {
    background: Option<([u64; 7], Vec<u8>)>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Masks<'a> {
    pub(super) label: Option<&'a Mask>,
    pub(super) live: Option<&'a Mask>,
}

impl Painter {
    pub(super) fn paint(&mut self, look: &Look, masks: Masks<'_>, canvas: &mut Canvas<'_>) {
        let placement = Placement::new(look, canvas);
        let key = [
            look.width.to_bits(),
            look.height.to_bits(),
            look.lift.to_bits(),
            look.opacity.to_bits(),
            u64::from(canvas.width),
            u64::from(canvas.height),
            u64::from(canvas.scale),
        ];
        if self
            .background
            .as_ref()
            .is_none_or(|(cached, _)| *cached != key)
        {
            let mut pixels = vec![0; canvas.pixels.len()];
            paint_background(look, &placement, (canvas.width, canvas.height), &mut pixels);
            self.background = Some((key, pixels));
        }
        if let Some((_, background)) = &self.background {
            canvas.pixels.copy_from_slice(background);
        }
        if look.opacity <= 0.0 {
            return;
        }
        let pixels = canvas.pixels.as_chunks_mut::<4>().0;
        for (x, y) in reached(&placement, canvas.width, canvas.height) {
            let (pill_x, pill_y) = placement.in_pill(x, y);
            if !(-1.0..=look.width + 1.0).contains(&pill_x)
                || !(-1.0..=look.height + 1.0).contains(&pill_y)
            {
                continue;
            }
            let content = content_at(look, masks, &placement, pill_x, pill_y);
            if content.alpha > 0.0 {
                let pixel = &mut pixels[index(x, y, canvas.width)];
                content
                    .faded_over(Premultiplied::read(*pixel), look.opacity)
                    .write(pixel);
            }
        }
    }
}

fn reached(placement: &Placement, width: u32, height: u32) -> impl Iterator<Item = (u32, u32)> {
    let (columns, rows) = placement.reach(width, height);
    rows.flat_map(move |y| columns.clone().map(move |x| (x, y)))
}

fn index(x: u32, y: u32, width: u32) -> usize {
    usize::try_from(u64::from(y) * u64::from(width) + u64::from(x)).unwrap_or(usize::MAX)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to 0 and a whole number of device pixels on a canvas"
)]
fn device(value: f64) -> u32 {
    value.clamp(0.0, f64::from(u32::MAX)) as u32
}

/// The corner radius: the pill's, turning into the card's as the live text makes it taller.
fn radius(height: f64) -> f64 {
    let grown = ((height - HEIGHT) / (CARD_TOP + LINE_HEIGHT)).clamp(0.0, 1.0);
    RADIUS.blend(CARD_RADIUS, grown)
}

fn paint_background(
    look: &Look,
    placement: &Placement,
    (width, height): (u32, u32),
    pixels: &mut [u8],
) {
    if look.opacity <= 0.0 {
        return;
    }
    let pixel = placement.pixel();
    let half = (look.width / 2.0, look.height / 2.0);
    let radius = radius(look.height);
    let pixels = pixels.as_chunks_mut::<4>().0;
    for (x, y) in reached(placement, width, height) {
        let bytes = &mut pixels[index(x, y, width)];
        let (pill_x, pill_y) = placement.in_pill(x, y);
        let edge = rounded_box((pill_x - half.0, pill_y - half.1), half, radius);
        let inside = coverage(edge, pixel);
        let outside = 1.0 - inside;
        let shadow_edge = rounded_box(
            (pill_x - half.0, pill_y - half.1 - SHADOW_DROP),
            half,
            radius,
        );
        let shadow =
            SHADOW_ALPHA * 0.5 * erfc(shadow_edge / (SHADOW_SIGMA * std::f64::consts::SQRT_2));
        let ring = RING_ALPHA * coverage(edge - 1.0, pixel) * outside;
        Premultiplied::CLEAR
            .under(Premultiplied::of(SHADOW_COLOUR, shadow * outside))
            .under(Premultiplied::of(RING_COLOUR, ring))
            .under(Premultiplied::of(FILL, FILL_ALPHA * inside))
            .times(look.opacity)
            .write(bytes);
    }
}

/// What the pill or card shows at a point from its top left corner: the row of the wave and
/// the label at the bottom, centred, and the live text above it.
fn content_at(
    look: &Look,
    masks: Masks<'_>,
    placement: &Placement,
    x: f64,
    y: f64,
) -> Premultiplied {
    let row_left = ((look.width - look.row) / 2.0).round();
    let mut painted = row_at(
        look,
        masks.label,
        placement,
        x - row_left,
        y - (look.height - HEIGHT),
    );
    if let (Some(live), Some(mask)) = (&look.live, masks.live) {
        painted = painted.under(live_at(live, mask, look, placement, x, y));
    }
    painted
}

fn live_at(
    live: &LiveLook,
    mask: &Mask,
    look: &Look,
    placement: &Placement,
    x: f64,
    y: f64,
) -> Premultiplied {
    if x < CARD_PADDING || x > look.width - CARD_PADDING || y < CARD_TOP / 2.0 {
        return Premultiplied::CLEAR;
    }
    let scale = placement.scale;
    let left = look.width / 2.0 - (count(mask.width) / 2.0).round() / scale;
    let above_bottom = HEIGHT + LINE_HEIGHT * count(live.lines.len()) - mask.top;
    let top = look.height - (above_bottom * scale).round() / scale;
    let (text, hint) = mask.sample((x - left) * scale, (y - top) * scale);
    Premultiplied::of(HINT, hint)
        .under(Premultiplied::of(WHITE, text))
        .times(live.opacity)
}

/// The wave and the label at a point from the row's top left corner.
fn row_at(
    look: &Look,
    mask: Option<&Mask>,
    placement: &Placement,
    x: f64,
    y: f64,
) -> Premultiplied {
    if x < PADDING - 1.0 || !(-1.0..=HEIGHT + 1.0).contains(&y) {
        return Premultiplied::CLEAR;
    }
    let pixel = placement.pixel();
    let mut painted = Premultiplied::CLEAR;
    let nearest = ((x - PADDING) / BAR_PITCH).floor();
    for bar in [nearest - 1.0, nearest, nearest + 1.0] {
        let Some(at) = (0.0..count(look.bars.len()))
            .contains(&bar)
            .then(|| whole(bar))
        else {
            continue;
        };
        let height = look.bars[at].height;
        let centre = (PADDING + bar * BAR_PITCH + BAR_WIDTH / 2.0, RADIUS);
        let half = (BAR_WIDTH / 2.0, height / 2.0);
        let edge = rounded_box((x - centre.0, y - centre.1), half, half.0.min(half.1));
        let covered = coverage(edge, pixel);
        if covered > 0.0 {
            painted = painted.under(Premultiplied::of(look.bars[at].colour, covered));
        }
        if let Some(next) = look.bars.get(at + 1) {
            let joined = covered_join(look.bars[at].joined, x - centre.0, y, pixel);
            if joined > 0.0 {
                let colour = look.bars[at].colour.blend(next.colour, 0.5);
                painted = painted.under(Premultiplied::of(colour, joined));
            }
        }
    }
    if let (Some(label), Some(mask)) = (&look.label, mask) {
        painted = painted.under(label_at(label, mask, placement, x, y));
    }
    painted
}

/// How much of a pixel the line between a bar and the next covers, from the bar's centre on.
fn covered_join(joined: f64, x: f64, y: f64, pixel: f64) -> f64 {
    if joined <= 0.0 {
        return 0.0;
    }
    let half = (BAR_PITCH / 2.0, LOWEST_BAR / 2.0);
    joined * coverage(rounded_box((x - half.0, y - RADIUS), half, 0.0), pixel)
}

fn label_at(
    label: &LabelLook,
    mask: &Mask,
    placement: &Placement,
    x: f64,
    y: f64,
) -> Premultiplied {
    let clip = coverage(x - (LABEL_LEFT + label.visible), placement.pixel());
    if clip <= 0.0 || x < LABEL_LEFT - 1.0 {
        return Premultiplied::CLEAR;
    }
    let (text, hint) = mask.sample(
        (x - LABEL_LEFT) * placement.scale,
        (y - mask.top) * placement.scale,
    );
    Premultiplied::of(HINT, hint)
        .under(Premultiplied::of(label.colour, text))
        .times(label.opacity * clip)
}

/// The signed distance from a point, relative to the box's centre, to the edge of a box with
/// rounded corners: negative inside.
fn rounded_box(point: (f64, f64), half: (f64, f64), radius: f64) -> f64 {
    let x = point.0.abs() - half.0 + radius;
    let y = point.1.abs() - half.1 + radius;
    x.max(0.0).hypot(y.max(0.0)) + x.max(y).min(0.0) - radius
}

/// How much of a pixel the shape covers, from the signed distance to its edge.
fn coverage(distance: f64, pixel: f64) -> f64 {
    (0.5 - distance / pixel).clamp(0.0, 1.0)
}

/// The complementary error function, to within 1.5e-7 (Abramowitz and Stegun, 7.1.26).
fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * z);
    let polynomial = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    let erfc = polynomial * (-z * z).exp();
    if x >= 0.0 { erfc } else { 2.0 - erfc }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to 0..=255 and rounded first"
)]
fn byte(share: f64) -> u8 {
    (share.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::{
        ABOVE_PANEL, Canvas, FILL, FILL_ALPHA, LABEL_LEFT, Mask, Masks, Painter, byte, erfc, whole,
    };
    use crate::platform::kde_overlay::scene::{
        BARS, BLUE, Bar, HINT, LOWEST_BAR, LabelLook, LiveLook, Look, ORANGE, RED, Rgb, Span,
        TALLEST_BAR, WHITE,
    };

    const WIDTH: u32 = 400;
    /// Room for the card with three lines of live text.
    const HEIGHT: u32 = 166;

    fn look(heights: [f64; BARS]) -> Look {
        Look {
            opacity: 1.0,
            lift: 1.0,
            width: 126.0,
            height: 44.0,
            row: 126.0,
            bars: heights.map(|height| Bar {
                height,
                colour: WHITE,
                joined: 0.0,
            }),
            label: None,
            live: None,
        }
    }

    fn paint(look: &Look, mask: Option<&Mask>, scale: u32) -> Vec<u8> {
        paint_with(
            look,
            Masks {
                label: mask,
                live: None,
            },
            scale,
        )
    }

    fn paint_with(look: &Look, masks: Masks<'_>, scale: u32) -> Vec<u8> {
        let height = HEIGHT * scale;
        let mut pixels = vec![0; usize::try_from(WIDTH * scale * height * 4).unwrap()];
        Painter::default().paint(
            look,
            masks,
            &mut Canvas {
                width: WIDTH * scale,
                height,
                scale,
                pixels: &mut pixels,
            },
        );
        pixels
    }

    /// The pixel at a point of the pill or card, from its top left corner, in logical pixels.
    fn pixel(pixels: &[u8], look: &Look, scale: u32, x: f64, y: f64) -> [u8; 4] {
        let left = (f64::from(WIDTH) - look.width) / 2.0;
        let top = f64::from(HEIGHT) - ABOVE_PANEL - look.height;
        let to_device = |value: f64| whole((value * f64::from(scale)).floor());
        let at = (to_device(top + y) * usize::try_from(WIDTH * scale).unwrap()
            + to_device(left + x))
            * 4;
        pixels[at..at + 4].try_into().unwrap()
    }

    fn bgra(colour: Rgb, alpha: f64) -> [u8; 4] {
        [
            byte(colour.blue * alpha),
            byte(colour.green * alpha),
            byte(colour.red * alpha),
            byte(alpha),
        ]
    }

    #[test]
    fn a_hidden_overlay_paints_nothing() {
        let mut hidden = look([LOWEST_BAR; BARS]);
        hidden.opacity = 0.0;

        assert!(paint(&hidden, None, 1).iter().all(|byte| *byte == 0));
    }

    #[test]
    fn the_pill_is_breeze_dark_at_86_percent() {
        let look = look([LOWEST_BAR; BARS]);
        let pixels = paint(&look, None, 1);
        let breeze_dark_at_86_percent = [
            byte(f64::from(0x26) / 255.0 * 0.86),
            byte(f64::from(0x23) / 255.0 * 0.86),
            byte(f64::from(0x20) / 255.0 * 0.86),
            byte(0.86),
        ];

        assert_eq!(
            pixel(&pixels, &look, 1, 8.5, 22.5),
            breeze_dark_at_86_percent
        );
        assert_eq!(
            pixel(&pixels, &look, 1, 63.5, 5.5),
            breeze_dark_at_86_percent
        );
    }

    #[test]
    fn the_colours_are_the_mockups() {
        assert_eq!(bgra(WHITE, 1.0), [0xfc, 0xfc, 0xfc, 0xff]);
        assert_eq!(bgra(ORANGE, 1.0), [0x00, 0x74, 0xf6, 0xff]);
        assert_eq!(bgra(BLUE, 1.0), [0xe9, 0xae, 0x3d, 0xff]);
        assert_eq!(bgra(RED, 1.0), [0x53, 0x44, 0xda, 0xff]);
        assert_eq!(bgra(HINT, 1.0), [0xa8, 0xa4, 0xa0, 0xff]);
    }

    #[test]
    fn a_fading_overlay_paints_everything_at_its_opacity() {
        let mut heights = [LOWEST_BAR; BARS];
        heights[0] = TALLEST_BAR;
        let mut look = look(heights);
        look.opacity = 0.5;

        let pixels = paint(&look, None, 1);

        assert_eq!(
            pixel(&pixels, &look, 1, 8.5, 22.5),
            bgra(FILL, FILL_ALPHA * 0.5)
        );
        assert_eq!(pixel(&pixels, &look, 1, 16.5, 22.5), bgra(WHITE, 0.5));
    }

    #[test]
    fn far_from_the_pill_the_surface_stays_clear() {
        let look = look([LOWEST_BAR; BARS]);

        let pixels = paint(&look, None, 1);

        assert_eq!(pixels[..4], [0, 0, 0, 0]);
    }

    #[test]
    fn the_shadow_falls_below_the_pill() {
        let look = look([LOWEST_BAR; BARS]);
        let pixels = paint(&look, None, 1);

        let below = pixel(&pixels, &look, 1, 63.5, 44.0 + 6.5)[3];
        let above = pixel(&pixels, &look, 1, 63.5, -6.5)[3];

        assert!(below > 0 && below < 128, "{below}");
        assert!(above < below, "{above} {below}");
    }

    #[test]
    fn a_bar_stands_in_the_middle_of_the_pill_as_tall_as_its_height() {
        let mut heights = [LOWEST_BAR; BARS];
        heights[3] = TALLEST_BAR;
        let look = look(heights);
        let pixels = paint(&look, None, 1);
        let bar_x = 16.0 + 3.0 * 4.0 + 0.5;

        assert_eq!(pixel(&pixels, &look, 1, bar_x, 22.5), bgra(WHITE, 1.0));
        assert_eq!(pixel(&pixels, &look, 1, bar_x, 11.5), bgra(WHITE, 1.0));
        assert_eq!(pixel(&pixels, &look, 1, bar_x, 9.5), bgra(FILL, FILL_ALPHA));
        assert_eq!(
            pixel(&pixels, &look, 1, bar_x + 4.0, 19.5),
            bgra(FILL, FILL_ALPHA)
        );
        assert_eq!(
            pixel(&pixels, &look, 1, bar_x + 2.0, 22.5),
            bgra(FILL, FILL_ALPHA)
        );
    }

    #[test]
    fn a_bar_takes_its_colour() {
        let mut look = look([TALLEST_BAR; BARS]);
        look.bars[0].colour = ORANGE;

        let pixels = paint(&look, None, 1);

        assert_eq!(pixel(&pixels, &look, 1, 16.5, 22.5), bgra(ORANGE, 1.0));
    }

    #[test]
    fn joined_bars_paint_one_solid_line_as_wide_as_the_wave() {
        let mut look = look([LOWEST_BAR; BARS]);
        for bar in &mut look.bars {
            bar.colour = RED;
            bar.joined = 1.0;
        }

        let pixels = paint(&look, None, 1);

        for x in (17..109).map(|x| f64::from(x) + 0.5) {
            assert_eq!(pixel(&pixels, &look, 1, x, 21.5), bgra(RED, 1.0), "{x}");
            assert_eq!(pixel(&pixels, &look, 1, x, 22.5), bgra(RED, 1.0), "{x}");
            assert_eq!(pixel(&pixels, &look, 1, x, 20.5), bgra(FILL, FILL_ALPHA));
            assert_eq!(pixel(&pixels, &look, 1, x, 23.5), bgra(FILL, FILL_ALPHA));
        }
        assert_eq!(pixel(&pixels, &look, 1, 15.5, 22.5), bgra(FILL, FILL_ALPHA));
        assert_eq!(
            pixel(&pixels, &look, 1, 110.5, 22.5),
            bgra(FILL, FILL_ALPHA)
        );
    }

    #[test]
    fn a_closing_gap_paints_the_blend_of_its_bars_at_how_far_it_has_closed() {
        let mut look = look([LOWEST_BAR; BARS]);
        look.bars[0].colour = RED;
        let gap = |look: &Look| pixel(&paint(look, None, 1), look, 1, 19.5, 22.5);

        look.bars[0].joined = 1.0;
        let closed = gap(&look);
        look.bars[0].joined = 0.5;
        let half_closed = gap(&look);

        assert_eq!(closed, [0xa8, 0xa0, 0xeb, 0xff]);
        assert_eq!(half_closed, [0x64, 0x5f, 0x84, 0xed]);
    }

    #[test]
    fn at_twice_the_scale_the_pill_takes_twice_the_pixels() {
        let mut heights = [LOWEST_BAR; BARS];
        heights[0] = TALLEST_BAR;
        let look = look(heights);
        let pixels = paint(&look, None, 2);

        assert_eq!(pixel(&pixels, &look, 2, 16.25, 22.25), bgra(WHITE, 1.0));
        assert_eq!(pixel(&pixels, &look, 2, 17.75, 22.25), bgra(WHITE, 1.0));
        assert_eq!(
            pixel(&pixels, &look, 2, 18.25, 22.25),
            bgra(FILL, FILL_ALPHA)
        );
    }

    #[test]
    fn the_label_paints_its_text_in_its_colour_and_the_hint_in_grey() {
        let mut look = look([LOWEST_BAR; BARS]);
        look.width = 300.0;
        look.row = 300.0;
        look.label = Some(LabelLook {
            spans: vec![Span {
                text: "x".to_owned(),
                hint: false,
            }],
            colour: ORANGE,
            opacity: 1.0,
            visible: 100.0,
        });
        let mask = Mask {
            width: 4,
            height: 2,
            top: 20.0,
            text: vec![255, 255, 0, 0, 255, 255, 0, 0],
            hint: vec![0, 0, 255, 255, 0, 0, 255, 255],
        };

        let pixels = paint(&look, Some(&mask), 1);

        assert_eq!(
            pixel(&pixels, &look, 1, LABEL_LEFT + 0.5, 20.5),
            bgra(ORANGE, 1.0)
        );
        assert_eq!(
            pixel(&pixels, &look, 1, LABEL_LEFT + 3.5, 21.5),
            bgra(HINT, 1.0)
        );
        assert_eq!(
            pixel(&pixels, &look, 1, LABEL_LEFT + 5.5, 20.5),
            bgra(FILL, FILL_ALPHA)
        );
    }

    #[test]
    fn the_label_shows_only_as_much_as_its_room() {
        let mut look = look([LOWEST_BAR; BARS]);
        look.width = 300.0;
        look.row = 300.0;
        look.label = Some(LabelLook {
            spans: Vec::new(),
            colour: WHITE,
            opacity: 1.0,
            visible: 2.0,
        });
        let mask = Mask {
            width: 4,
            height: 1,
            top: 20.0,
            text: vec![255; 4],
            hint: vec![0; 4],
        };

        let pixels = paint(&look, Some(&mask), 1);

        assert_eq!(
            pixel(&pixels, &look, 1, LABEL_LEFT + 1.5, 20.5),
            bgra(WHITE, 1.0)
        );
        assert_eq!(
            pixel(&pixels, &look, 1, LABEL_LEFT + 3.5, 20.5),
            bgra(FILL, FILL_ALPHA)
        );
    }

    #[test]
    fn a_sunk_overlay_stands_lower_and_smaller() {
        let mut look = look([LOWEST_BAR; BARS]);
        let risen = paint(&look, None, 1);
        look.lift = 0.0;

        let sunk = paint(&look, None, 1);

        assert_eq!(pixel(&risen, &look, 1, 63.5, 1.5), bgra(FILL, FILL_ALPHA));
        assert!(pixel(&sunk, &look, 1, 63.5, 1.5)[3] < 100);
        assert_eq!(pixel(&sunk, &look, 1, 63.5, 30.5), bgra(FILL, FILL_ALPHA));
        assert!(pixel(&risen, &look, 1, 63.5, 46.5)[3] < 100);
        assert_eq!(pixel(&sunk, &look, 1, 63.5, 46.5), bgra(FILL, FILL_ALPHA));
    }

    fn card(lines: usize) -> Look {
        let mut look = look([LOWEST_BAR; BARS]);
        look.width = 300.0;
        look.height = 44.0 + 12.0 + 23.2 * f64::from(u32::try_from(lines).unwrap());
        look.live = Some(LiveLook {
            lines: vec![Vec::new(); lines],
            opacity: 1.0,
        });
        look
    }

    #[test]
    fn a_card_keeps_the_wave_centred_in_its_bottom_row() {
        let mut look = card(1);
        look.bars[0].height = TALLEST_BAR;
        let pixels = paint(&look, None, 1);
        let row_left = (300.0 - 126.0) / 2.0;
        let row_top = 12.0 + 23.2;

        assert_eq!(
            pixel(&pixels, &look, 1, row_left + 16.5, row_top + 22.5),
            bgra(WHITE, 1.0)
        );
        assert_eq!(
            pixel(&pixels, &look, 1, row_left + 16.5, row_top - 2.5),
            bgra(FILL, FILL_ALPHA)
        );
        assert_eq!(pixel(&pixels, &look, 1, 150.5, 5.5), bgra(FILL, FILL_ALPHA));
    }

    #[test]
    fn a_card_has_tighter_corners_than_the_pills_round_ends() {
        let pill = look([LOWEST_BAR; BARS]);
        let card = card(3);

        let pill_corner = pixel(&paint(&pill, None, 1), &pill, 1, 6.5, 6.5);
        let card_corner = pixel(&paint(&card, None, 1), &card, 1, 6.5, 6.5);

        assert!(pill_corner[3] < byte(FILL_ALPHA), "{pill_corner:?}");
        assert_eq!(card_corner, bgra(FILL, FILL_ALPHA));
    }

    #[test]
    fn the_live_text_stands_centred_above_the_row_its_agreed_words_white_the_rest_grey() {
        let look = card(1);
        let mask = Mask {
            width: 4,
            height: 2,
            top: 5.0,
            text: vec![255, 255, 0, 0, 255, 255, 0, 0],
            hint: vec![0, 0, 255, 255, 0, 0, 255, 255],
        };

        let pixels = paint_with(
            &look,
            Masks {
                label: None,
                live: Some(&mask),
            },
            1,
        );

        assert_eq!(pixel(&pixels, &look, 1, 148.5, 17.5), bgra(WHITE, 1.0));
        assert_eq!(pixel(&pixels, &look, 1, 151.5, 18.5), bgra(HINT, 1.0));
        assert_eq!(
            pixel(&pixels, &look, 1, 152.5, 17.5),
            bgra(FILL, FILL_ALPHA)
        );
        assert_eq!(
            pixel(&pixels, &look, 1, 147.5, 17.5),
            bgra(FILL, FILL_ALPHA)
        );
    }

    #[test]
    fn erfc_matches_known_values() {
        assert!((erfc(0.0) - 1.0).abs() < 1e-6);
        assert!((erfc(1.0) - 0.157_299_2).abs() < 1e-6);
        assert!((erfc(-1.0) - 1.842_700_8).abs() < 1e-6);
    }
}
