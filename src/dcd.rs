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
