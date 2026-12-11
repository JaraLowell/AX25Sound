use anyhow::{Context, Result, bail};
use cpal::{
    Device, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use crossbeam_queue::ArrayQueue;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::Duration;

use ax25sound::config::Settings;

pub const BLOCK: usize = 1024;

#[derive(Default)]
pub struct Devices {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub serial: Vec<String>,
}

pub fn devices() -> Result<Devices> {
    let host = cpal::default_host();
    Ok(Devices {
        inputs: host
            .input_devices()?
            .map(|device| device.name())
            .collect::<Result<_, _>>()?,
        outputs: host
            .output_devices()?
            .map(|device| device.name())
            .collect::<Result<_, _>>()?,
        serial: serialport::available_ports()?
            .into_iter()
            .map(|port| port.port_name)
            .collect(),
    })
}

#[derive(Default)]
pub struct Health {
    pub dropped_input: AtomicU64,
    pub underruns: AtomicU64,
    pub failed: AtomicBool,
}

pub struct Playback {
    pub samples: ArrayQueue<f32>,
    pub remaining: AtomicUsize,
    pub playing: AtomicBool,
    pub drain_ms: AtomicU64,
}

pub struct Audio {
    _input: Stream,
    _output: Option<Stream>,
    pub input_rate: u32,
    pub output_rate: u32,
    pub input_channels: u16,
    pub input_buffer_size: cpal::BufferSize,
    pub output_channels: u16,
    pub input: Receiver<Vec<f32>>,
    pub errors: Receiver<String>,
    pub health: Arc<Health>,
    pub playback: Arc<Playback>,
}

fn select_device(name: &Option<String>, input: bool) -> Result<Device> {
    let host = cpal::default_host();
    if let Some(name) = name {
        let devices = if input {
            host.input_devices()?
        } else {
            host.output_devices()?
        };
        let mut selected = None;
        for device in devices {
            if device.name()? == *name {
                if selected.is_some() {
                    bail!(
                        "Multiple audio devices are named '{name}'. Rename them in the OS \
                         sound settings, or explicitly select System default."
                    );
                }
                selected = Some(device);
            }
        }
        return selected.with_context(|| format!("Selected audio device is unavailable: {name}"));
    }
    if input {
        host.default_input_device()
    } else {
        host.default_output_device()
    }
    .context("No default audio device is available")
}

impl Audio {
    pub fn open(settings: &Settings) -> Result<Self> {
        let input_device = select_device(&settings.input_device, true)?;
        let input_config = input_device.default_input_config()?;
        let output = if settings.receive_only {
            None
        } else {
            let device = select_device(&settings.output_device, false)?;
            let config = device.default_output_config()?;
            Some((device, config))
        };
        let input_rate = input_config.sample_rate().0;
        let output_rate = output
            .as_ref()
            .map_or(input_rate, |(_, config)| config.sample_rate().0);
        let output_channels = output.as_ref().map_or(0, |(_, config)| config.channels());
        if !(8000..=192_000).contains(&input_rate) || !(8000..=192_000).contains(&output_rate) {
            bail!("Audio sample rates must be between 8000 and 192000 Hz");
        }
        if settings.input_channel >= usize::from(input_config.channels()) {
            bail!("Selected input channel is unavailable on this device");
        }
        if !settings.receive_only && settings.output_channel >= usize::from(output_channels) {
            bail!("Selected output channel is unavailable on this device");
        }
        let (sender, input) = bounded(32);
        let (error_tx, errors) = bounded(8);
        let health = Arc::new(Health::default());
        let playback = Arc::new(Playback {
            samples: ArrayQueue::new(output_rate as usize / 2),
            remaining: AtomicUsize::new(0),
            playing: AtomicBool::new(false),
            drain_ms: AtomicU64::new(100),
        });
        let config: StreamConfig = input_config.clone().into();
        #[cfg(target_os = "windows")]
        let config = StreamConfig {
            buffer_size: capture_buffer_size(input_rate, input_config.buffer_size()),
            ..config
        };
        let input_buffer_size = config.buffer_size;
        let input_stream = match input_config.sample_format() {
            SampleFormat::F32 => input_stream::<f32>,
            SampleFormat::I16 => input_stream::<i16>,
            SampleFormat::U16 => input_stream::<u16>,
            format => bail!("Unsupported input sample format: {format:?}"),
        }(
            &input_device,
            &config,
            settings.input_channel,
            sender,
            error_tx.clone(),
            health.clone(),
        )?;
        let output_stream = if let Some((device, output_config)) = output {
            let config: StreamConfig = output_config.clone().into();
            Some(match output_config.sample_format() {
                SampleFormat::F32 => output_stream::<f32>,
                SampleFormat::I16 => output_stream::<i16>,
                SampleFormat::U16 => output_stream::<u16>,
                format => bail!("Unsupported output sample format: {format:?}"),
            }(
                &device,
                &config,
                settings.output_channel,
                playback.clone(),
                error_tx,
                health.clone(),
            )?)
        } else {
            None
        };
        input_stream.play().context("Cannot start audio input")?;
        if let Some(stream) = &output_stream {
            stream.play().context("Cannot start audio output")?;
        }
        Ok(Self {
            _input: input_stream,
            _output: output_stream,
            input_rate,
            output_rate,
            input_channels: input_config.channels(),
            input_buffer_size,
            output_channels,
            input,
            errors,
            health,
            playback,
        })
    }
}

#[cfg(target_os = "windows")]
fn capture_buffer_size(rate: u32, supported: &cpal::SupportedBufferSize) -> cpal::BufferSize {
    match supported {
        cpal::SupportedBufferSize::Range { min, max } => {
            cpal::BufferSize::Fixed(rate.div_ceil(20).clamp(*min, *max))
        }
        cpal::SupportedBufferSize::Unknown => cpal::BufferSize::Default,
    }
}

fn input_stream<T>(
    device: &Device,
    config: &StreamConfig,
    channel: usize,
    sender: Sender<Vec<f32>>,
    errors: Sender<String>,
    health: Arc<Health>,
) -> Result<Stream>
where
    T: SizedSample,
    f32: cpal::FromSample<T>,
{
    let channels = usize::from(config.channels);
    let mut buffer = Vec::with_capacity(BLOCK);
    let error_health = health.clone();
    Ok(device.build_input_stream(
        config,
        move |data: &[T], _| {
            for frame in data.chunks_exact(channels) {
                buffer.push(frame[channel].to_sample::<f32>());
                if buffer.len() == BLOCK {
                    let block = std::mem::replace(&mut buffer, Vec::with_capacity(BLOCK));
                    match sender.try_send(block) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {
                            health.dropped_input.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(TrySendError::Disconnected(_)) => return,
                    }
                }
            }
        },
        move |error| {
            error_health.failed.store(true, Ordering::Release);
            let _ = errors.try_send(format!("Audio input failed: {error}"));
        },
        None,
    )?)
}

fn output_stream<T>(
    device: &Device,
    config: &StreamConfig,
    channel: usize,
    playback: Arc<Playback>,
    errors: Sender<String>,
    health: Arc<Health>,
) -> Result<Stream>
where
    T: SizedSample + cpal::FromSample<f32>,
{
    let channels = usize::from(config.channels);
    let rate = config.sample_rate.0;
    let error_health = health.clone();
    Ok(device.build_output_stream(
        config,
        move |data: &mut [T], info| {
            let timestamp = info.timestamp();
            let latency = timestamp
                .playback
                .duration_since(&timestamp.callback)
                .unwrap_or(Duration::from_millis(100));
            let drain = latency
                + Duration::from_secs_f64((data.len() / channels) as f64 / f64::from(rate))
                + Duration::from_millis(20);
            playback
                .drain_ms
                .store(drain.as_millis() as u64, Ordering::Release);
            let mut underrun = false;
            for frame in data.chunks_exact_mut(channels) {
                let mut value = 0.0;
                if playback.playing.load(Ordering::Acquire)
                    && playback.remaining.load(Ordering::Acquire) > 0
                {
                    if let Some(sample) = playback.samples.pop() {
                        value = sample;
                        playback.remaining.fetch_sub(1, Ordering::AcqRel);
                    } else {
                        underrun = true;
                    }
                }
                frame.fill(T::from_sample(0.0));
                frame[channel] = T::from_sample(value);
            }
            if underrun {
                health.underruns.fetch_add(1, Ordering::Release);
            }
        },
        move |error| {
            error_health.failed.store(true, Ordering::Release);
            let _ = errors.try_send(format!("Audio output failed: {error}"));
        },
        None,
    )?)
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn capture_buffer_respects_device_limits_and_unknown_sizes() {
        for (rate, min, max, expected) in [
            (44_100, 0, u32::MAX, 2205),
            (48_000, 4800, 9600, 4800),
            (48_000, 128, 512, 512),
        ] {
            assert_eq!(
                capture_buffer_size(rate, &cpal::SupportedBufferSize::Range { min, max }),
                cpal::BufferSize::Fixed(expected),
            );
        }
        assert_eq!(
            capture_buffer_size(48_000, &cpal::SupportedBufferSize::Unknown),
            cpal::BufferSize::Default,
        );
    }
}
