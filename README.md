# AX25Sound

A native Rust sound-card **packet-radio modem**, with a Soundmodem-style
waterfall display. This is an original implementation.

## Current milestone

- 1200 baud AFSK: 1200/2200 Hz (VHF/UHF, default).
- 300 baud AFSK: 1600/1800 Hz (HF).
- 300-baud receive tracks a shared tone-frequency offset up to +/-100 Hz.
- AX.25 HDLC framing, bit stuffing, NRZI and CRC-16/X.25 verification.
- Optional single-symbol AX.25 repair, enabled by default, with CRC and
  connected-mode AX.25 address sanity checks.
- Selectable **IL2P+CRC** transmit and automatic AX.25/IL2P+CRC receive.
- Five parallel tone-energy slicers to handle mark/space imbalance, with
  independent clock recovery and duplicate suppression.
- AFSK 1200 additionally uses first- and second-difference emphasized receive
  paths with different tone windows and slower timing trackers, plus a
  decimated FIR receive branch with a 1000-2400 Hz internal bandpass. All paths
  share the selected RX filter, validate frames normally, and suppress duplicate
  receptions. These additional paths run only in AFSK 1200, in the existing
  receive thread.
- Bidirectional **KISS TCP at `127.0.0.1`**, configurable TCP port (default
  `8001`), KISS port 0.
  Received frames with an unrecognized AX.25 address header remain visible in
  the modem log but are not forwarded to KISS. A valid source with a blank
  destination is allowed; the information field is not filtered.
- Native UI with input/output device selection, audio-channel selection, serial
  RTS/DTR PTT, polarity, TX level, and a live 0-5.5 kHz waterfall with tone markers.
- Half-duplex p-persistent CSMA with tone/timing DCD, configurable threshold, TX delay/tail,
  persistence and slot time. TX delay and tail use HDLC flags for AX.25 or
  alternating-tone preamble/tail for IL2P.
- Settings saved automatically after edits and recalled on restart.
- Receive-only mode for WebSDR/virtual-cable testing, with no output stream or
  serial PTT opened.
- **Listen** beside **Modem settings** monitors the selected input channel on
  the system default playback device, independently of modem start/stop and
  the TX output. It plays unfiltered audio and is off on launch. Click
  **Stop listening** to stop; changing input device/channel also stops it.
  Select the desired system default before enabling Listen. Check routing to
  avoid acoustic feedback or sending monitored audio to a radio's VOX input.

### Experimental AFSK modes

The 600 and 2400 bps AFSK modes are experimental. Both exchanged AX.25
packets in each direction with UZ7HO SoundModem over virtual audio cables;
they have not yet been field tested. They are available in the normal instance
on the configured KISS TCP port, and the log warns when either mode is selected or
restored from settings. The 2400 bps mode requires an input sample rate of at
least 22050 Hz, and the same minimum output rate when transmitting. The
existing filter presets and custom receive filter are available.

An optional separate test instance uses KISS TCP `127.0.0.1:8002` and its own
`test-settings.json`. To avoid replacing a running debug executable, build it
in a separate target directory:

```powershell
cargo run --target-dir target\experimental -j 1 -- --test-instance
```

For a second test instance, use `--test-instance 8003` instead. Each test
port has its own settings file. The experimental instance's port is set by the
command line, not the UI; its port cannot be 8001.
Select explicit isolated virtual audio devices before starting. The test
instance rejects serial PTT. Configure the peer modem on a different KISS
port and use two virtual cables for bidirectional testing.

**The goal is AX.25 radio packet reception**
There is no 2400/4800 PSK or 9600 G3RUH mode. The focus is 300-baud HF AFSK
(including LSB operation) and 1200-baud FM packet on bands such as 10 m and 2 m.

There are deliberately no APRS services, digipeater, beacon, IGate, callsign
configuration, or connected-mode AX.25 session engine. Connected-mode I, S and U
frames are carried unchanged; your KISS host handles connections, addressing,
retries and routing. The modem does not interpret APRS or reject a frame based
on its information field.

Tested with **Signalink™ USB** from Tigertronics Radio (4 MY PEOPLE)
https://www.passion-radio.com/hf-accessories/signalusb-1455.html

## Build and run

Install stable Rust with Cargo. Windows requires the MSVC C++ build tools and
Windows SDK. On Debian/Ubuntu, install the native audio, serial and windowing
development libraries first:

```sh
sudo apt-get install build-essential pkg-config libasound2-dev libudev-dev \
  libx11-dev libxi-dev libxcursor-dev libxrandr-dev libxkbcommon-dev \
  libwayland-dev libgl1-mesa-dev
```

macOS requires the Xcode command line tools. Linux and macOS are intended targets
but have not been locally verified on the initial Windows development machine.

```text
cargo run --release
cargo run -- --list-devices
cargo clippy --all-targets -- -D warnings
```

Windows release builds use the GUI subsystem so starting the app does not open a
console window, and include the application icon from `ax25sound.ico`.
Consequently, `--help` and `--list-devices` output is only
visible in a console build, such as `cargo run` without `--release`. Linux and
macOS do not open a separate terminal when launched from a desktop environment.

To build a standalone executable, use `cargo build --release`; `AX25Sound.exe`
on Windows or `AX25Sound` on Linux and macOS is in Cargo's `target` release
directory. No Python or browser runtime is needed.

### Display renderer

The default is iced's software renderer, which can use less memory but may use
more CPU, especially with the waterfall enabled. Launch with `-uigpu` (or
`--uigpu`) to use GPU rendering instead. The option combines with
`-startmodem` and `--test-instance`, and does not change saved modem settings.
GPU mode requires a working GPU renderer; an initialization failure is reported
rather than silently switching modes. Renderer selection overrides
`ICED_BACKEND` for this process.

Software rendering is the default when starting `AX25Sound.exe` directly, so
no low-memory launcher is needed.

To start the modem automatically with previously saved settings, launch
`AX25Sound.exe -startmodem` (or `cargo run -- -startmodem` for a debug build).
Configure and save the settings first; a missing or invalid settings file
prevents automatic start. The flag also works with `--test-instance [port]`.
Without the flag the modem starts stopped, regardless of its previous state.
Once started, a connected KISS client can transmit using the configured audio
and PTT/VOX setup. For an unattended restart, add the flag to your normal
Windows startup shortcut or scheduled task.

Pushing a tag such as `v0.1.0` or `0.1.0` runs the release workflow and attaches ZIPs for
Windows x64, Linux x64, and macOS Intel and Apple Silicon to a GitHub Release.
The Release workflow can also be run manually with an existing tag to rebuild
its ZIPs. Tags containing `-` produce prereleases; existing prereleases remain
prereleases when rebuilt. The Windows build uses
`RUSTFLAGS="-C target-feature=+crt-static"`; Linux and macOS builds still
depend on system libraries. The macOS binaries are unsigned and not notarized.

## Using the modem

1. Select the radio interface's **Input** and **Output** in the top bar. The
   default mode is 1200 baud. Device changes require stopping the modem.
2. Select a serial PTT port and RTS or DTR if your interface needs it. Choose
   **None / radio VOX** only for an interface that keys the transmitter itself.
   The serial port is used for control lines, not CAT commands or serial KISS.
3. If necessary, expand **Modem settings**. Input/output channel numbers are
   zero-based: 0 is usually left, 1 right. Input channels are not averaged;
   only the selected output channel carries audio. Choose the correct channel
   for your interface.
4. Set the **KISS TCP** port in the top bar if needed (default `8001`, valid
   range 1-65535). Stop the modem before changing it. Press **Start modem** and
   connect your packet application to `127.0.0.1` using that TCP port and KISS
   channel/port `0`. The listener is available only while the modem is running
   and is not exposed to the LAN. For multiple running instances, choose a
   different TCP port in each. Normal instances share the same saved settings;
   the last instance to save determines the settings used on the next launch.
5. Adjust radio receive audio to avoid clipping. The input meter measures
   received audio level, not channel occupancy. Start **DCD threshold** at 30%
   and check that idle hiss shows CLEAR while actual packets show BUSY, even
   when packets are quieter than the hiss. The waterfall is not a squelch control.
6. Set transmit audio/deviation using your radio/interface's prescribed method.
   A TX level of 0.35 is only a starting point, not a calibrated deviation.

The **DCD** light beside ONLINE is red when packet-like activity is sensed and
gray when clear, with a **200 ms busy hold**. It uses the selected channel's raw
audio: normalized AFSK tone coherence plus symbol-rate transition timing, not
audio volume or successful CRC decoding. A damaged/undecodable packet can still
defer TX. At 300 baud DCD follows the receive tone-frequency offset.

**DCD threshold** is a 5-95% tone/timing score threshold, default **30%**:
lower is more sensitive, higher is stricter.
This is not SNR, decoding probability, or the same scale as UZ7HO. Adjust while
listening to both hiss and real packets; overly high settings can miss traffic,
overly low settings can falsely hold BUSY. Stationary tones and other modulation
types are not reliably covered, and very weak/distorted packets may still be
missed. CLEAR is not permission to transmit: listen and verify operation first.

`DCD --` means unavailable: stopped, missing/stale input, or half-duplex TX.
Half-duplex TX is deferred without fresh input (250 ms timeout), while input is
pending analysis, and for 200 ms after startup/input recovery, an overrun or TX.
Persistence and slot time still apply after clear. KISS full-duplex explicitly
bypasses carrier sensing; do not enable it for a normal single-radio VOX setup.
The slider works live and saves automatically. Use Up/Down in 1% steps while
the pointer is over it, or edit the number directly. It never gates decoding.
Old saved `squelch_db` audio-level thresholds are replaced by the 30% default,
not reinterpreted as percentages. Floor defaults to -65 dB and changes only display colours.

The **Input** meter includes all received audio, including idle static. Its
peak-to-peak level is measured over the most recent two seconds. The bar moves
left or right from the suggested center, with outer markers bracketing the
green target range. Outside that range it is yellow, becoming red at very high
levels. The status shows BAD LOW, LOW, OK, HIGH or BAD HIGH. These are input
level guides, not a guarantee of reception. A separate `NEAR CLIP` warning
appears if a sample reached -0.5 dBFS or higher within the last second. This
warning does not prove clipping occurred.

These are level guidelines, not a signal-to-noise or decode-quality
measurement; a low-level signal may decode and a green level may contain only
hiss. Upstream clipping cannot be detected here. With radio squelch enabled,
LOW or BAD LOW can be normal between packets; adjust using real packet audio
and leave headroom for peaks. Check that DCD responds to actual packets rather
than idle hiss. Average and one-second maximum peak dBFS remain visible
separately. No input level is shown while stopped or if input goes stale.

### RX filter

The **RX filter** selector can be changed while running and is saved
automatically. Off is the default; an existing enabled RX band-pass setting
is retained as Band-pass. The filter affects the decoder and waterfall:

| Choice | 1200 baud cutoffs | 300 baud cutoffs | Design |
|---|---|---|---|
| Off | - | - | Bypass |
| Band-pass | 500-3000 Hz | 1200-2200 Hz | Second-order Butterworth high-pass and low-pass |
| Sharper band-pass | 900-2500 Hz | 1300-2100 Hz | Two cascaded second-order stages at each cutoff |
| Custom band-pass | User-defined | User-defined | Adjustable cutoffs and optional sharper stages |

Use **Custom...** to edit the low and high cutoffs in Hz, then **Apply** to
save and select the filter. Custom settings are saved separately for each
modem mode, not for individual radios or audio devices. The high cutoff must
be below half the input sample rate. Filter changes can be made while receiving.
The existing presets are unchanged.

Cutoffs describe the individual stages, not brick-wall edges. The 300-baud
range allows the supported +/-100 Hz tone offset. Sharper filtering adds
attenuation and phase delay even within the passband.

The waterfall shows input through the same filter as the decoder; with Off it shows
the unfiltered input. Changing the filter clears the displayed history and
waits for fresh audio. Updates pause if input goes stale.
The input already includes radio and operating-system processing. A known test
signal or comparison recording can help assess upstream filtering, but the
waterfall cannot identify its source or restore missing frequencies.

Raw input levels, clipping warnings, DCD and TX are unchanged.
There is no receive-audio playback, so this does not change speaker audio or
external recordings. Switching resets receive synchronization and is logged;
compare between packets, not midway through a frame. Decoder counters are
retained, and the filter stays enabled across audio-overrun resets.

Filtering can reduce out-of-band rumble and hiss, but cannot remove noise
overlapping the packet tones or undo clipping. It may help or hurt reception
depending on the signal, so compare actual CRC-valid packet reception.
FM idle hiss can be louder than received packets; the independent DCD detector
uses tone/timing quality rather than comparing their volumes.

### GPNG and SignaLink USB

- In AX25Sound, choose the SignaLink's USB audio input and output and set
  **PTT = None / radio VOX**. The SignaLink keys the radio from transmit audio;
  no serial control line is normally required. Adjust its RX/TX/DLY controls
  according to the interface/radio documentation.
  Software DCD still matters: half-duplex CSMA delays sending TX audio while
  the packet channel is busy; VOX only keys the radio once that audio starts.
- In GPNG's modem settings, select **KISS over TCP**, host **127.0.0.1**,
  the configured TCP port (default **8001**), KISS port **0**. GPNG's existing
  KISS transport is compatible; no client code changes are required. Its default
  TCP port may differ, so set it explicitly. GPNG continues to own AX.25
  connections and retries.
- Start with **TX AX.25**. Select **TX IL2P+CRC** only when the modem at the
  other radio supports that format, including the trailing CRC.

Tone polarity is detected automatically for IL2P reception. AX.25 NRZI also
tolerates swapped mark/space. Avoid browser/OS speech noise suppression and
audio enhancements when possible: these can damage packet signals.

The waterfall shows filtered receive audio (or raw input when the filter is
off), newest at the top. **Refresh** selects 75, 150 or 250 ms while running;
the choice is saved, can be changed live, and defaults to 75 ms for existing
settings. Slower refresh can reduce GPU use, but the waterfall and status
display update less often, and short signals may not appear in the waterfall.
**Off** stops drawing and uploading the waterfall, and is also saved. Status
updates continue every 250 ms; selecting Off also sets the saved interval to
250 ms. Select a refresh rate to turn
the waterfall back on; its history starts fresh. These controls do not change
audio processing, decoding, DCD or frequency tracking.
Amber markers in a compact bar above
the waterfall show the active AFSK
frequencies; at 300 baud they follow the estimated receive offset, up to
+/-100 Hz (receive only; TX remains at 1600/1800 Hz). The display floor adjusts
visualization only.
The waterfall fills the available window width and is 140 logical pixels
high. The axis and tone markers scale with the plot. Labels stop at 5 kHz,
and the plot extends to 5.5 kHz. Frequencies above half the audio input
sample rate are left blank.
It keeps 140 history rows, with one update per logical pixel vertically rather
than squeezing a taller history into the strip. At a steady refresh rate this
represents approximately 10.5, 21 or 35 seconds respectively; mixing speeds
or missed updates changes the time represented.
The Iced interface redraws the scrolling history when a new spectrum row is
available, replacing only the 10-row image strip that contains the changed row.
The selected refresh timer drives the updates. Automatic status refresh uses
the chosen interval while running, or 250 ms while stopped or Off; interactions
can also trigger redraws. GPU use varies by renderer, hardware, and display
settings.
These display limits do not slow audio processing, decoding, DCD or receive
frequency tracking.
The packet log below uses the remaining window space, growing as the window
gets taller. It retains the latest 1,000 entries in memory, discarding the
oldest entries as new ones arrive.
The default window content area is 993 x 634 logical pixels and remains resizable.

Each received or successfully transmitted frame also gets an ASCII monitor
line below its byte-count/KISS summary, green for RX and salmon for TX.
The receive summary includes `audio level avg ... / peak ... (0-30, 100 ms)`:
raw selected-channel RMS average and absolute peak over the last 100 ms of
received samples ending at frame detection (or all available samples if shorter).
Each value is rounded to a whole number on a logarithmic scale: 0 is -45 dBFS
or lower, and 30 is 0 dBFS (digital maximum) or higher. A level near 30 can
indicate clipping, not better reception; these levels do not measure signal
quality or decoding corrections. They are not whole-packet averages or Dire
Wolf's audio-level scale. The RX filter does not affect them, and samples
arriving after decoding are excluded.
Very short frames or hiss returning before frame detection can include some idle audio.
AX.25 addresses appear as `SOURCE>DESTINATION,DIGIPEATER`, with SSIDs
and `*` on digipeaters marked as already repeated. Printable ASCII is shown
directly; CR/LF/tab are escaped as `\r`, `\n`, `\t`, backslashes as `\\`, and
other bytes as `\xNN`. Binary data cannot introduce fake log lines.
The displayed body includes control/PID bytes: the modem does not guess the
negotiated modulo-8/128 control length of a connected session. Unrecognized or
truncated AX.25 headers are explicitly labeled and shown as escaped raw bytes.
This display works for AX.25 and IL2P+CRC frames and never changes KISS data.

On Windows, input capture requests a 50 ms buffer, bounded by the device's
supported sizes, to give the capture thread more scheduling headroom than a
small driver-default buffer. The requested size is logged at startup; devices
that do not report buffer-size limits retain their default. This is separate
from the application's audio queue and does not change AFSK decoding.

**Radio safety:** initial launch is stopped, even when settings were restored.
No frame is transmitted until a KISS host submits one. Test first with the radio
disconnected or using an appropriate dummy load. Operating-system/USB drivers
may briefly toggle RTS/DTR on serial open/close; software cannot guarantee
glitch-free PTT with every adapter. Verify polarity and cabling before use.
Stop/exit aborts queued transmissions and releases PTT on a best-effort basis.
Hardware failure or process termination may prevent release: retain a physical
way to disable TX. No test-tone or unattended beacon is generated by this app.
RX-only mode is a software transmit lockout, not a substitute for disconnecting
radio hardware during initial setup.

## AX.25 single-bit repair

**Modem settings > AX.25 single-bit repair** is enabled by default,
including when loading older settings without this option. Stop the modem to
change it; the choice is saved and recalled.

An unmodified CRC-valid frame is always accepted first. Otherwise, the receiver
retries one inverted **raw demodulated symbol**, before NRZI decoding and
destuffing, One symbol inversion normally changes two adjacent NRZI-decoded
bits, not just one payload bit. The initial NRZI reference and final buffered
symbol are included in the candidate search. CRC-suffix filtering avoids
re-decoding the entire packet for every candidate.

A repaired candidate must have whole bytes, a matching original AX.25 FCS,
and sane AX.25 addresses: 2-10 seven-byte addresses, uppercase letters/digits
in callsigns (spaces allowed after the first character), and a control
field. There are no APRS PID, control-type or printable-payload restrictions.
Binary I/S/U traffic, digipeaters and extended-mode controls are preserved.
These additional checks apply only to repaired candidates, not clean frames.
Accepted bytes go to KISS without FCS, exactly like an unrepaired frame.

The UI counts **AX.25 repaired** separately from IL2P FEC and marks repaired
packets in the receive log. The status line shows statistics for the selected
TX format, while RX counts include both formats, which are always decoded in
parallel. Bad FCS counts the central slicer's initial failed
checks, including frames subsequently repaired. Accepted/repaired counts are
deduplicated across the five slicers.

This is not FEC and does not guarantee recovery of every single-symbol error:
damaged flags, aborts or lost synchronization can prevent buffering a frame.
There is no multi-symbol retry, insertion/deletion search, or passing of
CRC-invalid frames. CRC-16 plus address sanity reduces false acceptance but
cannot eliminate it; disable repair for strict unmodified-CRC-only AX.25 RX.

## IL2P+CRC

The implementation follows [IL2P specification v0.6](https://tarpn.net/t/il2p/il2p.html):
sync-word detection (up to one wrong sync bit), per-block scrambling, Reed-Solomon
FEC, and the trailing AX.25 CRC protected by four Hamming(7,4) codewords.
Header parity corrects one erroneous byte; maximum-FEC payload blocks correct
up to eight erroneous bytes per block. The CRC is checked after reconstructing
the original AX.25 bytes; a failed check never produces a KISS frame.

TX uses type 0 transparent encapsulation with maximum FEC, preserving every
byte, including digipeater addresses and extended-mode AX.25 controls. This
limits IL2P TX frames to **1023 bytes without FCS**; oversized KISS TX frames are
rejected and logged, never silently downgraded to another format. Type 0 has
more overhead than type 1 compressed addressing. RX supports both type 0 and
type 1, including I/S/U frames. TX retains the deployed maximum-FEC header bit
for older compatible decoders. RX also recognizes v0.6 reserved-bit-zero
maximum FEC and older baseline-FEC frames **when they carry a valid CRC**.

CRC-less legacy IL2P is intentionally not accepted. The UI shows accepted IL2P,
FEC-recovered frames, corrected RS symbols and rejected IL2P candidates.
Rejections can include false sync matches in noise. Bad-FCS/rejection counters
refer to the central slicer; accepted frames may come from any of the five
slicers. Duplicate suppression spans four symbols only, so legitimate
retransmissions remain visible.

KISS is independent of on-air FEC: GPNG always receives normal AX.25 KISS data.
FX.25 is another on-air FEC format, not a KISS feature; it is not required for
our AX.25/IL2P link, but would be needed to recover an FX.25 peer's protected
frames using its parity.

## KISS behavior

KISS data contains AX.25 bytes **without FCS**. The modem adds/removes the radio
FCS. It preserves binary payloads, including KISS-escaped `C0` and `DB` bytes.
Receive frames are broadcast to all connected clients; any client may submit TX.
Limits are 8 clients, 2048 bytes per AX.25 radio frame (excluding FCS), and 32 pending
TX frames. A full TX queue rejects the new frame and reports an error in the UI;
KISS itself has no delivery acknowledgement. Do not have multiple hosts manage
the same connected-mode link.

Supported KISS parameters: TXDELAY (1), PERSIST (2), SLOTTIME (3), TXTAIL (4),
and FULLDUPLEX (5). Time bytes use the standard 10 ms units. Zero slot time and
non-boolean duplex values are rejected. Commands affect the current session,
not the saved UI defaults. Full duplex bypasses carrier sensing and enables
receive processing during TX; use it only with suitable hardware.

Other ports, hardware-specific commands, and RETURN are rejected and logged;
malformed/unsupported client traffic disconnects that client. Slow clients with
more than 128 KiB of unread receive data are disconnected and logged. Audio
overruns reset receive synchronization and are logged. TX underruns or stream
failures stop the modem instead of reporting a damaged transmission as sent.

## Settings

No hand-written configuration is required. Hover over the settings indicator
in the footer for the actual location. Typical locations:

- Windows: `%APPDATA%\AX25Sound\AX25Sound\config\settings.json`
- Linux: `~/.config/ax25sound/settings.json`
- macOS: `~/Library/Application Support/org.AX25Sound.AX25Sound/settings.json`

Settings are serialized to a temporary file in the same directory, flushed, and
replaced atomically. Changes are saved after a one-second pause, before Start,
and on normal exit if pending. Read/write failures are shown in the UI. An
invalid config is not silently overwritten: explicitly select the offered
defaults action to replace it. Missing selected devices cause an error rather
than silently switching to a different radio interface. Selecting "System
default" explicitly follows the operating system's default device.
Device selections are stored by OS-reported name. If several devices have an
identical name, rename them in the OS sound settings or select System default;
ambiguous named selections are rejected rather than choosing an arbitrary one.
