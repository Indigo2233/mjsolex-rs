use std::io::{Read, Seek};

use crate::regression::weighted_fit;
use crate::{Error, Header, LineProfile, SerReader};

const AVERAGE_FRAMES: u32 = 64;
const AVERAGE_READ_BUDGET: usize = 256 * 1024 * 1024;
const TRACK_RADIUS: usize = 4;
const CONTINUUM_RADIUS: usize = 8;

pub struct Spectrum {
    header: Header,
    pixels: Vec<f32>,
    illuminated: (usize, usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Trace {
    coefficients: [f64; 3],
    width: usize,
}

impl Trace {
    pub fn row(self, column: usize) -> f64 {
        let x = normalized(column, self.width);
        let [constant, slope, curvature] = self.coefficients;
        (curvature * x + slope) * x + constant
    }

    pub fn constant(width: usize, row: f64) -> Self {
        Self {
            coefficients: [row, 0., 0.],
            width,
        }
    }

    pub(crate) fn width(self) -> usize {
        self.width
    }
}

fn normalized(column: usize, width: usize) -> f64 {
    2. * column as f64 / width.saturating_sub(1).max(1) as f64 - 1.
}

struct Sample {
    x: usize,
    y: f64,
    depth: f64,
}

impl Spectrum {
    pub(crate) fn slit(&self) -> (Header, (usize, usize)) {
        (self.header, self.illuminated)
    }

    /// Both wing samples must have their full extraction kernel across the illuminated slit.
    pub fn supports_wings(&self, trace: Trace, center: f64, offset: f64) -> bool {
        let margin = if self.header.trimmed { 0. } else { 1. };
        let limit = (self.header.height - 1) as f64;
        offset.is_finite()
            && offset > 0.
            && trace.width() == self.header.width
            && (self.illuminated.0..=self.illuminated.1).all(|x| {
                let row = trace.row(x) + center;
                row - offset - margin >= 0. && row + offset + margin < limit
            })
    }

    pub fn average<R: Read + Seek>(
        reader: &mut SerReader<R>,
        progress: impl FnMut(f32) -> bool,
    ) -> Result<Self, Error> {
        let frames = reader.header().frames;
        Self::average_range(reader, 0..frames, progress)
    }

    pub fn average_range<R: Read + Seek>(
        reader: &mut SerReader<R>,
        frames: std::ops::Range<u32>,
        mut progress: impl FnMut(f32) -> bool,
    ) -> Result<Self, Error> {
        let header = reader.header();
        if frames.is_empty() || frames.end > header.frames {
            return Err(Error::InvalidSer("invalid spectrum frame range"));
        }
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(header.pixel_count())?;
        pixels.resize(header.pixel_count(), 0.);
        let count = (frames.end - frames.start)
            .min(AVERAGE_FRAMES)
            .min((AVERAGE_READ_BUDGET / header.frame_bytes()).max(2) as u32);
        for i in 0..count {
            if !progress(i as f32 / count as f32) {
                return Err(Error::Cancelled);
            }
            let index = frames.start
                + (u64::from(i) * u64::from(frames.end - frames.start - 1)
                    / u64::from((count - 1).max(1))) as u32;
            let frame = reader.frame(index)?;
            header.accumulate(frame, &mut pixels);
        }
        if !progress(1.) {
            return Err(Error::Cancelled);
        }
        pixels.iter_mut().for_each(|pixel| *pixel /= count as f32);
        let mut columns = vec![0.; header.width];
        for row in pixels.chunks_exact(header.width) {
            for (sum, value) in columns.iter_mut().zip(row) {
                *sum += value;
            }
        }
        let peak = columns.iter().copied().fold(0., f32::max);
        let threshold = peak * 0.15;
        let left = columns.iter().position(|&x| x >= threshold).unwrap_or(0);
        let right = columns
            .iter()
            .rposition(|&x| x >= threshold)
            .unwrap_or(header.width - 1);
        Ok(Self {
            header,
            pixels,
            illuminated: (left, right),
        })
    }

    pub fn pixels(&self) -> &[f32] {
        &self.pixels
    }

    pub fn line_profile(&self, trace: Trace) -> LineProfile {
        if trace.width() != self.header.width {
            return LineProfile::new(Vec::new());
        }
        let (left, right) = self.illuminated;
        let margin = (right - left) / 4;
        let width = self.header.width;
        let height = self.header.height;
        let columns = left + margin..=right - margin;
        let count = (columns.end() - columns.start() + 1) as u32;
        let radius = height.min(32) as i32;
        let samples = (-radius..=radius)
            .filter_map(|offset| {
                let (mut sum, mut actual) = (0., 0_u32);
                for x in columns.clone() {
                    let position = trace.row(x) + f64::from(offset);
                    if !(0. ..=(height - 1) as f64).contains(&position) {
                        continue;
                    }
                    let lo = position.floor() as usize;
                    let hi = (lo + 1).min(height - 1);
                    let fraction = position - lo as f64;
                    let first = f64::from(self.pixels[lo * width + x]);
                    let next = f64::from(self.pixels[hi * width + x]);
                    sum += first + fraction * (next - first);
                    actual += 1;
                }
                (actual > 0 && actual * 4 >= count * 3)
                    .then(|| [f64::from(offset), sum / f64::from(actual)])
            })
            .collect();
        LineProfile::new(samples)
    }

    pub fn fit_line(&self, seed: Option<(usize, usize)>) -> Result<Trace, Error> {
        self.fit_line_with_seed(seed, true)
    }

    #[cfg(any(target_os = "android", test))]
    pub(crate) fn track_line(&self, reference: Trace) -> Result<Trace, Error> {
        let (left, right) = self.illuminated;
        let x = left.midpoint(right);
        let row = reference
            .row(x)
            .round()
            .clamp(0., (self.header.height - 1) as f64);
        self.fit_line_with_seed(Some((x, row as usize)), false)
    }

    fn fit_line_with_seed(
        &self,
        seed: Option<(usize, usize)>,
        manual: bool,
    ) -> Result<Trace, Error> {
        let (left, right) = self.illuminated;
        let (width, height) = (self.header.width, self.header.height);
        if let Some((x, y)) = seed
            && (x >= width || y >= height)
        {
            return Err(Error::InvalidTrace);
        }
        if height == 1 {
            return Ok(Trace::constant(width, 0.));
        }
        if height < 3 {
            return seed
                .map(|(_, y)| Trace::constant(width, y as f64))
                .ok_or(Error::NoLine);
        }

        let center = (left + right) / 2;
        let initial = if let Some((x, y)) = seed {
            self.nearby_minimum(x.clamp(left, right), y as f64, manual)
        } else {
            (1..height - 1)
                .filter_map(|y| self.local_minimum(center, y))
                .max_by(|a, b| a.depth.total_cmp(&b.depth))
        };
        let Some(initial) = initial else {
            return seed
                .filter(|_| manual)
                .map(|(_, y)| Trace::constant(width, y as f64))
                .ok_or(Error::NoLine);
        };
        if self.header.trimmed {
            return Ok(Trace::constant(width, initial.y.round()));
        }
        let (anchor, y) = (initial.x, initial.y);
        let mut samples = vec![initial];
        let mut track = |columns: &mut dyn Iterator<Item = usize>| {
            let mut last = y;
            for x in columns {
                if let Some(sample) = self.nearby_minimum(x, last, manual) {
                    last = sample.y;
                    samples.push(sample);
                }
            }
        };
        track(&mut (left..anchor).rev());
        track(&mut (anchor + 1..=right));
        let fallback = || {
            seed.filter(|_| manual)
                .map(|_| Trace::constant(width, y))
                .ok_or(Error::NoLine)
        };
        if samples.len() < 6 || samples.len() * 4 < right - left + 1 {
            return fallback();
        }
        let Some(first) = fit(&samples, width) else {
            return fallback();
        };
        let mut errors: Vec<_> = samples
            .iter()
            .map(|p| (p.y - first.row(p.x)).abs())
            .collect();
        let mid = errors.len() / 2;
        let threshold = (*errors.select_nth_unstable_by(mid, f64::total_cmp).1 * 3.).max(0.65);
        samples.retain(|p| (p.y - first.row(p.x)).abs() <= threshold);
        Ok(fit(&samples, width).unwrap_or(first))
    }

    fn nearby_minimum(&self, x: usize, row: f64, prefer_depth: bool) -> Option<Sample> {
        let center = row.round() as usize;
        let lo = center.saturating_sub(TRACK_RADIUS).max(1);
        let hi = (center + TRACK_RADIUS).min(self.header.height - 2);
        let score = |p: &Sample| {
            let distance = (row - p.y).abs();
            if prefer_depth {
                p.depth / (1. + distance)
            } else {
                -distance
            }
        };
        (lo..=hi)
            .filter_map(|y| self.local_minimum(x, y))
            .max_by(|a, b| {
                score(a)
                    .total_cmp(&score(b))
                    .then(a.depth.total_cmp(&b.depth))
            })
    }

    fn local_minimum(&self, x: usize, y: usize) -> Option<Sample> {
        let value = |row| f64::from(self.pixels[row * self.header.width + x]);
        let before = value(y - 1);
        let center = value(y);
        let after = value(y + 1);
        if center > before || center > after || (center == before && center == after) {
            return None;
        }
        let lower = (y.saturating_sub(CONTINUUM_RADIUS)..y)
            .map(value)
            .fold(0., f64::max);
        let upper = (y + 1..=(y + CONTINUUM_RADIUS).min(self.header.height - 1))
            .map(value)
            .fold(0., f64::max);
        let continuum = lower.min(upper);
        let depth = continuum - center;
        if depth < (continuum * 0.015).max(1.) {
            return None;
        }
        let delta = (before - after) / (2. * (before + after - 2. * center));
        Some(Sample {
            x,
            y: y as f64 + delta,
            depth,
        })
    }
}

fn fit(samples: &[Sample], width: usize) -> Option<Trace> {
    let coefficients = weighted_fit(samples.iter().map(|sample| {
        let x = normalized(sample.x, width);
        ([1., x, x * x], sample.y, sample.depth)
    }))?;
    Some(Trace {
        coefficients,
        width,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn tracks_shifted_reference_line_and_rejects_missing_line() {
        let (width, height) = (32_u32, 24_u32);
        let spectrum = |has_reference_line, other_line| {
            let mut bytes = vec![0; 178];
            bytes[..14].copy_from_slice(b"LUCAM-RECORDER");
            for (offset, value) in [(26, width), (30, height), (34, 8), (38, 1)] {
                bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            for y in 0..height {
                for x in 0..width {
                    bytes.push(match y {
                        9 if has_reference_line && x < width / 2 => 160,
                        10 if has_reference_line && x >= width / 2 => 160,
                        y if y == other_line => 40,
                        _ => 200,
                    });
                }
            }
            let mut reader = SerReader::open(Cursor::new(bytes)).unwrap();
            Spectrum::average(&mut reader, |_| true).unwrap()
        };
        let reference = Trace::constant(width as usize, 7.);
        let with_line = spectrum(true, 12);
        let tracked = with_line.track_line(reference).unwrap();
        assert!((tracked.row(0) - 9.).abs() < 0.5);
        assert!((tracked.row(width as usize - 1) - 10.).abs() < 0.5);
        assert!(with_line.fit_line(None).unwrap().row(0) > 11.);
        assert!(matches!(
            spectrum(false, 18).track_line(reference),
            Err(Error::NoLine)
        ));
    }
}
