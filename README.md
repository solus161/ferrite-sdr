# ferrite-sdr

A terminal FM radio for RTL-SDR dongles. It tunes, demodulates wideband FM in
stereo, plays it through your sound card, and draws a live spectrum and
waterfall, all inside a terminal.

It is built to run well on small hardware: a Raspberry Pi with a 70×24
terminal (such as the PocketTerm35) is the reference setup, and the layout is
designed around that size. Larger terminals work too.

**Status: v0.1.0, an early release.** Wideband FM is the only mode
implemented. See [Limitations](#limitations).

## Features

- Wideband FM with stereo decoding (pilot-locked PLL) and de-emphasis
- Live spectrum and waterfall, with a fullscreen view (`f`)
- Two frequencies: **Freq** moves the dongle and the whole span; **Tuned**
  moves the channel inside the span without retuning
- Gain stepped through the tuner's real gain table, or AGC
- Squelch, volume, mute, PPM correction, tuner bandwidth
- I/Q imbalance correction (blind, adaptive), on by default and switchable
- librtlsdr hardware offset tuning, which moves internal tuner spurs, the DC
  spike and the I/Q image out of view on zero-IF tuners (FC0013, E4000)
- Pause (`Space`) stops the dongle, the audio stream and the FFT, not just
  the sound
- RSSI, stereo pilot, ring lag and audio underruns in the Info panel
- Settings saved automatically and restored on the next start
- Optional trace log (`--trace`) for debugging, off by default

## Requirements

- An RTL-SDR dongle (RTL2832U-based). Tested with a Fitipower FC0013 tuner;
  the common R820T/R828D tuners are supported by librtlsdr as well.
- Linux with ALSA (default) or PipeWire.
- Debian, Ubuntu or Raspberry Pi OS for the install script. Other
  distributions can build by hand, see [Manual build](#manual-build).
- Rust 1.88 or newer (the install script sets this up).

## Install

```sh
git clone https://github.com/solus161/ferrite-sdr.git
cd ferrite-sdr
./install.sh
```

Run it as your normal user; it uses `sudo` where needed. The script:

1. installs the build dependencies with `apt` (`librtlsdr-dev`,
   `libasound2-dev`, `pkg-config`, a C toolchain);
2. blacklists the kernel DVB-T driver, so it does not claim the dongle as a TV
   tuner;
3. adds a udev rule so you can open the dongle without root, and adds you to
   the `plugdev` group;
4. installs Rust through rustup if you do not have it, or updates it if it is
   older than 1.88;
5. builds the release binary and installs it to `~/.local/bin/ferrite-sdr`,
   adding `~/.local/bin` to your PATH in `~/.bashrc` if it is not there yet.

Then **unplug and replug the dongle** and run:

```sh
ferrite-sdr
```

If the script added you to `plugdev`, log out and back in first. If it
changed your PATH, run `source ~/.bashrc` (or open a new terminal) so the
shell finds `ferrite-sdr`.

### Options

| Option | Effect |
|---|---|
| `--pipewire` | Build with the PipeWire audio backend instead of ALSA |
| `--deps-only` | Install system packages, the blacklist and udev rule only; do not build |
| `--no-blacklist` | Leave the DVB-T kernel driver alone |
| `--prefix DIR` | Install to `DIR/bin` instead of `~/.local/bin` |
| `--uninstall` | Remove the binary, and the udev rule, blacklist and PATH line if this script created them |

To upgrade, `git pull` and run `./install.sh` again.

### Building on a Raspberry Pi

The release profile uses fat LTO and a single codegen unit, because the DSP
depends on cross-crate inlining. That makes the build slow on a Pi: expect
several minutes on a Pi 4 or 5, and much longer on a Pi Zero 2 W. On boards
with 1 GB of RAM or less, enable swap before building.

### Manual build

On other distributions, install the equivalents of `librtlsdr-dev`,
`libasound2-dev` and `pkg-config`, then:

```sh
cargo build --release                      # ALSA
cargo build --release --features pipewire  # PipeWire (needs libpipewire, libspa, clang)
./target/release/ferrite-sdr
```

## Usage

```sh
ferrite-sdr                            # start on 91.0 MHz
ferrite-sdr --freq 57.450              # tune 57.450 MHz (centre 350 kHz below)
ferrite-sdr --center 57.6              # centre on 57.6 MHz (tuned 350 kHz above)
ferrite-sdr --center 57.0 --freq 57.6  # set both
ferrite-sdr --offset-tuning            # start with hardware offset tuning on
ferrite-sdr --no-config                # defaults this run; settings file untouched
ferrite-sdr --trace                    # also log to ./ferrite-sdr.log
ferrite-sdr --trace /tmp/f.log         # log to a chosen file
```

| Option | Effect |
|---|---|
| `--freq <MHz>` | Channel to tune at startup (Tuned), instead of the saved one. Without `--center`, the centre sits 350 kHz below it |
| `--center <MHz>` | Dongle centre frequency at startup (Freq). Without `--freq`, the channel sits 350 kHz above it. With both, the channel must be within 1 MHz of the centre |
| `--offset-tuning` | Start with **Offset tuning** on (see Controls) |
| `--no-config` | Ignore the saved settings and start from the defaults; nothing is saved this run |
| `--trace [path]` | Log to a file, `./ferrite-sdr.log` by default |
| `--iq-csv [path]` | Debug: ~20 IQ samples/s at each stage (raw, DC-removed, balanced) plus imbalance statistics, `./ferrite-iq.csv` by default |
| `--iq-burst [path]` | Debug: one contiguous 8192-sample IQ block per second at each stage, `./ferrite-burst.csv` by default. `tools/burst_spectrum.py` plots its spectrum |

Frequencies are in MHz and may be decimal. An out-of-range value exits with an
error.

### Saved settings

Every Control panel value (frequencies, step, gain, AGC, bandwidth, PPM,
Offset tuning, IQ bal, volume, mute, squelch, de-emphasis, floor and ceiling)
is saved about a second after it changes, and again on quit, to
`~/.config/ferrite-sdr/config.toml` (`$XDG_CONFIG_HOME/ferrite-sdr/` if that is
set). The next start picks up where the last run left off. Flags override the
saved values for that run, and the overridden values are then saved too.

The file is plain `key = value` text and can be edited by hand while ferrite
is not running. A key it does not recognise, or a value it cannot read, is
skipped with a warning and that setting falls back to its default. Delete the
file to reset everything.

The screen has a sidebar with two panels, **Control** and **Info**, next to
the spectrum and waterfall. Warnings and errors flash on the bottom bar. Press
`h` at any time for the list of keys.

### Keys

| Key | Action |
|---|---|
| `↑` `↓` | Select a control, or scroll the Info panel |
| `←` `→` | Adjust the selected control |
| `Tab` | Switch between the Control and Info panels |
| `Enter` | Collapse or expand the focused panel |
| `Space` | Pause or resume |
| `f` | Fullscreen spectrum and waterfall |
| `[` `]` | Lower or raise the waterfall floor |
| `v` | Change the spectrum style |
| `m` | Mute |
| `h` | Show or hide help |
| `Esc` | Close help |
| `q` | Quit |

### Controls

| Control | Meaning |
|---|---|
| Mode | Demodulator. Only WFM works in this release |
| Freq | Dongle centre frequency; moves the whole span, and the channel with it |
| Tuned | The channel you hear, moved within the span without retuning |
| Step | How far one press moves Freq or Tuned |
| Gain | Tuner gain, stepped through the tuner's own table; turns AGC off |
| AGC | Tuner automatic gain |
| BW | Tuner bandwidth |
| PPM | Frequency correction for the dongle's crystal |
| Offset tuning | librtlsdr hardware offset tuning: the tuner's oscillator sits about 2 MHz from Freq and the RTL2832 shifts the band back, so the display is unchanged. Moves the DC spike, I/Q image and the tuner's own mixing spurs out of view. Not supported on R820T/R828D (the trace log says so) |
| IQ bal | Adaptive I/Q imbalance correction, which suppresses the mirror image of strong signals across the centre. On by default |
| Volume, Mute | Audio output level |
| Squelch | Signal level below which audio is muted |
| De-emph | De-emphasis time constant (display only, see below) |
| Floor, Ceiling | dB range of the spectrum and waterfall colours |

The waterfall spans the dongle's sample rate (2.4 MS/s) around **Freq**. The
MHz axis marks its centre and both edges, and the orange cursor marks the
**Tuned** channel. With the default 100 kHz step, one press of Freq shifts the
picture by only about 4% of its width; use a larger Step to move faster.

## Troubleshooting

| Symptom | Fix |
|---|---|
| Cannot open the device | Unplug and replug the dongle. Check `lsusb` shows `0bda:2838`. Check the udev rule, and that you logged in again after joining `plugdev` |
| `usb_claim_interface error -6` | The DVB-T driver has the dongle. Run `./install.sh --deps-only`, or `sudo modprobe -r dvb_usb_rtl28xxu`, then replug |
| No sound | Check ALSA's default output (`aplay -l`, `alsamixer`), and that `Mute` is off and `Squelch` is below the RSSI shown in Info |
| Build fails in `libspa-sys` | You built with `--features pipewire` without the PipeWire dev packages. Use `./install.sh --pipewire`, or build without the feature |
| Build fails in `rtlsdr_sys` | `librtlsdr-dev` is missing |
| A strong column that moves the opposite way when you change Freq (e.g. near 57.6 MHz) | A mixing spur generated inside the tuner, not a station. Turn on **Offset tuning**, or move Freq a few hundred kHz away. See PLAN.md §8.0 |
| Anything else | Run with `--trace` and read `ferrite-sdr.log`. Panics are recorded there too |

`rtl_test -t` (from the `rtl-sdr` package) checks the dongle independently of
this program and prints which tuner it has.

## Limitations

- WFM only. NFM, AM, USB, LSB and Raw are listed under Mode but not built yet.
- De-emphasis is fixed at 50 µs. The De-emph control changes only the
  display; 75 µs (the Americas, South Korea) is not applied yet.
- The first RTL-SDR device (index 0) is always used.
- Linux only.

## Development

The workspace has two crates:

- `crates/sdr-core`: DSP building blocks and the lock-free single-producer,
  multi-consumer ring. It has no device, audio or UI dependencies.
- `crates/ferrite-sdr`: the application. It has the dongle source and DSP
  chain, the cpal speaker, and the ratatui interface.
- `vendor/rtlsdr_mt`: `rtlsdr_mt` 2.2.0 with `set_offset_tuning` added, used
  through `[patch.crates-io]` in the root `Cargo.toml`.
- `tools/burst_spectrum.py`: spectrum of an `--iq-burst` dump (no numpy).

```sh
cargo test
cargo bench --bench ring_vs_mutex   # see BENCHMARK.md
```

[PLAN.md](PLAN.md) has the design notes: the threading model, the ring design,
and the roadmap.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
