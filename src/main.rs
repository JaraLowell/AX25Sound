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

use anyhow::{Context, Result, bail};
use ax25sound::config::settings_path;

fn test_port(value: &str) -> Result<u16> {
    let port = value.parse::<u16>().context("Invalid test KISS TCP port")?;
    if port == 0 || port == 8001 {
        bail!("Test KISS TCP port must be nonzero and different from the live port 8001");
    }
    Ok(port)
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Run { test_port: Option<u16>, start: bool },
    ListDevices,
    Help,
}

fn parse_args(args: &[String]) -> Result<Action> {
    let mut port = None;
    let mut start = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-startmodem" | "--startmodem" if !start => start = true,
            "--test-instance" if port.is_none() => {
                port = Some(8002);
                if let Some(value) = args.get(index + 1)
                    && !value.starts_with('-')
                {
                    port = Some(test_port(value)?);
                    index += 1;
                }
            }
            "--list-devices" if args.len() == 1 => return Ok(Action::ListDevices),
            "--help" | "-h" if args.len() == 1 => return Ok(Action::Help),
            _ => bail!("Unknown or duplicate arguments. Use --help."),
        }
        index += 1;
    }
    Ok(Action::Run {
        test_port: port,
        start,
    })
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let (test_port, start) = match parse_args(&args)? {
        Action::Run { test_port, start } => (test_port, start),
        Action::ListDevices => {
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
            return Ok(());
        }
        Action::Help => {
            println!(
                "AX25Sound\n  (no arguments)           Open the native modem UI\n  -startmodem              Start with saved settings\n  --test-instance [port]   Open an experimental instance (default TCP 8002)\n  --list-devices           List audio devices and serial PTT ports\n  --help                   Show help\n\nKISS TCP: 127.0.0.1:8001, port 0. Starting the modem permits transmission\nwhen a KISS application supplies a frame."
            );
            return Ok(());
        }
    };
    let mut path = settings_path()?;
    if let Some(port) = test_port {
        if port == 8002 {
            path.set_file_name("test-settings.json");
        } else {
            path.set_file_name(format!("test-settings-{port}.json"));
        }
    }
    ui_iced::run(path, test_port.unwrap_or(8001), test_port.is_some(), start)
        .map_err(|error| anyhow::anyhow!("Native UI failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_instance_port_rejects_live_and_invalid_ports() {
        assert_eq!(test_port("8003").unwrap(), 8003);
        for value in ["0", "8001", "65536", "abc"] {
            assert!(test_port(value).is_err(), "{value}");
        }
    }

    #[test]
    fn start_flag_combines_with_test_instance_in_either_order() {
        for args in [
            vec!["-startmodem", "--test-instance", "8003"],
            vec!["--test-instance", "8003", "--startmodem"],
        ] {
            assert_eq!(
                parse_args(&args.into_iter().map(String::from).collect::<Vec<_>>()).unwrap(),
                Action::Run {
                    test_port: Some(8003),
                    start: true
                }
            );
        }
        assert!(parse_args(&["-startmodem".into(), "-startmodem".into()]).is_err());
    }
}
