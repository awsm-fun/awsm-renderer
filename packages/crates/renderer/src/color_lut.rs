//! 3D colour lookup tables (`.cube` files) for the colour grade.
//!
//! A [`ColorLut`] is CPU data and cheap to clone. The display pass makes a
//! texture of it while a grade uses it; see
//! [`ColorGrade::lut`](crate::post_process::ColorGrade::lut).

use std::sync::Arc;

use thiserror::Error;

/// The sizes a `.cube` file may have.
const SIZES: std::ops::RangeInclusive<u32> = 2..=256;

/// Why a [`ColorLut`] could not be made.
#[derive(Error, Debug, Clone, PartialEq)]
pub enum ColorLutError {
    #[error(
        "this is a 1D LUT (LUT_1D_SIZE); only 3D LUTs are supported: export it as a 3D .cube file"
    )]
    OneDimensional,
    #[error("no LUT_3D_SIZE line: not a 3D .cube file")]
    NoSize,
    #[error("LUT size {0} is outside of 2 to 256")]
    Size(u32),
    #[error("line {line}: cannot read `{text}`")]
    Line { line: usize, text: String },
    #[error("a LUT of size {size} has {expected} colours, this one has {found}")]
    Count {
        size: u32,
        expected: usize,
        found: usize,
    },
    #[error("the LUT's domain is empty: its maximum must be above its minimum in every channel")]
    Domain,
    #[error("a colour of the LUT is not a finite number")]
    NotFinite,
}

#[derive(PartialEq)]
struct Data {
    size: u32,
    domain_min: [f32; 3],
    domain_max: [f32; 3],
    texels: Vec<[f32; 3]>,
}

/// A 3D colour lookup table. Clones share the data.
#[derive(Clone)]
pub struct ColorLut(Arc<Data>);

impl PartialEq for ColorLut {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl std::fmt::Debug for ColorLut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColorLut")
            .field("size", &self.0.size)
            .field("domain_min", &self.0.domain_min)
            .field("domain_max", &self.0.domain_max)
            .finish_non_exhaustive()
    }
}

impl ColorLut {
    /// A LUT from its colours: `size³` of them, red changing fastest, then
    /// green, then blue (the order of a `.cube` file). `domain_min` and
    /// `domain_max` are the inputs of the first and the last colour, usually 0
    /// and 1.
    pub fn new(
        size: u32,
        domain_min: [f32; 3],
        domain_max: [f32; 3],
        texels: Vec<[f32; 3]>,
    ) -> Result<Self, ColorLutError> {
        if !SIZES.contains(&size) {
            return Err(ColorLutError::Size(size));
        }
        let expected = (size as usize).pow(3);
        if texels.len() != expected {
            return Err(ColorLutError::Count {
                size,
                expected,
                found: texels.len(),
            });
        }
        if texels.iter().flatten().any(|v| !v.is_finite()) {
            return Err(ColorLutError::NotFinite);
        }
        // Written so that a NaN fails too.
        if !(0..3)
            .all(|c| (domain_max[c] - domain_min[c]).is_normal() && domain_max[c] > domain_min[c])
        {
            return Err(ColorLutError::Domain);
        }
        Ok(Self(Arc::new(Data {
            size,
            domain_min,
            domain_max,
            texels,
        })))
    }

    /// Reads a 3D `.cube` file, as DaVinci Resolve, Photoshop and most other
    /// grading tools write it. Keywords it does not know are skipped.
    pub fn from_cube(text: &str) -> Result<Self, ColorLutError> {
        let mut size = None;
        let mut domain_min = [0.0; 3];
        let mut domain_max = [1.0; 3];
        let mut texels = Vec::new();

        for (index, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = || ColorLutError::Line {
                line: index + 1,
                text: line.chars().take(60).collect(),
            };
            let mut words = line.split_whitespace();
            let keyword = words.clone().next().unwrap_or_default();
            if !keyword.starts_with(|c: char| c.is_ascii_alphabetic()) {
                texels.push(numbers(words).ok_or_else(bad)?);
                continue;
            }
            words.next();
            match keyword {
                "LUT_1D_SIZE" => return Err(ColorLutError::OneDimensional),
                "LUT_3D_SIZE" => {
                    let n: u32 = words.next().and_then(|w| w.parse().ok()).ok_or_else(bad)?;
                    if !SIZES.contains(&n) {
                        return Err(ColorLutError::Size(n));
                    }
                    size = Some(n);
                }
                "DOMAIN_MIN" => domain_min = numbers(words).ok_or_else(bad)?,
                "DOMAIN_MAX" => domain_max = numbers(words).ok_or_else(bad)?,
                "LUT_3D_INPUT_RANGE" => {
                    let [min, max] = numbers(words).ok_or_else(bad)?;
                    domain_min = [min; 3];
                    domain_max = [max; 3];
                }
                _ => {}
            }
        }

        Self::new(
            size.ok_or(ColorLutError::NoSize)?,
            domain_min,
            domain_max,
            texels,
        )
    }

    /// Colours along one side.
    pub fn size(&self) -> u32 {
        self.0.size
    }

    /// The input the first colour stands for.
    pub fn domain_min(&self) -> [f32; 3] {
        self.0.domain_min
    }

    /// The input the last colour stands for.
    pub fn domain_max(&self) -> [f32; 3] {
        self.0.domain_max
    }

    /// The colours, red changing fastest.
    pub fn texels(&self) -> &[[f32; 3]] {
        &self.0.texels
    }

    /// The colours as the texels of an `rgba16float` texture.
    pub(crate) fn rgba16f_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.0.texels.len() * 8);
        for [r, g, b] in &self.0.texels {
            for v in [*r, *g, *b, 1.0] {
                let half = half::f16::from_f32(v.clamp(-65504.0, 65504.0));
                bytes.extend_from_slice(&half.to_le_bytes());
            }
        }
        bytes
    }

    /// What the shader's `grade_lut` computes: tetrahedral interpolation, the
    /// input clamped to the domain.
    #[cfg(test)]
    pub(crate) fn sample(&self, color: [f32; 3]) -> [f32; 3] {
        let last = (self.0.size - 1) as f32;
        let mut cell = [0usize; 3];
        let mut f = [0.0f32; 3];
        for c in 0..3 {
            let span = self.0.domain_max[c] - self.0.domain_min[c];
            let p = ((color[c] - self.0.domain_min[c]) / span).clamp(0.0, 1.0) * last;
            let base = p.floor().min(last - 1.0);
            cell[c] = base as usize;
            f[c] = p - base;
        }
        // Walk from the cell's first corner to its last one along the axes,
        // the one with the largest fraction first.
        let mut axes = [0, 1, 2];
        axes.sort_by(|a, b| f[*b].total_cmp(&f[*a]));
        let n = self.0.size as usize;
        let at = |i: [usize; 3]| self.0.texels[i[0] + i[1] * n + i[2] * n * n];
        let mut corner = cell;
        let mut out = at(corner);
        for axis in axes {
            let from = at(corner);
            corner[axis] += 1;
            let to = at(corner);
            for c in 0..3 {
                out[c] += (to[c] - from[c]) * f[axis];
            }
        }
        out
    }
}

/// Exactly `N` finite numbers.
fn numbers<'a, const N: usize>(mut words: impl Iterator<Item = &'a str>) -> Option<[f32; N]> {
    let mut out = [0.0; N];
    for v in &mut out {
        *v = words
            .next()?
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())?;
    }
    words.next().is_none().then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `.cube` file of `size` whose colours are `f(input)`.
    fn cube(size: u32, header: &str, f: impl Fn([f32; 3]) -> [f32; 3]) -> String {
        let mut text = format!("{header}LUT_3D_SIZE {size}\n");
        let step = |i: u32| i as f32 / (size - 1) as f32;
        for b in 0..size {
            for g in 0..size {
                for r in 0..size {
                    let [r, g, b] = f([step(r), step(g), step(b)]);
                    text += &format!("{r} {g} {b}\n");
                }
            }
        }
        text
    }

    fn close(a: [f32; 3], b: [f32; 3]) {
        for c in 0..3 {
            assert!((a[c] - b[c]).abs() < 1e-5, "{a:?} is not {b:?}");
        }
    }

    #[test]
    fn reads_what_grading_tools_write() {
        let header = "\u{feff}# made by a tool\r\nTITLE \"My look\"\r\n\r\nLUT_IN_VIDEO_RANGE\r\n\
                      DOMAIN_MIN 0.0 0.0 0.0\r\nDOMAIN_MAX 1.0 1.0 1.0\r\n";
        let lut = ColorLut::from_cube(&cube(3, header, |[r, g, b]| [b, r, g * 0.5])).unwrap();
        assert_eq!(lut.size(), 3);
        // Red changes fastest: the second colour is the input (0.5, 0, 0).
        assert_eq!(lut.texels()[1], [0.0, 0.5, 0.0]);
        close(lut.sample([1.0, 0.0, 0.0]), [0.0, 1.0, 0.0]);
        close(lut.sample([0.0, 1.0, 0.0]), [0.0, 0.0, 0.5]);
        close(lut.sample([0.0, 0.0, 1.0]), [1.0, 0.0, 0.0]);
        let exponent = ColorLut::from_cube(&cube(2, "", |_| [1e-7, 0.5, 1.0])).unwrap();
        assert_eq!(exponent.texels()[0], [1e-7, 0.5, 1.0]);
    }

    #[test]
    fn a_neutral_lut_changes_nothing_between_its_colours_either() {
        let lut = ColorLut::from_cube(&cube(5, "", |c| c)).unwrap();
        for c in [
            [0.0; 3],
            [1.0; 3],
            [0.1, 0.7, 0.33],
            [0.9, 0.2, 0.9],
            [0.5; 3],
        ] {
            close(lut.sample(c), c);
        }
        // Greys stay on the diagonal of a cell: no tint from its neighbours.
        let curve = ColorLut::from_cube(&cube(4, "", |c| c.map(|v| v * v))).unwrap();
        let [r, g, b] = curve.sample([0.4; 3]);
        assert!(r == g && g == b);
    }

    #[test]
    fn the_domain_is_what_the_first_and_last_colour_stand_for() {
        for header in [
            "DOMAIN_MIN -1 -1 -1\nDOMAIN_MAX 3 3 3\n",
            "LUT_3D_INPUT_RANGE -1.0 3.0\n",
        ] {
            let lut = ColorLut::from_cube(&cube(2, header, |c| c)).unwrap();
            close(lut.sample([1.0, -1.0, 3.0]), [0.5, 0.0, 1.0]);
            // Outside of it: the nearest colour.
            close(lut.sample([9.0, -9.0, 3.0]), [1.0, 0.0, 1.0]);
        }
    }

    #[test]
    fn says_what_is_wrong_with_a_file() {
        let error = |text: &str| ColorLut::from_cube(text).unwrap_err();
        assert_eq!(
            error("LUT_1D_SIZE 2\n0 0 0\n1 1 1\n"),
            ColorLutError::OneDimensional
        );
        assert_eq!(
            error("<html></html>"),
            ColorLutError::Line {
                line: 1,
                text: "<html></html>".into()
            }
        );
        assert_eq!(error(""), ColorLutError::NoSize);
        assert_eq!(error("LUT_3D_SIZE 1\n0 0 0\n"), ColorLutError::Size(1));
        assert_eq!(error("LUT_3D_SIZE 1000\n"), ColorLutError::Size(1000));
        assert_eq!(
            error("LUT_3D_SIZE 2\n0 0 0\n1 1\n"),
            ColorLutError::Line {
                line: 3,
                text: "1 1".into()
            }
        );
        assert_eq!(
            error("LUT_3D_SIZE 2\n0 0 0\n"),
            ColorLutError::Count {
                size: 2,
                expected: 8,
                found: 1
            }
        );
        assert_eq!(
            error(&cube(2, "DOMAIN_MIN 1 0 0\n", |c| c)),
            ColorLutError::Domain
        );
        assert_eq!(
            ColorLut::new(2, [0.0; 3], [1.0; 3], vec![[f32::NAN; 3]; 8]),
            Err(ColorLutError::NotFinite)
        );
    }

    #[test]
    fn uploads_as_half_floats() {
        let lut = ColorLut::new(2, [0.0; 3], [1.0; 3], vec![[0.5, 1.0, 1e9]; 8]).unwrap();
        let bytes = lut.rgba16f_bytes();
        assert_eq!(bytes.len(), 8 * 8);
        assert_eq!(bytes[..8], [0x00, 0x38, 0x00, 0x3c, 0xff, 0x7b, 0x00, 0x3c]);
    }

    #[test]
    fn equal_when_the_colours_are() {
        let text = cube(2, "", |c| c);
        let lut = ColorLut::from_cube(&text).unwrap();
        assert_eq!(lut, lut.clone());
        assert_eq!(lut, ColorLut::from_cube(&text).unwrap());
        assert_ne!(
            lut,
            ColorLut::from_cube(&cube(2, "", |[r, g, _]| [r, g, 0.0])).unwrap()
        );
    }
}
