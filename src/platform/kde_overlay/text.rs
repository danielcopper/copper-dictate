use std::fs;
use std::path::PathBuf;

use swash::scale::{Render, ScaleContext, Source};
use swash::shape::ShapeContext;
use swash::zeno::{Format, Vector};
use swash::{FontRef, GlyphId};

use super::paint::Mask;
use super::scene::{HEIGHT, LINE_HEIGHT, Span, Typeface};
use super::{count, whole};
use crate::platform;
use crate::xdg::{self, Env};

/// Plasma's UI font when kdeglobals names none.
const DEFAULT_FAMILY: &str = "Noto Sans";
const SIZE: f64 = 15.0;
const LIVE_SIZE: f64 = 16.0;
const MEDIUM: f32 = 500.0;
const REGULAR: f32 = 400.0;

/// The system UI font in the weights of the label, shaped and drawn by the client.
pub(super) struct Fonts {
    medium: Face,
    regular: Face,
    shaping: ShapeContext,
    scaling: ScaleContext,
}

struct Face {
    data: Vec<u8>,
    index: usize,
    weight: f32,
}

impl Face {
    fn load(family: &str, style: &str, weight: f32) -> Result<Self, String> {
        let (path, index) = locate(family, style)?;
        let data = fs::read(&path)
            .map_err(|error| format!("cannot read the font {}: {error}", path.display()))?;
        if FontRef::from_index(&data, index).is_none() {
            return Err(format!("{} holds no font at index {index}", path.display()));
        }
        Ok(Self {
            data,
            index,
            weight,
        })
    }

    fn font(&self) -> Option<FontRef<'_>> {
        FontRef::from_index(&self.data, self.index)
    }
}

/// A glyph of shaped text, its position in device pixels from the text's start.
struct Placed {
    id: GlyphId,
    x: f64,
    hint: bool,
    regular: bool,
}

impl Typeface {
    fn size(self) -> f64 {
        match self {
            Self::Label => SIZE,
            Self::Live => LIVE_SIZE,
        }
    }

    fn regular(self, span: &Span) -> bool {
        span.hint || self == Self::Live
    }
}

impl Fonts {
    pub(super) fn load(env: Env<'_>) -> Result<Self, String> {
        let family = xdg::config_home(env)
            .and_then(|config| fs::read_to_string(config.join("kdeglobals")).ok())
            .and_then(|kdeglobals| ui_family(&kdeglobals))
            .unwrap_or_else(|| DEFAULT_FAMILY.to_owned());
        Ok(Self {
            medium: Face::load(&family, "medium", MEDIUM)?,
            regular: Face::load(&family, "regular", REGULAR)?,
            shaping: ShapeContext::new(),
            scaling: ScaleContext::new(),
        })
    }

    /// The spans' width in logical pixels.
    pub(super) fn width(&mut self, typeface: Typeface, spans: &[Span]) -> f64 {
        self.shape(spans, 1, typeface).1
    }

    /// The label's text, its top relative to the pill's.
    pub(super) fn mask(&mut self, spans: &[Span], scale: u32) -> Mask {
        let (placed, width) = self.shape(spans, scale, Typeface::Label);
        let (ascent, descent) = self.metrics(Typeface::Label);
        let above = (ascent * f64::from(scale)).ceil() + 1.0;
        let below = (descent * f64::from(scale)).ceil() + 1.0;
        let mut mask = Mask::new(
            whole(width.ceil() + 2.0),
            whole(above + below),
            (HEIGHT + ascent - descent) / 2.0 - above / f64::from(scale),
        );
        self.render(&placed, Typeface::Label, scale, (0.0, above), &mut mask);
        mask
    }

    /// The lines of the live text, each centred, its top relative to the first line's.
    pub(super) fn live_mask(&mut self, lines: &[Vec<Span>], scale: u32) -> Mask {
        let scale_by = f64::from(scale);
        let shaped: Vec<(Vec<Placed>, f64)> = lines
            .iter()
            .map(|spans| self.shape(spans, scale, Typeface::Live))
            .collect();
        let widest = shaped.iter().map(|(_, width)| *width).fold(0.0, f64::max);
        let (ascent, descent) = self.metrics(Typeface::Live);
        let mut mask = Mask::new(
            whole(widest.ceil() + 2.0),
            whole((LINE_HEIGHT * count(lines.len()) * scale_by).ceil() + 2.0),
            -1.0 / scale_by,
        );
        for (line, (placed, width)) in shaped.iter().enumerate() {
            let left = ((widest - width) / 2.0).round();
            let baseline = 1.0
                + (LINE_HEIGHT * count(line) + (LINE_HEIGHT + ascent - descent) / 2.0) * scale_by;
            self.render(
                placed,
                Typeface::Live,
                scale,
                (left, baseline.round()),
                &mut mask,
            );
        }
        mask
    }

    /// Draws the glyphs into the mask, the text's start and baseline at `origin` in device pixels.
    fn render(
        &mut self,
        placed: &[Placed],
        typeface: Typeface,
        scale: u32,
        origin: (f64, f64),
        mask: &mut Mask,
    ) {
        let size = typeface.size() * f64::from(scale);
        for glyph in placed {
            let face = if glyph.regular {
                &self.regular
            } else {
                &self.medium
            };
            let Some(font) = face.font() else {
                continue;
            };
            let mut scaler = self
                .scaling
                .builder(font)
                .size(narrow(size))
                .variations([("wght", face.weight)])
                .build();
            let left = glyph.x.floor();
            let Some(image) = Render::new(&[Source::Outline])
                .format(Format::Alpha)
                .offset(Vector::new(narrow(glyph.x - left), 0.0))
                .render(&mut scaler, glyph.id)
            else {
                continue;
            };
            let placement = image.placement;
            let origin_x = origin.0 + left + f64::from(placement.left);
            let origin_y = origin.1 - f64::from(placement.top);
            for (row, line) in image
                .data
                .chunks_exact(usize::try_from(placement.width).unwrap_or(1).max(1))
                .enumerate()
            {
                for (column, coverage) in line.iter().enumerate() {
                    let Some(at) = mask.index(origin_x + count(column), origin_y + count(row))
                    else {
                        continue;
                    };
                    let target = if glyph.hint {
                        &mut mask.hint
                    } else {
                        &mut mask.text
                    };
                    target[at] = target[at].saturating_add(*coverage);
                }
            }
        }
    }

    /// Ascent and descent of the typeface's text face at its size, in logical pixels.
    fn metrics(&self, typeface: Typeface) -> (f64, f64) {
        let face = match typeface {
            Typeface::Label => &self.medium,
            Typeface::Live => &self.regular,
        };
        let size = typeface.size();
        face.font().map_or((size, 0.0), |font| {
            let metrics = font.metrics(&[]).scale(narrow(size));
            (f64::from(metrics.ascent), f64::from(metrics.descent.abs()))
        })
    }

    fn shape(&mut self, spans: &[Span], scale: u32, typeface: Typeface) -> (Vec<Placed>, f64) {
        let size = typeface.size() * f64::from(scale);
        let mut placed = Vec::new();
        let mut pen = 0.0;
        for span in spans {
            let regular = typeface.regular(span);
            let face = if regular { &self.regular } else { &self.medium };
            let Some(font) = face.font() else {
                continue;
            };
            let mut shaper = self
                .shaping
                .builder(font)
                .size(narrow(size))
                .variations([("wght", face.weight)])
                .build();
            shaper.add_str(&span.text);
            shaper.shape_with(|cluster| {
                for glyph in cluster.glyphs {
                    placed.push(Placed {
                        id: glyph.id,
                        x: pen + f64::from(glyph.x),
                        hint: span.hint,
                        regular,
                    });
                    pen += f64::from(glyph.advance);
                }
            });
        }
        (placed, pen)
    }
}

/// The family of Plasma's UI font, from kdeglobals' `font` in `[General]`.
pub(super) fn ui_family(kdeglobals: &str) -> Option<String> {
    let mut general = false;
    for line in kdeglobals.lines().map(str::trim) {
        if line.starts_with('[') {
            general = line == "[General]";
        } else if general && let Some(value) = line.strip_prefix("font=") {
            let family = value.split(',').next().unwrap_or_default().trim();
            return (!family.is_empty()).then(|| family.to_owned());
        }
    }
    None
}

/// A fontconfig pattern for the family in a weight such as `medium`.
pub(super) fn pattern(family: &str, style: &str) -> String {
    let mut pattern = String::with_capacity(family.len() + style.len() + 1);
    for char in family.chars() {
        if matches!(char, '\\' | '-' | ':' | ',') {
            pattern.push('\\');
        }
        pattern.push(char);
    }
    pattern.push(':');
    pattern.push_str(style);
    pattern
}

/// The font file and the index of the face in it from fc-match's `%{file}\n%{index}`.
pub(super) fn located(output: &str) -> Option<(PathBuf, usize)> {
    let mut lines = output.lines();
    let file = PathBuf::from(lines.next()?);
    let index: u32 = lines.next()?.trim().parse().ok()?;
    file.is_absolute()
        .then(|| (file, usize::try_from(index & 0xffff).unwrap_or(0)))
}

/// The font fontconfig picks for the pattern, as the rest of the desktop would.
fn locate(family: &str, style: &str) -> Result<(PathBuf, usize), String> {
    let pattern = pattern(family, style);
    let output = platform::run("fc-match", &["--format=%{file}\\n%{index}", &pattern])
        .map_err(|error| error.to_string())?;
    located(&output).ok_or_else(|| format!("fc-match finds no font for {pattern}"))
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "font sizes and glyph offsets are small enough for f32"
)]
fn narrow(value: f64) -> f32 {
    value as f32
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::scene::{LINE_HEIGHT, Span, Typeface};
    use super::{Fonts, located, pattern, ui_family};

    fn span(text: &str, hint: bool) -> Span {
        Span {
            text: text.to_owned(),
            hint,
        }
    }

    /// The columns and rows a coverage has any text in.
    fn extent(coverage: &[u8], width: usize) -> Option<((usize, usize), (usize, usize))> {
        let inked: Vec<(usize, usize)> = coverage
            .iter()
            .enumerate()
            .filter(|(_, coverage)| **coverage > 0)
            .map(|(at, _)| (at % width, at / width))
            .collect();
        let columns = inked.iter().map(|(x, _)| *x);
        let rows = inked.iter().map(|(_, y)| *y);
        Some((
            (columns.clone().min()?, columns.max()?),
            (rows.clone().min()?, rows.max()?),
        ))
    }

    #[test]
    fn the_label_reaches_past_its_logical_width_at_twice_the_scale() {
        let mut fonts = Fonts::load(&|_| None).unwrap();
        let spans = [
            Span {
                text: "Limit reached".to_owned(),
                hint: false,
            },
            Span {
                text: "toggle to insert, cancel to discard".to_owned(),
                hint: true,
            },
        ];
        let logical = fonts.width(Typeface::Label, &spans);

        let mask = fonts.mask(&spans, 2);

        let rightmost = mask
            .hint
            .chunks_exact(mask.width)
            .filter_map(|row| row.iter().rposition(|coverage| *coverage > 0))
            .max()
            .unwrap();
        assert!(
            f64::from(u32::try_from(rightmost).unwrap()) > 2.0 * logical - 8.0,
            "the hint ends at {rightmost} of {} device pixels",
            2.0 * logical
        );
    }

    #[test]
    fn the_live_text_is_regular_and_larger_than_the_labels_hint_by_16_to_15() {
        let mut fonts = Fonts::load(&|_| None).unwrap();
        let hint = [span("Bitte schau dir das an", true)];
        let agreed = [span("Bitte schau dir das an", false)];

        let label = fonts.width(Typeface::Label, &hint);
        let live = fonts.width(Typeface::Live, &hint);

        assert!((live / label - 16.0 / 15.0).abs() < 0.02, "{live} {label}");
        assert!((fonts.width(Typeface::Live, &agreed) - live).abs() < 1e-9);
    }

    #[test]
    fn each_line_of_live_text_stands_centred_below_the_one_before() {
        let mut fonts = Fonts::load(&|_| None).unwrap();
        let lines = [
            vec![span("Hallo", false)],
            vec![span("und noch etwas mehr Text", true)],
        ];

        let mask = fonts.live_mask(&lines, 2);

        let ((left, right), (top, bottom)) = extent(&mask.text, mask.width).unwrap();
        let (_, (hint_top, hint_bottom)) = extent(&mask.hint, mask.width).unwrap();
        let line = 2.0 * LINE_HEIGHT;
        let middle = f64::from(u32::try_from(left + right).unwrap()) / 2.0;
        let centre = f64::from(u32::try_from(mask.width).unwrap()) / 2.0;
        assert!((middle - centre).abs() < 4.0, "{middle} {centre}");
        assert!(
            f64::from(u32::try_from(bottom).unwrap()) < line,
            "{top} {bottom}"
        );
        assert!(
            f64::from(u32::try_from(hint_top).unwrap()) > line,
            "{hint_top}"
        );
        assert!(
            f64::from(u32::try_from(hint_bottom).unwrap()) < 2.0 * line,
            "{hint_bottom}"
        );
    }

    #[test]
    fn the_ui_font_is_the_family_kdeglobals_names_in_general() {
        let kdeglobals = "[KDE]\nfont=Wrong,9\n\n[General]\nColorScheme=BreezeDark\nfont=Inter Display,10,-1,5,400,0,0,0,0,0,0,0,0,0,0,1\n";

        assert_eq!(ui_family(kdeglobals).as_deref(), Some("Inter Display"));
    }

    #[test]
    fn without_a_font_in_general_kdeglobals_names_none() {
        assert_eq!(ui_family("[General]\nColorScheme=BreezeDark\n"), None);
        assert_eq!(ui_family("[General]\nfont=\n"), None);
        assert_eq!(ui_family(""), None);
    }

    #[test]
    fn the_pattern_escapes_what_fontconfig_would_read_as_its_own() {
        assert_eq!(pattern("Noto Sans", "medium"), "Noto Sans:medium");
        assert_eq!(
            pattern("A-B:C,D\\E", "regular"),
            "A\\-B\\:C\\,D\\\\E:regular"
        );
    }

    #[test]
    fn fc_match_names_the_file_and_the_face_in_it() {
        assert_eq!(
            located("/usr/share/fonts/noto/NotoSans-Medium.ttf\n0"),
            Some((
                PathBuf::from("/usr/share/fonts/noto/NotoSans-Medium.ttf"),
                0
            ))
        );
        assert_eq!(
            located("/usr/share/fonts/NotoSans[wght].ttf\n196610"),
            Some((PathBuf::from("/usr/share/fonts/NotoSans[wght].ttf"), 2))
        );
    }

    #[test]
    fn fc_match_output_without_a_font_names_none() {
        assert_eq!(located(""), None);
        assert_eq!(located("relative.ttf\n0"), None);
        assert_eq!(located("/font.ttf\nmany"), None);
    }
}
