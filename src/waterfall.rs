use crate::engine::{Monitor, SPECTRUM_BINS};
use ax25sound::config::Settings;
use std::time::{Duration, Instant};

pub const ROWS: usize = 140;
const ROW_BYTES: usize = SPECTRUM_BINS * 4;

pub struct Waterfall {
    pixels: Vec<u8>,
    first_row: usize,
    sequence: u64,
    last_update: Option<Instant>,
}

impl Waterfall {
    pub fn new() -> Self {
        Self {
            pixels: [0, 0, 0, 255].repeat(SPECTRUM_BINS * ROWS),
            first_row: 0,
            sequence: 0,
            last_update: None,
        }
    }

    pub fn clear(&mut self, sequence: u64) {
        for pixel in self.pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[0, 0, 0, 255]);
        }
        self.first_row = 0;
        self.sequence = sequence;
        self.last_update = None;
    }

    pub fn update(
        &mut self,
        settings: &Settings,
        monitor: &Monitor,
        floor: f32,
        now: Instant,
    ) -> bool {
        if !settings.waterfall_enabled
            || monitor.rx_bandpass != settings.rx_bandpass
            || monitor.spectrum_filter != settings.rx_bandpass
            || monitor.spectrum_sequence == self.sequence
            || self.last_update.is_some_and(|last| {
                now.duration_since(last) < Duration::from_millis(settings.waterfall_refresh_ms)
            })
        {
            return false;
        }
        self.first_row = (self.first_row + ROWS - 1) % ROWS;
        let row = &mut self.pixels[self.first_row * ROW_BYTES..(self.first_row + 1) * ROW_BYTES];
        for (pixel, db) in row.as_chunks_mut::<4>().0.iter_mut().zip(&monitor.spectrum) {
            pixel.copy_from_slice(&color(((*db - floor) / 65.0).clamp(0.0, 1.0)));
        }
        self.sequence = monitor.spectrum_sequence;
        self.last_update = Some(now);
        true
    }

    pub fn rgba(&self) -> Vec<u8> {
        let split = self.first_row * ROW_BYTES;
        let mut pixels = Vec::with_capacity(self.pixels.len());
        pixels.extend_from_slice(&self.pixels[split..]);
        pixels.extend_from_slice(&self.pixels[..split]);
        pixels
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
