use std::fs;
use std::path::PathBuf;

use swash::scale::{Render, ScaleContext, Source};
use swash::shape::ShapeContext;
use swash::zeno::{Format, Vector};
use swash::{FontRef, GlyphId};

use super::paint::Mask;
use super::scene::{HEIGHT, Span};
use super::{count, whole};
use crate::platform;
use crate::xdg::{self, Env};

/// Plasma's UI font when kdeglobals names none.
const DEFAULT_FAMILY: &str = "Noto Sans";
const SIZE: f64 = 15.0;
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
    pub(super) fn width(&mut self, spans: &[Span]) -> f64 {
        self.shape(spans, 1).1
    }

    pub(super) fn mask(&mut self, spans: &[Span], scale: u32) -> Mask {
        let size = SIZE * f64::from(scale);
        let (placed, width) = self.shape(spans, scale);
        let (ascent, descent) = self.metrics();
        let above = (ascent * f64::from(scale)).ceil() + 1.0;
        let below = (descent * f64::from(scale)).ceil() + 1.0;
        let mut mask = Mask {
            width: whole(width.ceil() + 2.0),
            height: whole(above + below),
            top: (HEIGHT + ascent - descent) / 2.0 - above / f64::from(scale),
            text: Vec::new(),
            hint: Vec::new(),
        };
        let length = mask.width * mask.height;
        mask.text = vec![0; length];
        mask.hint = vec![0; length];
        for glyph in placed {
            let face = if glyph.hint {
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
            let origin_x = left + f64::from(placement.left);
            let origin_y = above - f64::from(placement.top);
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
        mask
    }

    /// Ascent and descent of the medium face at the label's size, in logical pixels.
    fn metrics(&self) -> (f64, f64) {
        self.medium.font().map_or((SIZE, 0.0), |font| {
            let metrics = font.metrics(&[]).scale(narrow(SIZE));
            (f64::from(metrics.ascent), f64::from(metrics.descent.abs()))
        })
    }

    fn shape(&mut self, spans: &[Span], scale: u32) -> (Vec<Placed>, f64) {
        let size = SIZE * f64::from(scale);
        let mut placed = Vec::new();
        let mut pen = 0.0;
        for span in spans {
            let face = if span.hint {
                &self.regular
            } else {
                &self.medium
            };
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

    use super::super::scene::Span;
    use super::{Fonts, located, pattern, ui_family};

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
        let logical = fonts.width(&spans);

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
