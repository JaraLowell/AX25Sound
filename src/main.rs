#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]
#![allow(
    non_snake_case,
    reason = "The executable name matches the product name."
)]

mod audio;
mod engine;
mod ui_iced;
mod waterfall;

use anyhow::{Result, bail};
use ax25sound::config::settings_path;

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
    ui_iced::run(settings_path()?).map_err(|error| anyhow::anyhow!("Native UI failed: {error}"))
}
