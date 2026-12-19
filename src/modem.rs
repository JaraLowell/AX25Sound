use crate::{
    config::{RxFilter, Settings, Speed, TxFormat},
    il2p,
};
use anyhow::{Result, bail};
use std::f64::consts::TAU;

pub const MAX_FRAME: usize = 2048;
const FLAG: u8 = 0x7e;

pub fn fcs(data: &[u8]) -> u16 {
    let mut crc = 0xffffu16;
    for &byte in data {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0x8408 } else { 0 };
        }
    }
    !crc
}

fn byte_bits(byte: u8) -> impl Iterator<Item = bool> {
    (0..8).map(move |bit| byte & (1 << bit) != 0)
}

pub fn frame_bits(frame: &[u8], preamble_flags: usize, tail_flags: usize) -> Vec<bool> {
    let mut bits = Vec::new();
    for _ in 0..preamble_flags.max(1) {
        bits.extend(byte_bits(FLAG));
    }
    let mut ones = 0;
    for byte in frame.iter().copied().chain(fcs(frame).to_le_bytes()) {
        for bit in byte_bits(byte) {
            bits.push(bit);
            ones = if bit { ones + 1 } else { 0 };
            if ones == 5 {
                bits.push(false);
                ones = 0;
            }
        }
    }
    for _ in 0..tail_flags.max(1) {
        bits.extend(byte_bits(FLAG));
    }
    bits
}

pub fn modulate(
    frame: &[u8],
    speed: Speed,
    sample_rate: u32,
    delay_ms: u32,
    tail_ms: u32,
    level: f32,
) -> Vec<f32> {
    let flags = |ms: u32| (u64::from(ms) * u64::from(speed.baud())).div_ceil(8000) as usize;
    let bits = frame_bits(frame, flags(delay_ms), flags(tail_ms));
    modulate_bits(bits, true, speed, sample_rate, level)
}

pub fn modulate_packet(frame: &[u8], settings: &Settings, sample_rate: u32) -> Result<Vec<f32>> {
    if settings.tx_format == TxFormat::Ax25 {
        return Ok(modulate(
            frame,
            settings.speed,
            sample_rate,
            settings.tx_delay_ms,
            settings.tx_tail_ms,
            settings.tx_level,
        ));
    }
    let encoded = il2p::encode(frame)?;
    let bytes_for = |ms| (u64::from(ms) * u64::from(settings.speed.baud())).div_ceil(8000) as usize;
    let mut wire = vec![0x55; bytes_for(settings.tx_delay_ms).max(1)];
    wire.extend(encoded);
    wire.extend(std::iter::repeat_n(
        0x55,
        bytes_for(settings.tx_tail_ms).max(1),
    ));
    let bits = wire
        .into_iter()
        .flat_map(|byte| (0..8).rev().map(move |bit| byte & (1 << bit) != 0))
        .collect();
    Ok(modulate_bits(
        bits,
        false,
        settings.speed,
        sample_rate,
        settings.tx_level,
    ))
}

fn modulate_bits(
    bits: Vec<bool>,
    nrzi: bool,
    speed: Speed,
    sample_rate: u32,
    level: f32,
) -> Vec<f32> {
    let (mark, space) = speed.tones();
    let mut tone = true;
    let mut phase: f64 = 0.0;
    let mut sample_index = 0u64;
    let mut samples = Vec::with_capacity(
        (bits.len() as u64 * u64::from(sample_rate) / u64::from(speed.baud())) as usize,
    );
    for (index, bit) in bits.into_iter().enumerate() {
        if nrzi && !bit {
            tone = !tone;
        } else if !nrzi {
            tone = bit;
        }
        let end = (index as u64 + 1) * u64::from(sample_rate) / u64::from(speed.baud());
        let step = TAU * (if tone { mark } else { space }) / f64::from(sample_rate);
        while sample_index < end {
            samples.push(phase.sin() as f32 * level);
            phase = (phase + step) % TAU;
            sample_index += 1;
        }
    }
    samples
}

#[derive(Default)]
pub struct HdlcDecoder {
    shift: u8,
    bits: Vec<bool>,
    in_frame: bool,
    ones: usize,
    pub bad_fcs: u64,
    repair_enabled: bool,
    last_repaired: bool,
}

impl HdlcDecoder {
    pub fn push(&mut self, bit: bool) -> Option<Vec<u8>> {
        self.shift = (self.shift >> 1) | if bit { 0x80 } else { 0 };
        self.ones = if bit { self.ones + 1 } else { 0 };
        if self.in_frame {
            self.bits.push(bit);
        }
        if self.shift == FLAG {
            let frame = if self.in_frame && self.bits.len() > 8 {
                self.decode(self.bits.len() - 8)
            } else {
                None
            };
            self.bits.clear();
            self.in_frame = true;
            return frame;
        }
        if self.ones >= 7 || self.bits.len() > (MAX_FRAME + 2) * 10 + 8 {
            self.bits.clear();
            self.in_frame = false;
        }
        None
    }

    fn decode(&mut self, length: usize) -> Option<Vec<u8>> {
        self.last_repaired = false;
        let bits = &self.bits[..length];
        match decode_hdlc(bits, None) {
            Ok(frame) => return Some(frame),
            Err(FrameError::Fcs) => self.bad_fcs += 1,
            Err(FrameError::Framing) => {}
        }
        if self.repair_enabled
            && let Some(frame) = repair_single_symbol(bits)
        {
            self.last_repaired = true;
            return Some(frame);
        }
        None
    }
}

#[derive(Clone, Copy)]
enum RawFlip {
    OpeningSeed,
    Symbol(usize),
}

impl RawFlip {
    fn changes(self, index: usize) -> bool {
        match self {
            Self::OpeningSeed => index == 0,
            // A raw NRZI symbol influences its own decoded bit and the next one.
            Self::Symbol(position) => index == position || index == position + 1,
        }
    }
}

#[derive(Debug)]
enum FrameError {
    Framing,
    Fcs,
}

fn unstuff_step(ones: usize, bit: bool) -> Option<(usize, bool)> {
    if ones == 5 {
        (!bit).then_some((0, false))
    } else {
        Some((if bit { ones + 1 } else { 0 }, true))
    }
}

fn decode_hdlc(bits: &[bool], flip: Option<RawFlip>) -> Result<Vec<u8>, FrameError> {
    let mut frame = Vec::new();
    let (mut ones, mut count, mut byte) = (0, 0, 0u8);
    for (index, &received) in bits.iter().enumerate() {
        let bit = received ^ flip.is_some_and(|change| change.changes(index));
        let (next_ones, data) = unstuff_step(ones, bit).ok_or(FrameError::Framing)?;
        ones = next_ones;
        if !data {
            continue;
        }
        byte |= u8::from(bit) << count;
        count += 1;
        if count == 8 {
            frame.push(byte);
            count = 0;
            byte = 0;
        }
    }
    if count != 0 || frame.len() < 3 || frame.len() > MAX_FRAME + 2 {
        return Err(FrameError::Framing);
    }
    let payload_len = frame.len() - 2;
    if fcs(&frame[..payload_len])
        != u16::from_le_bytes([frame[payload_len], frame[payload_len + 1]])
    {
        return Err(FrameError::Fcs);
    }
    frame.truncate(payload_len);
    Ok(frame)
}

pub fn ax25_addresses(frame: &[u8]) -> Option<&[[u8; 7]]> {
    parse_ax25_addresses(frame, false)
}

pub fn ax25_addresses_with_empty_destination(frame: &[u8]) -> Option<&[[u8; 7]]> {
    parse_ax25_addresses(frame, true)
}

fn parse_ax25_addresses(frame: &[u8], allow_empty_destination: bool) -> Option<&[[u8; 7]]> {
    let end = frame.iter().position(|byte| byte & 1 != 0).map(|i| i + 1)?;
    if !(14..=70).contains(&end) || end % 7 != 0 || frame.len() <= end {
        return None;
    }
    let addresses = frame[..end].as_chunks::<7>().0;
    addresses
        .iter()
        .enumerate()
        .all(|(index, address)| {
            if allow_empty_destination && index == 0 && address[..6].iter().all(|&b| b == b' ' << 1)
            {
                return true;
            }
            address[..6].iter().enumerate().all(|(i, byte)| {
                let ch = byte >> 1;
                ch.is_ascii_uppercase() || ch.is_ascii_digit() || (i != 0 && ch == b' ')
            })
        })
        .then_some(addresses)
}

#[derive(Clone, Copy)]
struct RepairPrefix {
    ones: usize,
    crc: u16,
    data_bits: usize,
}

impl RepairPrefix {
    fn push(self, bit: bool) -> Option<Self> {
        let (ones, data) = unstuff_step(self.ones, bit)?;
        let crc = if data {
            (self.crc >> 1)
                ^ if (self.crc ^ u16::from(bit)) & 1 != 0 {
                    0x8408
                } else {
                    0
                }
        } else {
            self.crc
        };
        Some(Self {
            ones,
            crc,
            data_bits: self.data_bits + usize::from(data),
        })
    }

    fn joins(self, suffix: Option<RepairSuffix>) -> bool {
        suffix.is_some_and(|suffix| {
            let bits = self.data_bits + suffix.data_bits;
            self.crc == suffix.required_crc
                && ((15 + 2) * 8..=(MAX_FRAME + 2) * 8).contains(&bits)
                && bits & 7 == 0
        })
    }
}

#[derive(Clone, Copy)]
struct RepairSuffix {
    required_crc: u16,
    data_bits: usize,
}

fn repair_single_symbol(bits: &[bool]) -> Option<Vec<u8>> {
    if bits.len() < (15 + 2) * 8 {
        return None;
    }
    // Work backwards through all six stuffing states. This filters candidates by
    // CRC without decoding the entire frame once for every possible symbol flip.
    let mut suffixes = vec![[None; 6]; bits.len() + 1];
    suffixes[bits.len()] = [Some(RepairSuffix {
        required_crc: 0xf0b8, // X.25 residue including the received FCS, before final complement.
        data_bits: 0,
    }); 6];
    for index in (0..bits.len()).rev() {
        for ones in 0..6 {
            if let Some((next_ones, data)) = unstuff_step(ones, bits[index])
                && let Some(mut suffix) = suffixes[index + 1][next_ones]
            {
                if data {
                    let feedback = suffix.required_crc >> 15;
                    suffix.required_crc = ((suffix.required_crc ^ (feedback * 0x8408)) << 1)
                        | (feedback ^ u16::from(bits[index]));
                    suffix.data_bits += 1;
                }
                suffixes[index][ones] = Some(suffix);
            }
        }
    }
    let mut prefix = RepairPrefix {
        ones: 0,
        crc: 0xffff,
        data_bits: 0,
    };
    let validate = |change| {
        decode_hdlc(bits, Some(change))
            .ok()
            .filter(|frame| ax25_addresses(frame).is_some())
    };
    if let Some(changed) = prefix.push(!bits[0])
        && changed.joins(suffixes[1][changed.ones])
        && let Some(frame) = validate(RawFlip::OpeningSeed)
    {
        return Some(frame);
    }
    for index in 0..bits.len() {
        let end = (index + 2).min(bits.len());
        let changed = prefix.push(!bits[index]).and_then(|state| {
            if index + 1 < bits.len() {
                state.push(!bits[index + 1])
            } else {
                Some(state)
            }
        });
        if let Some(changed) = changed
            && changed.joins(suffixes[end][changed.ones])
            && let Some(frame) = validate(RawFlip::Symbol(index))
        {
            return Some(frame);
        }
        prefix = prefix.push(bits[index])?;
    }
    None
}

pub struct Demodulator {
    speed: Speed,
    sample_rate: u32,
    tones: ToneDetector,
    clock_step: f64,
    rx_bandpass: RxBandpass,
    rx_filter: RxFilter,
    slicers: Vec<Slicer>,
    diversity: Option<AfskDiversity>,
    fir_receiver: Option<FirReceiver>,
    sample_index: u64,
    dedup_samples: u64,
    last_frame: Vec<u8>,
    last_frame_at: u64,
    pub stats: DecodeStats,
    pub last_format: TxFormat,
    pub last_repaired: bool,
    pub last_filtered_sample: f32,
}

pub(crate) struct ToneEnergy {
    pub mark: f64,
    pub space: f64,
    pub coherence: f64,
}

pub(crate) struct ToneDetector {
    speed: Speed,
    sample_rate: u32,
    oscillators: [(f64, f64); 2],
    steps: [(f64, f64); 2],
    history: Vec<[f64; 5]>,
    sum: [f64; 5],
    cursor: usize,
    dc: f64,
}

impl ToneDetector {
    pub fn new(speed: Speed, sample_rate: u32) -> Self {
        Self::with_window(speed, sample_rate, (sample_rate / speed.baud()) as usize)
    }

    fn with_window(speed: Speed, sample_rate: u32, window: usize) -> Self {
        let (mark, space) = speed.tones();
        Self {
            speed,
            sample_rate,
            oscillators: [(1.0, 0.0); 2],
            steps: tone_steps(mark, space, sample_rate),
            history: vec![[0.0; 5]; window],
            sum: [0.0; 5],
            cursor: 0,
            dc: 0.0,
        }
    }

    pub fn set_tone_offset(&mut self, offset_hz: f32) -> Result<()> {
        if !offset_hz.is_finite() || !(-100.0..=100.0).contains(&offset_hz) {
            bail!("AFSK tone offset must be finite and between -100 and 100 Hz");
        }
        if self.speed != Speed::Afsk300 && offset_hz != 0.0 {
            bail!("Automatic tone offset is only supported at 300 baud");
        }
        let (mark, space) = self.speed.tones();
        self.steps = tone_steps(
            mark + f64::from(offset_hz),
            space + f64::from(offset_hz),
            self.sample_rate,
        );
        Ok(())
    }

    pub fn push(&mut self, sample: f64) -> ToneEnergy {
        self.dc += 0.001 * (sample - self.dc);
        let sample = sample - self.dc;
        let mut mixed = [0.0; 5];
        for i in 0..2 {
            let (cos, sin) = self.oscillators[i];
            mixed[2 * i] = sample * cos;
            mixed[2 * i + 1] = sample * sin;
            let (c, s) = self.steps[i];
            self.oscillators[i] = (cos * c - sin * s, sin * c + cos * s);
        }
        mixed[4] = sample * sample;
        for (i, value) in mixed.iter().enumerate() {
            self.sum[i] += value - self.history[self.cursor][i];
        }
        self.history[self.cursor] = mixed;
        self.cursor = (self.cursor + 1) % self.history.len();
        let mark = self.sum[0].powi(2) + self.sum[1].powi(2);
        let space = self.sum[2].powi(2) + self.sum[3].powi(2);
        let reference = self.sum[4].max(0.0) * self.history.len() as f64 / 2.0;
        ToneEnergy {
            mark,
            space,
            coherence: if reference > 1e-12 {
                (mark.max(space) / reference).clamp(0.0, 1.0)
            } else {
                0.0
            },
        }
    }
}

struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    delay: [f64; 2],
}

impl Biquad {
    fn new(cutoff: f64, sample_rate: u32, high_pass: bool) -> Self {
        Self::with_q(
            cutoff,
            sample_rate,
            high_pass,
            std::f64::consts::FRAC_1_SQRT_2,
        )
    }

    fn with_q(cutoff: f64, sample_rate: u32, high_pass: bool, q: f64) -> Self {
        let omega = TAU * cutoff / f64::from(sample_rate);
        let cosine = omega.cos();
        let alpha = omega.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        let b = if high_pass {
            [(1.0 + cosine) / 2.0, -(1.0 + cosine), (1.0 + cosine) / 2.0]
        } else {
            [(1.0 - cosine) / 2.0, 1.0 - cosine, (1.0 - cosine) / 2.0]
        };
        Self {
            b: b.map(|value| value / a0),
            a: [-2.0 * cosine / a0, (1.0 - alpha) / a0],
            delay: [0.0; 2],
        }
    }

    fn push(&mut self, sample: f64) -> f64 {
        let output = self.b[0] * sample + self.delay[0];
        self.delay[0] = self.b[1] * sample - self.a[0] * output + self.delay[1];
        self.delay[1] = self.b[2] * sample - self.a[1] * output;
        output
    }

    fn gain(&self, frequency: f64, sample_rate: u32) -> f64 {
        let w = TAU * frequency / f64::from(sample_rate);
        let (s, c) = w.sin_cos();
        let (s2, c2) = (2.0 * w).sin_cos();
        let magnitude = |coeff: [f64; 3]| {
            (coeff[0] + coeff[1] * c + coeff[2] * c2).hypot(coeff[1] * s + coeff[2] * s2)
        };
        magnitude(self.b) / magnitude([1.0, self.a[0], self.a[1]])
    }
}

struct RxBandpass {
    high_pass: Biquad,
    low_pass: Biquad,
    extra_high_pass: Biquad,
    extra_low_pass: Biquad,
    sharp: bool,
}

impl RxBandpass {
    fn new(speed: Speed, rate: u32, filter: RxFilter) -> Self {
        let (low, high) = match (speed, filter) {
            (Speed::Afsk1200, RxFilter::Sharp) => (900.0, 2500.0),
            (Speed::Afsk300, RxFilter::Sharp) => (1300.0, 2100.0),
            (Speed::Afsk600, RxFilter::Sharp) => (1300.0, 2100.0),
            (Speed::Afsk2400, RxFilter::Sharp) => (200.0, 5200.0),
            (_, RxFilter::Custom(custom)) => (f64::from(custom.low_hz), f64::from(custom.high_hz)),
            (Speed::Afsk1200, _) => (500.0, 3000.0),
            (Speed::Afsk300, _) => (1200.0, 2200.0),
            (Speed::Afsk600, _) => (1200.0, 2200.0),
            (Speed::Afsk2400, _) => (150.0, 6000.0),
        };
        Self {
            high_pass: Biquad::new(low, rate, true),
            low_pass: Biquad::new(high, rate, false),
            extra_high_pass: Biquad::new(low, rate, true),
            extra_low_pass: Biquad::new(high, rate, false),
            sharp: filter == RxFilter::Sharp
                || matches!(filter, RxFilter::Custom(custom) if custom.sharp),
        }
    }

    fn push(&mut self, sample: f64) -> f64 {
        let sample = self.low_pass.push(self.high_pass.push(sample));
        if self.sharp {
            self.extra_low_pass.push(self.extra_high_pass.push(sample))
        } else {
            sample
        }
    }

    fn gain(&self, frequency: f64, rate: u32) -> f64 {
        let gain = self.high_pass.gain(frequency, rate) * self.low_pass.gain(frequency, rate);
        if self.sharp {
            gain * self.extra_high_pass.gain(frequency, rate)
                * self.extra_low_pass.gain(frequency, rate)
        } else {
            gain
        }
    }
}

/// Magnitude response of the selected decoder filter, in dB.
pub fn rx_filter_response(filter: RxFilter, speed: Speed, rate: u32, frequency: f64) -> f64 {
    if filter == RxFilter::Off {
        0.0
    } else {
        20.0 * RxBandpass::new(speed, rate, filter)
            .gain(frequency, rate)
            .max(1e-8)
            .log10()
    }
}

#[derive(Clone, Default)]
pub struct DecodeStats {
    pub bad_fcs: u64,
    pub il2p_frames: u64,
    pub corrected_frames: u64,
    pub corrected_symbols: u64,
    pub rejected_il2p: u64,
    pub repaired_frames: u64,
}

struct Slicer {
    bias: f64,
    phase: f64,
    tone: bool,
    previous_symbol: bool,
    hdlc: HdlcDecoder,
    il2p: il2p::Receiver,
    clock_gain: f64,
}

struct AfskDiversity {
    tones: ToneDetector,
    previous_sample: f64,
    previous_difference: f64,
    slicers: [Slicer; 4],
    short_tones: ToneDetector,
    short_slicer: Slicer,
}

impl AfskDiversity {
    fn new(sample_rate: u32) -> Self {
        // A longer, emphasized tone window provides independent decisions in noise.
        let window =
            (u64::from(sample_rate) * 11 / (u64::from(Speed::Afsk1200.baud()) * 8)) as usize;
        Self {
            tones: ToneDetector::with_window(Speed::Afsk1200, sample_rate, window),
            previous_sample: 0.0,
            previous_difference: 0.0,
            slicers: [
                Slicer::new(1.0),
                Slicer::new(1.4),
                Slicer::new(2.0),
                Slicer {
                    clock_gain: 0.07,
                    ..Slicer::new(2.0)
                },
            ],
            short_tones: ToneDetector::new(Speed::Afsk1200, sample_rate),
            short_slicer: Slicer {
                clock_gain: 0.07,
                ..Slicer::new(1.0)
            },
        }
    }

    fn push(&mut self, sample: f64, clock_step: f64) -> Option<Reception> {
        let emphasized = sample - self.previous_sample;
        self.previous_sample = sample;
        let second_difference = emphasized - self.previous_difference;
        self.previous_difference = emphasized;
        let energy = self.tones.push(emphasized);
        let mut candidate = None;
        for slicer in &mut self.slicers {
            if let Some(frame) = slicer.push(energy.mark, energy.space, clock_step)
                && candidate
                    .as_ref()
                    .is_none_or(|previous: &Reception| previous.repaired && !frame.repaired)
            {
                candidate = Some(frame);
            }
        }
        let energy = self.short_tones.push(second_difference);
        if let Some(frame) = self
            .short_slicer
            .push(energy.mark, energy.space, clock_step)
            && candidate
                .as_ref()
                .is_none_or(|previous| previous.repaired && !frame.repaired)
        {
            candidate = Some(frame);
        }
        candidate
    }
}

struct FirReceiver {
    anti_alias: [Biquad; 2],
    decimation: u32,
    pending: u32,
    coefficients: Vec<f64>,
    history: Vec<f64>,
    cursor: usize,
    tones: [ToneDetector; 2],
    previous: [f64; 2],
    slicers: [Slicer; 2],
    clock_step: f64,
}

impl FirReceiver {
    fn new(sample_rate: u32) -> Self {
        let mut decimation = (sample_rate / 11025).max(1);
        while !sample_rate.is_multiple_of(decimation) {
            decimation -= 1;
        }
        let rate = sample_rate / decimation;
        let taps = (u64::from(rate) * 256 / 11025) as usize;
        let center = (taps - 1) as f64 / 2.0;
        let mut coefficients: Vec<_> = (0..taps)
            .map(|i| {
                let offset = i as f64 - center;
                let low_pass = |hz: f64| {
                    if offset == 0.0 {
                        2.0 * hz / f64::from(rate)
                    } else {
                        (TAU * hz * offset / f64::from(rate)).sin()
                            / (std::f64::consts::PI * offset)
                    }
                };
                let window = 0.54 - 0.46 * (TAU * i as f64 / (taps - 1) as f64).cos();
                (low_pass(2400.0) - low_pass(1000.0)) * window
            })
            .collect();
        let gain: f64 = coefficients
            .iter()
            .enumerate()
            .map(|(i, value)| value * (TAU * 1700.0 * (i as f64 - center) / f64::from(rate)).cos())
            .sum();
        for value in &mut coefficients {
            *value /= gain;
        }
        Self {
            anti_alias: [
                Biquad::with_q(3000.0, sample_rate, false, 0.541196100146197),
                Biquad::with_q(3000.0, sample_rate, false, 1.306562964876377),
            ],
            decimation,
            pending: decimation - 1,
            coefficients,
            history: vec![0.0; taps],
            cursor: 0,
            tones: std::array::from_fn(|_| {
                ToneDetector::with_window(
                    Speed::Afsk1200,
                    rate,
                    (u64::from(rate) * 11 / 9600) as usize,
                )
            }),
            previous: [0.0; 2],
            slicers: [
                Slicer::new(1.4),
                Slicer {
                    clock_gain: 0.12,
                    ..Slicer::new(2.0)
                },
            ],
            clock_step: 1200.0 / f64::from(rate),
        }
    }

    fn push(&mut self, sample: f64) -> Option<Reception> {
        let sample = self.anti_alias[0].push(sample);
        let sample = self.anti_alias[1].push(sample);
        self.pending += 1;
        if self.pending != self.decimation {
            return None;
        }
        self.pending = 0;
        self.history[self.cursor] = sample;
        self.cursor = (self.cursor + 1) % self.history.len();
        let filtered: f64 = self.history[self.cursor..]
            .iter()
            .chain(&self.history[..self.cursor])
            .zip(&self.coefficients)
            .map(|(sample, coefficient)| sample * coefficient)
            .sum();
        let difference = filtered - self.previous[0];
        let emphasized = difference - self.previous[1];
        self.previous = [filtered, difference];
        let mut candidate = None;
        for ((tones, slicer), sample) in self
            .tones
            .iter_mut()
            .zip(&mut self.slicers)
            .zip([difference, emphasized])
        {
            let energy = tones.push(sample);
            if let Some(frame) = slicer.push(energy.mark, energy.space, self.clock_step)
                && candidate
                    .as_ref()
                    .is_none_or(|previous: &Reception| previous.repaired && !frame.repaired)
            {
                candidate = Some(frame);
            }
        }
        candidate
    }
}

struct Reception {
    bytes: Vec<u8>,
    format: TxFormat,
    symbols: usize,
    crc_bits: usize,
    repaired: bool,
}

impl Slicer {
    fn new(bias: f64) -> Self {
        Self {
            bias,
            phase: 0.0,
            tone: true,
            previous_symbol: true,
            hdlc: HdlcDecoder::default(),
            il2p: il2p::Receiver::default(),
            clock_gain: 0.25,
        }
    }

    fn push(&mut self, mark: f64, space: f64, clock_step: f64) -> Option<Reception> {
        let tone = mark >= space * self.bias;
        if tone != self.tone {
            // The trailing symbol window delays tone transitions by half a symbol.
            self.phase += (0.5 - self.phase) * self.clock_gain;
            self.tone = tone;
        }
        self.phase += clock_step;
        if self.phase < 1.0 {
            return None;
        }
        self.phase -= 1.0;
        let bit = tone == self.previous_symbol;
        self.previous_symbol = tone;
        let ax25 = self.hdlc.push(bit);
        let il2p = self.il2p.push(tone);
        if let Some(decoded) = il2p {
            return Some(Reception {
                bytes: decoded.frame,
                format: TxFormat::Il2pCrc,
                symbols: decoded.corrected_symbols,
                crc_bits: decoded.corrected_crc_bits,
                repaired: false,
            });
        }
        ax25.map(|bytes| Reception {
            bytes,
            format: TxFormat::Ax25,
            symbols: 0,
            crc_bits: 0,
            repaired: self.hdlc.last_repaired,
        })
    }
}

impl Demodulator {
    pub fn new(speed: Speed, sample_rate: u32) -> Self {
        let fir_receiver = (speed == Speed::Afsk1200).then(|| FirReceiver::new(sample_rate));
        let fir_delay = fir_receiver.as_ref().map_or(0, |receiver| {
            receiver.coefficients.len() as u64 * u64::from(receiver.decimation) / 2
        });
        Self {
            speed,
            sample_rate,
            tones: ToneDetector::new(speed, sample_rate),
            clock_step: f64::from(speed.baud()) / f64::from(sample_rate),
            rx_bandpass: RxBandpass::new(speed, sample_rate, RxFilter::Off),
            rx_filter: RxFilter::Off,
            slicers: [1.0, 0.5, 2.0, 0.25, 4.0]
                .into_iter()
                .map(Slicer::new)
                .collect(),
            diversity: (speed == Speed::Afsk1200).then(|| AfskDiversity::new(sample_rate)),
            fir_receiver,
            sample_index: 0,
            // The FIR branch reports the same packet about 12 ms after the direct paths.
            dedup_samples: u64::from(sample_rate) * 4 / u64::from(speed.baud()) + fir_delay,
            last_frame: Vec::new(),
            last_frame_at: 0,
            stats: DecodeStats::default(),
            last_format: TxFormat::Ax25,
            last_repaired: false,
            last_filtered_sample: 0.0,
        }
    }

    pub fn set_bit_repair(&mut self, enabled: bool) {
        for slicer in &mut self.slicers {
            slicer.hdlc.repair_enabled = enabled;
        }
        if let Some(diversity) = &mut self.diversity {
            diversity.short_slicer.hdlc.repair_enabled = enabled;
            for slicer in &mut diversity.slicers {
                slicer.hdlc.repair_enabled = enabled;
            }
        }
        if let Some(receiver) = &mut self.fir_receiver {
            for slicer in &mut receiver.slicers {
                slicer.hdlc.repair_enabled = enabled;
            }
        }
    }

    pub fn set_rx_bandpass(&mut self, enabled: bool) {
        self.set_rx_filter(if enabled {
            RxFilter::Bandpass
        } else {
            RxFilter::Off
        });
    }

    pub fn set_rx_filter(&mut self, filter: RxFilter) {
        if self.rx_filter != filter {
            let steps = self.tones.steps;
            self.rx_filter = filter;
            self.reset(self.speed, self.sample_rate);
            self.tones.steps = steps;
        }
    }

    pub fn set_tone_offset(&mut self, offset_hz: f32) -> Result<()> {
        self.tones.set_tone_offset(offset_hz)
    }

    pub fn reset(&mut self, speed: Speed, sample_rate: u32) {
        let stats = self.stats.clone();
        let repair = self.slicers[0].hdlc.repair_enabled;
        let rx_filter = self.rx_filter;
        *self = Self::new(speed, sample_rate);
        self.rx_filter = rx_filter;
        self.rx_bandpass = RxBandpass::new(speed, sample_rate, rx_filter);
        self.set_bit_repair(repair);
        self.stats = stats;
    }

    fn filter_sample(&mut self, sample: f32) -> f64 {
        let sample = if self.rx_filter != RxFilter::Off {
            self.rx_bandpass.push(f64::from(sample))
        } else {
            f64::from(sample)
        };
        self.last_filtered_sample = sample as f32;
        sample
    }

    pub fn push_filter_only(&mut self, sample: f32) {
        self.filter_sample(sample);
    }

    pub fn push(&mut self, sample: f32) -> Option<Vec<u8>> {
        let sample = self.filter_sample(sample);
        let ToneEnergy { mark, space, .. } = self.tones.push(sample);
        self.sample_index += 1;
        let old_bad_fcs = self.slicers[0].hdlc.bad_fcs;
        let old_rejected = self.slicers[0].il2p.rejected;
        let mut candidate: Option<Reception> = None;
        for slicer in &mut self.slicers {
            if let Some(frame) = slicer.push(mark, space, self.clock_step)
                && candidate
                    .as_ref()
                    .is_none_or(|previous| previous.repaired && !frame.repaired)
            {
                candidate = Some(frame);
            }
        }
        if let Some(diversity) = &mut self.diversity
            && let Some(frame) = diversity.push(sample, self.clock_step)
            && candidate
                .as_ref()
                .is_none_or(|previous| previous.repaired && !frame.repaired)
        {
            candidate = Some(frame);
        }
        if let Some(receiver) = &mut self.fir_receiver
            && let Some(frame) = receiver.push(sample)
            && candidate
                .as_ref()
                .is_none_or(|previous| previous.repaired && !frame.repaired)
        {
            candidate = Some(frame);
        }
        self.stats.bad_fcs += self.slicers[0].hdlc.bad_fcs - old_bad_fcs;
        self.stats.rejected_il2p += self.slicers[0].il2p.rejected - old_rejected;
        if let Some(frame) = candidate {
            if frame.bytes == self.last_frame
                && self.sample_index - self.last_frame_at <= self.dedup_samples
            {
                return None;
            }
            self.last_frame.clone_from(&frame.bytes);
            self.last_frame_at = self.sample_index;
            self.last_format = frame.format;
            self.last_repaired = frame.repaired;
            self.stats.repaired_frames += u64::from(frame.repaired);
            self.stats.il2p_frames += u64::from(frame.format == TxFormat::Il2pCrc);
            self.stats.corrected_frames += u64::from(frame.symbols != 0 || frame.crc_bits != 0);
            self.stats.corrected_symbols += frame.symbols as u64;
            return Some(frame.bytes);
        }
        None
    }
}

fn tone_steps(mark: f64, space: f64, sample_rate: u32) -> [(f64, f64); 2] {
    let step = |hz: f64| {
        let angle = TAU * hz / f64::from(sample_rate);
        (angle.cos(), angle.sin())
    };
    [step(mark), step(space)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dcd::DcdDetector;
    use crate::kiss::{self, Command, Parser};

    fn frame_from_hex(hex: &str) -> Vec<u8> {
        let frame: Vec<u8> = hex
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect();
        assert_eq!(frame.len() * 2, hex.len());
        frame
    }

    fn wav_samples(path: &str) -> (u32, Vec<f32>) {
        let wav = std::fs::read(path).unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        let mut offset = 12;
        let mut data = &[][..];
        let (mut channels, mut sample_rate) = (0_u16, 0_u32);
        while offset + 8 <= wav.len() {
            let size = u32::from_le_bytes(wav[offset + 4..offset + 8].try_into().unwrap()) as usize;
            let start = offset + 8;
            match &wav[offset..offset + 4] {
                b"fmt " => {
                    assert_eq!(
                        u16::from_le_bytes(wav[start..start + 2].try_into().unwrap()),
                        1
                    );
                    channels = u16::from_le_bytes(wav[start + 2..start + 4].try_into().unwrap());
                    sample_rate = u32::from_le_bytes(wav[start + 4..start + 8].try_into().unwrap());
                    assert_eq!(
                        u16::from_le_bytes(wav[start + 14..start + 16].try_into().unwrap()),
                        16
                    );
                }
                b"data" => data = &wav[start..start + size],
                _ => {}
            }
            offset = start + size + (size & 1);
        }
        assert!(channels > 0 && sample_rate > 0 && !data.is_empty());
        let samples = data
            .chunks_exact(usize::from(channels) * 2)
            .map(|frame| f32::from(i16::from_le_bytes([frame[0], frame[1]])) / 32768.0)
            .collect();
        (sample_rate, samples)
    }

    #[test]
    #[ignore = "requires AX25_ONE2GO_WAV pointing to One2Go.wav"]
    fn afsk_1200_one2go_recording() {
        let (rate, samples) = wav_samples(&std::env::var("AX25_ONE2GO_WAV").unwrap());
        let expected = [
            frame_from_hex("a89e82989840e09c986282a6406103f0"),
            b"-= NL1AS - MultiBand Packet - JO32KX Stadskanaal NLD - GPNG =-\r\n\
-= DigiPeater ON (CB-LoRa-PMR) = iNET OFF (Internet-Link) =-"
                .to_vec(),
        ]
        .concat();
        assert_eq!(expected.len() - 16, 124);
        for filter in [RxFilter::Off, RxFilter::Bandpass, RxFilter::Sharp] {
            for repair in [false, true] {
                let mut demod = Demodulator::new(Speed::Afsk1200, rate);
                demod.set_rx_filter(filter);
                demod.set_bit_repair(repair);
                let frames: Vec<_> = samples
                    .iter()
                    .filter_map(|&sample| {
                        demod.push(sample).map(|frame| (frame, demod.last_repaired))
                    })
                    .collect();
                let wanted = if repair {
                    vec![(expected.clone(), true)]
                } else {
                    Vec::new()
                };
                assert_eq!(frames, wanted, "{filter:?}, repair={repair}");
            }
        }
    }

    #[test]
    #[ignore = "requires AX25_TEST_WAV and AX25_TEST_FRAME_HEX"]
    fn afsk_1200_recording() {
        let (sample_rate, samples) = wav_samples(&std::env::var("AX25_TEST_WAV").unwrap());
        let expected = frame_from_hex(&std::env::var("AX25_TEST_FRAME_HEX").unwrap());
        for filter in [RxFilter::Off, RxFilter::Bandpass, RxFilter::Sharp] {
            let mut demod = Demodulator::new(Speed::Afsk1200, sample_rate);
            demod.set_rx_filter(filter);
            let frames: Vec<_> = samples.iter().filter_map(|&x| demod.push(x)).collect();
            assert_eq!(
                frames.as_slice(),
                std::slice::from_ref(&expected),
                "{filter:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires AX25_CHALLENGE_WAV pointing to 6Chalange.wav"]
    fn afsk_1200_challenge_recording() {
        let (rate, samples) = wav_samples(&std::env::var("AX25_CHALLENGE_WAV").unwrap());
        let expected: Vec<_> = [
            "989ea4824040e0848a8aa44040609c986282a640e103f054657374204c6f5261204c696c6c74476f2054332056312e362e3120284a4f33324b5829",
            "86a240404040e09c986482a640609c986282a640e103f02a2044494749204e4c3241532053746164736b616e61616c204a4f33334c41202a",
            "a2a4ac404040e09c9862ae9c846113f03c2d2a2d3e204e4c31574e42202a205379736f702057696d203c20517468204e69657577204275696e656e203e204a4f33324c58202a20536f667477617265204e706720322e3130203c2d2a2d3e0d",
        ].into_iter().map(frame_from_hex).collect();
        for repair in [false, true] {
            let mut demod = Demodulator::new(Speed::Afsk1200, rate);
            demod.set_rx_filter(RxFilter::Sharp);
            demod.set_bit_repair(repair);
            let frames: Vec<_> = samples
                .iter()
                .filter_map(|&sample| demod.push(sample).map(|frame| (frame, demod.last_repaired)))
                .collect();
            let wanted = if repair {
                vec![
                    (expected[0].clone(), true),
                    (expected[1].clone(), true),
                    (expected[2].clone(), false),
                ]
            } else {
                vec![(expected[2].clone(), false)]
            };
            assert_eq!(frames, wanted, "repair={repair}");
        }
    }

    #[test]
    fn afsk_1200_fir_recovers_out_of_band_interference() {
        let frame = b"\x82\xa0\xa4\xa6\x40\x40\x60\x9c\x60\x86\x82\x98\x98\x61\x03\xf0fir-test";
        let signal = modulate(frame, Speed::Afsk1200, 44100, 300, 100, 0.1);
        let mut fir = FirReceiver::new(44100);
        let mut demod = Demodulator::new(Speed::Afsk1200, 44100);
        let (mut fir_frames, mut improved) = (Vec::new(), Vec::new());
        for (i, sample) in signal.into_iter().enumerate() {
            let noise = 0.4 * (TAU * 850.0 * i as f64 / 44100.0).sin() as f32;
            fir_frames.extend(fir.push(f64::from(sample + noise)).map(|frame| frame.bytes));
            improved.extend(demod.push(sample + noise));
        }
        assert_eq!(fir_frames, [frame.to_vec()]);
        assert_eq!(improved, [frame.to_vec()]);
        assert_eq!(demod.stats.repaired_frames, 0);
    }

    #[test]
    fn afsk_1200_diversity_recovers_interfered_frame_once() {
        let frame = b"\x82\xa0\xa4\xa6\x40\x40\x60\x9c\x60\x86\x82\x98\x98\x61\x03\xf0noise-test";
        let samples = modulate(frame, Speed::Afsk1200, 44100, 300, 100, 0.15);
        let mut state = 13_u32;
        let mut baseline = Demodulator::new(Speed::Afsk1200, 44100);
        baseline.diversity = None;
        baseline.fir_receiver = None;
        let mut demod = Demodulator::new(Speed::Afsk1200, 44100);
        let mut baseline_frames = Vec::new();
        let mut frames = Vec::new();
        for (i, sample) in samples.into_iter().enumerate() {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let noise = (state as f32 / u32::MAX as f32 * 2.0 - 1.0) * 0.15
                + 0.1 * (TAU * 900.0 * i as f64 / 44100.0).sin() as f32;
            if let Some(decoded) = baseline.push(sample + noise) {
                baseline_frames.push(decoded);
            }
            if let Some(decoded) = demod.push(sample + noise) {
                frames.push(decoded);
            }
        }
        assert!(baseline_frames.is_empty());
        assert_eq!(frames, [frame.to_vec()]);
    }

    #[test]
    fn afsk_1200_diversity_does_not_duplicate_clean_frames() {
        let frame = b"\x82\xa0\xa4\xa6\x40\x40\x60\x9c\x60\x86\x82\x98\x98\x61\x03\xf0repeat";
        for sample_rate in [8000, 11025, 22050, 44100, 48000, 96000] {
            for format in [TxFormat::Ax25, TxFormat::Il2pCrc] {
                let settings = Settings {
                    tx_format: format,
                    tx_tail_ms: 50,
                    ..Settings::default()
                };
                let samples = modulate_packet(frame, &settings, sample_rate).unwrap();
                for filter in [RxFilter::Off, RxFilter::Sharp] {
                    let mut demod = Demodulator::new(Speed::Afsk1200, sample_rate);
                    demod.set_rx_filter(filter);
                    let frames: Vec<_> = samples
                        .iter()
                        .chain(&samples)
                        .filter_map(|&sample| demod.push(sample))
                        .collect();
                    assert_eq!(
                        frames,
                        [frame.to_vec(), frame.to_vec()],
                        "{sample_rate}, {format:?}, {filter:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn custom_filter_changes_response_and_survives_decoder_reset() {
        let filter = RxFilter::Custom(crate::config::CustomFilter {
            low_hz: 600,
            high_hz: 2800,
            sharp: true,
        });
        let mut demod = Demodulator::new(Speed::Afsk1200, 48_000);
        demod.set_rx_filter(filter);
        let gain_at_100 = rx_filter_response(filter, Speed::Afsk1200, 48_000, 100.0);
        let gain_at_1700 = rx_filter_response(filter, Speed::Afsk1200, 48_000, 1700.0);
        assert!(gain_at_100 < -50.0);
        assert!(gain_at_1700 > -3.0);
        demod.reset(Speed::Afsk1200, 48_000);
        assert_eq!(demod.rx_filter, filter);
        let frame = b"\x82\xa0\xa4\xa6\x40\x40\x60\x9c\x60\x86\x82\x98\x98\x61\x03\xf0custom";
        let decoded = modulate(frame, Speed::Afsk1200, 48_000, 300, 100, 0.35)
            .into_iter()
            .find_map(|sample| demod.push(sample));
        assert_eq!(decoded.as_deref(), Some(frame.as_slice()));
    }

    #[test]
    fn afsk_round_trips_kiss_frames_through_each_filter() {
        let frame = b"\x82\xa0\xa4\xa6\x40\x40\x60\x9c\x60\x86\x82\x98\x98\x61\x03\xf0\xc0\xdb";
        let kiss_frame = kiss::encode(frame);
        let mut parser = Parser::default();
        let command = kiss_frame
            .into_iter()
            .filter_map(|byte| parser.push(byte))
            .next()
            .expect("KISS frame")
            .expect("valid KISS command");
        let Command::Data(data) = command else {
            panic!("expected KISS data");
        };
        for speed in [Speed::Afsk600, Speed::Afsk1200, Speed::Afsk2400] {
            for sample_rate in [
                8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 96_000,
            ] {
                if speed == Speed::Afsk2400 && sample_rate < 22_050 {
                    continue;
                }
                for filter in [RxFilter::Off, RxFilter::Bandpass, RxFilter::Sharp] {
                    let samples = modulate(&data, speed, sample_rate, 300, 100, 0.35);
                    let mut demod = Demodulator::new(speed, sample_rate);
                    demod.set_rx_filter(filter);
                    let decoded = samples.into_iter().find_map(|sample| demod.push(sample));
                    assert_eq!(
                        decoded.as_deref(),
                        Some(frame.as_slice()),
                        "{speed:?}, sample rate {sample_rate}, filter {filter:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn afsk_reports_packet_activity_and_decodes_il2p() {
        let frame = b"\x82\xa0\xa4\xa6\x40\x40\x60\x9c\x60\x86\x82\x98\x98\x61\x03\xf0packet";
        for speed in [Speed::Afsk600, Speed::Afsk1200, Speed::Afsk2400] {
            let settings = Settings {
                speed,
                tx_format: TxFormat::Il2pCrc,
                ..Settings::default()
            };
            for sample_rate in [8_000, 16_000, 22_050, 32_000, 44_100, 48_000] {
                if speed == Speed::Afsk2400 && sample_rate < 22_050 {
                    continue;
                }
                let samples =
                    modulate_packet(frame, &settings, sample_rate).expect("IL2P encoding");
                let mut dcd = DcdDetector::new(speed, sample_rate);
                let mut demod = Demodulator::new(speed, sample_rate);
                let mut quality = 0.0_f32;
                let mut decoded = None;
                for sample in samples {
                    quality = quality.max(dcd.push(sample));
                    if let Some(frame) = demod.push(sample) {
                        decoded = Some(frame);
                    }
                }
                assert!(
                    quality >= 30.0,
                    "{speed:?}, sample rate {sample_rate}: DCD {quality}"
                );
                assert_eq!(
                    decoded.as_deref(),
                    Some(frame.as_slice()),
                    "{speed:?}, sample rate {sample_rate}"
                );
                assert_eq!(demod.last_format, TxFormat::Il2pCrc);
            }
        }
    }
}
