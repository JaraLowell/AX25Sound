use crate::{config::Speed, modem::ToneDetector};
use anyhow::Result;
use std::{collections::VecDeque, f64::consts::TAU};

struct Transition {
    time: u64,
    good: bool,
    tone: usize,
    phase: (f64, f64),
}

pub struct DcdDetector {
    tones: ToneDetector,
    samples_per_symbol: f64,
    window_samples: u64,
    sample_index: u64,
    tone: Option<bool>,
    last_transition: Option<u64>,
    transitions: VecDeque<Transition>,
    good_transitions: usize,
    phase_sum: [(f64, f64); 2],
    phase_count: [usize; 2],
    coherence: f64,
    smoothing: f64,
    pub quality: f32,
}

impl DcdDetector {
    pub fn new(speed: Speed, sample_rate: u32) -> Self {
        let samples_per_symbol = f64::from(sample_rate) / f64::from(speed.baud());
        Self {
            tones: ToneDetector::new(speed, sample_rate),
            samples_per_symbol,
            window_samples: (samples_per_symbol * 24.0).ceil() as u64,
            sample_index: 0,
            tone: None,
            last_transition: None,
            transitions: VecDeque::new(),
            good_transitions: 0,
            phase_sum: [(0.0, 0.0); 2],
            phase_count: [0; 2],
            coherence: 0.0,
            smoothing: 1.0 - (-1.0 / (samples_per_symbol * 4.0)).exp(),
            quality: 0.0,
        }
    }

    pub fn set_tone_offset(&mut self, offset_hz: f32) -> Result<()> {
        self.tones.set_tone_offset(offset_hz)
    }

    pub fn push(&mut self, sample: f32) -> f32 {
        self.sample_index += 1;
        let energy = self.tones.push(f64::from(sample));
        self.coherence += self.smoothing * (energy.coherence - self.coherence);
        let tone = match self.tone {
            Some(true) => energy.mark * 1.5 >= energy.space,
            Some(false) => energy.mark >= energy.space * 1.5,
            None => energy.mark >= energy.space,
        };
        if self.tone.is_some_and(|previous| previous != tone) {
            if let Some(previous) = self.last_transition {
                let symbols = (self.sample_index - previous) as f64 / self.samples_per_symbol;
                // NRZI flags have seven-symbol gaps; allow eight for damaged data/IL2P.
                let good =
                    (0.6..=8.4).contains(&symbols) && (symbols - symbols.round()).abs() <= 0.4;
                let phase = (TAU * self.sample_index as f64 / self.samples_per_symbol).sin_cos();
                let direction = usize::from(tone);
                self.phase_sum[direction].0 += phase.0;
                self.phase_sum[direction].1 += phase.1;
                self.phase_count[direction] += 1;
                self.transitions.push_back(Transition {
                    time: self.sample_index,
                    good,
                    tone: direction,
                    phase,
                });
                self.good_transitions += usize::from(good);
            }
            self.last_transition = Some(self.sample_index);
        }
        self.tone = Some(tone);
        while self
            .transitions
            .front()
            .is_some_and(|event| self.sample_index - event.time >= self.window_samples)
        {
            let event = self.transitions.pop_front().expect("front checked");
            self.good_transitions -= usize::from(event.good);
            self.phase_sum[event.tone].0 -= event.phase.0;
            self.phase_sum[event.tone].1 -= event.phase.1;
            self.phase_count[event.tone] -= 1;
        }
        // A stationary tone is not packet activity, even if its coherence is high.
        self.quality = if self.good_transitions >= 3
            && self.phase_count.iter().all(|count| *count >= 2)
            && self.last_transition.is_some_and(|time| {
                (self.sample_index - time) as f64 <= 8.5 * self.samples_per_symbol
            }) {
            // Separate directions tolerate unequal mark/space amplitudes shifting the crossings.
            let clock_coherence: f64 = self
                .phase_sum
                .iter()
                .zip(self.phase_count)
                .map(|(&(sin, cos), count)| {
                    ((sin * sin + cos * cos) / (count as f64).powi(2)).clamp(0.0, 1.0)
                })
                .product();
            (100.0 * self.coherence * self.good_transitions as f64 / self.transitions.len() as f64
                * clock_coherence) as f32
        } else {
            0.0
        };
        self.quality
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{Settings, TxFormat},
        modem::{Demodulator, modulate_packet},
    };
    use std::f64::consts::TAU;

    fn noise(seed: &mut u32) -> f32 {
        *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (*seed as f64 / f64::from(u32::MAX) * 2.0 - 1.0) as f32
    }

    #[test]
    fn louder_hiss_silence_dc_and_stationary_tones_do_not_assert_dcd() {
        for rate in [8000, 44_100, 48_000, 96_000, 192_000] {
            for speed in [Speed::Vhf1200, Speed::Hf300] {
                let mut detector = DcdDetector::new(speed, rate);
                for _ in 0..rate / 4 {
                    assert_eq!(detector.push(0.0), 0.0);
                }
                let mut seed = 41;
                let mut low = 0.0;
                let mut high = 0.0;
                for i in 0..rate * 3 {
                    let white = noise(&mut seed) * 0.7;
                    low += (1.0 - (-TAU * 3000.0 / f64::from(rate)).exp()) as f32 * (white - low);
                    high += (1.0 - (-TAU * 400.0 / f64::from(rate)).exp()) as f32 * (low - high);
                    let sample = if i < rate { white } else { low - high };
                    let quality = detector.push(sample);
                    if i > rate / 4 {
                        assert!(quality < 30.0, "{speed:?} {rate}: noise quality {quality}");
                    }
                }
                for frequency in [0.0, speed.tones().0, speed.tones().1, 1000.0, 2900.0] {
                    let mut detector = DcdDetector::new(speed, rate);
                    for i in 0..rate / 4 {
                        let sample = 0.4 * (TAU * frequency * f64::from(i) / f64::from(rate)).sin();
                        assert!(detector.push(sample as f32 + 0.1) < 30.0);
                    }
                }
            }
        }
    }

    #[test]
    fn quieter_packets_assert_early_at_both_speeds_rates_and_formats() {
        let frame: Vec<_> = (0..96).map(|i| (i * 73 + 11) as u8).collect();
        for rate in [8000, 44_100, 48_000, 96_000, 192_000] {
            for speed in [Speed::Vhf1200, Speed::Hf300] {
                for format in [TxFormat::Ax25, TxFormat::Il2pCrc] {
                    let settings = Settings {
                        speed,
                        tx_format: format,
                        ..Settings::default()
                    };
                    let samples = modulate_packet(&frame, &settings, rate).unwrap();
                    for gain in [0.01, 0.1, 1.0] {
                        let mut detector = DcdDetector::new(speed, rate);
                        let mut seed = 19;
                        for _ in 0..rate / 4 {
                            detector.push(noise(&mut seed) * 0.7);
                        }
                        let mut first_busy = None;
                        let mut busy = 0;
                        for (i, &sample) in samples.iter().enumerate() {
                            if detector.push(sample * gain) >= 30.0 {
                                first_busy.get_or_insert(i);
                                busy += 1;
                            }
                        }
                        assert!(
                            first_busy.is_some_and(|i| i < rate as usize / 10),
                            "{speed:?} {format:?} {rate} gain {gain}: first busy {first_busy:?}"
                        );
                        assert!(
                            busy as f32 / samples.len() as f32 > 0.85,
                            "{speed:?} {format:?} {rate} gain {gain}: busy {busy}/{}",
                            samples.len()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn shifted_unframed_and_damaged_tones_are_busy_without_a_decodable_packet() {
        for rate in [8000, 44_100, 48_000] {
            for (speed, offset) in [
                (Speed::Vhf1200, 0.0),
                (Speed::Hf300, -90.0),
                (Speed::Hf300, 90.0),
            ] {
                let mut detector = DcdDetector::new(speed, rate);
                detector.set_tone_offset(offset as f32).unwrap();
                let mut demod = Demodulator::new(speed, rate);
                demod.set_tone_offset(offset as f32).unwrap();
                let mut phase = 0.0_f64;
                let mut seed = 17;
                let mut busy = 0;
                let mut decoded = 0;
                for i in 0..rate {
                    let symbol = u64::from(i) * u64::from(speed.baud()) / u64::from(rate);
                    let mark = symbol % 11 < 5;
                    let frequency = if mark {
                        speed.tones().0
                    } else {
                        speed.tones().1
                    } + offset;
                    phase = (phase + TAU * frequency / f64::from(rate)) % TAU;
                    let amplitude = if mark { 0.05 } else { 0.15 };
                    let sample = phase.sin() as f32 * amplitude + noise(&mut seed) * 0.015;
                    busy += usize::from(detector.push(sample) >= 30.0);
                    decoded += usize::from(demod.push(sample).is_some());
                }
                assert_eq!(decoded, 0);
                assert!(busy as f32 / rate as f32 > 0.85, "{speed:?} {rate}: {busy}");
            }
        }
    }
}
