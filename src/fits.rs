use std::io::{Read, Seek, Write};

use crate::{
    APP_NAME, BandingAxis, ColorMode, DiskGeometry, Error, Framing, Header, Observation,
    Reconstruction, ScanReport, SerReader, Trace,
};

const CARD: usize = 80;
const BLOCK: usize = 2880;

#[derive(Clone, Debug, Default)]
pub struct FitsMetadata {
    pub observation: Observation,
    pub source_name: Option<String>,
    pub source_header: Option<Header>,
    pub flat_file: Option<String>,
    pub physical_flat_scale: Option<f64>,
    pub synthetic_flat_strength: Option<u8>,
    pub frame_step: Option<u32>,
    pub offset_pixels: Option<f64>,
    pub line_center_angstrom: Option<f64>,
    pub dispersion_angstrom: Option<f64>,
    pub fwhm_pixels: Option<f64>,
    pub geometry: Option<DiskGeometry>,
    pub framing: Framing,
    pub scan_corrections: ScanReport,
}

impl Reconstruction {
    /// Write a FITS primary image with the reconstructed unsigned 16-bit samples.
    /// The first FITS row corresponds to the first row stored in the image.
    pub fn write_fits(&self, output: impl Write) -> std::io::Result<()> {
        self.write_fits_with_metadata(output, &FitsMetadata::default())
    }

    pub fn write_fits_with_metadata(
        &self,
        mut output: impl Write,
        metadata: &FitsMetadata,
    ) -> std::io::Result<()> {
        write_header(
            &mut output,
            self.width(),
            self.height(),
            self.has_synthetic_flat(),
            metadata,
        )?;
        let mut bytes = [0; BLOCK];
        for samples in self.pixels().chunks(BLOCK / 2) {
            encode_samples(&mut bytes, samples.iter().copied());
            bytes[samples.len() * 2..].fill(0);
            output.write_all(&bytes)?;
        }
        Ok(())
    }
}

impl<R: Read + Seek> SerReader<R> {
    /// Write one nearest detector sample per slit column and frame, in capture order.
    /// This reads one frame at a time and leaves the sampled grid uncorrected.
    pub fn write_sampled_fits(
        &mut self,
        mut output: impl Write,
        trace: Trace,
        shift: f64,
        wavelength: Option<f64>,
        dispersion: Option<f64>,
        mut progress: impl FnMut(f32) -> bool,
    ) -> Result<(), Error> {
        let header = self.header();
        if header.color != ColorMode::Mono || header.trimmed {
            return Err(Error::InvalidSer(
                "sampled FITS requires a complete monochrome SER",
            ));
        }
        if trace.width() != header.width || !shift.is_finite() {
            return Err(Error::InvalidTrace);
        }
        let columns = (0..header.width)
            .map(|x| {
                let row = (trace.row(x) + shift).round();
                (0.0..header.height as f64)
                    .contains(&row)
                    .then(|| row as usize * header.width + x)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(Error::InvalidTrace)?;
        let metadata = FitsMetadata {
            observation: self.observation().clone(),
            source_header: Some(header),
            offset_pixels: Some(shift),
            frame_step: Some(1),
            line_center_angstrom: wavelength,
            dispersion_angstrom: dispersion,
            ..FitsMetadata::default()
        };
        write_header(
            &mut output,
            header.width,
            header.frames as usize,
            false,
            &metadata,
        )?;
        let first_row = columns.iter().min().unwrap() / header.width;
        let last_row = columns.iter().max().unwrap() / header.width;
        let start = first_row * header.width;
        let bit_shift = 16 - header.depth;
        let mut bytes = vec![0; 2 * header.width];
        for index in 0..header.frames {
            if !progress(index as f32 / header.frames as f32) {
                return Err(Error::Cancelled);
            }
            let frame = self.frame_rows(index, first_row..last_row + 1)?;
            let samples = columns
                .iter()
                .map(|offset| header.sample(frame, offset - start, first_row) >> bit_shift);
            encode_samples(&mut bytes, samples);
            output.write_all(&bytes)?;
        }
        let remainder = (bytes.len() as u64 * u64::from(header.frames) % BLOCK as u64) as usize;
        if remainder != 0 {
            output.write_all(&[0; BLOCK][..BLOCK - remainder])?;
        }
        if !progress(1.) {
            return Err(Error::Cancelled);
        }
        Ok(())
    }
}

fn encode_samples(bytes: &mut [u8], samples: impl IntoIterator<Item = u16>) {
    for (word, sample) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
        *word = (sample ^ 0x8000).to_be_bytes();
    }
}

fn write_header(
    mut output: impl Write,
    width: usize,
    height: usize,
    synthetic_flat: bool,
    metadata: &FitsMetadata,
) -> std::io::Result<()> {
    let mut cards = vec![
        "SIMPLE  =                    T".to_owned(),
        "BITPIX  =                   16".to_owned(),
        "NAXIS   =                    2".to_owned(),
        format!("NAXIS1  = {width:>20}"),
        format!("NAXIS2  = {height:>20}"),
        "BSCALE  =                    1".to_owned(),
        "BZERO   =                32768".to_owned(),
        text_card("ORIGIN", APP_NAME),
    ];
    if metadata.flat_file.is_some() {
        cards.push(text_card("FLATCORR", "PHYSICAL"));
    } else if synthetic_flat {
        cards.push(text_card("FLATCORR", "SYNTHETIC"));
        if let Some(strength) = metadata.synthetic_flat_strength {
            cards.push(format!("FLATSTR = {strength:>20}"));
        }
    }
    metadata.cards(&mut cards);
    cards.push("END".to_owned());
    for block in cards.chunks(BLOCK / CARD) {
        let mut header = [b' '; BLOCK];
        for (slot, card) in header.as_chunks_mut::<CARD>().0.iter_mut().zip(block) {
            slot[..card.len()].copy_from_slice(card.as_bytes());
        }
        output.write_all(&header)?;
    }
    Ok(())
}

impl FitsMetadata {
    fn cards(&self, cards: &mut Vec<String>) {
        let obs = &self.observation;
        for (key, text) in [
            ("DATE-OBS", obs.start_utc.as_deref()),
            ("DATE-END", obs.end_utc.as_deref()),
            ("OBSERVER", obs.observer.as_deref()),
            ("INSTRUME", obs.instrument.as_deref()),
            ("TELESCOP", obs.telescope.as_deref()),
            ("FILTER", obs.filter.as_deref()),
            ("RECORDER", obs.recorder),
            ("SERFILE", self.source_name.as_deref()),
            ("FLATFILE", self.flat_file.as_deref()),
        ] {
            if let Some(text) = text {
                cards.push(text_card(key, text));
            }
        }
        if obs.start_utc.is_some() || obs.end_utc.is_some() {
            cards.push(text_card("TIMESYS", "UTC"));
        }
        if let Some(header) = self.source_header {
            cards.push(format!("FRMCOUNT= {:>20}", header.frames));
            cards.push(format!("SERDEPTH= {:>20}", header.depth));
            cards.push(format!("COLORID = {:>20}", header.color as u32));
            cards.push(if self.geometry.is_some() {
                "GEOMFIX =                    T".to_owned()
            } else {
                "GEOMFIX =                    F".to_owned()
            });
        }
        if let Some(stride) = self.frame_step {
            cards.push(format!("SCNSTEP = {stride:>20}"));
        }
        match self.scan_corrections.banding {
            BandingAxis::Off => {}
            BandingAxis::Slit => cards.push(text_card("BANDCORR", "SLIT")),
            BandingAxis::Scan => cards.push(text_card("BANDCORR", "SCAN")),
            BandingAxis::Both => cards.push(text_card("BANDCORR", "BOTH")),
        }
        if let Some(width) = self.scan_corrections.banding_width {
            cards.push(format!("BANDWID = {width:>20}"));
        }
        let bright_columns = self.scan_corrections.bright_columns;
        if bright_columns > 0 {
            cards.push(format!("BRGTCOLS= {bright_columns:>20}"));
        }
        for (key, applied) in [
            ("JAGGCOR", self.scan_corrections.jagged),
            ("FLIPX", self.framing.flip_x),
            ("FLIPY", self.framing.flip_y),
        ] {
            if applied {
                cards.push(format!("{key:<8}=                    T"));
            }
        }
        let wavelength =
            self.line_center_angstrom
                .zip(self.offset_pixels)
                .and_then(|(center, shift)| {
                    if shift == 0. {
                        Some(center)
                    } else {
                        self.dispersion_angstrom.map(|disp| center + shift * disp)
                    }
                });
        let width_angstrom = self
            .fwhm_pixels
            .zip(self.dispersion_angstrom)
            .map(|(width, disp)| width * disp.abs());
        if wavelength.is_some_and(f64::is_finite) {
            cards.push(text_card("WAVEUNIT", "Angstrom"));
        }
        for (key, value) in [
            ("PXSHIFT", self.offset_pixels),
            ("LINEANG", self.line_center_angstrom),
            ("ANGPERPX", self.dispersion_angstrom),
            ("WAVELNTH", wavelength),
            ("FWHMPIX", self.fwhm_pixels),
            ("FWHMANG", width_angstrom),
            ("SLITRAD", self.geometry.map(|g| g.slit_radius)),
            ("SCANRAD", self.geometry.map(|g| g.scan_radius)),
            ("SHEAR", self.geometry.map(|g| g.shear)),
            (
                "ROTANGLE",
                (self.framing.rotation_deg != 0.).then_some(self.framing.rotation_deg),
            ),
            ("CROPFACT", self.framing.crop_factor),
            ("FLATSCL", self.physical_flat_scale),
            ("BANDSCL", self.scan_corrections.banding_scale),
            (
                "OSCPER",
                self.scan_corrections.oscillation.map(|(period, _)| period),
            ),
            (
                "OSCAMP",
                self.scan_corrections.oscillation.map(|(_, amp)| amp),
            ),
        ] {
            if let Some(value) = value.filter(|n| n.is_finite()) {
                cards.push(format!("{key:<8}= {value:>20.12E}"));
            }
        }
    }
}

fn text_card(key: &str, text: &str) -> String {
    let mut card = format!("{key:<8}= '");
    for character in text.chars() {
        let quote = character == '\'';
        if card.len() + usize::from(quote) + 2 > CARD {
            break;
        }
        if quote {
            card.push('\'');
        }
        card.push(if character.is_ascii_graphic() || character == ' ' {
            character
        } else {
            '?'
        });
    }
    card.push('\'');
    card
}
