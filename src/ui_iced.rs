use crate::{
    audio,
    engine::{Engine, FrameDirection, Monitor, SPECTRUM_HZ, SharedMonitor},
    waterfall::{PLOT_BACKGROUND, ROWS, Waterfall},
};
use anyhow::Context;
use ax25sound::config::{CustomFilter, PttLine, RxFilter, Settings, Speed, TxFormat};
use iced::{
    Color, ContentFit, Element, Length, Subscription, Task, Theme,
    advanced::{
        Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
        widget::{Operation, Tree},
    },
    widget::{
        Space, button, canvas, checkbox, column, container, image, opaque, pick_list, row,
        scrollable, slider, stack, text, text_input, tooltip,
    },
    window,
};
use std::{
    fmt,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const IDLE_INTERVAL: Duration = Duration::from_millis(250);
const TEXT_SIZE: f32 = 14.0;
const AUDIO_MENU_WIDTH: f32 = 600.0;
const POSITIVE_COLOR: Color = Color::from_rgb8(144, 238, 144);
const SALMON_COLOR: Color = Color::from_rgb8(250, 160, 150);

fn validate_test_settings(settings: &Settings) -> anyhow::Result<()> {
    if settings.input_device.is_none()
        || (!settings.receive_only && settings.output_device.is_none())
        || settings.serial_port.is_some()
    {
        anyhow::bail!("Test instance requires explicitly selected audio devices and no serial PTT");
    }
    Ok(())
}

fn input_level_color(level: u32) -> Color {
    if level > 135 {
        Color::from_rgb8(255, 120, 120)
    } else if !(80..120).contains(&level) {
        Color::from_rgb8(255, 220, 80)
    } else {
        POSITIVE_COLOR
    }
}

fn input_level_description(level: u32) -> &'static str {
    match level {
        0..=49 => "BAD LOW",
        50..=79 => "LOW",
        80..=119 => "OK",
        120..=135 => "HIGH",
        _ => "BAD HIGH",
    }
}

fn window_icon() -> anyhow::Result<window::Icon> {
    let pixels = ::image::load_from_memory_with_format(
        include_bytes!("../ax25sound.ico"),
        ::image::ImageFormat::Ico,
    )
    .context("Failed to decode application icon")?
    .into_rgba8();
    let (width, height) = pixels.dimensions();
    window::icon::from_rgba(pixels.into_raw(), width, height)
        .context("Failed to create application window icon")
}

pub fn run(path: PathBuf, kiss_port: u16, test_instance: bool, start: bool) -> anyhow::Result<()> {
    let icon = window_icon()?;
    iced::application(
        move || App::new(path.clone(), kiss_port, test_instance, start),
        App::update,
        App::view,
    )
    .title(if test_instance {
        "AX25Sound - Experimental test instance"
    } else {
        "AX25Sound - Packet Radio Modem"
    })
    .settings(iced::Settings {
        default_text_size: TEXT_SIZE.into(),
        ..Default::default()
    })
    .window(window::Settings {
        size: iced::Size::new(993.0, 634.0),
        min_size: Some(iced::Size::new(900.0, 620.0)),
        exit_on_close_request: false,
        icon: Some(icon),
        ..Default::default()
    })
    .theme(|_: &App| Theme::Dark)
    .subscription(App::subscription)
    .run()?;
    Ok(())
}

#[derive(Clone, Debug)]
struct Choice<T> {
    value: T,
    label: String,
}

impl<T: PartialEq> PartialEq for Choice<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T> Choice<T> {
    fn new(value: T, label: impl Into<String>) -> Self {
        Self {
            value,
            label: label.into(),
        }
    }
}

impl<T> fmt::Display for Choice<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

#[derive(Clone, Copy, Debug)]
enum Number {
    InputChannel,
    OutputChannel,
    TxDelay,
    TxTail,
    Persistence,
    Slot,
    Dcd,
    KissPort,
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    Close(window::Id),
    ToggleModem,
    ToggleListen,
    RefreshDevices,
    UseDefaults,
    Input(Choice<Option<String>>),
    Output(Choice<Option<String>>),
    Serial(Choice<Option<String>>),
    Speed(Choice<Speed>),
    Format(Choice<TxFormat>),
    Filter(Choice<RxFilter>),
    EditCustom,
    CustomLow(String),
    CustomHigh(String),
    CustomSharp(bool),
    ApplyCustom,
    CancelCustom,
    PttLine(Choice<PttLine>),
    ReceiveOnly(bool),
    PttInverted(bool),
    Repair(bool),
    TxLevel(f32),
    Floor(f32),
    Dcd(u8),
    Number(Number, String),
    SettingsExpanded,
    Refresh(Option<u64>),
}

struct CustomDialog {
    speed: Speed,
    low: String,
    high: String,
    sharp: bool,
    error: Option<String>,
}

struct App {
    settings: Settings,
    path: PathBuf,
    kiss_port: u16,
    test_instance: bool,
    load_failed: bool,
    dirty_since: Option<Instant>,
    devices: audio::Devices,
    monitor: SharedMonitor,
    state: Monitor,
    engine: Option<Engine>,
    listen: Option<audio::Listen>,
    waterfall: Waterfall,
    waterfall_floor: f32,
    error: Option<String>,
    expanded: bool,
    numbers: [String; 8],
    custom_dialog: Option<CustomDialog>,
}

impl App {
    fn new(path: PathBuf, kiss_port: u16, test_instance: bool, start: bool) -> Self {
        let monitor = Arc::new(Mutex::new(Monitor::default()));
        let missing_settings = matches!(path.try_exists(), Ok(false));
        let (settings, load_failed, error) = match Settings::load(&path) {
            Ok(settings) => (settings, false, None),
            Err(error) => (Settings::default(), true, Some(format!("{error:#}"))),
        };
        let mut numbers = Self::number_values(&settings);
        if test_instance {
            numbers[Number::KissPort as usize] = kiss_port.to_string();
        }
        let mut app = Self {
            settings,
            path,
            kiss_port,
            test_instance,
            load_failed,
            dirty_since: None,
            devices: audio::Devices::default(),
            monitor,
            state: Monitor::default(),
            engine: None,
            listen: None,
            waterfall: Waterfall::new(),
            waterfall_floor: -65.0,
            error,
            expanded: false,
            numbers,
            custom_dialog: None,
        };
        app.refresh_devices();
        app.monitor
            .lock()
            .expect("monitor poisoned")
            .message(if test_instance {
                "Experimental test instance: use isolated audio devices; serial PTT is disabled."
            } else {
                "Ready."
            });
        app.warn_experimental_speed();
        app.state = app.monitor.lock().expect("monitor poisoned").clone();
        if start {
            if missing_settings {
                app.report(anyhow::anyhow!(
                    "Cannot start automatically: configure and save settings first"
                ));
            } else {
                app.start();
                app.state = app.monitor.lock().expect("monitor poisoned").clone();
            }
        }
        app
    }

    fn number_values(settings: &Settings) -> [String; 8] {
        [
            settings.input_channel.to_string(),
            settings.output_channel.to_string(),
            settings.tx_delay_ms.to_string(),
            settings.tx_tail_ms.to_string(),
            settings.persistence.to_string(),
            settings.slot_ms.to_string(),
            settings.dcd_threshold.to_string(),
            settings.kiss_port.to_string(),
        ]
    }

    fn report(&mut self, error: anyhow::Error) {
        let message = format!("{error:#}");
        self.monitor
            .lock()
            .expect("monitor poisoned")
            .message(format!("ERROR: {message}"));
        self.error = Some(message);
    }

    fn warn_experimental_speed(&self) {
        if matches!(self.settings.speed, Speed::Afsk600 | Speed::Afsk2400) {
            self.monitor
                .lock()
                .expect("monitor poisoned")
                .message(format!(
                    "WARNING: {} is experimental and has not yet been field tested.",
                    self.settings.speed.label()
                ));
        }
    }

    fn refresh_devices(&mut self) {
        match audio::devices() {
            Ok(devices) => self.devices = devices,
            Err(error) => self.report(error.context("Cannot enumerate audio/serial devices")),
        }
    }

    fn save(&mut self) -> bool {
        match self.settings.save(&self.path) {
            Ok(()) => {
                self.dirty_since = None;
                true
            }
            Err(error) => {
                self.dirty_since = Some(Instant::now());
                self.report(error);
                false
            }
        }
    }

    fn stop(&mut self) {
        if let Some(mut engine) = self.engine.take()
            && let Err(error) = engine.stop()
        {
            self.report(error);
        }
    }

    fn start(&mut self) {
        if self.engine.is_some() || self.load_failed || !self.numbers_valid() || !self.save() {
            return;
        }
        if self.test_instance
            && let Err(error) = validate_test_settings(&self.settings)
        {
            self.report(error);
            return;
        }
        let port = if self.test_instance {
            self.kiss_port
        } else {
            self.settings.kiss_port
        };
        match Engine::start(self.settings.clone(), self.monitor.clone(), port) {
            Ok(engine) => {
                self.engine = Some(engine);
                self.error = None;
            }
            Err(error) => {
                self.monitor.lock().expect("monitor poisoned").running = false;
                self.report(error);
            }
        }
    }

    fn numbers_valid(&self) -> bool {
        self.numbers.iter().enumerate().all(|(index, text)| {
            text.parse::<u32>().ok().is_some_and(|number| match index {
                0 | 1 => number <= 31,
                2 | 3 => number <= 10_000,
                4 => number <= 255,
                5 => (10..=2550).contains(&number),
                6 => (5..=95).contains(&number),
                7 => (1..=65535).contains(&number),
                _ => false,
            })
        })
    }

    fn set_number(&mut self, field: Number, value: String) {
        let index = field as usize;
        self.numbers[index] = value;
        let Ok(value) = self.numbers[index].parse::<u32>() else {
            return;
        };
        match field {
            Number::InputChannel if value <= 31 => self.settings.input_channel = value as usize,
            Number::OutputChannel if value <= 31 => self.settings.output_channel = value as usize,
            Number::TxDelay if value <= 10_000 => self.settings.tx_delay_ms = value,
            Number::TxTail if value <= 10_000 => self.settings.tx_tail_ms = value,
            Number::Persistence if value <= 255 => self.settings.persistence = value as u8,
            Number::Slot if (10..=2550).contains(&value) => self.settings.slot_ms = value,
            Number::Dcd if (5..=95).contains(&value) => {
                self.settings.dcd_threshold = value as u8;
                self.monitor.lock().expect("monitor poisoned").dcd_threshold = value as u8;
            }
            Number::KissPort if (1..=65535).contains(&value) && !self.test_instance => {
                self.settings.kiss_port = value as u16;
            }
            _ => {}
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        let interval = if self.state.running && self.settings.waterfall_enabled {
            Duration::from_millis(self.settings.waterfall_refresh_ms)
        } else {
            IDLE_INTERVAL
        };
        Subscription::batch([
            iced::time::every(interval).map(|_| Message::Tick),
            window::close_requests().map(Message::Close),
        ])
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let before = self.settings.clone();
        match message {
            Message::Tick => {
                if let Some(error) = self.listen.as_ref().and_then(audio::Listen::error) {
                    self.listen = None;
                    self.report(anyhow::anyhow!(error));
                }
                let state = self.monitor.lock().expect("monitor poisoned").clone();
                if !state.running && self.engine.is_some() {
                    self.stop();
                }
                self.waterfall
                    .update(&self.settings, &state, self.waterfall_floor);
                self.state = state;
                if self
                    .dirty_since
                    .is_some_and(|time| time.elapsed() >= Duration::from_secs(1))
                {
                    self.save();
                }
            }
            Message::Close(id) => {
                self.listen = None;
                self.stop();
                if !self.numbers_valid()
                    || (!self.load_failed && self.dirty_since.is_some() && !self.save())
                {
                    return Task::none();
                }
                return window::close(id);
            }
            Message::ToggleModem => {
                if self.state.running {
                    self.stop()
                } else {
                    self.start()
                }
            }
            Message::ToggleListen => {
                if self.listen.take().is_some() {
                    self.monitor
                        .lock()
                        .expect("monitor poisoned")
                        .message("Listen stopped.");
                } else {
                    match audio::Listen::open(&self.settings) {
                        Ok(listen) => {
                            self.monitor
                                .lock()
                                .expect("monitor poisoned")
                                .message(format!(
                                    "Listen: selected input channel -> {} (default playback).",
                                    listen.output_name
                                ));
                            self.listen = Some(listen);
                            self.error = None;
                        }
                        Err(error) => self.report(error.context("Cannot start Listen")),
                    }
                }
            }
            Message::RefreshDevices => self.refresh_devices(),
            Message::UseDefaults => {
                self.load_failed = false;
                self.error = None;
                self.save();
            }
            Message::Input(choice) if !self.state.running => {
                self.listen = None;
                self.settings.input_device = choice.value
            }
            Message::Output(choice) if !self.state.running && !self.settings.receive_only => {
                self.settings.output_device = choice.value
            }
            Message::Serial(choice) if !self.state.running && !self.settings.receive_only => {
                self.settings.serial_port = choice.value
            }
            Message::Speed(choice) if !self.state.running => {
                let changed = self.settings.speed != choice.value;
                self.settings.speed = choice.value;
                if matches!(self.settings.rx_bandpass, RxFilter::Custom(_)) {
                    self.settings.rx_bandpass =
                        RxFilter::Custom(self.settings.custom_filters.get(choice.value));
                }
                if changed {
                    self.warn_experimental_speed();
                }
            }
            Message::Format(choice) if !self.state.running => {
                self.settings.tx_format = choice.value
            }
            Message::PttLine(choice)
                if !self.state.running
                    && !self.settings.receive_only
                    && self.settings.serial_port.is_some() =>
            {
                self.settings.ptt_line = choice.value
            }
            Message::ReceiveOnly(value) if !self.state.running => {
                self.settings.receive_only = value
            }
            Message::PttInverted(value)
                if !self.state.running
                    && !self.settings.receive_only
                    && self.settings.serial_port.is_some() =>
            {
                self.settings.ptt_inverted = value
            }
            Message::Repair(value) if !self.state.running => self.settings.repair_ax25 = value,
            Message::TxLevel(value) if !self.state.running => self.settings.tx_level = value,
            Message::SettingsExpanded => self.expanded = !self.expanded,
            Message::Floor(value) => self.waterfall_floor = value,
            Message::Dcd(value) => {
                self.settings.dcd_threshold = value;
                self.numbers[Number::Dcd as usize] = value.to_string();
                self.monitor.lock().expect("monitor poisoned").dcd_threshold = value;
            }
            Message::Number(field, value)
                if (matches!(field, Number::Dcd) || !self.state.running)
                    && !(matches!(field, Number::KissPort) && self.test_instance) =>
            {
                if matches!(field, Number::InputChannel) {
                    self.listen = None;
                }
                self.set_number(field, value)
            }
            Message::Filter(choice) if choice.value != self.settings.rx_bandpass => {
                if let RxFilter::Custom(filter) = choice.value
                    && self.state.running
                {
                    let result = self
                        .state
                        .input_rate
                        .context("Input sample rate is unavailable")
                        .and_then(|rate| filter.validate_rate(rate));
                    if let Err(error) = result {
                        self.report(error);
                        return Task::none();
                    }
                }
                self.settings.rx_bandpass = choice.value;
                let mut state = self.monitor.lock().expect("monitor poisoned");
                state.rx_bandpass = choice.value;
                self.waterfall.clear(state.spectrum_sequence);
            }
            Message::EditCustom => {
                let speed = self.settings.speed;
                let filter = self.settings.custom_filters.get(speed);
                self.custom_dialog = Some(CustomDialog {
                    speed,
                    low: filter.low_hz.to_string(),
                    high: filter.high_hz.to_string(),
                    sharp: filter.sharp,
                    error: None,
                });
            }
            Message::CustomLow(value) => {
                if let Some(dialog) = &mut self.custom_dialog {
                    dialog.low = value;
                }
            }
            Message::CustomHigh(value) => {
                if let Some(dialog) = &mut self.custom_dialog {
                    dialog.high = value;
                }
            }
            Message::CustomSharp(value) => {
                if let Some(dialog) = &mut self.custom_dialog {
                    dialog.sharp = value;
                }
            }
            Message::CancelCustom => self.custom_dialog = None,
            Message::ApplyCustom => self.apply_custom_filter(),
            Message::Refresh(Some(ms)) => {
                self.settings.waterfall_refresh_ms = ms;
                self.settings.waterfall_enabled = true;
            }
            Message::Refresh(None) => {
                self.settings.waterfall_enabled = false;
                self.settings.waterfall_refresh_ms = 250;
                self.waterfall.clear(self.state.spectrum_sequence);
            }
            _ => {}
        }
        if before != self.settings && !self.load_failed {
            self.dirty_since = Some(Instant::now());
        }
        let current = self.monitor.lock().expect("monitor poisoned").clone();
        self.state = current;
        Task::none()
    }

    fn apply_custom_filter(&mut self) {
        let Some(dialog) = &self.custom_dialog else {
            return;
        };
        let result = (|| -> anyhow::Result<Settings> {
            anyhow::ensure!(
                dialog.speed == self.settings.speed,
                "Modem mode changed; reopen the custom filter"
            );
            let filter = CustomFilter {
                low_hz: dialog
                    .low
                    .parse()
                    .context("Enter a whole-number low cutoff in Hz")?,
                high_hz: dialog
                    .high
                    .parse()
                    .context("Enter a whole-number high cutoff in Hz")?,
                sharp: dialog.sharp,
            };
            filter.validate()?;
            if self.state.running {
                filter.validate_rate(
                    self.state
                        .input_rate
                        .context("Input sample rate is unavailable")?,
                )?;
            }
            anyhow::ensure!(
                !self.load_failed,
                "Resolve the settings load error before saving"
            );
            let mut settings = self.settings.clone();
            settings.custom_filters.set(dialog.speed, filter);
            settings.rx_bandpass = RxFilter::Custom(filter);
            settings.save(&self.path)?;
            Ok(settings)
        })();
        match result {
            Ok(settings) => {
                self.settings = settings;
                self.dirty_since = None;
                let mut state = self.monitor.lock().expect("monitor poisoned");
                state.rx_bandpass = self.settings.rx_bandpass;
                self.waterfall.clear(state.spectrum_sequence);
                self.custom_dialog = None;
            }
            Err(error) => {
                if let Some(dialog) = &mut self.custom_dialog {
                    dialog.error = Some(format!("{error:#}"));
                }
            }
        }
    }

    fn view(&self) -> Element<'_, Message> {
        let running = self.state.running;
        let controls = row![
            text("AX25Sound").color(Color::from_rgb8(90, 210, 230)),
            text("PACKET MODEM"),
            compact_button(if running { "Stop modem" } else { "Start modem" })
            .style(if running { button::primary } else { start_button_style })
            .on_press_maybe(
                (running || (!self.load_failed && self.numbers_valid()))
                    .then_some(Message::ToggleModem)
            ),
            text(if running { "ONLINE" } else { "STOPPED" }).color(if running {
                POSITIVE_COLOR
            } else {
                Color::from_rgb8(150, 150, 150)
            }),
            hint(text(if !running || !self.state.dcd_valid {
                "DCD --"
            } else if self.state.busy {
                "DCD BUSY"
            } else {
                "DCD CLEAR"
            })
            .color(if running && self.state.dcd_valid && self.state.busy {
                Color::from_rgb8(255, 120, 120)
            } else {
                Color::from_rgb8(150, 150, 150)
            }), "Packet-tone and symbol-timing carrier sense, independent of successful decoding. BUSY holds for 200 ms. DCD -- means unavailable (including half-duplex TX); missing or stale RX audio defers half-duplex TX. CLEAR is not permission to transmit: listen first. KISS full-duplex bypasses carrier sensing."),
            text("KISS TCP 127.0.0.1:"),
            self.number_input(Number::KissPort, !running && !self.test_instance, 65),
            text("| KISS port 0"),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center);

        let speeds = [
            Speed::Afsk1200,
            Speed::Afsk300,
            Speed::Afsk600,
            Speed::Afsk2400,
        ]
        .into_iter()
        .map(|value| Choice::new(value, value.label()))
        .collect::<Vec<_>>();
        let formats = [TxFormat::Ax25, TxFormat::Il2pCrc]
            .into_iter()
            .map(|value| Choice::new(value, format!("TX {}", value.label())))
            .collect::<Vec<_>>();
        let devices = row![
            text("Input"),
            device_picker(
                &self.devices.inputs,
                &self.settings.input_device,
                "System default",
                !running,
                Message::Input,
                188,
                Some(AUDIO_MENU_WIDTH)
            ),
            text("Output"),
            device_picker(
                &self.devices.outputs,
                &self.settings.output_device,
                "System default",
                !running && !self.settings.receive_only,
                Message::Output,
                188,
                Some(AUDIO_MENU_WIDTH)
            ),
            choice_picker(
                speeds,
                Choice::new(self.settings.speed, self.settings.speed.label()),
                !running,
                Message::Speed,
                160
            ),
            choice_picker(
                formats,
                Choice::new(
                    self.settings.tx_format,
                    format!("TX {}", self.settings.tx_format.label())
                ),
                !running,
                Message::Format,
                100
            ),
            compact_button("Refresh devices")
                .on_press_maybe((!running).then_some(Message::RefreshDevices)),
        ]
        .spacing(4)
        .align_y(iced::Alignment::Center);
        let lines = vec![
            Choice::new(PttLine::Rts, "RTS"),
            Choice::new(PttLine::Dtr, "DTR"),
        ];
        let ptt_enabled =
            !running && !self.settings.receive_only && self.settings.serial_port.is_some();
        let serial = row![
            checkbox(self.settings.receive_only)
                .label("RX only")
                .size(14)
                .on_toggle_maybe((!running).then_some(Message::ReceiveOnly)),
            text("PTT"),
            device_picker(
                &self.devices.serial,
                &self.settings.serial_port,
                "None / radio VOX",
                !running && !self.settings.receive_only,
                Message::Serial,
                150,
                None
            ),
            choice_picker(
                lines,
                Choice::new(
                    self.settings.ptt_line,
                    if self.settings.ptt_line == PttLine::Rts {
                        "RTS"
                    } else {
                        "DTR"
                    }
                ),
                ptt_enabled,
                Message::PttLine,
                60
            ),
            checkbox(self.settings.ptt_inverted)
                .label("Active low")
                .size(14)
                .on_toggle_maybe(ptt_enabled.then_some(Message::PttInverted)),
            text("Input ch"),
            self.number_input(Number::InputChannel, !running, 45),
            text("Output ch"),
            self.number_input(Number::OutputChannel, !running, 45),
        ]
        .spacing(5)
        .align_y(iced::Alignment::Center);

        let mut content = column![
            controls.wrap(),
            devices.wrap(),
            serial.wrap(),
            row![compact_button(if self.expanded {
                "- Modem settings"
            } else {
                "+ Modem settings"
            })
            .on_press(Message::SettingsExpanded),
            tooltip(
                compact_button(if self.listen.is_some() { "Stop listening" } else { "Listen" })
                    .on_press(Message::ToggleListen),
                "Play the selected input channel on the default playback device. Check routing to avoid feedback or radio VOX.",
                tooltip::Position::Bottom,
            )].spacing(5)
        ]
        .spacing(4);
        if self.expanded {
            let tx_slider: Element<'_, Message> = if running {
                container(text(format!("{:.2}", self.settings.tx_level)))
                    .width(130)
                    .into()
            } else {
                slider(0.0..=1.0, self.settings.tx_level, Message::TxLevel)
                    .step(0.01_f32)
                    .width(130)
                    .into()
            };
            let tx = row![
                text("TX level"),
                tx_slider,
                text(format!("{:.2}", self.settings.tx_level)),
                text("TX delay"),
                self.number_input(Number::TxDelay, !running, 62),
                text("ms"),
                text("TX tail"),
                self.number_input(Number::TxTail, !running, 62),
                text("ms"),
                text("Persistence"),
                self.number_input(Number::Persistence, !running, 55),
                text("Slot"),
                self.number_input(Number::Slot, !running, 62),
                text("ms"),
            ]
            .spacing(4)
            .align_y(iced::Alignment::Center);
            content = content.push(tx.wrap())
                            .push(checkbox(self.settings.repair_ax25).label("AX.25 single-bit repair (FIX_BITS 1)").size(14)
                                .on_toggle_maybe((!running).then_some(Message::Repair)))
                            .push(text("Half-duplex p-persistent CSMA. KISS parameter commands override this session only."))
                            .push(text("SignaLink USB: select its audio devices; PTT None / radio VOX. RTS/DTR is not CAT."))
                            .push(text("RX detects AX.25 and IL2P+CRC in parallel. Coordinate IL2P+CRC TX with the other radio."));
        }
        if let Some(error) = &self.error {
            content = content
                .push(text(format!("ERROR: {error}")).color(Color::from_rgb8(255, 120, 120)));
        }
        if self.load_failed {
            content = content.push(
                compact_button("Use defaults and replace invalid settings")
                    .on_press(Message::UseDefaults),
            );
        }
        if !self.numbers_valid() {
            content = content.push(text("Invalid number: KISS TCP port 1-65535; channels 0-31; TX delay/tail 0-10000 ms; persistence 0-255; slot 10-2550 ms; DCD 5-95%.")
                            .color(Color::from_rgb8(255, 120, 120)));
        }

        let level = self.state.input_level.filter(|_| running);
        let (level_text, level_color) = match level {
            Some(level) => (input_level_description(level), input_level_color(level)),
            None => ("--", Color::from_rgb8(150, 150, 150)),
        };
        let near_clip = level.is_some() && self.state.input_peak_db >= -0.5;
        let levels = if running && level.is_some() {
            format!(
                "Avg {:.0} / Peak {:.1} dBFS",
                self.state.input_db, self.state.input_peak_db
            )
        } else {
            "Avg -- / Peak -- dBFS".to_owned()
        };
        let mut header = row![
            text("RX WATERFALL"),
            text(levels),
            hint(
                row![
                    text(format!("Input {level_text}")).width(140).color(level_color),
                    canvas(InputMeter { level, color: level_color }).width(90).height(12),
                    text(if near_clip { "NEAR CLIP" } else { "" })
                        .width(75)
                        .color(Color::from_rgb8(255, 120, 120)),
                ]
                .spacing(4)
                .align_y(iced::Alignment::Center),
                "The bar shows recent input level, moving left or right from the suggested center. Aim between the outer marks using actual packet audio. LOW or BAD LOW can be normal when the radio is squelched. Hiss can be louder than packets. NEAR CLIP warns of a peak close to the digital limit; it does not prove clipping. This is not a measure of decode quality and cannot detect upstream distortion.",
            ),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center);
        if self.settings.speed == Speed::Afsk300 {
            header = header.push(text(format!(
                "AFSK offset {:+.0} Hz",
                self.state.tone_offset_hz
            )));
        }
        header = header
            .push(text("DCD threshold"))
            .push(hint(
                slider(5..=95, self.settings.dcd_threshold, Message::Dcd)
                    .step(1)
                    .width(150),
                "Live tone/timing quality threshold (default 30%). Lower is more sensitive; higher rejects more activity. Not dBFS, SNR, or UZ7HO's scale. Check that hiss stays CLEAR and actual packets show BUSY. Does not gate decoding; Floor only changes colours.",
            ))
            .push(self.number_input(Number::Dcd, true, 42))
            .push(text("%"));
        let filters = [
            RxFilter::Off,
            RxFilter::Bandpass,
            RxFilter::Sharp,
            RxFilter::Custom(self.settings.custom_filters.get(self.settings.speed)),
        ]
        .into_iter()
        .map(|value| Choice::new(value, value.label()))
        .collect::<Vec<_>>();
        let filter = row![
            text("RX filter"),
            choice_picker(
                filters,
                Choice::new(self.settings.rx_bandpass, self.settings.rx_bandpass.label()),
                true,
                Message::Filter,
                150
            ),
            compact_button("Custom...").on_press(Message::EditCustom),
            text("Refresh"),
            refresh_button("75 ms", Some(75), &self.settings),
            refresh_button("150 ms", Some(150), &self.settings),
            refresh_button("250 ms", Some(250), &self.settings),
            refresh_button("Off", None, &self.settings),
            text("Floor"),
            slider(-100.0..=-30.0, self.waterfall_floor, Message::Floor)
                .step(1.0_f32)
                .width(100),
            text(format!("{:.0} dB", self.waterfall_floor)),
        ]
        .spacing(5)
        .align_y(iced::Alignment::Center);

        let summary = row![
            text(if self.state.transmitting {
                "TX ACTIVE"
            } else {
                "TX idle"
            })
            .color(if self.state.transmitting {
                Color::from_rgb8(255, 120, 120)
            } else {
                Color::from_rgb8(150, 150, 150)
            }),
            text(status_summary(&self.state, self.settings.tx_format))
        ]
        .spacing(5);
        let log = self
            .state
            .log
            .iter()
            .fold(column![].spacing(0), |column, line| {
                let color = match line.direction {
                    Some(FrameDirection::Rx) => Some(POSITIVE_COLOR),
                    Some(FrameDirection::Tx) => Some(SALMON_COLOR),
                    None => None,
                };
                column.push(text(&line.text).color_maybe(color))
            });
        content = content
            .push(header.wrap())
            .push(filter.wrap())
            .push(waterfall_panel(
                &self.waterfall,
                &self.settings,
                &self.state,
            ))
            .push(summary)
            .push(
                scrollable(log)
                    .anchor_bottom()
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .push(text(if self.dirty_since.is_some() {
                "AX.25 + IL2P/CRC  |  Settings pending save"
            } else {
                "AX.25 + IL2P/CRC  |  Settings auto-save"
            }));
        let main: Element<'_, Message> = container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(8)
            .into();
        if let Some(dialog) = &self.custom_dialog {
            let mut fields = column![
                text(format!("Custom RX filter - {}", dialog.speed.label())).size(18),
                text("Cutoffs in Hz (the filter is not a brick wall):"),
                row![
                    text("Low"),
                    text_input("Hz", &dialog.low)
                        .on_input(Message::CustomLow)
                        .width(90),
                    text("High"),
                    text_input("Hz", &dialog.high)
                        .on_input(Message::CustomHigh)
                        .width(90),
                ]
                .spacing(8)
                .align_y(iced::Alignment::Center),
                checkbox(dialog.sharp)
                    .label("Sharper filtering")
                    .on_toggle(Message::CustomSharp),
                text("Narrow filters can distort or remove packet signals. DCD is unaffected."),
            ]
            .spacing(12);
            if let Some(error) = &dialog.error {
                fields = fields.push(text(error).color(SALMON_COLOR));
            }
            fields = fields.push(
                row![
                    button("Apply").on_press(Message::ApplyCustom),
                    button("Cancel").on_press(Message::CancelCustom)
                ]
                .spacing(10),
            );
            let modal = container(container(fields).padding(20).style(container::rounded_box))
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(|_| container::Style {
                    background: Some(Color::from_rgba(0.0, 0.0, 0.0, 0.65).into()),
                    ..Default::default()
                });
            stack![main, opaque(modal)].into()
        } else {
            main
        }
    }

    fn number_input(&self, field: Number, enabled: bool, width: u32) -> Element<'_, Message> {
        let input = text_input("", &self.numbers[field as usize])
            .padding([2, 4])
            .width(width);
        if enabled {
            input
                .on_input(move |value| Message::Number(field, value))
                .into()
        } else {
            input.into()
        }
    }
}

fn status_summary(state: &Monitor, format: TxFormat) -> String {
    let format_stats = match format {
        TxFormat::Ax25 => format!(
            "Bad FCS {} | AX.25 repaired {}",
            state.bad_fcs, state.repaired_frames
        ),
        TxFormat::Il2pCrc => format!(
            "IL2P {} | FEC recovered {} ({} symbols) | Rejected IL2P {}",
            state.il2p_frames, state.corrected_frames, state.corrected_symbols, state.rejected_il2p
        ),
    };
    format!(
        "| RX {} | TX {} | {} | Queue {} | KISS clients {}",
        state.rx_frames, state.tx_frames, format_stats, state.queued, state.clients
    )
}

fn compact_button<'a>(label: &'static str) -> button::Button<'a, Message> {
    button(label).padding([2, 6]).style(button::secondary)
}

fn start_button_style(theme: &Theme, status: button::Status) -> button::Style {
    if status == button::Status::Disabled {
        return button::secondary(theme, status);
    }
    let background = match status {
        button::Status::Hovered => Color::from_rgb8(255, 185, 175),
        _ => SALMON_COLOR,
    };
    button::Style {
        text_color: Color::BLACK,
        ..button::secondary(theme, status).with_background(background)
    }
}

fn hint<'a>(
    content: impl Into<Element<'a, Message>>,
    description: &'a str,
) -> Element<'a, Message> {
    tooltip(
        content,
        container(text(description).width(390))
            .padding(8)
            .style(container::rounded_box),
        tooltip::Position::Bottom,
    )
    .into()
}

fn refresh_button<'a>(
    label: &'static str,
    interval: Option<u64>,
    settings: &Settings,
) -> button::Button<'a, Message> {
    let active = match interval {
        Some(ms) => settings.waterfall_enabled && settings.waterfall_refresh_ms == ms,
        None => !settings.waterfall_enabled,
    };
    compact_button(label)
        .style(if active {
            button::primary
        } else {
            button::secondary
        })
        .on_press(Message::Refresh(interval))
}

fn choice_picker<'a, T: Clone + PartialEq + 'a>(
    options: Vec<Choice<T>>,
    selected: Choice<T>,
    enabled: bool,
    action: fn(Choice<T>) -> Message,
    width: u32,
) -> Element<'a, Message> {
    if enabled {
        pick_list(options, Some(selected), action)
            .padding([2, 5])
            .width(width)
            .into()
    } else {
        container(text(selected.label))
            .padding([2, 5])
            .width(width)
            .into()
    }
}

fn device_picker<'a>(
    devices: &[String],
    selected: &Option<String>,
    default: &str,
    enabled: bool,
    action: fn(Choice<Option<String>>) -> Message,
    width: u32,
    menu_width: Option<f32>,
) -> Element<'a, Message> {
    let mut options = vec![Choice::new(None, default)];
    options.extend(
        devices
            .iter()
            .cloned()
            .map(|device| Choice::new(Some(device.clone()), device)),
    );
    let label = selected.as_deref().unwrap_or(default);
    let max_chars = if width > 150 { 21 } else { 17 };
    let short = if label.chars().count() > max_chars {
        format!(
            "{}...",
            label.chars().take(max_chars - 3).collect::<String>()
        )
    } else {
        label.to_owned()
    };
    let selection = Choice::new(selected.clone(), short);
    let picker = choice_picker(options, selection, enabled, action, width);
    if enabled && let Some(menu_width) = menu_width {
        return Element::new(WideMenu {
            content: picker,
            menu_width,
        });
    }
    picker
}

struct WideMenu<'a, Renderer: renderer::Renderer> {
    content: Element<'a, Message, Theme, Renderer>,
    menu_width: f32,
}

impl<Renderer: renderer::Renderer> Widget<Message, Theme, Renderer> for WideMenu<'_, Renderer> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> iced::Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let size = node.size();
        layout::Node::with_children(
            size,
            vec![layout::Node::new(iced::Size::new(
                size.width.max(self.menu_width),
                size.height,
            ))],
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        // PickList uses its layout width for the menu; keep the closed field narrow.
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout.children().next().expect("menu layout"),
            renderer,
            viewport,
            translation,
        )
    }
}

fn waterfall_panel<'a>(
    waterfall: &'a Waterfall,
    settings: &Settings,
    state: &Monitor,
) -> Element<'a, Message> {
    let plot: Element<'_, Message> = if waterfall.has_history() {
        column(waterfall.visible_strips().map(|(strip, rows)| {
            let height = rows.len() as f32;
            match strip {
                Some(handle) => image(handle.clone())
                    .width(Length::Fill)
                    .height(height)
                    .content_fit(ContentFit::Fill)
                    .into(),
                None => Space::new().height(height).into(),
            }
        }))
        .into()
    } else {
        container(
            text(if !settings.waterfall_enabled {
                "Waterfall display off"
            } else if state.running {
                "Waiting for receive audio"
            } else {
                "Start the modem to view live audio"
            })
            .color(Color::from_rgb8(150, 150, 150)),
        )
        .center_x(Length::Fill)
        .center_y(ROWS as f32)
        .into()
    };
    let marker = canvas(Markers {
        tones: settings.speed.tones(),
        offset: if settings.speed == Speed::Afsk300 {
            state.tone_offset_hz
        } else {
            0.0
        },
    })
    .width(Length::Fill)
    .height(12);
    let axis = canvas(Axis).width(Length::Fill).height(18);
    container(column![marker, plot, axis])
        .width(Length::Fill)
        .padding(1)
        .style(|_| {
            container::Style::default()
                .background(PLOT_BACKGROUND)
                .border(iced::border::width(1).color(Color::from_rgb8(42, 54, 69)))
        })
        .into()
}

struct Markers {
    tones: (f64, f64),
    offset: f32,
}

struct Axis;

struct InputMeter {
    level: Option<u32>,
    color: Color,
}

fn input_meter_x(level: u32, width: f32) -> f32 {
    width * level.saturating_sub(50).min(100) as f32 / 100.0
}

impl canvas::Program<Message> for InputMeter {
    type State = ();

    fn draw(
        &self,
        _: &(),
        renderer: &iced::Renderer,
        _: &Theme,
        bounds: iced::Rectangle,
        _: iced::mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        frame.fill_rectangle(iced::Point::ORIGIN, bounds.size(), PLOT_BACKGROUND);
        if let Some(level) = self.level {
            let center = input_meter_x(100, bounds.width);
            let position = input_meter_x(level, bounds.width);
            frame.fill_rectangle(
                iced::Point::new(position.min(center), 0.0),
                iced::Size::new((position - center).abs(), bounds.height),
                self.color,
            );
        }
        for boundary in [80, 120] {
            frame.fill_rectangle(
                iced::Point::new(input_meter_x(boundary, bounds.width), 0.0),
                iced::Size::new(1.0, bounds.height),
                Color::from_rgb8(150, 150, 150),
            );
        }
        frame.fill_rectangle(
            iced::Point::new(input_meter_x(100, bounds.width), 0.0),
            iced::Size::new(1.0, bounds.height),
            Color::WHITE,
        );
        vec![frame.into_geometry()]
    }
}

fn frequency_x(hz: f32, width: f32) -> f32 {
    hz / SPECTRUM_HZ * width
}

impl canvas::Program<Message> for Axis {
    type State = ();

    fn draw(
        &self,
        _: &(),
        renderer: &iced::Renderer,
        _: &Theme,
        bounds: iced::Rectangle,
        _: iced::mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        for (hz, label) in [
            (0.0, "0 Hz"),
            (1000.0, "1 kHz"),
            (2000.0, "2 kHz"),
            (3000.0, "3 kHz"),
            (4000.0, "4 kHz"),
            (5000.0, "5 kHz"),
        ] {
            frame.fill_text(canvas::Text {
                content: label.to_owned(),
                position: iced::Point::new(frequency_x(hz, bounds.width), bounds.height / 2.0),
                align_x: if hz == 0.0 {
                    iced::widget::text::Alignment::Left
                } else {
                    iced::widget::text::Alignment::Center
                },
                align_y: iced::alignment::Vertical::Center,
                size: TEXT_SIZE.into(),
                color: Color::from_rgb8(150, 150, 150),
                ..Default::default()
            });
        }
        vec![frame.into_geometry()]
    }
}

impl canvas::Program<Message> for Markers {
    type State = ();

    fn draw(
        &self,
        _: &(),
        renderer: &iced::Renderer,
        _: &Theme,
        bounds: iced::Rectangle,
        _: iced::mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        frame.fill_rectangle(
            iced::Point::ORIGIN,
            bounds.size(),
            Color::from_rgb8(8, 14, 23),
        );
        for hz in [self.tones.0, self.tones.1] {
            let x = frequency_x(hz as f32 + self.offset, bounds.width);
            frame.fill_rectangle(
                iced::Point::new(x, 0.0),
                iced::Size::new(1.0, bounds.height),
                Color::from_rgb8(240, 180, 60),
            );
        }

        vec![frame.into_geometry()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::Rectangle;
    use iced::advanced::renderer::{Headless, Renderer as _};

    #[test]
    fn kiss_tcp_port_is_validated_saved_and_locked_when_running() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let mut app = App::new(path.clone(), 8001, false, false);
        assert_eq!(app.numbers[Number::KissPort as usize], "8001");
        for invalid in ["", "0", "65536", "abc"] {
            let _ = app.update(Message::Number(Number::KissPort, invalid.into()));
            assert!(!app.numbers_valid());
            assert_eq!(app.settings.kiss_port, 8001);
        }
        let _ = app.update(Message::Number(Number::KissPort, "65535".into()));
        assert!(app.numbers_valid());
        assert!(app.save());
        assert_eq!(Settings::load(&path).unwrap().kiss_port, 65535);
        let mut restored = App::new(path, 8001, false, false);
        assert_eq!(restored.numbers[Number::KissPort as usize], "65535");
        restored.monitor.lock().unwrap().running = true;
        let _ = restored.update(Message::Tick);
        let _ = restored.update(Message::Number(Number::KissPort, "8003".into()));
        assert_eq!(restored.settings.kiss_port, 65535);
    }

    #[test]
    fn kiss_tcp_port_is_used_for_binding_and_test_instance_remains_fixed() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new(directory.path().join("normal.json"), 8001, false, false);
        let _ = app.update(Message::Number(Number::KissPort, port.to_string()));
        app.start();
        assert!(
            app.error
                .as_deref()
                .unwrap()
                .contains(&format!("127.0.0.1:{port}"))
        );
        assert!(app.engine.is_none());

        let mut test_app = App::new(directory.path().join("test.json"), 8002, true, false);
        assert_eq!(test_app.numbers[Number::KissPort as usize], "8002");
        let _ = test_app.update(Message::Number(Number::KissPort, "8003".into()));
        assert_eq!(test_app.numbers[Number::KissPort as usize], "8002");
    }

    #[test]
    fn normal_instance_warns_when_experimental_speed_is_selected() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new(directory.path().join("settings.json"), 8001, false, false);
        for speed in [Speed::Afsk600, Speed::Afsk2400] {
            let _ = app.update(Message::Speed(Choice::new(speed, speed.label())));
            assert_eq!(app.settings.speed, speed);
            assert_eq!(app.kiss_port, 8001);
            let log = &app.state.log.back().unwrap().text;
            assert!(log.contains(speed.label()));
            assert!(log.contains("experimental"));
            assert!(log.contains("not yet been field tested"));
        }
        let log_len = app.state.log.len();
        for speed in [Speed::Afsk300, Speed::Afsk1200] {
            let _ = app.update(Message::Speed(Choice::new(speed, speed.label())));
            assert_eq!(app.state.log.len(), log_len);
        }
    }

    #[test]
    fn normal_instance_warns_when_experimental_speed_is_restored() {
        let directory = tempfile::tempdir().unwrap();
        for speed in [Speed::Afsk600, Speed::Afsk2400] {
            let path = directory.path().join(format!("{}.json", speed.baud()));
            Settings {
                speed,
                ..Settings::default()
            }
            .save(&path)
            .unwrap();
            let app = App::new(path, 8001, false, false);
            assert!(app.state.log.iter().any(|entry| {
                entry.text.contains(speed.label())
                    && entry.text.contains("experimental")
                    && entry.text.contains("not yet been field tested")
            }));
        }
    }

    #[test]
    fn custom_dialog_saves_only_valid_filters_for_selected_mode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let mut app = App::new(path.clone(), 8002, true, false);
        let _ = app.update(Message::EditCustom);
        let _ = app.update(Message::CustomLow("800".into()));
        let _ = app.update(Message::CustomHigh("700".into()));
        let _ = app.update(Message::ApplyCustom);
        assert!(app.custom_dialog.as_ref().unwrap().error.is_some());
        assert!(!path.exists());
        let _ = app.update(Message::CustomHigh("2700".into()));
        let _ = app.update(Message::ApplyCustom);
        let saved = Settings::load(&path).unwrap();
        assert_eq!(
            saved.rx_bandpass,
            RxFilter::Custom(CustomFilter {
                low_hz: 800,
                high_hz: 2700,
                sharp: false,
            })
        );
        let _ = app.update(Message::Speed(Choice::new(Speed::Afsk300, "300")));
        assert_eq!(
            app.settings.rx_bandpass,
            RxFilter::Custom(ax25sound::config::CustomFilters::default().get(Speed::Afsk300))
        );
        let _ = app.update(Message::Speed(Choice::new(Speed::Afsk1200, "1200")));
        assert_eq!(app.settings.rx_bandpass, saved.rx_bandpass);
    }

    #[test]
    fn custom_filter_above_running_nyquist_is_not_applied() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let mut app = App::new(path.clone(), 8002, true, false);
        {
            let mut monitor = app.monitor.lock().unwrap();
            monitor.running = true;
            monitor.input_rate = Some(8_000);
        }
        let _ = app.update(Message::Tick);
        let _ = app.update(Message::EditCustom);
        let _ = app.update(Message::CustomHigh("4000".into()));
        let _ = app.update(Message::ApplyCustom);
        assert!(
            app.custom_dialog
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("half")
        );
        assert_eq!(app.settings.rx_bandpass, RxFilter::Off);
        assert!(!path.exists());
    }

    #[test]
    fn custom_dialog_renders_over_main_window() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new(directory.path().join("settings.json"), 8002, true, false);
        let mut renderer = iced::futures::executor::block_on(iced::Renderer::new(
            iced::Font::default(),
            TEXT_SIZE.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
        let render = |app: &App, renderer: &mut iced::Renderer| {
            let size = iced::Size::new(993, 634);
            let viewport = Rectangle::with_size(iced::Size::new(993.0, 634.0));
            let mut view = app.view();
            let mut tree = Tree::new(view.as_widget());
            let node = view.as_widget_mut().layout(
                &mut tree,
                renderer,
                &layout::Limits::new(iced::Size::ZERO, viewport.size()),
            );
            renderer.reset(viewport);
            view.as_widget().draw(
                &tree,
                renderer,
                &Theme::Dark,
                &renderer::Style::default(),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &viewport,
            );
            renderer.screenshot(size, 1.0, Color::BLACK)
        };
        let before = render(&app, &mut renderer);
        let _ = app.update(Message::EditCustom);
        let after = render(&app, &mut renderer);
        assert!(
            before
                .iter()
                .zip(after.iter())
                .filter(|(a, b)| a != b)
                .count()
                > 10_000
        );
    }

    #[test]
    fn automatic_start_refuses_missing_settings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing.json");
        let app = App::new(path.clone(), 8002, true, true);
        assert!(app.engine.is_none());
        assert!(app.error.as_deref().unwrap().contains("configure and save"));
        assert!(!path.exists());
    }

    #[test]
    #[ignore = "requires AX25_TEST_INPUT and AX25_TEST_OUTPUT virtual audio devices"]
    fn automatic_start_opens_saved_test_setup() {
        let input = std::env::var("AX25_TEST_INPUT").expect("virtual input device");
        let output = std::env::var("AX25_TEST_OUTPUT").expect("virtual output device");
        assert!(input.starts_with("CABLE-") && output.starts_with("CABLE-"));
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let settings = Settings {
            input_device: Some(input),
            output_device: Some(output),
            serial_port: None,
            ..Settings::default()
        };
        settings.save(&path).unwrap();
        let mut app = App::new(path, port, true, true);
        assert!(app.state.running, "startup error: {:?}", app.error);
        std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        app.stop();
    }

    #[test]
    fn test_instance_requires_explicit_audio_and_disables_serial_ptt() {
        let mut settings = Settings::default();
        assert!(validate_test_settings(&settings).is_err());
        settings.input_device = Some("input".into());
        assert!(validate_test_settings(&settings).is_err());
        settings.output_device = Some("output".into());
        assert!(validate_test_settings(&settings).is_ok());
        settings.serial_port = Some("COM1".into());
        assert!(validate_test_settings(&settings).is_err());
        settings.serial_port = None;
        settings.receive_only = true;
        settings.output_device = None;
        assert!(validate_test_settings(&settings).is_ok());
    }

    #[test]
    fn input_level_colors_highlight_target_range() {
        let yellow = Color::from_rgb8(255, 220, 80);
        let red = Color::from_rgb8(255, 120, 120);
        assert_eq!(input_level_color(79), yellow);
        assert_eq!(input_level_color(80), POSITIVE_COLOR);
        assert_eq!(input_level_color(119), POSITIVE_COLOR);
        assert_eq!(input_level_color(120), yellow);
        assert_eq!(input_level_color(135), yellow);
        assert_eq!(input_level_color(136), red);
    }

    #[test]
    fn input_level_guidance_uses_agreed_ranges() {
        for (level, expected) in [
            (49, "BAD LOW"),
            (50, "LOW"),
            (79, "LOW"),
            (80, "OK"),
            (119, "OK"),
            (120, "HIGH"),
            (135, "HIGH"),
            (136, "BAD HIGH"),
        ] {
            assert_eq!(input_level_description(level), expected);
        }
    }

    #[test]
    fn input_meter_centers_on_100_and_limits_extremes() {
        for (level, expected) in [
            (0, 0.0),
            (50, 0.0),
            (80, 30.0),
            (100, 50.0),
            (120, 70.0),
            (150, 100.0),
            (200, 100.0),
        ] {
            assert_eq!(input_meter_x(level, 100.0), expected);
        }
    }

    #[test]
    fn software_waterfall_does_not_draw_outside_scrolling_rows() {
        let mut renderer = iced::futures::executor::block_on(iced::Renderer::new(
            iced::Font::default(),
            TEXT_SIZE.into(),
            Some("tiny-skia"),
        ))
        .expect("software renderer");
        let settings = Settings::default();
        let mut monitor = Monitor::default();
        let mut waterfall = Waterfall::new();
        let width = 988_u32;
        let viewport = Rectangle::with_size(iced::Size::new(width as f32, 180.0));
        for sequence in 1..=151 {
            monitor.spectrum_sequence = sequence;
            monitor.spectrum.fill(0.0);
            waterfall.update(&settings, &monitor, -65.0);
            if ![1, 2, 9, 10, 11, 15, 139, 140, 141, 151].contains(&sequence) {
                continue;
            }
            let mut panel = waterfall_panel(&waterfall, &settings, &monitor);
            let mut tree = Tree::new(panel.as_widget());
            let node = panel.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, viewport.size()),
            );
            let layout = Layout::new(&node);
            let plot = layout.child(0).child(1).bounds();
            renderer.reset(viewport);
            panel.as_widget().draw(
                &tree,
                &mut renderer,
                &Theme::Dark,
                &renderer::Style::default(),
                layout,
                mouse::Cursor::Unavailable,
                &viewport,
            );
            let pixels = renderer.screenshot(iced::Size::new(width, 180), 1.0, Color::BLACK);
            let x = width as usize / 2;
            for row in 0..ROWS {
                let i = (((plot.y as usize) + row) * width as usize + x) * 4;
                let pixel = &pixels[i..i + 3];
                if row < (sequence as usize).min(ROWS) {
                    assert!(
                        pixel[0] > 200,
                        "sequence={sequence}, row={row}, pixel={pixel:?}"
                    );
                } else {
                    assert!(
                        pixel[0] < 20,
                        "sequence={sequence}, row={row}, pixel={pixel:?}"
                    );
                }
            }
            for y in [
                plot.y as usize - 2,
                (plot.y as usize) + ROWS,
                (plot.y as usize) + ROWS + 2,
            ] {
                let i = (y * width as usize + x) * 4;
                let pixel = &pixels[i..i + 3];
                assert!(pixel[0] < 20, "sequence={sequence}, y={y}, pixel={pixel:?}");
            }
            for scale in [1.25_f32, 1.5, 2.0] {
                let physical_width = (width as f32 * scale) as u32;
                let physical_height = (180.0 * scale) as u32;
                let pixels = renderer.screenshot(
                    iced::Size::new(physical_width, physical_height),
                    scale,
                    Color::BLACK,
                );
                let x = physical_width as usize / 2;
                for y in [
                    ((plot.y - 2.0) * scale) as usize,
                    ((plot.y + ROWS as f32 + 2.0) * scale) as usize,
                ] {
                    let i = (y * physical_width as usize + x) * 4;
                    let pixel = &pixels[i..i + 3];
                    assert!(
                        pixel[0] < 20,
                        "sequence={sequence}, scale={scale}, y={y}, pixel={pixel:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn waterfall_fills_available_width_and_scrolls_one_row_per_update() {
        let mut renderer = iced::futures::executor::block_on(iced::Renderer::new(
            iced::Font::default(),
            TEXT_SIZE.into(),
            Some("tiny-skia"),
        ))
        .expect("software renderer");
        let settings = Settings::default();
        let mut monitor = Monitor::default();
        let mut waterfall = Waterfall::new();
        for sequence in 1..=15 {
            monitor.spectrum_sequence = sequence;
            monitor.spectrum.fill(if sequence.is_multiple_of(2) {
                -30.0
            } else {
                0.0
            });
            waterfall.update(&settings, &monitor, -65.0);
        }

        for width in [884, 977, 1200] {
            let plot_width = width as usize - 2;
            let viewport = Rectangle::with_size(iced::Size::new(width as f32, 180.0));
            let mut panel = waterfall_panel(&waterfall, &settings, &monitor);
            let mut tree = Tree::new(panel.as_widget());
            let node = panel.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, viewport.size()),
            );
            let layout = Layout::new(&node);
            let tracks = layout.child(0);
            let plot = tracks.child(1).bounds();
            assert_eq!(plot.width, plot_width as f32);
            assert_eq!(plot.height, 140.0);
            assert_eq!(plot.center_x(), viewport.center_x());
            for index in [0, 2] {
                let track = tracks.child(index).bounds();
                assert_eq!((track.x, track.width), (plot.x, plot.width));
            }

            renderer.reset(viewport);
            panel.as_widget().draw(
                &tree,
                &mut renderer,
                &Theme::Dark,
                &renderer::Style::default(),
                layout,
                mouse::Cursor::Unavailable,
                &viewport,
            );
            let pixels = renderer.screenshot(iced::Size::new(width, 180), 1.0, Color::BLACK);
            let pixel = |x: usize, y: usize| {
                let i = (y * width as usize + x) * 4;
                &pixels[i..i + 4]
            };
            let x = plot.x.floor() as usize;
            let y = plot.y as usize;
            let newest = pixel(x + 1, y);
            let previous = pixel(x + 1, y + 1);
            let blank = pixel(x + 1, y + 15);
            assert!(newest[0] > previous[0] && previous[0] > blank[0]);
            assert_eq!(pixel(x + plot_width - 2, y), newest);
            for row in 0..15 {
                let expected = if row % 2 == 0 { newest } else { previous };
                assert_eq!(
                    pixel(x + plot_width / 2, y + row),
                    expected,
                    "plot row {row}"
                );
            }
            let axis = tracks.child(2).bounds();
            let axis_rows = axis.y as usize..(axis.y + axis.height) as usize;
            let has_label = |columns: std::ops::Range<usize>| {
                axis_rows.clone().any(|y| {
                    columns.clone().any(|x| {
                        let color = pixel(x, y);
                        color[0] > 100 && color[0] == color[1] && color[1] == color[2]
                    })
                })
            };
            assert!(has_label(width as usize - 125..width as usize - 55));
            assert!(!has_label(width as usize - 45..width as usize - 1));
        }
    }
}
