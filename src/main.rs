#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod audio;
mod engine;

use anyhow::{Result, bail};
use ax25sound::config::{PttLine, Settings, Speed, TxFormat, settings_path};
use eframe::egui::{self, Color32, RichText, Stroke, TextureHandle, TextureOptions, Vec2};
use engine::{Engine, InputLevel, Monitor, SPECTRUM_BINS, SPECTRUM_HZ, SharedMonitor};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const WATERFALL_ROWS: usize = 140;
const WATERFALL_INTERVAL: Duration = Duration::from_millis(75);
const IDLE_INTERVAL: Duration = Duration::from_millis(250);

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        return match args.as_slice() {
            [arg] if arg == "--list-devices" => {
                let devices = audio::devices()?;
                println!("Input audio:\n  System default");
                for device in devices.inputs {
                    println!("  {device}");
                }
                println!("Output audio:\n  System default");
                for device in devices.outputs {
                    println!("  {device}");
                }
                println!("Serial PTT ports:");
                for port in devices.serial {
                    println!("  {port}");
                }
                Ok(())
            }
            [arg] if arg == "--help" || arg == "-h" => {
                println!(
                    "AX25Sound\n  (no arguments)    Open the native modem UI\n  --list-devices    List audio devices and serial PTT ports\n  --help            Show help\n\nKISS TCP: 127.0.0.1:8001, port 0. No radio transmission occurs until Start\nis pressed and a KISS application supplies a frame."
                );
                Ok(())
            }
            _ => bail!("Unknown arguments. Use --help."),
        };
    }
    let path = settings_path()?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([993.0, 634.0])
            .with_min_inner_size([900.0, 620.0]),
        ..Default::default()
    };
    eframe::run_native(
        "AX25Sound - Packet Radio Modem",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(ModemApp::new(path)))
        }),
    )
    .map_err(|error| anyhow::anyhow!("Native UI failed: {error}"))
}

struct ModemApp {
    settings: Settings,
    path: PathBuf,
    load_failed: bool,
    dirty_since: Option<Instant>,
    devices: audio::Devices,
    monitor: SharedMonitor,
    engine: Option<Engine>,
    texture: Option<TextureHandle>,
    waterfall_row: usize,
    last_waterfall_update: Option<Instant>,
    spectrum_sequence: u64,
    waterfall_floor: f32,
    error: Option<String>,
}

impl ModemApp {
    fn new(path: PathBuf) -> Self {
        let monitor = Arc::new(Mutex::new(Monitor::default()));
        let (settings, load_failed, error) = match Settings::load(&path) {
            Ok(settings) => (settings, false, None),
            Err(error) => (Settings::default(), true, Some(format!("{error:#}"))),
        };
        let mut app = Self {
            settings,
            path,
            load_failed,
            dirty_since: None,
            devices: audio::Devices::default(),
            monitor,
            engine: None,
            texture: None,
            waterfall_row: 0,
            last_waterfall_update: None,
            spectrum_sequence: 0,
            waterfall_floor: -65.0,
            error,
        };
        app.refresh_devices();
        app.monitor
            .lock()
            .expect("monitor poisoned")
            .message("Ready.");
        app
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
                self.dirty_since = None;
                self.report(error);
                false
            }
        }
    }

    fn start(&mut self) {
        if !self.save() {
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

    fn stop(&mut self) {
        if let Some(mut engine) = self.engine.take()
            && let Err(error) = engine.stop()
        {
            self.report(error);
        }
    }

    fn controls(&mut self, ui: &mut egui::Ui, state: &Monitor) {
        let running = state.running;
        ui.horizontal_wrapped(|ui| {
            ui.heading(RichText::new("AX25Sound").color(Color32::from_rgb(90, 210, 230)));
            ui.label("PACKET MODEM");
            ui.separator();
            if running {
                if ui.button("Stop modem").clicked() {
                    self.stop();
                }
            } else if ui
                .add_enabled(!self.load_failed, egui::Button::new("Start modem"))
                .clicked()
            {
                self.start();
            }
            ui.label(
                RichText::new(if running { "ONLINE" } else { "STOPPED" }).color(if running {
                    Color32::LIGHT_GREEN
                } else {
                    Color32::GRAY
                }),
            );
            let (dcd_color, dcd_label) = if !running || !state.dcd_valid {
                (Color32::DARK_GRAY, "DCD --")
            } else if state.busy {
                (Color32::LIGHT_RED, "DCD BUSY")
            } else {
                (Color32::GRAY, "DCD CLEAR")
            };
            ui.horizontal(|ui| {
                let (light, _) = ui.allocate_exact_size(Vec2::splat(9.0), egui::Sense::hover());
                ui.painter().circle_filled(light.center(), 4.0, dcd_color);
                ui.label(dcd_label);
            })
            .response
            .on_hover_text(
                "Packet-tone and symbol-timing carrier sense, independent of successful decoding. BUSY holds for 200 ms. DCD -- means unavailable (including half-duplex TX); missing/stale RX audio defers half-duplex TX. CLEAR is not permission to transmit: listen first. KISS full-duplex bypasses carrier sensing.",
            );
            ui.separator();
            ui.label("KISS TCP 127.0.0.1:8001 | port 0");
        });
        ui.add_enabled_ui(!running, |ui| {
            ui.horizontal_wrapped(|ui| {
                device_combo(ui, "Input", "input-device", &mut self.settings.input_device, &self.devices.inputs, "System default");
                ui.add_enabled_ui(!self.settings.receive_only, |ui| {
                    device_combo(ui, "Output", "output-device", &mut self.settings.output_device, &self.devices.outputs, "System default");
                });
                egui::ComboBox::from_id_salt("speed").selected_text(self.settings.speed.label()).show_ui(ui, |ui| {
                    for speed in [Speed::Vhf1200, Speed::Hf300] {
                        ui.selectable_value(&mut self.settings.speed, speed, speed.label());
                    }
                });
                egui::ComboBox::from_id_salt("tx-format")
                    .selected_text(format!("TX {}", self.settings.tx_format.label()))
                    .show_ui(ui, |ui| {
                        for format in [TxFormat::Ax25, TxFormat::Il2pCrc] {
                            ui.selectable_value(&mut self.settings.tx_format, format, format.label());
                        }
                    });
                if ui.button("Refresh devices").clicked() {
                    self.refresh_devices();
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut self.settings.receive_only, "RX only")
                    .on_hover_text("WebSDR/virtual cable testing: no output audio or serial PTT is opened; KISS TX is rejected.");
                ui.add_enabled_ui(!self.settings.receive_only, |ui| {
                    device_combo(ui, "PTT", "ptt-device", &mut self.settings.serial_port, &self.devices.serial, "None / radio VOX");
                });
                ui.add_enabled_ui(self.settings.serial_port.is_some() && !self.settings.receive_only, |ui| {
                    egui::ComboBox::from_id_salt("ptt-line")
                        .selected_text(format!("{:?}", self.settings.ptt_line)).width(60.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.settings.ptt_line, PttLine::Rts, "RTS");
                            ui.selectable_value(&mut self.settings.ptt_line, PttLine::Dtr, "DTR");
                        });
                    ui.checkbox(&mut self.settings.ptt_inverted, "Active low");
                });
                ui.label("Input ch");
                ui.add(egui::DragValue::new(&mut self.settings.input_channel).range(0..=31))
                    .on_hover_text("Zero-based audio channel. Usually 0 = left, 1 = right. Channels are not mixed.");
                ui.label("Output ch");
                ui.add(egui::DragValue::new(&mut self.settings.output_channel).range(0..=31))
                    .on_hover_text("Only this output channel carries audio. Other channels are silent.");
            });
            ui.collapsing("Modem settings", |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("TX level");
                    ui.add(egui::Slider::new(&mut self.settings.tx_level, 0.0..=1.0).fixed_decimals(2));
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("TX delay");
                    ui.add(egui::DragValue::new(&mut self.settings.tx_delay_ms).range(0..=10_000).suffix(" ms"));
                    ui.label("TX tail");
                    ui.add(egui::DragValue::new(&mut self.settings.tx_tail_ms).range(0..=10_000).suffix(" ms"));
                    ui.label("Persistence");
                    ui.add(egui::DragValue::new(&mut self.settings.persistence).range(0..=255));
                    ui.label("Slot");
                    ui.add(egui::DragValue::new(&mut self.settings.slot_ms).range(10..=2550).suffix(" ms"));
                });
                ui.label("Half-duplex p-persistent CSMA by default. KISS parameter commands override this session only.");
                ui.checkbox(&mut self.settings.repair_ax25, "AX.25 single-bit repair (FIX_BITS 1)")
                    .on_hover_text("Retry one raw demodulated symbol inversion. A repaired frame must pass CRC and AX.25 address checks. No APRS or text-only restrictions.");
                ui.label("SignaLink USB: select its audio devices; PTT None / radio VOX. RTS/DTR is not CAT.");
                ui.label("RX detects AX.25 and IL2P+CRC in parallel. Coordinate IL2P+CRC TX with the other radio.");
            });
        });
        if let Some(error) = &self.error {
            ui.colored_label(Color32::LIGHT_RED, error);
        }
        if self.load_failed
            && ui
                .button("Use defaults and replace invalid settings")
                .clicked()
        {
            self.load_failed = false;
            self.error = None;
            self.save();
        }
    }

    fn update_waterfall(&mut self, ctx: &egui::Context, state: &Monitor, now: Instant) {
        if state.spectrum_sequence == self.spectrum_sequence
            || self
                .last_waterfall_update
                .is_some_and(|last| now.duration_since(last) < WATERFALL_INTERVAL)
        {
            return;
        }
        let texture = self.texture.get_or_insert_with(|| {
            ctx.load_texture(
                "waterfall",
                egui::ColorImage::new([SPECTRUM_BINS, WATERFALL_ROWS], Color32::BLACK),
                TextureOptions::LINEAR,
            )
        });
        // Store history in a ring so only the newest row crosses to the GPU.
        self.waterfall_row = (self.waterfall_row + WATERFALL_ROWS - 1) % WATERFALL_ROWS;
        let pixels = state
            .spectrum
            .iter()
            .map(|db| waterfall_color(((db - self.waterfall_floor) / 65.0).clamp(0.0, 1.0)))
            .collect();
        texture.set_partial(
            [0, self.waterfall_row],
            egui::ColorImage {
                size: [SPECTRUM_BINS, 1],
                pixels,
            },
            TextureOptions::LINEAR,
        );
        self.spectrum_sequence = state.spectrum_sequence;
        self.last_waterfall_update = Some(now);
    }

    fn waterfall(&mut self, ui: &mut egui::Ui, state: &Monitor) {
        ui.horizontal_wrapped(|ui| {
            ui.label("INPUT WATERFALL");
            ui.separator();
            let (level_text, level_color) = match state.input_level {
                Some(InputLevel::Low) if state.running => ("LO", Color32::LIGHT_RED),
                Some(InputLevel::Ok) if state.running => ("OK", Color32::LIGHT_GREEN),
                Some(InputLevel::High) if state.running => ("HIGH", Color32::LIGHT_RED),
                _ => ("--", Color32::GRAY),
            };
            if state.running && state.input_level.is_some() {
                ui.label(format!("Avg {:.0} / Peak {:.1} dBFS", state.input_db, state.input_peak_db));
            } else {
                ui.label("Avg -- / Peak -- dBFS");
            }
            let level_width = ui.painter().layout_no_wrap(
                "Input HIGH".to_owned(),
                egui::TextStyle::Body.resolve(ui.style()),
                level_color,
            ).size().x;
            ui.add_sized(
                [level_width, ui.spacing().interact_size.y],
                egui::Label::new(RichText::new(format!("Input {level_text}")).color(level_color))
                    .halign(egui::Align::Min)
                    .wrap_mode(egui::TextWrapMode::Extend),
            )
                .on_hover_text(
                    "LO: average below -45 dBFS (including squelched silence). HIGH: a peak reached -0.5 dBFS. Peak shows the maximum over the last second. OK only indicates level, not signal quality or freedom from upstream distortion. Static counts too.",
                );
            if self.settings.speed == Speed::Hf300 {
                ui.label(format!("AFSK offset {:+.0} Hz", state.tone_offset_hz));
            }
            ui.label("Floor");
            ui.add(egui::Slider::new(&mut self.waterfall_floor, -100.0..=-30.0).suffix(" dB"));
            if ui.checkbox(&mut self.settings.rx_bandpass, "RX band-pass")
                .on_hover_text(
                    "Live decoder-only filter: 500-3000 Hz at 1200 baud, 1200-2200 Hz at 300 baud. Raw levels, DCD, waterfall and speaker audio are unchanged. Switching resets receive synchronization; compare between packets.",
                )
                .changed()
            {
                self.monitor.lock().expect("monitor poisoned").rx_bandpass =
                    self.settings.rx_bandpass;
            }
            ui.label("DCD threshold");
            let slider_size = Vec2::new(
                ui.spacing().slider_width * 1.5 + ui.spacing().interact_size.x + ui.spacing().item_spacing.x,
                ui.spacing().interact_size.y,
            );
            if ui.allocate_ui(slider_size, |ui| {
                ui.spacing_mut().slider_width *= 1.5;
                ui.add(
                    egui::Slider::new(&mut self.settings.dcd_threshold, 5..=95)
                        .step_by(1.0)
                        .fixed_decimals(0)
                        .suffix("%"),
                )
                .on_hover_text(
                    "Live tone/timing quality threshold (default 30%). Lower is more sensitive; higher rejects more activity. Not dBFS, SNR, or UZ7HO's scale. Adjust in 1% steps with Left/Right while focused, or edit the number. Check that hiss stays CLEAR and actual packets show BUSY. Does not gate decoding; Floor only changes colours.",
                )
            }).inner.changed()
            {
                self.monitor.lock().expect("monitor poisoned").dcd_threshold =
                    self.settings.dcd_threshold;
            }
        });
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 12.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(rect, 0.0, Color32::from_rgb(8, 14, 23));
        let tone_offset = if self.settings.speed == Speed::Hf300 {
            state.tone_offset_hz
        } else {
            0.0
        };
        for hz in [self.settings.speed.tones().0, self.settings.speed.tones().1] {
            let x = rect.left() + (hz as f32 + tone_offset) / SPECTRUM_HZ * rect.width();
            ui.painter().vline(
                x,
                rect.y_range(),
                Stroke::new(1.0_f32, Color32::from_rgb(240, 180, 60)),
            );
        }
        self.update_waterfall(ui.ctx(), state, Instant::now());
        let height = WATERFALL_ROWS as f32;
        if let Some(texture) = &self.texture {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
            let split_y = rect.top() + (WATERFALL_ROWS - self.waterfall_row) as f32;
            let split_v = self.waterfall_row as f32 / WATERFALL_ROWS as f32;
            ui.painter().image(
                texture.id(),
                egui::Rect::from_min_max(rect.min, egui::pos2(rect.right(), split_y)),
                egui::Rect::from_min_max(egui::pos2(0.0, split_v), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            if self.waterfall_row != 0 {
                ui.painter().image(
                    texture.id(),
                    egui::Rect::from_min_max(egui::pos2(rect.left(), split_y), rect.max),
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, split_v)),
                    Color32::WHITE,
                );
            }
        } else {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
            ui.painter()
                .rect_filled(rect, 0.0, Color32::from_rgb(8, 14, 23));
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Start the modem to view live audio",
                egui::FontId::proportional(16.0),
                Color32::GRAY,
            );
        }
        let (axis, _) = ui.allocate_exact_size(Vec2::new(width, 18.0), egui::Sense::hover());
        for (index, label) in ["0 Hz", "1 kHz", "2 kHz", "3 kHz", "4 kHz"]
            .into_iter()
            .enumerate()
        {
            let anchor = match index {
                0 => egui::Align2::LEFT_CENTER,
                4 => egui::Align2::RIGHT_CENTER,
                _ => egui::Align2::CENTER_CENTER,
            };
            ui.painter().text(
                egui::pos2(
                    axis.left() + index as f32 / 4.0 * axis.width(),
                    axis.center().y,
                ),
                anchor,
                label,
                egui::FontId::proportional(12.0),
                Color32::GRAY,
            );
        }
    }
}

impl eframe::App for ModemApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let state = self.monitor.lock().expect("monitor poisoned").clone();
        if !state.running && self.engine.is_some() {
            self.stop();
        }
        let before = self.settings.clone();
        egui::TopBottomPanel::top("controls").show(ctx, |ui| self.controls(ui, &state));
        egui::TopBottomPanel::bottom("footer").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(Color32::from_rgb(240, 180, 60), "AX.25 + IL2P/CRC");
                ui.label("Press Start once you selected input and output.");
                ui.separator();
                ui.label(if self.dirty_since.is_some() {
                    "Settings pending save"
                } else {
                    "Settings auto-save"
                })
                .on_hover_text(self.path.display().to_string());
            });
        });
        egui::TopBottomPanel::top("waterfall")
            .default_height(240.0)
            .show(ctx, |ui| self.waterfall(ui, &state));
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    if state.transmitting {
                        Color32::LIGHT_RED
                    } else {
                        Color32::GRAY
                    },
                    if state.transmitting {
                        "TX ACTIVE"
                    } else {
                        "TX idle"
                    },
                );
                ui.label(if !state.running || state.input_level.is_none() {
                    "Channel unknown"
                } else if state.busy {
                    "Channel BUSY"
                } else {
                    "Channel clear"
                });
                ui.separator();
                ui.label(format!(
                    "RX {} | TX {} | Bad FCS {} | AX.25 repaired {} | Queue {} | KISS clients {}",
                    state.rx_frames,
                    state.tx_frames,
                    state.bad_fcs,
                    state.repaired_frames,
                    state.queued,
                    state.clients
                ));
                ui.label(format!(
                    "IL2P {} | FEC recovered {} ({} symbols) | Rejected IL2P {}",
                    state.il2p_frames,
                    state.corrected_frames,
                    state.corrected_symbols,
                    state.rejected_il2p
                ));
            });
            egui::ScrollArea::vertical()
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for message in &state.log {
                        ui.monospace(message);
                    }
                });
        });
        if before != self.settings && !self.load_failed {
            self.dirty_since = Some(Instant::now());
        }
        if self
            .dirty_since
            .is_some_and(|time| time.elapsed() >= Duration::from_secs(1))
        {
            self.save();
        }
        ctx.request_repaint_after(if state.running {
            WATERFALL_INTERVAL
        } else {
            IDLE_INTERVAL
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop();
        if !self.load_failed && self.dirty_since.is_some() {
            self.save();
        }
    }
}

fn device_combo(
    ui: &mut egui::Ui,
    label: &str,
    id: &str,
    selected: &mut Option<String>,
    devices: &[String],
    default: &str,
) {
    ui.label(label);
    egui::ComboBox::from_id_salt(id)
        .width(170.0)
        .selected_text(selected.as_deref().unwrap_or(default))
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, None, default);
            for device in devices {
                ui.selectable_value(selected, Some(device.clone()), device);
            }
        });
}

fn waterfall_color(level: f32) -> Color32 {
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
    Color32::from_rgb(channel(0), channel(1), channel(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app(ctx: &egui::Context) -> ModemApp {
        let texture = ctx.load_texture(
            "test-waterfall",
            egui::ColorImage::new([SPECTRUM_BINS, WATERFALL_ROWS], Color32::BLACK),
            TextureOptions::LINEAR,
        );
        ModemApp {
            settings: Settings::default(),
            path: PathBuf::new(),
            load_failed: false,
            dirty_since: None,
            devices: audio::Devices::default(),
            monitor: Arc::new(Mutex::new(Monitor::default())),
            engine: None,
            texture: Some(texture),
            waterfall_row: 0,
            last_waterfall_update: None,
            spectrum_sequence: 0,
            waterfall_floor: -65.0,
            error: None,
        }
    }

    #[test]
    fn waterfall_uploads_one_row_and_preserves_history_across_wraps() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let texture_id = app.texture.as_ref().unwrap().id();
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let start = Instant::now();
        let mut stored_rows = [Color32::BLACK; WATERFALL_ROWS];
        let mut history = std::collections::VecDeque::new();
        for index in 0..WATERFALL_ROWS + 3 {
            let db = -65.0 + (index % 65) as f32;
            let color = waterfall_color((db + 65.0) / 65.0);
            let state = Monitor {
                spectrum: vec![db; SPECTRUM_BINS],
                spectrum_sequence: index as u64 + 1,
                ..Monitor::default()
            };
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                app.update_waterfall(ctx, &state, start + WATERFALL_INTERVAL * index as u32);
            });
            assert_eq!(output.textures_delta.set.len(), 1);
            let (id, delta) = &output.textures_delta.set[0];
            assert_eq!(*id, texture_id);
            assert_eq!(delta.pos, Some([0, app.waterfall_row]));
            assert_eq!(delta.image.size(), [SPECTRUM_BINS, 1]);
            let egui::ImageData::Color(image) = &delta.image else {
                panic!("expected a colour row");
            };
            assert!(image.pixels.iter().all(|pixel| *pixel == color));
            stored_rows[app.waterfall_row] = color;
            history.push_front(color);
            history.truncate(WATERFALL_ROWS);
            for (age, expected) in history.iter().enumerate() {
                assert_eq!(
                    stored_rows[(app.waterfall_row + age) % WATERFALL_ROWS],
                    *expected,
                    "row {index}, age {age}"
                );
            }
        }
    }

    #[test]
    fn waterfall_limits_uploads_during_interaction_and_ignores_unchanged_spectra() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let start = Instant::now();
        let mut state = Monitor {
            spectrum_sequence: 1,
            ..Monitor::default()
        };
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.update_waterfall(ctx, &state, start);
        });
        state.spectrum_sequence = 2;
        let early = ctx.run(egui::RawInput::default(), |ctx| {
            app.update_waterfall(ctx, &state, start + Duration::from_millis(74));
        });
        assert!(early.textures_delta.set.is_empty());
        assert_eq!(app.spectrum_sequence, 1);
        let due = ctx.run(egui::RawInput::default(), |ctx| {
            app.update_waterfall(ctx, &state, start + Duration::from_millis(75));
        });
        assert_eq!(due.textures_delta.set.len(), 1);
        assert_eq!(app.spectrum_sequence, 2);
        let unchanged = ctx.run(egui::RawInput::default(), |ctx| {
            app.update_waterfall(ctx, &state, start + Duration::from_millis(150));
        });
        assert!(unchanged.textures_delta.set.is_empty());
    }

    #[test]
    fn input_status_keeps_following_controls_in_place_and_uses_level_colors() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let mut floor_position = None;
        for (level, text, color) in [
            (Some(InputLevel::Low), "Input LO", Color32::LIGHT_RED),
            (Some(InputLevel::Ok), "Input OK", Color32::LIGHT_GREEN),
            (Some(InputLevel::High), "Input HIGH", Color32::LIGHT_RED),
        ] {
            let state = Monitor {
                running: true,
                input_level: level,
                ..Monitor::default()
            };
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(993.0, 634.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| app.waterfall(ui, &state));
                },
            );
            let find_text = |label: &str| {
                output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.job.text == label => Some(text),
                        _ => None,
                    })
                    .expect("rendered label")
            };
            let status = find_text(text);
            assert_eq!(status.galley.job.sections[0].format.color, color);
            let baseline = |label: &str| {
                let shape = find_text(label);
                shape.pos.y + shape.galley.rows[0].glyphs[0].pos.y
            };
            let header_y = baseline("INPUT WATERFALL");
            for label in [
                "Avg -100 / Peak -100.0 dBFS",
                text,
                "Floor",
                "RX band-pass",
                "DCD threshold",
            ] {
                assert_eq!(
                    baseline(label),
                    header_y,
                    "{label} is not aligned with the waterfall header"
                );
            }
            let floor = find_text("Floor").pos;
            if let Some(position) = floor_position {
                assert_eq!(floor, position, "{text} moved the following controls");
            } else {
                floor_position = Some(floor);
            }
        }
    }

    #[test]
    fn waterfall_keeps_fixed_height_and_full_width_while_log_grows() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.waterfall_row = 1;
        let texture_id = app.texture.as_ref().unwrap().id();
        let mut previous_log_height = 0.0;
        for (height, speed, offset) in [
            (380.0, Speed::Vhf1200, 0.0),
            (634.0, Speed::Hf300, 65.0),
            (900.0, Speed::Hf300, -85.0),
        ] {
            app.settings.speed = speed;
            app.last_waterfall_update = None;
            let state = Monitor {
                tone_offset_hz: offset,
                spectrum_sequence: app.spectrum_sequence + 1,
                ..Monitor::default()
            };
            let mut plot_bounds = egui::Rect::NOTHING;
            let mut log_bounds = egui::Rect::NOTHING;
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(993.0, height),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::TopBottomPanel::top("waterfall")
                        .default_height(240.0)
                        .show(ctx, |ui| {
                            plot_bounds = ui.available_rect_before_wrap();
                            app.waterfall(ui, &state);
                        });
                    egui::CentralPanel::default().show(ctx, |ui| {
                        log_bounds = ui.available_rect_before_wrap();
                    });
                },
            );
            let markers: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::LineSegment { points, stroke }
                        if stroke.color == Color32::from_rgb(240, 180, 60) =>
                    {
                        Some(points)
                    }
                    _ => None,
                })
                .collect();
            let texture_update = output
                .textures_delta
                .set
                .iter()
                .rev()
                .find(|(id, _)| *id == texture_id)
                .expect("updated waterfall texture");
            assert_eq!(texture_update.1.image.size(), [SPECTRUM_BINS, 1]);
            assert_eq!(texture_update.1.pos, Some([0, app.waterfall_row]));
            assert_eq!(markers.len(), 2);
            for (marker, hz) in markers.iter().zip([speed.tones().0, speed.tones().1]) {
                let expected_x =
                    plot_bounds.left() + (hz as f32 + offset) / SPECTRUM_HZ * plot_bounds.width();
                assert!(
                    (marker[0].x - expected_x).abs() <= 1.0,
                    "height {height}: marker {}, expected {expected_x}, plot {plot_bounds:?}",
                    marker[0].x
                );
                assert!((marker[1].x - expected_x).abs() <= 1.0);
                assert!((marker[1].y - marker[0].y).abs() <= 12.0);
            }
            let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
            let mesh = primitives
                .iter()
                .find_map(|shape| match &shape.primitive {
                    egui::epaint::Primitive::Mesh(mesh) if mesh.texture_id == texture_id => {
                        Some(mesh)
                    }
                    _ => None,
                })
                .expect("rendered waterfall image");
            let left = mesh
                .vertices
                .iter()
                .map(|vertex| vertex.pos.x)
                .fold(f32::INFINITY, f32::min);
            let right = mesh
                .vertices
                .iter()
                .map(|vertex| vertex.pos.x)
                .fold(f32::NEG_INFINITY, f32::max);
            let top = mesh
                .vertices
                .iter()
                .map(|vertex| vertex.pos.y)
                .fold(f32::INFINITY, f32::min);
            let bottom = mesh
                .vertices
                .iter()
                .map(|vertex| vertex.pos.y)
                .fold(f32::NEG_INFINITY, f32::max);
            assert!((bottom - top - 140.0).abs() <= 1.0, "height {height}");
            for vertex in &mesh.vertices {
                let expected_y =
                    top + vertex.uv.y * WATERFALL_ROWS as f32 - app.waterfall_row as f32;
                let distance = vertex.pos.y - expected_y;
                assert!(distance.abs() <= 1.0 || (distance - WATERFALL_ROWS as f32).abs() <= 1.0);
            }
            assert!(log_bounds.top() > bottom);
            assert!(log_bounds.height() > previous_log_height);
            previous_log_height = log_bounds.height();
            assert!((left - plot_bounds.left()).abs() <= 1.0, "height {height}");
            assert!(
                (right - plot_bounds.right()).abs() <= 1.0,
                "height {height}: waterfall ends at {right}, axis ends at {}",
                plot_bounds.right()
            );
        }
    }
}
