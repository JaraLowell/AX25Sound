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
    Run {
        test_port: Option<u16>,
        start: bool,
        ui_gpu: bool,
    },
    ListDevices,
    Help,
}

fn parse_args(args: &[String]) -> Result<Action> {
    let mut port = None;
    let mut start = false;
    let mut ui_gpu = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-startmodem" | "--startmodem" if !start => start = true,
            "-uigpu" | "--uigpu" if !ui_gpu => ui_gpu = true,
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
        ui_gpu,
    })
}

fn select_renderer(ui_gpu: bool, args: &[String]) -> Result<()> {
    let backend = if ui_gpu { "wgpu" } else { "tiny-skia" };
    if std::env::var_os("ICED_BACKEND").as_deref() == Some(std::ffi::OsStr::new(backend)) {
        return Ok(());
    }
    #[cfg(windows)]
    {
        // Windows environment operations are thread-safe.
        unsafe { std::env::set_var("ICED_BACKEND", backend) };
        let _ = args;
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(std::env::current_exe()?)
            .args(args)
            .env("ICED_BACKEND", backend)
            .exec();
        Err(error).context("Failed to start with the selected UI renderer")
    }
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let (test_port, start, ui_gpu) = match parse_args(&args)? {
        Action::Run {
            test_port,
            start,
            ui_gpu,
        } => (test_port, start, ui_gpu),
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
                "AX25Sound\n  (no arguments)           Open the UI with software rendering\n  -uigpu                   Use GPU rendering instead\n  -startmodem              Start with saved settings\n  --test-instance [port]   Open an experimental instance (default TCP 8002)\n  --list-devices           List audio devices and serial PTT ports\n  --help                   Show help\n\nKISS TCP: 127.0.0.1, configurable TCP port (default 8001), KISS port 0.\nStarting the modem permits transmission when a KISS application supplies a frame."
            );
            return Ok(());
        }
    };
    select_renderer(ui_gpu, &args)?;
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
                    start: true,
                    ui_gpu: false,
                }
            );
        }
        assert!(parse_args(&["-startmodem".into(), "-startmodem".into()]).is_err());
    }

    #[test]
    fn gpu_flag_is_optional_and_combines_with_existing_flags() {
        let parse = |args: &[&str]| {
            parse_args(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(
            parse(&[]).unwrap(),
            Action::Run {
                test_port: None,
                start: false,
                ui_gpu: false
            }
        );
        for args in [
            vec!["-uigpu", "--test-instance", "8003", "-startmodem"],
            vec!["--test-instance", "8003", "--startmodem", "--uigpu"],
        ] {
            assert_eq!(
                parse(&args).unwrap(),
                Action::Run {
                    test_port: Some(8003),
                    start: true,
                    ui_gpu: true
                }
            );
        }
        assert!(parse(&["-uigpu", "--uigpu"]).is_err());
    }
}
