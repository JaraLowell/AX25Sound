use crate::engine::{Monitor, SPECTRUM_BINS};
use ax25sound::config::Settings;
use iced::{Color, widget::image};
use std::ops::Range;

pub const ROWS: usize = 140;
const STRIP_ROWS: usize = 10;
const ROW_BYTES: usize = SPECTRUM_BINS * 4;
const BACKGROUND: [u8; 4] = [5, 10, 20, 255];
pub const PLOT_BACKGROUND: Color = Color::from_rgb8(BACKGROUND[0], BACKGROUND[1], BACKGROUND[2]);

pub struct Waterfall {
    pixels: Vec<u8>,
    strips: [Option<image::Handle>; ROWS / STRIP_ROWS],
    split_strips: [Option<image::Handle>; 2],
    first_row: usize,
    sequence: u64,
}

impl Waterfall {
    pub fn new() -> Self {
        Self {
            pixels: BACKGROUND.repeat(SPECTRUM_BINS * ROWS),
            strips: Default::default(),
            split_strips: Default::default(),
            first_row: 0,
            sequence: 0,
        }
    }

    pub fn clear(&mut self, sequence: u64) {
        for pixel in self.pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&BACKGROUND);
        }
        self.strips.fill(None);
        self.split_strips.fill(None);
        self.first_row = 0;
        self.sequence = sequence;
    }

    pub fn update(&mut self, settings: &Settings, monitor: &Monitor, floor: f32) {
        if !settings.waterfall_enabled
            || monitor.rx_bandpass != settings.rx_bandpass
            || monitor.spectrum_filter != settings.rx_bandpass
            || monitor.spectrum_sequence == self.sequence
        {
            return;
        }
        self.first_row = (self.first_row + ROWS - 1) % ROWS;
        let row = &mut self.pixels[self.first_row * ROW_BYTES..(self.first_row + 1) * ROW_BYTES];
        for (pixel, db) in row.as_chunks_mut::<4>().0.iter_mut().zip(&monitor.spectrum) {
            pixel.copy_from_slice(&color(((*db - floor) / 65.0).clamp(0.0, 1.0)));
        }
        self.sequence = monitor.spectrum_sequence;

        let index = self.first_row / STRIP_ROWS;
        let bytes = STRIP_ROWS * ROW_BYTES;
        self.strips[index] = Some(image::Handle::from_rgba(
            SPECTRUM_BINS as u32,
            STRIP_ROWS as u32,
            self.pixels[index * bytes..(index + 1) * bytes].to_vec(),
        ));
        let split = self.first_row % STRIP_ROWS;
        if split == 0 {
            self.split_strips.fill(None);
        } else {
            // Cropped image widgets can leak outside their bounds in the software renderer.
            let start = index * bytes;
            let middle = start + split * ROW_BYTES;
            let end = start + bytes;
            self.split_strips = [
                Some(image::Handle::from_rgba(
                    SPECTRUM_BINS as u32,
                    (STRIP_ROWS - split) as u32,
                    self.pixels[middle..end].to_vec(),
                )),
                Some(image::Handle::from_rgba(
                    SPECTRUM_BINS as u32,
                    split as u32,
                    self.pixels[start..middle].to_vec(),
                )),
            ];
        }
    }

    pub fn has_history(&self) -> bool {
        self.strips.iter().any(Option::is_some)
    }

    pub fn visible_strips(&self) -> impl Iterator<Item = (Option<&image::Handle>, Range<usize>)> {
        let mut age = 0;
        std::iter::from_fn(move || {
            if age == ROWS {
                return None;
            }
            // The ring can split the newest strip between the top and bottom of the view.
            let row = (self.first_row + age) % ROWS;
            let start = row % STRIP_ROWS;
            let count = (STRIP_ROWS - start).min(ROWS - age);
            age += count;
            let strip = if start != 0 {
                self.split_strips[0].as_ref()
            } else if count < STRIP_ROWS {
                self.split_strips[1].as_ref()
            } else {
                self.strips[row / STRIP_ROWS].as_ref()
            };
            Some((strip, 0..count))
        })
    }
}

fn color(level: f32) -> [u8; 4] {
    let stops: [[f32; 3]; 5] = [
        [5.0, 10.0, 20.0],
        [15.0, 40.0, 105.0],
        [0.0, 170.0, 190.0],
        [230.0, 190.0, 40.0],
        [255.0, 250.0, 230.0],
    ];
    let position = level * 3.999;
    let index = position as usize;
    let fraction = position.fract();
    let channel = |i| (stops[index][i] * (1.0 - fraction) + stops[index + 1][i] * fraction) as u8;
    [channel(0), channel(1), channel(2), 255]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ax25sound::config::RxFilter;

    fn visible_rows(waterfall: &Waterfall) -> Vec<[u8; 4]> {
        waterfall
            .visible_strips()
            .flat_map(|(strip, rows)| {
                rows.map(move |row| match strip {
                    Some(image::Handle::Rgba { pixels, .. }) => {
                        pixels[row * ROW_BYTES..][..4].try_into().unwrap()
                    }
                    None => BACKGROUND,
                    _ => panic!("expected an RGBA strip"),
                })
            })
            .collect()
    }

    #[test]
    fn waterfall_scrolls_across_strip_edges_and_ring_wraps() {
        let settings = Settings::default();
        let mut monitor = Monitor::default();
        let mut waterfall = Waterfall::new();
        let mut expected = vec![BACKGROUND; ROWS];
        for sequence in 1..=(2 * ROWS + 3) as u64 {
            monitor.spectrum_sequence = sequence;
            let level = (sequence % 127 + 1) as f32 / 128.0;
            monitor.spectrum.fill(level * 65.0);
            let level = monitor.spectrum[0] / 65.0;
            let previous_ids = waterfall
                .strips
                .each_ref()
                .map(|strip| strip.as_ref().map(image::Handle::id));

            waterfall.update(&settings, &monitor, 0.0);

            expected.pop();
            expected.insert(0, color(level));
            assert_eq!(visible_rows(&waterfall), expected);
            let changed = waterfall
                .strips
                .iter()
                .zip(previous_ids)
                .filter(|(strip, id)| strip.as_ref().map(image::Handle::id) != *id)
                .count();
            assert_eq!(changed, 1);
        }
    }

    #[test]
    fn waterfall_ignores_stale_spectra_after_clear_or_filter_change() {
        let mut settings = Settings::default();
        let mut monitor = Monitor {
            spectrum_sequence: 1,
            spectrum: vec![0.0; SPECTRUM_BINS],
            ..Monitor::default()
        };
        let mut waterfall = Waterfall::new();
        waterfall.update(&settings, &monitor, -65.0);
        assert!(waterfall.has_history());

        settings.rx_bandpass = RxFilter::Bandpass;
        monitor.rx_bandpass = settings.rx_bandpass;
        waterfall.clear(monitor.spectrum_sequence);
        monitor.spectrum_sequence += 1;
        waterfall.update(&settings, &monitor, -65.0);
        monitor.spectrum_filter = settings.rx_bandpass;
        settings.waterfall_enabled = false;
        waterfall.update(&settings, &monitor, -65.0);
        assert!(!waterfall.has_history());

        settings.waterfall_enabled = true;
        waterfall.update(&settings, &monitor, -65.0);
        waterfall.update(&settings, &monitor, -65.0);
        let rows = visible_rows(&waterfall);
        assert_eq!(rows[0], color(1.0));
        assert!(rows[1..].iter().all(|row| *row == BACKGROUND));
    }
}
