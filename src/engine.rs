use crate::audio::{Audio, Health, Playback};
use anyhow::{Context, Result, bail};
use ax25sound::{
    config::{PttLine, RxFilter, Settings, Speed, TxFormat},
    dcd::DcdDetector,
    kiss::{Command, Server},
    modem::{Demodulator, ax25_addresses_with_empty_destination, modulate_packet},
};
use crossbeam_channel::Receiver;
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::{
    collections::VecDeque,
    fmt::Write as _,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const SPECTRUM_BINS: usize = 720;
pub const SPECTRUM_HZ: f32 = 5500.0;
const SPECTRUM_FLOOR_DB: f32 = -100.0;
pub const SPECTRUM_UPDATE_MS: u64 = 67;
const DCD_HOLD: Duration = Duration::from_millis(200);
const DCD_INPUT_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_LOG_ENTRIES: usize = 1000;

#[derive(Default)]
struct InputLevelMeter {
    last_input: Option<Instant>,
    peaks: VecDeque<(Instant, f32)>,
    minima: VecDeque<(Instant, f32)>,
    maxima: VecDeque<(Instant, f32)>,
}

impl InputLevelMeter {
    fn update(&mut self, min: f32, max: f32, now: Instant) {
        self.last_input = Some(now);
        let peak = min.abs().max(max.abs());
        // A decreasing queue keeps the rolling one-second maximum at the front.
        while self
            .peaks
            .front()
            .is_some_and(|(time, _)| now.duration_since(*time) >= Duration::from_secs(1))
        {
            self.peaks.pop_front();
        }
        while self.peaks.back().is_some_and(|(_, value)| *value <= peak) {
            self.peaks.pop_back();
        }
        self.peaks.push_back((now, peak));

        while self
            .minima
            .front()
            .is_some_and(|(time, _)| now.duration_since(*time) >= Duration::from_secs(2))
        {
            self.minima.pop_front();
        }
        while self
            .maxima
            .front()
            .is_some_and(|(time, _)| now.duration_since(*time) >= Duration::from_secs(2))
        {
            self.maxima.pop_front();
        }
        while self.minima.back().is_some_and(|(_, value)| *value >= min) {
            self.minima.pop_back();
        }
        while self.maxima.back().is_some_and(|(_, value)| *value <= max) {
            self.maxima.pop_back();
        }
        self.minima.push_back((now, min));
        self.maxima.push_back((now, max));
    }

    fn peak_db(&self, now: Instant) -> f32 {
        let peak = self
            .peaks
            .iter()
            .find(|(time, _)| now.duration_since(*time) < Duration::from_secs(1))
            .map_or(0.0, |(_, peak)| *peak);
        20.0 * peak.max(1e-5).log10()
    }

    fn level(&self, now: Instant) -> Option<u32> {
        if now.duration_since(self.last_input?) >= Duration::from_secs(1) {
            return None;
        }
        let min = self
            .minima
            .iter()
            .find(|(time, _)| now.duration_since(*time) < Duration::from_secs(2))?
            .1
            .min(0.0);
        let max = self
            .maxima
            .iter()
            .find(|(time, _)| now.duration_since(*time) < Duration::from_secs(2))?
            .1
            .max(0.0);
        Some(((max - min) * 75.0) as u32)
    }
}

struct RxAudioWindow {
    samples: Vec<f32>,
    cursor: usize,
    count: usize,
}

impl RxAudioWindow {
    fn new(sample_rate: u32) -> Self {
        Self {
            samples: vec![0.0; sample_rate.div_ceil(10) as usize],
            cursor: 0,
            count: 0,
        }
    }

    fn clear(&mut self) {
        self.cursor = 0;
        self.count = 0;
    }

    fn push(&mut self, sample: f32) {
        self.samples[self.cursor] = sample;
        self.cursor = (self.cursor + 1) % self.samples.len();
        self.count = (self.count + 1).min(self.samples.len());
    }

    fn levels(&self) -> Option<(f32, f32)> {
        if self.count == 0 {
            return None;
        }
        let (power, peak) = self.samples[..self.count]
            .iter()
            .fold((0.0_f64, 0.0_f32), |(power, peak), &sample| {
                (power + f64::from(sample).powi(2), peak.max(sample.abs()))
            });
        Some((
            (10.0 * (power / self.count as f64).max(1e-10).log10()) as f32,
            20.0 * peak.max(1e-5).log10(),
        ))
    }
}

fn packet_audio_level(dbfs: f32) -> u8 {
    ((dbfs + 45.0) * (30.0 / 45.0)).clamp(0.0, 30.0).round() as u8
}

#[derive(Clone)]
pub struct Monitor {
    pub running: bool,
    pub transmitting: bool,
    pub busy: bool,
    pub clients: usize,
    pub rx_frames: u64,
    pub tx_frames: u64,
    pub bad_fcs: u64,
    pub repaired_frames: u64,
    pub il2p_frames: u64,
    pub corrected_frames: u64,
    pub corrected_symbols: u64,
    pub rejected_il2p: u64,
    pub queued: usize,
    pub input_db: f32,
    pub input_peak_db: f32,
    pub input_level: Option<u32>,
    pub input_rate: Option<u32>,
    pub dcd_threshold: u8,
    pub dcd_valid: bool,
    pub rx_bandpass: RxFilter,
    pub tone_offset_hz: f32,
    pub spectrum: Vec<f32>,
    pub spectrum_filter: RxFilter,
    pub spectrum_sequence: u64,
    pub log: VecDeque<LogEntry>,
}

#[derive(Clone)]
pub struct LogEntry {
    pub text: String,
    pub direction: Option<FrameDirection>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameDirection {
    Rx,
    Tx,
}

impl FrameDirection {
    fn label(self) -> &'static str {
        match self {
            Self::Rx => "RX",
            Self::Tx => "TX",
        }
    }
}

impl Default for Monitor {
    fn default() -> Self {
        Self {
            running: false,
            transmitting: false,
            busy: false,
            clients: 0,
            rx_frames: 0,
            tx_frames: 0,
            bad_fcs: 0,
            repaired_frames: 0,
            il2p_frames: 0,
            corrected_frames: 0,
            corrected_symbols: 0,
            rejected_il2p: 0,
            queued: 0,
            input_db: -100.0,
            input_peak_db: -100.0,
            input_level: None,
            input_rate: None,
            dcd_threshold: Settings::default().dcd_threshold,
            dcd_valid: false,
            rx_bandpass: RxFilter::Off,
            tone_offset_hz: 0.0,
            spectrum: vec![SPECTRUM_FLOOR_DB; SPECTRUM_BINS],
            spectrum_filter: RxFilter::Off,
            spectrum_sequence: 0,
            log: VecDeque::new(),
        }
    }
}

impl Monitor {
    pub fn message(&mut self, message: impl Into<String>) {
        self.push_message(message, None);
    }

    fn frame(&mut self, frame: &[u8], direction: FrameDirection) {
        self.push_message(frame_ascii(frame, direction), Some(direction));
    }

    fn received_frame(
        &mut self,
        server: &mut Server,
        frame: &[u8],
        format: TxFormat,
        repaired: bool,
        levels: (f32, f32),
        messages: &mut Vec<String>,
    ) {
        let recognized = ax25_addresses_with_empty_destination(frame).is_some();
        if recognized {
            server.broadcast(frame, messages);
        }
        self.rx_frames += 1;
        self.message(format!(
            "RX {}{} {} bytes {} | audio level avg {} / peak {} (0-30, 100 ms)",
            format.label(),
            if repaired {
                " [single-bit repaired]"
            } else {
                ""
            },
            frame.len(),
            if recognized {
                "-> KISS port 0"
            } else {
                "[unrecognized AX.25 header; not sent to KISS]"
            },
            packet_audio_level(levels.0),
            packet_audio_level(levels.1)
        ));
        self.frame(frame, FrameDirection::Rx);
    }

    fn push_message(&mut self, message: impl Into<String>, direction: Option<FrameDirection>) {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs() % 86_400);
        self.log.push_back(LogEntry {
            text: format!(
                "{:02}:{:02}:{:02} UTC  {}",
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60,
                message.into(),
            ),
            direction,
        });
        while self.log.len() > MAX_LOG_ENTRIES {
            self.log.pop_front();
        }
    }
}

pub type SharedMonitor = Arc<Mutex<Monitor>>;

fn monitor_address(address: &[u8; 7]) -> String {
    let call: String = address[..6]
        .iter()
        .map(|byte| char::from(byte >> 1))
        .collect();
    let ssid = (address[6] >> 1) & 0x0f;
    if ssid == 0 {
        call.trim_end().to_owned()
    } else {
        format!("{}-{ssid}", call.trim_end())
    }
}

fn frame_ascii(frame: &[u8], direction: FrameDirection) -> String {
    let direction = direction.label();
    let (mut text, body) = if let Some(addresses) = ax25_addresses_with_empty_destination(frame) {
        let mut route = format!(
            "{}>{}",
            monitor_address(&addresses[1]),
            monitor_address(&addresses[0])
        );
        for address in &addresses[2..] {
            route.push(',');
            route.push_str(&monitor_address(address));
            if address[6] & 0x80 != 0 {
                route.push('*');
            }
        }
        (
            format!("{direction} {route}: "),
            &frame[addresses.len() * 7..],
        )
    } else {
        (
            format!("{direction} raw ASCII (unrecognized AX.25 header): "),
            frame,
        )
    };
    // Keep every byte visible without allowing payload control characters to
    // create log lines. Control/PID bytes stay included: I/S control length
    // depends on the host's negotiated modulo-8/128 session, not the modem.
    for &byte in body {
        match byte {
            b'\\' => text.push_str("\\\\"),
            b'\r' => text.push_str("\\r"),
            b'\n' => text.push_str("\\n"),
            b'\t' => text.push_str("\\t"),
            b' '..=b'~' => text.push(char::from(byte)),
            _ => write!(text, "\\x{byte:02X}").expect("writing to a String cannot fail"),
        }
    }
    text
}

struct Ptt {
    serial: Option<Box<dyn serialport::SerialPort>>,
    line: PttLine,
    inverted: bool,
}

impl Ptt {
    fn open(settings: &Settings) -> Result<Self> {
        let serial = settings
            .serial_port
            .as_ref()
            .filter(|_| !settings.receive_only)
            .map(|name| {
                serialport::new(name, 9600)
                    .timeout(Duration::from_millis(100))
                    .dtr_on_open(settings.ptt_line == PttLine::Dtr && settings.ptt_inverted)
                    .open()
                    .with_context(|| format!("Cannot open PTT port {name}"))
            })
            .transpose()?;
        let mut ptt = Self {
            serial,
            line: settings.ptt_line,
            inverted: settings.ptt_inverted,
        };
        ptt.set(false)?;
        Ok(ptt)
    }

    fn set(&mut self, active: bool) -> Result<()> {
        if let Some(serial) = &mut self.serial {
            let level = active != self.inverted;
            match self.line {
                PttLine::Rts => serial.write_request_to_send(level)?,
                PttLine::Dtr => serial.write_data_terminal_ready(level)?,
            }
        }
        Ok(())
    }
}

impl Drop for Ptt {
    fn drop(&mut self) {
        if let Err(error) = self.set(false) {
            eprintln!("Cannot release PTT during cleanup: {error:#}");
        }
    }
}

pub struct Engine {
    audio: Option<Audio>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(settings: Settings, monitor: SharedMonitor, kiss_port: u16) -> Result<Self> {
        settings.validate()?;
        let address = format!("127.0.0.1:{kiss_port}");
        let server = Server::bind_address(&address)
            .with_context(|| format!("Cannot listen on KISS TCP {address}"))?;
        let audio = Audio::open(&settings)?;
        let ptt = Ptt::open(&settings)?;
        let mut demod = Demodulator::new(settings.speed, audio.input_rate);
        demod.set_bit_repair(settings.repair_ax25);
        demod.set_rx_filter(settings.rx_bandpass);
        let stop = Arc::new(AtomicBool::new(false));
        let mut worker = Worker {
            demod,
            dcd: DcdDetector::new(settings.speed, audio.input_rate),
            spectrum: Spectrum::new(audio.input_rate),
            filtered_spectrum: Spectrum::new(audio.input_rate),
            input: audio.input.clone(),
            errors: audio.errors.clone(),
            health: audio.health.clone(),
            playback: audio.playback.clone(),
            output_rate: audio.output_rate,
            stop: stop.clone(),
            monitor: monitor.clone(),
            ptt,
            server,
            settings,
            duplex: false,
            queued: VecDeque::new(),
            tx: None,
            quiet_since: Instant::now(),
            input_level_meter: InputLevelMeter::default(),
            rx_audio: RxAudioWindow::new(audio.input_rate),
            next_slot: Instant::now(),
            random: SystemTime::now().duration_since(UNIX_EPOCH)?.subsec_nanos(),
            dropped_input: 0,
        };
        {
            let mut state = monitor.lock().expect("monitor poisoned");
            state.running = true;
            state.input_level = None;
            state.input_rate = Some(audio.input_rate);
            state.dcd_threshold = worker.settings.dcd_threshold;
            state.dcd_valid = false;
            state.rx_bandpass = worker.settings.rx_bandpass;
            state.message(format!(
                "RX filter: {} (decoder and waterfall)",
                worker.settings.rx_bandpass.label()
            ));
            state.message(format!(
                "Tone/timing DCD enabled ({}% threshold, 200 ms hold); half-duplex TX waits for fresh RX audio",
                worker.settings.dcd_threshold,
            ));
            state.message(format!(
                "Started {}. Audio RX {} Hz / {} ch, TX {} Hz / {} ch. KISS {}",
                worker.settings.speed.label(),
                audio.input_rate,
                audio.input_channels,
                audio.output_rate,
                audio.output_channels,
                address,
            ));
            if let cpal::BufferSize::Fixed(frames) = audio.input_buffer_size {
                state.message(format!(
                    "RX capture buffer requested: {frames} frames ({:.0} ms)",
                    f64::from(frames) * 1000.0 / f64::from(audio.input_rate),
                ));
            }
            state.message(if worker.settings.receive_only {
                "RX only: output audio and serial PTT are not opened; KISS TX is rejected"
                    .to_string()
            } else {
                format!(
                    "TX {}; RX automatically detects AX.25 and IL2P+CRC",
                    worker.settings.tx_format.label()
                )
            });
            state.message(if worker.settings.repair_ax25 {
                "AX.25 single-bit repair enabled"
            } else {
                "AX.25 single-bit repair disabled"
            });
        }
        let worker = thread::Builder::new()
            .name("packet-modem".into())
            .spawn(move || {
                let result = worker.run();
                worker.playback.playing.store(false, Ordering::Release);
                if let Err(error) = worker.ptt.set(false) {
                    worker
                        .monitor
                        .lock()
                        .expect("monitor poisoned")
                        .message(format!("ERROR releasing PTT: {error:#}"));
                }
                let mut state = worker.monitor.lock().expect("monitor poisoned");
                if let Err(error) = result {
                    state.message(format!("ERROR: {error:#}"));
                }
                if worker.tx.is_some() || !worker.queued.is_empty() {
                    state.message(
                        "Stopped: pending transmission(s) discarded, not reported as sent",
                    );
                }
                state.running = false;
                state.transmitting = false;
                state.busy = false;
                state.input_level = None;
                state.dcd_valid = false;
                state.clients = 0;
                state.queued = 0;
                state.message("Modem stopped; PTT released if the serial interface is responsive");
            })?;
        Ok(Self {
            audio: Some(audio),
            stop,
            worker: Some(worker),
        })
    }

    pub fn stop(&mut self) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("Modem worker panicked"))?;
        }
        self.audio.take();
        Ok(())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("Modem shutdown failed: {error:#}");
        }
    }
}

struct Transmission {
    samples: Vec<f32>,
    cursor: usize,
    frame: Vec<u8>,
    drained_at: Option<Instant>,
}

struct Worker {
    settings: Settings,
    server: Server,
    ptt: Ptt,
    demod: Demodulator,
    dcd: DcdDetector,
    spectrum: Spectrum,
    filtered_spectrum: Spectrum,
    input: Receiver<Vec<f32>>,
    errors: Receiver<String>,
    health: Arc<Health>,
    playback: Arc<Playback>,
    output_rate: u32,
    monitor: SharedMonitor,
    stop: Arc<AtomicBool>,
    duplex: bool,
    queued: VecDeque<Vec<u8>>,
    tx: Option<Transmission>,
    quiet_since: Instant,
    input_level_meter: InputLevelMeter,
    rx_audio: RxAudioWindow,
    next_slot: Instant,
    random: u32,
    dropped_input: u64,
}

impl Worker {
    fn message(&self, message: impl Into<String>) {
        self.monitor
            .lock()
            .expect("monitor poisoned")
            .message(message);
    }

    fn reset_receivers(&mut self) -> Result<()> {
        self.demod
            .reset(self.settings.speed, self.spectrum.sample_rate);
        self.rx_audio.clear();
        self.filtered_spectrum = Spectrum::new(self.spectrum.sample_rate);
        self.demod.set_tone_offset(self.spectrum.tone_offset_hz)?;
        self.reset_dcd()
    }

    fn reset_dcd(&mut self) -> Result<()> {
        self.dcd = DcdDetector::new(self.settings.speed, self.spectrum.sample_rate);
        self.dcd.set_tone_offset(self.spectrum.tone_offset_hz)?;
        self.input_level_meter = InputLevelMeter::default();
        self.quiet_since = Instant::now();
        Ok(())
    }

    fn input_fresh(&self) -> bool {
        self.input_level_meter
            .last_input
            .is_some_and(|time| time.elapsed() < DCD_INPUT_TIMEOUT)
    }

    fn channel_busy(&self) -> bool {
        !self.input_fresh() || !self.input.is_empty() || self.quiet_since.elapsed() < DCD_HOLD
    }

    fn receive_block(
        &mut self,
        block: &[f32],
        threshold: u8,
        messages: &mut Vec<String>,
    ) -> Result<()> {
        if !self.input_fresh() {
            self.reset_dcd()?;
            self.filtered_spectrum = Spectrum::new(self.spectrum.sample_rate);
        }
        let power = block.iter().map(|x| x * x).sum::<f32>() / block.len() as f32;
        let db = 10.0 * power.max(1e-10).log10();
        let (min, max) = block
            .iter()
            .fold((0.0_f32, 0.0_f32), |(min, max), &sample| {
                (min.min(sample), max.max(sample))
            });
        self.input_level_meter.update(min, max, Instant::now());
        self.monitor.lock().expect("monitor poisoned").input_db = db;
        let mut quality = 0.0_f32;
        for &sample in block {
            self.spectrum.push(sample);
            if self.tx.is_some() && !self.duplex {
                self.demod.push_filter_only(sample);
                self.filtered_spectrum.push(self.demod.last_filtered_sample);
                continue;
            }
            self.rx_audio.push(sample);
            let score = self.dcd.push(sample);
            quality = quality.max(score);
            let frame = self.demod.push(sample);
            self.filtered_spectrum.push(self.demod.last_filtered_sample);
            if let Some(frame) = frame {
                let (average, peak) = self
                    .rx_audio
                    .levels()
                    .expect("received frames have audio samples");
                let mut state = self.monitor.lock().expect("monitor poisoned");
                state.received_frame(
                    &mut self.server,
                    &frame,
                    self.demod.last_format,
                    self.demod.last_repaired,
                    (average, peak),
                    messages,
                );
            }
        }
        if quality >= f32::from(threshold) {
            self.quiet_since = Instant::now();
        }
        Ok(())
    }

    fn run(&mut self) -> Result<()> {
        let mut last_update = Instant::now();
        while !self.stop.load(Ordering::Acquire) {
            if self.health.failed.load(Ordering::Acquire) {
                let details: Vec<_> = self.errors.try_iter().collect();
                bail!("Audio stream failed. {}", details.join("; "));
            }
            if self.health.underruns.load(Ordering::Acquire) != 0 {
                bail!("TX audio underrun: transmission aborted; reduce system load and restart");
            }
            let dropped = self.health.dropped_input.load(Ordering::Relaxed);
            if dropped != self.dropped_input {
                self.message(format!(
                    "RX overrun: {} audio blocks lost; decoder/DCD reset",
                    dropped - self.dropped_input
                ));
                self.dropped_input = dropped;
                self.reset_receivers()?;
                // Discard the buffered pre-gap samples as well, so HDLC cannot bridge a gap.
                while self.input.try_recv().is_ok() {}
            }
            let mut commands = Vec::new();
            let mut messages = Vec::new();
            self.server.poll(&mut commands, &mut messages)?;
            for command in commands {
                self.command(command);
            }
            let (dcd_threshold, rx_bandpass) = {
                let state = self.monitor.lock().expect("monitor poisoned");
                (state.dcd_threshold, state.rx_bandpass)
            };
            if rx_bandpass != self.settings.rx_bandpass {
                self.demod.set_rx_filter(rx_bandpass);
                self.settings.rx_bandpass = rx_bandpass;
                self.filtered_spectrum = Spectrum::new(self.spectrum.sample_rate);
                self.message(format!(
                    "RX filter: {} (decoder and waterfall); receive synchronization reset",
                    rx_bandpass.label(),
                ));
            }
            for _ in 0..16 {
                let Ok(block) = self.input.try_recv() else {
                    break;
                };
                self.receive_block(&block, dcd_threshold, &mut messages)?;
            }
            for message in messages {
                self.message(message);
            }
            self.transmit()?;
            if last_update.elapsed() >= Duration::from_millis(SPECTRUM_UPDATE_MS) {
                let mut state = self.monitor.lock().expect("monitor poisoned");
                state.clients = self.server.client_count();
                state.input_level = self.input_level_meter.level(Instant::now());
                state.input_peak_db = self.input_level_meter.peak_db(Instant::now());
                state.dcd_valid = self.input_fresh() && (self.tx.is_none() || self.duplex);
                state.busy = self.channel_busy();
                state.transmitting = self.tx.is_some();
                state.queued = self.queued.len();
                state.bad_fcs = self.demod.stats.bad_fcs;
                state.repaired_frames = self.demod.stats.repaired_frames;
                state.il2p_frames = self.demod.stats.il2p_frames;
                state.corrected_frames = self.demod.stats.corrected_frames;
                state.corrected_symbols = self.demod.stats.corrected_symbols;
                state.rejected_il2p = self.demod.stats.rejected_il2p;
                if self.spectrum.ready {
                    let (_, offset_hz) = self.spectrum.calculate(self.settings.speed);
                    if self.filtered_spectrum.ready
                        && self.input_fresh()
                        && state.rx_bandpass == self.settings.rx_bandpass
                    {
                        state.spectrum = self.filtered_spectrum.calculate(self.settings.speed).0;
                        state.spectrum_filter = self.settings.rx_bandpass;
                        state.spectrum_sequence += 1;
                    }
                    state.tone_offset_hz = offset_hz;
                    self.demod.set_tone_offset(offset_hz)?;
                    self.dcd.set_tone_offset(offset_hz)?;
                }
                last_update = Instant::now();
            }
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Data(frame) => {
                if self.settings.receive_only {
                    self.message("RX only: rejected outgoing KISS frame; nothing transmitted");
                } else if self.settings.tx_format == TxFormat::Il2pCrc
                    && frame.len() > ax25sound::il2p::MAX_PAYLOAD
                {
                    self.message("ERROR: IL2P transparent frames are limited to 1023 bytes; KISS TX rejected");
                } else if self.queued.len() >= 32 {
                    self.message("ERROR: TX queue full (32 frames); incoming KISS frame rejected");
                } else {
                    self.queued.push_back(frame);
                }
            }
            Command::TxDelay(value) => self.settings.tx_delay_ms = u32::from(value) * 10,
            Command::Persistence(value) => self.settings.persistence = value,
            Command::Slot(value) => self.settings.slot_ms = u32::from(value) * 10,
            Command::TxTail(value) => self.settings.tx_tail_ms = u32::from(value) * 10,
            Command::FullDuplex(value) => self.duplex = value,
        }
    }

    fn transmit(&mut self) -> Result<()> {
        if let Some(tx) = &mut self.tx {
            while tx.cursor < tx.samples.len() {
                if self.playback.samples.push(tx.samples[tx.cursor]).is_err() {
                    break;
                }
                tx.cursor += 1;
            }
            self.playback.playing.store(true, Ordering::Release);
            if self.playback.remaining.load(Ordering::Acquire) == 0 {
                let deadline = *tx.drained_at.get_or_insert_with(|| {
                    Instant::now()
                        + Duration::from_millis(self.playback.drain_ms.load(Ordering::Acquire))
                });
                if Instant::now() >= deadline {
                    self.playback.playing.store(false, Ordering::Release);
                    self.ptt.set(false).context("Cannot release PTT")?;
                    let frame = self.tx.take().expect("transmission in progress").frame;
                    self.reset_receivers()?;
                    let mut state = self.monitor.lock().expect("monitor poisoned");
                    state.tx_frames += 1;
                    state.message(format!("TX {} bytes from KISS port 0", frame.len()));
                    state.frame(&frame, FrameDirection::Tx);
                }
            }
            return Ok(());
        }
        if self.queued.is_empty() {
            return Ok(());
        }
        if !self.duplex {
            if self.channel_busy() {
                self.next_slot =
                    Instant::now() + Duration::from_millis(u64::from(self.settings.slot_ms));
                return Ok(());
            }
            if Instant::now() < self.next_slot {
                return Ok(());
            }
            self.next_slot =
                Instant::now() + Duration::from_millis(u64::from(self.settings.slot_ms));
            self.random = self.random.wrapping_mul(1664525).wrapping_add(1013904223);
            if (self.random >> 24) as u8 > self.settings.persistence {
                return Ok(());
            }
        }
        let frame = self.queued.pop_front().expect("queue checked");
        let samples = modulate_packet(&frame, &self.settings, self.output_rate)?;
        self.ptt.set(true).context("Cannot assert PTT")?;
        self.playback
            .remaining
            .store(samples.len(), Ordering::Release);
        self.tx = Some(Transmission {
            samples,
            cursor: 0,
            frame,
            drained_at: None,
        });
        Ok(())
    }
}

struct Spectrum {
    sample_rate: u32,
    samples: Vec<f32>,
    cursor: usize,
    ready: bool,
    tone_offset_hz: f32,
    has_tone_offset: bool,
    average_power: Vec<f32>,
    has_average_power: bool,
    fft: Arc<dyn Fft<f32>>,
    scratch: Vec<Complex<f32>>,
}

impl Spectrum {
    fn new(sample_rate: u32) -> Self {
        // Start near 43 ms and round up to an FFT-friendly size.
        let size = (sample_rate as usize / 23).next_power_of_two();
        let fft = FftPlanner::new().plan_fft_forward(size);
        let scratch = vec![Complex::default(); fft.get_inplace_scratch_len()];
        Self {
            sample_rate,
            samples: vec![0.0; size],
            cursor: 0,
            ready: false,
            tone_offset_hz: 0.0,
            has_tone_offset: false,
            average_power: vec![0.0; size / 2 + 1],
            has_average_power: false,
            fft,
            scratch,
        }
    }

    fn push(&mut self, sample: f32) {
        self.samples[self.cursor] = sample;
        self.cursor = (self.cursor + 1) % self.samples.len();
        if self.cursor == 0 {
            self.ready = true;
        }
    }

    fn calculate(&mut self, speed: Speed) -> (Vec<f32>, f32) {
        let n = self.samples.len();
        let mut bins: Vec<_> = (0..n)
            .map(|i| {
                let window = 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n as f32).cos();
                Complex::new(self.samples[(self.cursor + i) % n] * window, 0.0)
            })
            .collect();
        self.fft.process_with_scratch(&mut bins, &mut self.scratch);
        for (average, bin) in self.average_power.iter_mut().zip(&bins) {
            let power = bin.norm_sqr();
            *average = if self.has_average_power {
                (*average + power) * 0.5
            } else {
                power
            };
        }
        self.has_average_power = true;
        if speed == Speed::Afsk300 {
            if let Some(offset) = estimate_afsk_offset(&self.average_power, self.sample_rate) {
                self.tone_offset_hz = if self.has_tone_offset {
                    (self.tone_offset_hz + offset) * 0.5
                } else {
                    offset
                };
                self.has_tone_offset = true;
            }
        } else {
            self.tone_offset_hz = 0.0;
            self.has_tone_offset = false;
        }
        let nyquist = self.sample_rate as f32 / 2.0;
        let waterfall = (0..SPECTRUM_BINS)
            .map(|i| {
                let frequency = i as f32 * SPECTRUM_HZ / SPECTRUM_BINS as f32;
                if frequency > nyquist {
                    return SPECTRUM_FLOOR_DB;
                }
                let index = (frequency * n as f32 / self.sample_rate as f32) as usize;
                let amplitude = bins[index].norm() * 4.0 / n as f32;
                20.0 * amplitude.max(1e-5).log10()
            })
            .collect();
        (waterfall, self.tone_offset_hz)
    }
}

fn estimate_afsk_offset(power: &[f32], sample_rate: u32) -> Option<f32> {
    const SEARCH_RANGE_HZ: f32 = 100.0;
    const MIN_PROMINENCE_DB: f32 = 7.0;
    const MAX_TONE_DELTA_MISMATCH_HZ: f32 = 45.0;
    const MIN_PAIR_PROMINENCE_DB: f32 = 3.0;

    fn peak_frequency(power: &[f32], sample_rate: u32, expected_hz: f32) -> Option<(f32, f32)> {
        let bin_hz = sample_rate as f32 / ((power.len() - 1) * 2) as f32;
        let first = ((expected_hz - SEARCH_RANGE_HZ) / bin_hz).ceil() as usize;
        let last = ((expected_hz + SEARCH_RANGE_HZ) / bin_hz).floor() as usize;
        if first == 0 || last >= power.len() - 1 || last <= first + 4 {
            return None;
        }

        let peak = (first..=last).max_by(|&a, &b| power[a].total_cmp(&power[b]))?;
        if peak == 0 || peak + 1 >= power.len() {
            return None;
        }

        let mut background: Vec<_> = (first..=last)
            .filter(|&index| index.abs_diff(peak) > 2)
            .map(|index| power[index])
            .collect();
        if background.is_empty() {
            return None;
        }
        background.sort_by(f32::total_cmp);
        let median = background[background.len() / 2].max(1e-20);
        let peak_power = power[peak].max(1e-20);
        let prominence_db = 10.0 * (peak_power / median).log10();
        if prominence_db < MIN_PROMINENCE_DB {
            return None;
        }

        let log_power = |index: usize| power[index].max(1e-20).log10();
        let left = log_power(peak - 1);
        let center = log_power(peak);
        let right = log_power(peak + 1);
        let denominator = left - 2.0 * center + right;
        let fraction = if denominator.abs() > f32::EPSILON {
            (0.5 * (left - right) / denominator).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        Some(((peak as f32 + fraction) * bin_hz, prominence_db))
    }

    fn tone_presence(power: &[f32], sample_rate: u32, target_hz: f32) -> bool {
        let bin_hz = sample_rate as f32 / ((power.len() - 1) * 2) as f32;
        let first = ((target_hz - 100.0) / bin_hz).ceil().max(1.0) as usize;
        let last = ((target_hz + 100.0) / bin_hz).floor() as usize;
        if last >= power.len() - 1 {
            return false;
        }
        let peak = (first..=last)
            .filter(|&index| (index as f32 * bin_hz - target_hz).abs() <= 30.0)
            .map(|index| power[index])
            .max_by(f32::total_cmp);
        let Some(peak) = peak else {
            return false;
        };
        let mut background: Vec<_> = (first..=last)
            .filter(|&index| (index as f32 * bin_hz - target_hz).abs() >= 40.0)
            .map(|index| power[index])
            .collect();
        if background.is_empty() {
            return false;
        }
        background.sort_by(f32::total_cmp);
        let median = background[background.len() / 2].max(1e-20);
        10.0 * (peak.max(1e-20) / median).log10() >= MIN_PAIR_PROMINENCE_DB
    }

    let mark = peak_frequency(power, sample_rate, 1600.0)
        .map(|(frequency, prominence)| (frequency - 1600.0, prominence));
    let space = peak_frequency(power, sample_rate, 1800.0)
        .map(|(frequency, prominence)| (frequency - 1800.0, prominence));
    let offset = match (mark, space) {
        (Some((mark_offset, mark_prominence)), Some((space_offset, space_prominence))) => {
            if (mark_offset - space_offset).abs() <= MAX_TONE_DELTA_MISMATCH_HZ {
                (mark_offset + space_offset) * 0.5
            } else if mark_prominence >= space_prominence {
                mark_offset
            } else {
                space_offset
            }
        }
        (Some((offset, _)), None) | (None, Some((offset, _))) => offset,
        (None, None) => return None,
    };
    if !tone_presence(power, sample_rate, 1600.0 + offset)
        || !tone_presence(power, sample_rate, 1800.0 + offset)
    {
        return None;
    }
    Some(offset.clamp(-SEARCH_RANGE_HZ, SEARCH_RANGE_HZ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, net::TcpStream};

    #[test]
    fn input_level_uses_two_second_peak_to_peak_range() {
        let now = Instant::now();
        let mut meter = InputLevelMeter::default();
        assert_eq!(meter.level(now), None);
        meter.update(-0.5, 0.5, now);
        assert_eq!(meter.level(now), Some(75));
        meter.update(-2.0 / 3.0, 2.0 / 3.0, now + Duration::from_millis(500));
        assert_eq!(meter.level(now + Duration::from_millis(500)), Some(100));
        meter.update(-1.0, 1.0, now + Duration::from_secs(1));
        assert_eq!(meter.level(now + Duration::from_secs(1)), Some(150));
        meter.update(-0.1, 0.1, now + Duration::from_millis(2999));
        assert_eq!(meter.level(now + Duration::from_millis(2999)), Some(150));
        assert_eq!(meter.level(now + Duration::from_secs(3)), Some(15));
        meter.update(-0.1, 0.1, now + Duration::from_secs(3));
        assert_eq!(meter.level(now + Duration::from_secs(3)), Some(15));
        assert_eq!(meter.level(now + Duration::from_secs(4)), None);
    }

    #[test]
    fn monitor_formats_tx_and_rx_frames_safely() {
        let address = |call: &str, ssid: u8, last: bool| {
            let mut result = [b' ' << 1; 7];
            for (slot, byte) in result.iter_mut().zip(call.bytes()) {
                *slot = byte << 1;
            }
            result[6] = 0x60 | (ssid << 1) | u8::from(last);
            result
        };
        let mut frame = Vec::new();
        frame.extend(address("APRS", 0, false));
        frame.extend(address("N0CALL", 2, true));
        frame.extend(b"\x03\xf0hello\r\n\\");

        assert_eq!(
            frame_ascii(&frame, FrameDirection::Rx),
            r"RX N0CALL-2>APRS: \x03\xF0hello\r\n\\"
        );
        assert_eq!(
            frame_ascii(&frame, FrameDirection::Tx),
            r"TX N0CALL-2>APRS: \x03\xF0hello\r\n\\"
        );
        assert_eq!(
            frame_ascii(b"\0\n", FrameDirection::Tx),
            r"TX raw ASCII (unrecognized AX.25 header): \x00\n"
        );
    }

    #[test]
    fn received_frames_filter_unrecognized_headers_before_kiss() {
        let address = |call: &str, last: bool| {
            let mut result = [b' ' << 1; 7];
            for (slot, byte) in result.iter_mut().zip(call.bytes()) {
                *slot = byte << 1;
            }
            result[6] = 0x60 | u8::from(last);
            result
        };
        let make_frame = |destination: &str, source: &str, body: &[u8]| {
            [
                address(destination, false).as_slice(),
                address(source, true).as_slice(),
                body,
            ]
            .concat()
        };
        let mut server = Server::bind_address("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut messages = Vec::new();
        let mut commands = Vec::new();
        server.poll(&mut commands, &mut messages).unwrap();
        assert_eq!(server.client_count(), 1);
        let mut monitor = Monitor::default();
        let malformed = [
            vec![0xa4, 0xee, 0x84],
            make_frame("APRS", "", b"\x03\xf0"),
            make_frame("APRS", "N0CALL", b""),
        ];
        for frame in &malformed {
            monitor.received_frame(
                &mut server,
                frame,
                TxFormat::Ax25,
                false,
                (0.0, 0.0),
                &mut messages,
            );
        }
        server.poll(&mut commands, &mut messages).unwrap();
        let error = client.read(&mut [0; 1]).unwrap_err();
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
        assert_eq!(monitor.rx_frames, 3);
        assert!(
            monitor
                .log
                .iter()
                .any(|entry| entry.text.contains("not sent to KISS"))
        );
        assert!(
            monitor
                .log
                .iter()
                .any(|entry| entry.text.contains("unrecognized AX.25 header"))
        );

        let valid = [
            make_frame("APRS", "N0CALL", b"\x03\xf0hello\xc0\xdb"),
            make_frame("", "N0CALL", b"\x2f"),
        ];
        for frame in &valid {
            monitor.received_frame(
                &mut server,
                frame,
                TxFormat::Ax25,
                false,
                (0.0, 0.0),
                &mut messages,
            );
        }
        server.poll(&mut commands, &mut messages).unwrap();
        let expected: Vec<_> = valid
            .iter()
            .flat_map(|frame| ax25sound::kiss::encode(frame))
            .collect();
        let mut received = vec![0; expected.len()];
        client.read_exact(&mut received).unwrap();
        assert_eq!(received, expected);
        assert!(
            monitor
                .log
                .iter()
                .any(|entry| entry.text.contains("RX N0CALL>:"))
        );
    }

    #[test]
    fn monitor_limits_log_entries_and_preserves_frame_direction() {
        let mut monitor = Monitor::default();
        for i in 0..1000 {
            monitor.message(format!("entry {i}"));
        }
        monitor.frame(b"payload", FrameDirection::Tx);

        assert_eq!(monitor.log.len(), 1000);
        assert!(monitor.log.front().unwrap().text.ends_with("entry 1"));
        let last = monitor.log.back().unwrap();
        assert_eq!(last.direction, Some(FrameDirection::Tx));
        assert!(last.text.contains("TX raw ASCII"));
    }

    fn waterfall_for_tone(sample_rate: u32, hz: f32) -> Vec<f32> {
        let mut spectrum = Spectrum::new(sample_rate);
        for i in 0..spectrum.samples.len() {
            spectrum.push((std::f32::consts::TAU * hz * i as f32 / sample_rate as f32).sin());
        }
        spectrum.calculate(Speed::Afsk1200).0
    }

    #[test]
    fn waterfall_displays_tones_above_four_khz() {
        let spectrum = waterfall_for_tone(48_000, 5_000.0);
        let (index, db) = spectrum
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.total_cmp(b))
            .unwrap();
        let hz = index as f32 * 5500.0 / spectrum.len() as f32;
        assert!(
            (hz - 5000.0).abs() < 25.0 && *db > -3.0,
            "peak at {hz} Hz, {db} dB"
        );
    }

    #[test]
    fn waterfall_does_not_mirror_tones_above_nyquist() {
        let spectrum = waterfall_for_tone(8_000, 3_000.0);
        let column = |hz: f32| hz / 5500.0 * spectrum.len() as f32;
        assert!(spectrum[column(3000.0).ceil() as usize] > -3.0);
        assert!(
            spectrum[column(4000.0).floor() as usize + 1..]
                .iter()
                .all(|db| *db == SPECTRUM_FLOOR_DB)
        );
    }
}
