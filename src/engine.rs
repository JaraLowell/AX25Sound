use crate::audio::{Audio, Health, Playback};
use anyhow::{Context, Result, bail};
use ax25sound::{
    config::{PttLine, RxFilter, Settings, Speed, TxFormat},
    dcd::DcdDetector,
    kiss::{Command, Server},
    modem::{Demodulator, ax25_addresses, modulate_packet},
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

pub const SPECTRUM_BINS: usize = 512;
pub const SPECTRUM_HZ: f32 = 4000.0;
pub const SPECTRUM_UPDATE_MS: u64 = 67;
const DCD_HOLD: Duration = Duration::from_millis(200);
const DCD_INPUT_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputLevel {
    Low,
    Ok,
    High,
}

#[derive(Default)]
struct InputLevelMeter {
    last_input: Option<Instant>,
    peaks: VecDeque<(Instant, f32)>,
    input_db: f32,
}

impl InputLevelMeter {
    fn update(&mut self, input_db: f32, peak: f32, now: Instant) {
        self.last_input = Some(now);
        self.input_db = input_db;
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
    }

    fn peak_db(&self, now: Instant) -> f32 {
        let peak = self
            .peaks
            .iter()
            .find(|(time, _)| now.duration_since(*time) < Duration::from_secs(1))
            .map_or(0.0, |(_, peak)| *peak);
        20.0 * peak.max(1e-5).log10()
    }

    fn level(&self, now: Instant) -> Option<InputLevel> {
        if now.duration_since(self.last_input?) >= Duration::from_secs(1) {
            return None;
        }
        if self.peak_db(now) >= -0.5 {
            Some(InputLevel::High)
        } else if self.input_db < -45.0 {
            Some(InputLevel::Low)
        } else {
            Some(InputLevel::Ok)
        }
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
    pub input_level: Option<InputLevel>,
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
    pub received_frame: bool,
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
            dcd_threshold: Settings::default().dcd_threshold,
            dcd_valid: false,
            rx_bandpass: RxFilter::Off,
            tone_offset_hz: 0.0,
            spectrum: vec![-100.0; SPECTRUM_BINS],
            spectrum_filter: RxFilter::Off,
            spectrum_sequence: 0,
            log: VecDeque::new(),
        }
    }
}

impl Monitor {
    pub fn message(&mut self, message: impl Into<String>) {
        self.push_message(message, false);
    }

    fn received_frame(&mut self, frame: &[u8]) {
        self.push_message(frame_ascii(frame), true);
    }

    fn push_message(&mut self, message: impl Into<String>, received_frame: bool) {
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
            received_frame,
        });
        while self.log.len() > 200 {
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

fn frame_ascii(frame: &[u8]) -> String {
    let (mut text, body) = if let Some(addresses) = ax25_addresses(frame) {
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
        (format!("RX {route}: "), &frame[addresses.len() * 7..])
    } else {
        (
            "RX raw ASCII (unrecognized AX.25 header): ".to_owned(),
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
    pub fn start(settings: Settings, monitor: SharedMonitor) -> Result<Self> {
        settings.validate()?;
        let server = Server::bind().context("Cannot listen on KISS TCP 127.0.0.1:8001")?;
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
                "Started {}. Audio RX {} Hz / {} ch, TX {} Hz / {} ch. KISS 127.0.0.1:8001",
                worker.settings.speed.label(),
                audio.input_rate,
                audio.input_channels,
                audio.output_rate,
                audio.output_channels,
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
    length: usize,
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
        self.input_level_meter.last_input = None;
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
        let peak = block
            .iter()
            .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
        self.input_level_meter.update(db, peak, Instant::now());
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
                self.server.broadcast(&frame, messages);
                let mut state = self.monitor.lock().expect("monitor poisoned");
                state.rx_frames += 1;
                state.message(format!(
                    "RX {}{} {} bytes -> KISS port 0 | audio level avg {} / peak {} (0-30, 100 ms)",
                    self.demod.last_format.label(),
                    if self.demod.last_repaired {
                        " [single-bit repaired]"
                    } else {
                        ""
                    },
                    frame.len(),
                    packet_audio_level(average),
                    packet_audio_level(peak)
                ));
                state.received_frame(&frame);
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
                    let length = tx.length;
                    self.tx = None;
                    self.reset_receivers()?;
                    let mut state = self.monitor.lock().expect("monitor poisoned");
                    state.tx_frames += 1;
                    state.message(format!("TX {length} bytes from KISS port 0"));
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
            length: frame.len(),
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
        if speed == Speed::Hf300 {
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
        let waterfall = (0..SPECTRUM_BINS)
            .map(|i| {
                let frequency = i as f32 * SPECTRUM_HZ / SPECTRUM_BINS as f32;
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
    use ax25sound::{config::Speed, kiss, modem::frame_bits};
    use crossbeam_channel::{Sender, bounded};
    use std::{io::Read, net::TcpStream};

    #[test]
    fn received_frame_log_entries_are_distinct_from_status_messages() {
        let mut monitor = Monitor::default();
        monitor.message("RX filter: band-pass");
        monitor.received_frame(b"unrecognized frame");
        assert!(!monitor.log[0].received_frame);
        assert!(monitor.log[1].received_frame);
        assert!(monitor.log[1].text.contains("RX raw ASCII"));
    }

    #[test]
    fn live_dcd_controls_ignore_louder_hiss_and_detect_quieter_packets() {
        let (mut worker, sender) = test_worker();
        let mut seed = 41_u32;
        let hiss: Vec<_> = (0..48_000)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed as f64 / f64::from(u32::MAX) - 0.5) as f32 * 0.8
            })
            .collect();
        let packet = modulate_packet(
            b"DCD must not depend on audio volume",
            &Settings {
                tx_level: 0.04,
                ..Settings::default()
            },
            48_000,
        )
        .unwrap();
        let stop = worker.stop.clone();
        let monitor = worker.monitor.clone();
        let thread = thread::spawn(move || worker.run());
        let observe = |threshold: u8, samples: &[f32], busy: bool, bandpass: bool| {
            {
                let mut state = monitor.lock().unwrap();
                state.dcd_threshold = threshold;
                state.rx_bandpass = if bandpass {
                    RxFilter::Bandpass
                } else {
                    RxFilter::Off
                };
            }
            let start = Instant::now();
            let deadline = start + Duration::from_secs(3);
            let mut blocks = samples.chunks(crate::audio::BLOCK).cycle();
            while Instant::now() < deadline {
                if sender
                    .send_timeout(blocks.next().unwrap().to_vec(), Duration::from_millis(100))
                    .is_err()
                {
                    return false;
                }
                thread::sleep(Duration::from_millis(10));
                let state = monitor.lock().unwrap();
                if start.elapsed() >= Duration::from_millis(300)
                    && state.dcd_valid
                    && state.busy == busy
                {
                    return true;
                }
            }
            false
        };
        let static_clear = observe(30, &hiss, false, false);
        let strict_clear = observe(95, &packet, false, false);
        let packet_busy = observe(30, &packet, true, false);
        let filtered_busy = observe(30, &packet, true, true);
        let static_clear_again = observe(30, &hiss, false, true);
        stop.store(true, Ordering::Release);
        thread.join().unwrap().unwrap();
        assert!(static_clear && static_clear_again, "hiss must not hold DCD");
        assert!(strict_clear, "a stricter live threshold must clear DCD");
        assert!(
            packet_busy && filtered_busy,
            "quieter packets assert DCD independently of RX filtering"
        );
    }

    #[test]
    fn input_level_reports_quiet_static_and_held_peaks() {
        let mut meter = InputLevelMeter::default();
        let now = Instant::now();
        assert_eq!(meter.level(now), None);

        meter.update(-60.0, 0.003, now);
        assert_eq!(meter.level(now), Some(InputLevel::Low));
        meter.update(-20.0, 0.3, now);
        assert_eq!(meter.level(now), Some(InputLevel::Ok));

        // Even when the average is low, a near-full-scale peak needs attention.
        meter.update(-17.0, 0.8, now);
        assert_eq!(meter.level(now), Some(InputLevel::Ok));
        meter.update(-60.0, 0.95, now);
        assert_eq!(meter.level(now), Some(InputLevel::High));
        assert!((meter.peak_db(now) - -0.4455).abs() < 0.001);
        let later = now + Duration::from_millis(900);
        meter.update(-20.0, 0.3, later);
        assert_eq!(meter.level(later), Some(InputLevel::High));
        assert_eq!(
            meter.level(now + Duration::from_secs(1)),
            Some(InputLevel::Ok)
        );
        assert!((meter.peak_db(now + Duration::from_secs(1)) - -10.4576).abs() < 0.001);
        assert_eq!(meter.level(later + Duration::from_secs(1)), None);
    }

    #[test]
    fn rx_audio_window_measures_recent_raw_samples_and_forgets_louder_history() {
        for rate in [8000, 44_100, 48_000, 192_000] {
            let mut meter = RxAudioWindow::new(rate);
            assert_eq!(meter.levels(), None);
            for _ in 0..rate / 5 {
                meter.push(0.9);
            }
            for _ in 0..rate / 10 {
                meter.push(0.125);
            }
            let (average, peak) = meter.levels().unwrap();
            let expected = 20.0 * 0.125_f32.log10();
            assert!((average - expected).abs() < 0.001, "{rate}: {average}");
            assert!((peak - expected).abs() < 0.001, "{rate}: {peak}");
            meter.clear();
            assert_eq!(meter.levels(), None);
            meter.push(-0.25);
            let (average, peak) = meter.levels().unwrap();
            assert!((average - 20.0 * 0.25_f32.log10()).abs() < 0.001);
            assert!((peak - average).abs() < 0.001);
        }
    }

    #[test]
    fn packet_audio_level_maps_and_clamps_dbfs_to_thirty_steps() {
        for (dbfs, expected) in [
            (-100.0, 0),
            (-45.0, 0),
            (-22.5, 15),
            (-15.3, 20),
            (-9.6, 24),
            (0.0, 30),
            (6.0, 30),
        ] {
            assert_eq!(packet_audio_level(dbfs), expected, "{dbfs} dBFS");
        }
    }

    fn test_worker() -> (Worker, Sender<Vec<f32>>) {
        let settings = Settings::default();
        let (sender, input) = bounded(64);
        let (_, errors) = bounded(8);
        let mut demod = Demodulator::new(settings.speed, 48_000);
        demod.set_bit_repair(settings.repair_ax25);
        let worker = Worker {
            demod,
            dcd: DcdDetector::new(settings.speed, 48_000),
            spectrum: Spectrum::new(48_000),
            filtered_spectrum: Spectrum::new(48_000),
            input,
            errors,
            health: Arc::new(Health::default()),
            playback: Arc::new(Playback {
                samples: crossbeam_queue::ArrayQueue::new(4096),
                remaining: std::sync::atomic::AtomicUsize::new(0),
                playing: AtomicBool::new(false),
                drain_ms: std::sync::atomic::AtomicU64::new(20),
            }),
            output_rate: 48_000,
            stop: Arc::new(AtomicBool::new(false)),
            monitor: Arc::new(Mutex::new(Monitor::default())),
            ptt: Ptt::open(&settings).unwrap(),
            server: Server::bind_address("127.0.0.1:0").unwrap(),
            settings,
            duplex: false,
            queued: VecDeque::new(),
            tx: None,
            quiet_since: Instant::now(),
            input_level_meter: InputLevelMeter::default(),
            rx_audio: RxAudioWindow::new(48_000),
            next_slot: Instant::now(),
            random: 123,
            dropped_input: 0,
        };
        (worker, sender)
    }

    #[test]
    fn filtered_spectrum_uses_actual_decoder_input_and_resets() {
        let samples: Vec<_> = (0..12_000)
            .map(|i| (std::f32::consts::TAU * 300.0 * i as f32 / 48_000.0).sin() * 0.4)
            .collect();
        for transmitting in [false, true] {
            let (mut worker, _) = test_worker();
            worker.demod.set_rx_filter(RxFilter::Sharp);
            if transmitting {
                worker.tx = Some(Transmission {
                    samples: Vec::new(),
                    cursor: 0,
                    length: 0,
                    drained_at: None,
                });
            }
            for block in samples.chunks(crate::audio::BLOCK) {
                worker.receive_block(block, 30, &mut Vec::new()).unwrap();
            }
            assert!(worker.spectrum.ready && worker.filtered_spectrum.ready);
            let raw = worker.spectrum.calculate(Speed::Vhf1200).0;
            let filtered = worker.filtered_spectrum.calculate(Speed::Vhf1200).0;
            let bin = (300.0 * SPECTRUM_BINS as f32 / SPECTRUM_HZ) as usize;
            assert!(raw[bin] - filtered[bin] > 25.0);
            worker.reset_receivers().unwrap();
            assert!(!worker.filtered_spectrum.ready);
        }
    }

    #[test]
    fn waterfall_tracks_live_filter_switches() {
        let (mut worker, sender) = test_worker();
        let samples: Vec<_> = (0..48_000)
            .map(|i| (std::f32::consts::TAU * 300.0 * i as f32 / 48_000.0).sin() * 0.4)
            .collect();
        let stop = worker.stop.clone();
        let monitor = worker.monitor.clone();
        let thread = thread::spawn(move || worker.run());
        let mut blocks = samples.chunks(crate::audio::BLOCK).cycle();
        let mut observe = |filter| {
            let sequence = {
                let mut state = monitor.lock().unwrap();
                state.rx_bandpass = filter;
                state.spectrum_sequence
            };
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if sender
                    .send_timeout(blocks.next().unwrap().to_vec(), Duration::from_millis(100))
                    .is_err()
                {
                    break;
                }
                thread::sleep(Duration::from_millis(3));
                let state = monitor.lock().unwrap();
                if state.spectrum_sequence > sequence {
                    let bin = (300.0 * SPECTRUM_BINS as f32 / SPECTRUM_HZ) as usize;
                    return Some(state.spectrum[bin]);
                }
            }
            None
        };
        let raw = observe(RxFilter::Off);
        let sharp = observe(RxFilter::Sharp);
        let restored = observe(RxFilter::Off);
        stop.store(true, Ordering::Release);
        thread.join().unwrap().unwrap();
        let (raw, sharp, restored) = (raw.unwrap(), sharp.unwrap(), restored.unwrap());
        assert!(raw - sharp > 25.0, "raw {raw}, sharp {sharp}");
        assert!(
            (raw - restored).abs() < 2.0,
            "raw {raw}, restored {restored}"
        );
    }

    fn shifted_afsk_packet(frame: &[u8], rate: u32, offset_hz: f64) -> Vec<f32> {
        let speed = Speed::Hf300;
        let delay_flags = (300 * speed.baud()).div_ceil(8000) as usize;
        let tail_flags = (100 * speed.baud()).div_ceil(8000) as usize;
        let (mark, space) = speed.tones();
        let mut tone = true;
        let mut phase = 0.0_f64;
        let mut noise = 17u32;
        let mut samples = Vec::new();
        for (symbol, bit) in frame_bits(frame, delay_flags, tail_flags)
            .into_iter()
            .enumerate()
        {
            if !bit {
                tone = !tone;
            }
            let frequency = (if tone { mark } else { space }) + offset_hz;
            let end = (symbol as u64 + 1) * u64::from(rate) / u64::from(speed.baud());
            while samples.len() < end as usize {
                noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
                let noise_sample = (noise as f32 / u32::MAX as f32 - 0.5) * 0.05;
                samples.push((phase.sin() * 0.5) as f32 + noise_sample + 0.1);
                phase = (phase + std::f64::consts::TAU * frequency / f64::from(rate))
                    % std::f64::consts::TAU;
            }
        }
        samples
    }

    #[test]
    fn decoded_audio_reaches_a_real_kiss_tcp_client_without_fcs() {
        let frame =
            b"\x9c\x9e\x86\x82\x98\x98\x60\x9c\x60\x86\x82\x98\x98\x61\x00\xf0binary:\xc0\xdb";
        for (format, repaired, rx_bandpass) in [
            (TxFormat::Ax25, false, RxFilter::Off),
            (TxFormat::Il2pCrc, false, RxFilter::Off),
            (TxFormat::Ax25, true, RxFilter::Off),
            (TxFormat::Ax25, false, RxFilter::Bandpass),
            (TxFormat::Il2pCrc, false, RxFilter::Bandpass),
            (TxFormat::Ax25, true, RxFilter::Bandpass),
            (TxFormat::Ax25, false, RxFilter::Sharp),
            (TxFormat::Il2pCrc, false, RxFilter::Sharp),
        ] {
            let (mut worker, sender) = test_worker();
            worker.settings.tx_format = format;
            worker.settings.tx_tail_ms = 10;
            worker.monitor.lock().unwrap().rx_bandpass = rx_bandpass;
            let samples = if repaired {
                let bits = ax25sound::modem::frame_bits(frame, 45, 2);
                let (mark, space) = worker.settings.speed.tones();
                let mut samples = Vec::new();
                let mut tone = true;
                let mut phase = 0.0_f64;
                for (i, bit) in bits.into_iter().enumerate() {
                    if !bit {
                        tone = !tone;
                    }
                    // Invert one transmitted tone symbol, not a decoded payload bit.
                    let raw = tone ^ (i == 45 * 8 + 3);
                    let step = std::f64::consts::TAU * if raw { mark } else { space } / 48_000.0;
                    for _ in 0..48_000 / worker.settings.speed.baud() {
                        samples.push(phase.sin() as f32 * 0.5);
                        phase = (phase + step) % std::f64::consts::TAU;
                    }
                }
                samples
            } else {
                modulate_packet(frame, &worker.settings, 48_000).unwrap()
            };
            let (expected_average, expected_peak) = if repaired { (24, 26) } else { (22, 24) };
            let mut audio = vec![0.9; 9600];
            audio.extend(samples);
            audio.extend(vec![0.9; crate::audio::BLOCK * 2]);
            for block in audio.chunks(crate::audio::BLOCK) {
                sender.send(block.to_vec()).unwrap();
            }
            let mut client = TcpStream::connect(worker.server.local_addr().unwrap()).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let stop = worker.stop.clone();
            let monitor = worker.monitor.clone();
            let thread = thread::spawn(move || {
                let result = worker.run();
                (result, worker.demod.stats)
            });
            let expected = kiss::encode(frame);
            let mut received = vec![0; expected.len()];
            let result = client.read_exact(&mut received);
            stop.store(true, Ordering::Release);
            let (run_result, stats) = thread.join().unwrap();
            run_result.unwrap();
            result.unwrap();
            assert_eq!(received, expected, "{format:?}");
            assert_eq!(monitor.lock().unwrap().rx_frames, 1);
            assert_eq!(stats.repaired_frames, u64::from(repaired));
            {
                let state = monitor.lock().unwrap();
                let summary = state
                    .log
                    .iter()
                    .find(|message| {
                        message
                            .text
                            .contains(" bytes -> KISS port 0 | audio level avg ")
                    })
                    .expect("RX summary includes audio levels");
                let (_, levels) = summary.text.split_once(" | audio level avg ").unwrap();
                let (average, peak) = levels.split_once(" / peak ").unwrap();
                let average: u8 = average.parse().unwrap();
                let peak: u8 = peak
                    .strip_suffix(" (0-30, 100 ms)")
                    .unwrap()
                    .parse()
                    .unwrap();
                assert_eq!(average, expected_average, "{}", summary.text);
                assert_eq!(peak, expected_peak, "{}", summary.text);
            }
            assert_eq!(
                monitor.lock().unwrap().log.iter().any(|message| message
                    .text
                    .contains(&format!("RX filter: {}", rx_bandpass.label()))),
                rx_bandpass != RxFilter::Off,
            );
            assert!(monitor.lock().unwrap().log.iter().any(|message| {
                message.received_frame
                    && message
                        .text
                        .ends_with(r"RX N0CALL>NOCALL: \x00\xF0binary:\xC0\xDB")
            }));
            assert_eq!(
                monitor
                    .lock()
                    .unwrap()
                    .log
                    .iter()
                    .any(|message| message.text.contains("[single-bit repaired]")),
                repaired
            );
        }
    }

    #[test]
    fn ascii_monitor_decodes_ssids_and_digipeaters_and_escapes_binary() {
        let frame = b"\x9c\x9e\x86\x82\x98\x98\x64\x9c\x60\x86\x82\x98\x98\x7e\
            \xa4\x8a\x98\x82\xb2\x40\xe1\x03\xf0Hello\r\n\t\x00\x1b\x7f\x80\xc0\xdb\\end";
        assert_eq!(
            frame_ascii(frame),
            r"RX N0CALL-15>NOCALL-2,RELAY*: \x03\xF0Hello\r\n\t\x00\x1B\x7F\x80\xC0\xDB\\end"
        );
    }

    #[test]
    fn ascii_monitor_preserves_control_bytes_and_reports_unrecognized_headers() {
        let mut frame = b"\x9c\x9e\x86\x82\x98\x98\x60\x9c\x60\x86\x82\x98\x98\x61".to_vec();
        let cases: &[(&[u8], &str)] = &[
            (&[0x01], r"\x01"),
            (&[0x00, 0x02, 0xf0, b'A'], r"\x00\x02\xF0A"),
            (&[0x2f], "/"),
        ];
        for &(body, expected) in cases {
            frame.truncate(14);
            frame.extend(body);
            assert_eq!(frame_ascii(&frame), format!("RX N0CALL>NOCALL: {expected}"));
        }
        for (frame, expected) in [
            (&b""[..], ""),
            (&b"short\r\n"[..], r"short\r\n"),
            (&b"\xff\x00"[..], r"\xFF\x00"),
            (
                &frame[..14],
                r"\x9C\x9E\x86\x82\x98\x98`\x9C`\x86\x82\x98\x98a",
            ),
        ] {
            assert_eq!(
                frame_ascii(frame),
                format!("RX raw ASCII (unrecognized AX.25 header): {expected}")
            );
        }
    }

    #[test]
    fn tx_waits_for_clear_channel_and_playback_drain_before_counting_sent() {
        let (mut worker, _) = test_worker();
        let frame = b"binary frame \xc0\xdb\xff".to_vec();
        worker.command(Command::Data(frame.clone()));
        worker.command(Command::Persistence(255));
        worker.transmit().unwrap();
        assert!(worker.tx.is_none(), "must not TX on a busy channel");
        worker.quiet_since = Instant::now() - Duration::from_secs(1);
        worker.input_level_meter.update(-100.0, 0.0, Instant::now());
        worker.next_slot = Instant::now();
        worker.transmit().unwrap();
        assert!(worker.tx.is_some());
        let mut audio = Vec::new();
        while worker.playback.remaining.load(Ordering::Acquire) > 0 {
            worker.transmit().unwrap();
            while let Some(sample) = worker.playback.samples.pop() {
                audio.push(sample);
                worker.playback.remaining.fetch_sub(1, Ordering::AcqRel);
            }
        }
        worker.transmit().unwrap();
        assert_eq!(
            worker.monitor.lock().unwrap().tx_frames,
            0,
            "still in hardware drain guard"
        );
        worker.tx.as_mut().unwrap().drained_at = Some(Instant::now());
        worker.transmit().unwrap();
        assert!(worker.tx.is_none());
        assert_eq!(worker.monitor.lock().unwrap().tx_frames, 1);
        let mut demod = Demodulator::new(Speed::Vhf1200, 48_000);
        assert_eq!(
            audio
                .into_iter()
                .filter_map(|s| demod.push(s))
                .collect::<Vec<_>>(),
            [frame]
        );
    }

    #[test]
    fn detected_packet_defers_queued_tx_until_hold_expires_with_fresh_clear_audio() {
        let (mut worker, sender) = test_worker();
        worker.command(Command::Persistence(255));
        worker.command(Command::Data(b"queued outgoing packet".to_vec()));
        worker.quiet_since = Instant::now() - Duration::from_secs(1);
        worker.transmit().unwrap();
        assert!(worker.tx.is_none(), "missing input is not a clear channel");
        worker.input_level_meter.last_input = Some(Instant::now() - DCD_INPUT_TIMEOUT);
        worker.transmit().unwrap();
        assert!(worker.tx.is_none(), "stale input must defer TX");

        worker.input_level_meter.update(-100.0, 0.0, Instant::now());
        sender.send(vec![0.0; crate::audio::BLOCK]).unwrap();
        worker.transmit().unwrap();
        assert!(worker.tx.is_none(), "unexamined input must defer TX");
        worker.input.try_recv().unwrap();

        let packet = modulate_packet(b"incoming packet", &worker.settings, 48_000).unwrap();
        let mut messages = Vec::new();
        worker
            .receive_block(&packet[..9600], 30, &mut messages)
            .unwrap();
        assert_eq!(
            worker.monitor.lock().unwrap().rx_frames,
            0,
            "DCD must assert during preamble, before CRC"
        );
        assert!(worker.dcd.quality >= 30.0);
        worker.transmit().unwrap();
        assert!(
            worker.tx.is_none(),
            "detected activity must defer queued TX"
        );

        worker
            .receive_block(&vec![0.0; 4800], 30, &mut messages)
            .unwrap();
        let last_busy = worker.quiet_since;
        let deadline = Instant::now() + Duration::from_secs(2);
        while worker.tx.is_none() && Instant::now() < deadline {
            worker
                .receive_block(&vec![0.0; crate::audio::BLOCK], 30, &mut messages)
                .unwrap();
            worker.transmit().unwrap();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            worker.tx.is_some(),
            "clear channel must eventually release queued TX"
        );
        assert!(
            last_busy.elapsed() >= DCD_HOLD,
            "must respect the busy hold"
        );
    }

    #[test]
    fn full_duplex_remains_an_explicit_carrier_sense_override() {
        let (mut worker, _) = test_worker();
        worker.command(Command::Data(b"explicit full-duplex packet".to_vec()));
        worker.command(Command::FullDuplex(true));
        worker.transmit().unwrap();
        assert!(worker.tx.is_some());
    }

    #[test]
    fn delayed_but_contiguous_input_rearms_dcd_without_discarding_the_received_frame() {
        let (mut worker, _) = test_worker();
        let frame: Vec<_> = (0..128).collect();
        let samples = modulate_packet(&frame, &worker.settings, 48_000).unwrap();
        let (first, second) = samples.split_at(samples.len() / 2);
        let mut messages = Vec::new();
        worker.receive_block(first, 30, &mut messages).unwrap();
        assert_eq!(worker.monitor.lock().unwrap().rx_frames, 0);
        worker.input_level_meter.last_input = Some(Instant::now() - DCD_INPUT_TIMEOUT);
        worker.quiet_since = Instant::now() - Duration::from_secs(1);
        worker.receive_block(second, 30, &mut messages).unwrap();
        assert_eq!(worker.monitor.lock().unwrap().rx_frames, 1);
        assert!(worker.channel_busy());
    }

    #[test]
    fn receive_only_rejects_kiss_tx_and_il2p_rejects_oversized_frames() {
        let (mut worker, _) = test_worker();
        worker.settings.receive_only = true;
        worker.command(Command::Data(vec![1; 30]));
        assert!(worker.queued.is_empty());
        assert!(
            worker
                .monitor
                .lock()
                .unwrap()
                .log
                .back()
                .unwrap()
                .text
                .contains("RX only")
        );
        worker.settings.receive_only = false;
        worker.settings.tx_format = TxFormat::Il2pCrc;
        worker.command(Command::Data(vec![1; 1024]));
        assert!(worker.queued.is_empty());
        worker.command(Command::Data(vec![1; 1023]));
        assert_eq!(worker.queued.len(), 1);
    }

    #[test]
    fn waterfall_finds_a_real_audio_tone() {
        for rate in [44_100, 48_000, 96_000] {
            let mut spectrum = Spectrum::new(rate);
            for i in 0..rate / 5 {
                spectrum
                    .push((std::f32::consts::TAU * 2200.0 * i as f32 / rate as f32).sin() * 0.5);
            }
            let (bins, _) = spectrum.calculate(Speed::Vhf1200);
            let (index, db) = bins
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .unwrap();
            let hz = index as f32 * SPECTRUM_HZ / SPECTRUM_BINS as f32;
            assert!((hz - 2200.0).abs() < 60.0, "{rate}: {hz}");
            assert!(*db > -10.0 && *db < 0.0, "{db}");
        }
    }

    #[test]
    fn estimates_shared_afsk_tone_offsets_from_the_audio_spectrum() {
        let frame: Vec<_> = (0..64).map(|byte| (byte * 73 + 11) as u8).collect();
        for rate in [8_000, 44_100, 48_000, 96_000, 192_000] {
            for expected_offset in [-75.0_f32, 55.0_f32] {
                let samples = shifted_afsk_packet(&frame, rate, f64::from(expected_offset));
                let mut spectrum = Spectrum::new(rate);
                let mut estimated_offset = 0.0;
                let update_samples = (u64::from(rate) * SPECTRUM_UPDATE_MS / 1000) as usize;
                for block in samples.chunks(update_samples) {
                    for &sample in block {
                        spectrum.push(sample);
                    }
                    if spectrum.ready {
                        let (_, offset) = spectrum.calculate(Speed::Hf300);
                        estimated_offset = offset;
                    }
                }
                assert!(
                    (estimated_offset - expected_offset).abs() < 30.0,
                    "{rate} Hz sample rate, expected {expected_offset} Hz, got {estimated_offset} Hz"
                );
            }
        }
    }

    #[test]
    fn spectrum_tuning_decodes_frequency_shifted_ax25() {
        let frame: Vec<_> = (0..64).map(|byte| (byte * 73 + 11) as u8).collect();
        let rate = 48_000;
        let update_samples = (u64::from(rate) * SPECTRUM_UPDATE_MS / 1000) as usize;
        for expected_offset in [-75.0, 55.0] {
            let samples = shifted_afsk_packet(&frame, rate, expected_offset);
            let mut spectrum = Spectrum::new(rate);
            let mut demod = Demodulator::new(Speed::Hf300, rate);
            let mut decoded = Vec::new();
            for block in samples.chunks(update_samples) {
                for &sample in block {
                    spectrum.push(sample);
                    if let Some(frame) = demod.push(sample) {
                        decoded.push(frame);
                    }
                }
                if spectrum.ready {
                    let (_, offset) = spectrum.calculate(Speed::Hf300);
                    demod.set_tone_offset(offset).unwrap();
                }
            }
            assert!(
                decoded.contains(&frame),
                "failed to decode at {expected_offset:+.0} Hz; tracked {:+.1} Hz",
                spectrum.tone_offset_hz
            );
        }
    }

    #[test]
    fn single_audio_tone_does_not_change_afsk_offset() {
        let rate = 48_000;
        let mut spectrum = Spectrum::new(rate);
        for sample_index in 0..rate / 2 {
            let phase = std::f32::consts::TAU * 1650.0 * sample_index as f32 / rate as f32;
            spectrum.push(phase.sin() * 0.5);
        }
        let (_, offset) = spectrum.calculate(Speed::Hf300);
        assert_eq!(offset, 0.0);
    }
}
