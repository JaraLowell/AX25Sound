#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod audio;
mod engine;

use anyhow::{Result, bail};
use ax25sound::config::{PttLine, Settings, Speed, TxFormat, settings_path};
use eframe::egui::{self, Color32, RichText, Stroke, TextureHandle, TextureOptions, Vec2};
use engine::{
    Engine, InputLevel, Monitor, SPECTRUM_BINS, SPECTRUM_HZ, SPECTRUM_UPDATE_MS, SharedMonitor,
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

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
            .with_inner_size([1160.0, 780.0])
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
    waterfall: Vec<Color32>,
    texture: Option<TextureHandle>,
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
            waterfall: vec![Color32::BLACK; SPECTRUM_BINS * 220],
            texture: None,
            spectrum_sequence: 0,
            waterfall_floor: -80.0,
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
            let (dcd_color, dcd_label) = if !running || state.input_level.is_none() {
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
                "Audio-level carrier sense using Busy threshold and a 200 ms hold. CLEAR does not guarantee a safe or immediate transmission; RX-only, TX, persistence and KISS full-duplex also affect transmission.",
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
                    ui.label("Busy threshold");
                    ui.add(egui::Slider::new(&mut self.settings.squelch_db, -90.0..=0.0).suffix(" dBFS"));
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

    fn waterfall(&mut self, ui: &mut egui::Ui, state: &Monitor) {
        ui.horizontal(|ui| {
            ui.label("INPUT SPECTRUM / WATERFALL");
            ui.separator();
            let (level_text, level_color) = match state.input_level {
                Some(InputLevel::Low) if state.running => ("LOW", Color32::LIGHT_RED),
                Some(InputLevel::Ok) if state.running => ("OK", Color32::LIGHT_GREEN),
                Some(InputLevel::High) if state.running => ("HIGH", Color32::LIGHT_RED),
                _ => ("--", Color32::GRAY),
            };
            if state.running && state.input_level.is_some() {
                ui.label(format!("{:.0} dBFS", state.input_db));
            } else {
                ui.label("-- dBFS");
            }
            ui.colored_label(level_color, format!("Input {level_text}"))
                .on_hover_text(
                    "LOW: average below -45 dBFS (including squelched silence). HIGH: a peak reached -3 dBFS, held for 1 second. OK only indicates level, not signal quality or freedom from upstream distortion. Static counts too.",
                );
            if self.settings.speed == Speed::Hf300 {
                ui.label(format!("AFSK offset {:+.0} Hz", state.tone_offset_hz));
            }
            ui.label("Floor");
            ui.add(egui::Slider::new(&mut self.waterfall_floor, -100.0..=-30.0).suffix(" dB"));
            ui.label("Newest at top");
        });
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 90.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(rect, 0.0, Color32::from_rgb(8, 14, 23));
        for db in [-80.0, -60.0, -40.0, -20.0] {
            let y = rect.bottom() - (db + 100.0) / 100.0 * rect.height();
            ui.painter().hline(
                rect.x_range(),
                y,
                Stroke::new(0.5_f32, Color32::from_gray(40)),
            );
        }
        let points: Vec<_> = state
            .spectrum
            .iter()
            .enumerate()
            .map(|(i, db)| {
                egui::pos2(
                    rect.left() + i as f32 / SPECTRUM_BINS as f32 * rect.width(),
                    rect.bottom() - ((db + 100.0) / 100.0).clamp(0.0, 1.0) * rect.height(),
                )
            })
            .collect();
        ui.painter().add(egui::Shape::line(
            points,
            Stroke::new(1.0_f32, Color32::from_rgb(80, 210, 225)),
        ));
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
        if state.spectrum_sequence != self.spectrum_sequence {
            let length = self.waterfall.len();
            self.waterfall
                .copy_within(0..length - SPECTRUM_BINS, SPECTRUM_BINS);
            for (pixel, db) in self.waterfall[..SPECTRUM_BINS]
                .iter_mut()
                .zip(&state.spectrum)
            {
                *pixel = waterfall_color(((db - self.waterfall_floor) / 65.0).clamp(0.0, 1.0));
            }
            self.spectrum_sequence = state.spectrum_sequence;
            let image = egui::ColorImage {
                size: [SPECTRUM_BINS, 220],
                pixels: self.waterfall.clone(),
            };
            if let Some(texture) = &mut self.texture {
                texture.set(image, TextureOptions::LINEAR);
            } else {
                self.texture = Some(ui.ctx().load_texture(
                    "waterfall",
                    image,
                    TextureOptions::LINEAR,
                ));
            }
        }
        let height = ui.available_height().max(80.0) - 25.0;
        if let Some(texture) = &self.texture {
            ui.add(
                egui::Image::new(texture)
                    .maintain_aspect_ratio(false)
                    .fit_to_exact_size(Vec2::new(width, height)),
            );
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
        if before != self.settings && !self.load_failed {
            self.dirty_since = Some(Instant::now());
        }
        if self
            .dirty_since
            .is_some_and(|time| time.elapsed() >= Duration::from_secs(1))
        {
            self.save();
        }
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
        egui::TopBottomPanel::bottom("log")
            .resizable(true)
            .default_height(155.0)
            .show(ctx, |ui| {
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
        egui::CentralPanel::default().show(ctx, |ui| self.waterfall(ui, &state));
        ctx.request_repaint_after(Duration::from_millis(SPECTRUM_UPDATE_MS));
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

    #[test]
    fn waterfall_fills_the_frequency_axis_at_different_panel_heights() {
        let ctx = egui::Context::default();
        let texture = ctx.load_texture(
            "test-waterfall",
            egui::ColorImage::new([SPECTRUM_BINS, 220], Color32::BLACK),
            TextureOptions::LINEAR,
        );
        let texture_id = texture.id();
        let mut app = ModemApp {
            settings: Settings::default(),
            path: PathBuf::new(),
            load_failed: false,
            dirty_since: None,
            devices: audio::Devices::default(),
            monitor: Arc::new(Mutex::new(Monitor::default())),
            engine: None,
            waterfall: vec![Color32::BLACK; SPECTRUM_BINS * 220],
            texture: Some(texture),
            spectrum_sequence: 0,
            waterfall_floor: -80.0,
            error: None,
        };
        for height in [380.0, 620.0, 900.0] {
            let mut plot_bounds = egui::Rect::NOTHING;
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1160.0, height),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        plot_bounds = ui.available_rect_before_wrap();
                        app.waterfall(ui, &Monitor::default());
                    });
                },
            );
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
            assert!((left - plot_bounds.left()).abs() <= 1.0, "height {height}");
            assert!(
                (right - plot_bounds.right()).abs() <= 1.0,
                "height {height}: waterfall ends at {right}, axis ends at {}",
                plot_bounds.right()
            );
        }
    }
}
