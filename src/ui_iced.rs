use crate::{
    audio,
    engine::{Engine, InputLevel, Monitor, SPECTRUM_BINS, SPECTRUM_HZ, SharedMonitor},
    waterfall::{ROWS, Waterfall},
};
use anyhow::Context;
use ax25sound::config::{PttLine, RxFilter, Settings, Speed, TxFormat};
use iced::{
    Color, ContentFit, Element, Length, Subscription, Task, Theme,
    advanced::{
        Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
        widget::{Operation, Tree},
    },
    widget::{
        button, canvas, checkbox, column, container, image, pick_list, row, scrollable, slider,
        text, text_input, tooltip,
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

pub fn run(path: PathBuf) -> anyhow::Result<()> {
    let icon = window_icon()?;
    iced::application(move || App::new(path.clone()), App::update, App::view)
        .title("AX25Sound - Packet Radio Modem")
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
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    Close(window::Id),
    ToggleModem,
    RefreshDevices,
    UseDefaults,
    Input(Choice<Option<String>>),
    Output(Choice<Option<String>>),
    Serial(Choice<Option<String>>),
    Speed(Choice<Speed>),
    Format(Choice<TxFormat>),
    Filter(Choice<RxFilter>),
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

struct App {
    settings: Settings,
    path: PathBuf,
    load_failed: bool,
    dirty_since: Option<Instant>,
    devices: audio::Devices,
    monitor: SharedMonitor,
    state: Monitor,
    engine: Option<Engine>,
    waterfall: Waterfall,
    waterfall_image: Option<image::Handle>,
    waterfall_floor: f32,
    error: Option<String>,
    expanded: bool,
    numbers: [String; 7],
}

impl App {
    fn new(path: PathBuf) -> Self {
        let monitor = Arc::new(Mutex::new(Monitor::default()));
        let (settings, load_failed, error) = match Settings::load(&path) {
            Ok(settings) => (settings, false, None),
            Err(error) => (Settings::default(), true, Some(format!("{error:#}"))),
        };
        let numbers = Self::number_values(&settings);
        let mut app = Self {
            settings,
            path,
            load_failed,
            dirty_since: None,
            devices: audio::Devices::default(),
            monitor,
            state: Monitor::default(),
            engine: None,
            waterfall: Waterfall::new(),
            waterfall_image: None,
            waterfall_floor: -65.0,
            error,
            expanded: false,
            numbers,
        };
        app.refresh_devices();
        app.monitor
            .lock()
            .expect("monitor poisoned")
            .message("Ready.");
        app.state = app.monitor.lock().expect("monitor poisoned").clone();
        app
    }

    fn number_values(settings: &Settings) -> [String; 7] {
        [
            settings.input_channel.to_string(),
            settings.output_channel.to_string(),
            settings.tx_delay_ms.to_string(),
            settings.tx_tail_ms.to_string(),
            settings.persistence.to_string(),
            settings.slot_ms.to_string(),
            settings.dcd_threshold.to_string(),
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
        match Engine::start(self.settings.clone(), self.monitor.clone()) {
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
                let state = self.monitor.lock().expect("monitor poisoned").clone();
                if !state.running && self.engine.is_some() {
                    self.stop();
                }
                if self.waterfall.update(
                    &self.settings,
                    &state,
                    self.waterfall_floor,
                    Instant::now(),
                ) {
                    self.waterfall_image = Some(image::Handle::from_rgba(
                        SPECTRUM_BINS as u32,
                        ROWS as u32,
                        self.waterfall.rgba(),
                    ));
                }
                self.state = state;
                if self
                    .dirty_since
                    .is_some_and(|time| time.elapsed() >= Duration::from_secs(1))
                {
                    self.save();
                }
            }
            Message::Close(id) => {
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
            Message::RefreshDevices => self.refresh_devices(),
            Message::UseDefaults => {
                self.load_failed = false;
                self.error = None;
                self.save();
            }
            Message::Input(choice) if !self.state.running => {
                self.settings.input_device = choice.value
            }
            Message::Output(choice) if !self.state.running && !self.settings.receive_only => {
                self.settings.output_device = choice.value
            }
            Message::Serial(choice) if !self.state.running && !self.settings.receive_only => {
                self.settings.serial_port = choice.value
            }
            Message::Speed(choice) if !self.state.running => self.settings.speed = choice.value,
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
                if matches!(field, Number::Dcd) || !self.state.running =>
            {
                self.set_number(field, value)
            }
            Message::Filter(choice) if choice.value != self.settings.rx_bandpass => {
                self.settings.rx_bandpass = choice.value;
                let mut state = self.monitor.lock().expect("monitor poisoned");
                state.rx_bandpass = choice.value;
                self.waterfall.clear(state.spectrum_sequence);
                self.waterfall_image = None;
            }
            Message::Refresh(Some(ms)) => {
                self.settings.waterfall_refresh_ms = ms;
                self.settings.waterfall_enabled = true;
            }
            Message::Refresh(None) => {
                self.settings.waterfall_enabled = false;
                self.settings.waterfall_refresh_ms = 250;
                self.waterfall.clear(self.state.spectrum_sequence);
                self.waterfall_image = None;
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
    fn view(&self) -> Element<'_, Message> {
        let running = self.state.running;
        let controls = row![
            text("AX25Sound").color(Color::from_rgb8(90, 210, 230)),
            text("PACKET MODEM"),
            compact_button(if running { "Stop modem" } else { "Start modem" }).on_press_maybe(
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
            text("KISS TCP 127.0.0.1:8001 | port 0"),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center);

        let speeds = [Speed::Vhf1200, Speed::Hf300]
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
            compact_button(if self.expanded {
                "- Modem settings"
            } else {
                "+ Modem settings"
            })
            .on_press(Message::SettingsExpanded)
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
            content = content.push(text("Invalid number: channels 0-31; TX delay/tail 0-10000 ms; persistence 0-255; slot 10-2550 ms; DCD 5-95%.")
                            .color(Color::from_rgb8(255, 120, 120)));
        }

        let (level_text, level_color) = match self.state.input_level {
            Some(InputLevel::Low) if running => ("LO", Color::from_rgb8(255, 120, 120)),
            Some(InputLevel::Ok) if running => ("OK", POSITIVE_COLOR),
            Some(InputLevel::High) if running => ("HIGH", Color::from_rgb8(255, 120, 120)),
            _ => ("--", Color::from_rgb8(150, 150, 150)),
        };
        let levels = if running && self.state.input_level.is_some() {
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
            hint(text(format!("Input {level_text}"))
                .width(78)
                .color(level_color), "LO: average below -45 dBFS, including squelched silence. HIGH: a peak reached -0.5 dBFS. Peak is the maximum over the last second. OK indicates level, not signal quality or freedom from upstream distortion."),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center);
        if self.settings.speed == Speed::Hf300 {
            header = header.push(text(format!(
                "AFSK offset {:+.0} Hz",
                self.state.tone_offset_hz
            )));
        }
        header = header
            .push(text("Floor"))
            .push(
                slider(-100.0..=-30.0, self.waterfall_floor, Message::Floor)
                    .step(1.0_f32)
                    .width(100),
            )
            .push(text(format!("{:.0} dB", self.waterfall_floor)))
            .push(text("DCD threshold"))
            .push(hint(
                slider(5..=95, self.settings.dcd_threshold, Message::Dcd)
                    .step(1)
                    .width(150),
                "Live tone/timing quality threshold (default 30%). Lower is more sensitive; higher rejects more activity. Not dBFS, SNR, or UZ7HO's scale. Check that hiss stays CLEAR and actual packets show BUSY. Does not gate decoding; Floor only changes colours.",
            ))
            .push(self.number_input(Number::Dcd, true, 42))
            .push(text("%"));
        let filters = [RxFilter::Off, RxFilter::Bandpass, RxFilter::Sharp]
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
            text("Refresh"),
            refresh_button("75 ms", Some(75), &self.settings),
            refresh_button("150 ms", Some(150), &self.settings),
            refresh_button("250 ms", Some(250), &self.settings),
            refresh_button("Off", None, &self.settings),
        ]
        .spacing(5)
        .align_y(iced::Alignment::Center);

        let plot: Element<'_, Message> = match &self.waterfall_image {
            Some(handle) if self.settings.waterfall_enabled => image(handle.clone())
                .width(Length::Fill)
                .height(ROWS as f32)
                .content_fit(ContentFit::Fill)
                .into(),
            _ => container(text(if !self.settings.waterfall_enabled {
                "Waterfall display off"
            } else if running {
                "Waiting for receive audio"
            } else {
                "Start the modem to view live audio"
            }))
            .center_x(Length::Fill)
            .center_y(ROWS as f32)
            .style(|_| container::Style::default().background(Color::from_rgb8(8, 14, 23)))
            .into(),
        };
        let offset = if self.settings.speed == Speed::Hf300 {
            self.state.tone_offset_hz
        } else {
            0.0
        };
        let marker = canvas(Markers {
            tones: self.settings.speed.tones(),
            offset,
        })
        .width(Length::Fill)
        .height(12);
        let axis = canvas(Axis).width(Length::Fill).height(18);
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
                column.push(
                    text(&line.text).color_maybe(line.received_frame.then_some(POSITIVE_COLOR)),
                )
            });
        content = content
            .push(header.wrap())
            .push(filter.wrap())
            .push(marker)
            .push(plot)
            .push(axis)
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
        container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(8)
            .into()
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

struct Markers {
    tones: (f64, f64),
    offset: f32,
}

struct Axis;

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
        for (index, label) in ["0 Hz", "1 kHz", "2 kHz", "3 kHz", "4 kHz"]
            .iter()
            .enumerate()
        {
            frame.fill_text(canvas::Text {
                content: (*label).to_owned(),
                position: iced::Point::new(bounds.width * index as f32 / 4.0, bounds.height / 2.0),
                align_x: match index {
                    0 => iced::widget::text::Alignment::Left,
                    4 => iced::widget::text::Alignment::Right,
                    _ => iced::widget::text::Alignment::Center,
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
            let x = (hz as f32 + self.offset) / SPECTRUM_HZ * bounds.width;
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
    #[test]
    fn application_icon_loads_for_the_window() {
        let (rgba, size) = super::window_icon().unwrap().into_raw();
        assert!(size.width > 0 && size.height > 0);
        assert!(rgba.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0));
    }

    use super::*;

    #[test]
    fn audio_menu_is_wider_than_field_and_selects_in_extended_area() {
        for field_x in [0.0, 300.0, 500.0] {
            check_audio_menu(field_x);
        }
    }

    fn check_audio_menu(field_x: f32) {
        let device = "A long audio device name".to_owned();
        let options = vec![
            Choice::new(None, "System default"),
            Choice::new(Some(device.clone()), &device),
        ];
        let picker: Element<'_, Message, Theme, ()> = pick_list(
            options,
            Some(Choice::new(None, "System default")),
            Message::Input,
        )
        .padding([2, 5])
        .width(188)
        .into();
        let mut picker = WideMenu {
            content: picker,
            menu_width: AUDIO_MENU_WIDTH,
        };
        let mut tree = Tree {
            tag: picker.tag(),
            state: picker.state(),
            children: picker.children(),
        };
        let viewport = iced::Rectangle::new(iced::Point::ORIGIN, iced::Size::new(900.0, 620.0));
        let limits = layout::Limits::new(iced::Size::ZERO, viewport.size());
        let node = picker.layout(&mut tree, &(), &limits);
        assert_eq!(node.size().width, 188.0);
        let layout = Layout::with_offset(iced::Vector::new(field_x, 0.0), &node);

        let mut messages = Vec::new();
        let mut clipboard = iced::advanced::clipboard::Null;
        let press = iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        picker.update(
            &mut tree,
            &press,
            layout,
            mouse::Cursor::Available(iced::Point::new(field_x + 10.0, 10.0)),
            &(),
            &mut clipboard,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        {
            let mut menu = picker
                .overlay(&mut tree, layout, &(), &viewport, iced::Vector::ZERO)
                .expect("opened menu");
            let menu_node = menu.as_overlay_mut().layout(&(), viewport.size());
            assert_eq!(
                menu_node.size().width,
                AUDIO_MENU_WIDTH.min(viewport.width - field_x)
            );
            let position = iced::Point::new(field_x + 200.0, menu_node.bounds().y + 30.0);
            let cursor = mouse::Cursor::Available(position);
            let mut shell = Shell::new(&mut messages);
            menu.as_overlay_mut().update(
                &iced::Event::Mouse(mouse::Event::CursorMoved { position }),
                Layout::new(&menu_node),
                cursor,
                &(),
                &mut clipboard,
                &mut shell,
            );
            menu.as_overlay_mut().update(
                &press,
                Layout::new(&menu_node),
                cursor,
                &(),
                &mut clipboard,
                &mut shell,
            );
        }
        assert!(matches!(
            messages.as_slice(),
            [Message::Input(choice)] if choice.value.as_deref() == Some(device.as_str())
        ));
        assert!(
            picker
                .overlay(&mut tree, layout, &(), &viewport, iced::Vector::ZERO,)
                .is_none()
        );
    }

    #[test]
    fn status_summary_shows_only_selected_format_statistics() {
        let state = Monitor {
            rx_frames: 1,
            tx_frames: 2,
            bad_fcs: 3,
            repaired_frames: 4,
            il2p_frames: 5,
            corrected_frames: 6,
            corrected_symbols: 7,
            rejected_il2p: 8,
            queued: 9,
            clients: 10,
            ..Monitor::default()
        };
        assert_eq!(
            status_summary(&state, TxFormat::Ax25),
            "| RX 1 | TX 2 | Bad FCS 3 | AX.25 repaired 4 | Queue 9 | KISS clients 10"
        );
        assert_eq!(
            status_summary(&state, TxFormat::Il2pCrc),
            "| RX 1 | TX 2 | IL2P 5 | FEC recovered 6 (7 symbols) | Rejected IL2P 8 | Queue 9 | KISS clients 10"
        );
    }

    fn test_app(path: PathBuf) -> App {
        let settings = Settings::default();
        let monitor = Arc::new(Mutex::new(Monitor::default()));
        App {
            numbers: App::number_values(&settings),
            settings,
            path,
            load_failed: false,
            dirty_since: None,
            devices: audio::Devices::default(),
            state: Monitor::default(),
            monitor,
            engine: None,
            waterfall: Waterfall::new(),
            waterfall_image: None,
            waterfall_floor: -65.0,
            error: None,
            expanded: false,
        }
    }

    #[test]
    fn invalid_numeric_edits_do_not_change_settings_or_start_the_modem() {
        let temp = tempfile::tempdir().unwrap();
        let mut app = test_app(temp.path().join("settings.json"));
        let _ = app.update(Message::Number(Number::Dcd, "96".into()));
        assert!(!app.numbers_valid());
        assert_eq!(app.settings.dcd_threshold, 30);
        assert_eq!(app.monitor.lock().unwrap().dcd_threshold, 30);
        let _ = app.update(Message::ToggleModem);
        assert!(app.engine.is_none());
        assert!(!app.path.exists());
        let _ = app.update(Message::Number(Number::Dcd, "22".into()));
        assert!(app.numbers_valid());
        assert_eq!(app.settings.dcd_threshold, 22);
        assert_eq!(app.monitor.lock().unwrap().dcd_threshold, 22);
        assert!(app.dirty_since.is_some());
    }

    #[test]
    fn filter_and_refresh_controls_update_live_state() {
        let temp = tempfile::tempdir().unwrap();
        let mut app = test_app(temp.path().join("settings.json"));
        let _ = app.update(Message::Filter(Choice::new(
            RxFilter::Sharp,
            "Sharper band-pass",
        )));
        assert_eq!(app.settings.rx_bandpass, RxFilter::Sharp);
        assert_eq!(app.monitor.lock().unwrap().rx_bandpass, RxFilter::Sharp);
        let _ = app.update(Message::Refresh(None));
        assert!(!app.settings.waterfall_enabled);
        assert_eq!(app.settings.waterfall_refresh_ms, 250);
        let _ = app.update(Message::Refresh(Some(150)));
        assert!(app.settings.waterfall_enabled);
        assert_eq!(app.settings.waterfall_refresh_ms, 150);
    }

    #[test]
    fn failed_save_stays_pending_and_reports_error() {
        let temp = tempfile::tempdir().unwrap();
        let mut app = test_app(temp.path().to_path_buf());
        app.dirty_since = Some(Instant::now());
        assert!(!app.save());
        assert!(app.dirty_since.is_some());
        assert!(app.error.is_some());
        assert!(
            app.monitor
                .lock()
                .unwrap()
                .log
                .back()
                .unwrap()
                .text
                .contains("ERROR:")
        );
    }

    #[test]
    fn running_modem_rejects_configuration_changes_but_allows_live_dcd() {
        let temp = tempfile::tempdir().unwrap();
        let mut app = test_app(temp.path().join("settings.json"));
        app.monitor.lock().unwrap().running = true;
        app.state.running = true;
        let _ = app.update(Message::Speed(Choice::new(Speed::Hf300, "300 baud")));
        let _ = app.update(Message::Number(Number::TxDelay, "900".into()));
        assert_eq!(app.settings.speed, Speed::Vhf1200);
        assert_eq!(app.settings.tx_delay_ms, 300);
        let _ = app.update(Message::Dcd(40));
        assert_eq!(app.settings.dcd_threshold, 40);
        assert_eq!(app.monitor.lock().unwrap().dcd_threshold, 40);
    }

    #[test]
    fn selected_device_labels_preserve_identity_when_shortened() {
        let full = Choice::new(
            Some("A long audio device name".to_owned()),
            "A long audio device name",
        );
        let shortened = Choice::new(full.value.clone(), "A long audio d...");
        assert_eq!(full, shortened);
        let other = Choice::new(
            Some("A long audio device name 2".to_owned()),
            "A long audio d...",
        );
        assert_ne!(full, other);
    }

    #[test]
    fn tick_creates_waterfall_image_only_for_fresh_enabled_spectra() {
        let temp = tempfile::tempdir().unwrap();
        let mut app = test_app(temp.path().join("settings.json"));
        {
            let mut monitor = app.monitor.lock().unwrap();
            monitor.spectrum_sequence = 1;
            monitor.spectrum.fill(-20.0);
        }
        let _ = app.update(Message::Tick);
        let first = app.waterfall_image.as_ref().unwrap();
        let image::Handle::Rgba {
            width,
            height,
            pixels,
            ..
        } = first
        else {
            panic!("expected raw waterfall pixels");
        };
        assert_eq!((*width, *height), (SPECTRUM_BINS as u32, ROWS as u32));
        assert_eq!(pixels.len(), SPECTRUM_BINS * ROWS * 4);
        let id = first.id();
        let _ = app.update(Message::Tick);
        assert_eq!(app.waterfall_image.as_ref().unwrap().id(), id);
        let _ = app.update(Message::Refresh(None));
        assert!(app.waterfall_image.is_none());
        app.monitor.lock().unwrap().spectrum_sequence = 2;
        let _ = app.update(Message::Tick);
        assert!(app.waterfall_image.is_none());
    }
}
