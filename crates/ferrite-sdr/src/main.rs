use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32};
use std::sync::mpsc::channel;

#[macro_use]
mod log;

mod config;
mod source;
mod speaker;
mod tui;

use sdr_core::{control_signal::CtrlSignal, exceptions::CustomError, spmc::RingProducer};

#[allow(unused_imports)] // RawFlow: swap it in below for dev A/B
use crate::source::{AudioChain, CPAL_BLOCK, DSPFlow, IQ_BLOCK, IQ_SLOTS, CHANNEL_OFFSET_HZ, RawFlow, SDR};
use crate::config::Config;
use crate::source::sdr::TUNE_SPAN_HZ;
use crate::speaker::Speaker;
use crate::tui::{tui_core::Tui, tui_states::Health, tui_states::TuiStates};

/// Ring geometry lives with the producers: audio is `IQ_SLOTS × CPAL_BLOCK`,
/// raw IQ is `IQ_SLOTS × IQ_BLOCK` (see `source::sdr`). A block only becomes
/// readable once it is full, so the block size is a latency floor paid by every
/// consumer — CPAL_BLOCK (164 stereo frames) @ 48 kHz is ~3.4 ms, ~55 ms for
/// the whole ring.
/// Consumers wanting a larger window (an FFT, say) accumulate blocks on their
/// own side; that is cheap, whereas splitting a large block down to cpal's
/// ~512-frame callbacks would mean holding a borrow into a ring slot across
/// dozens of real-time callbacks.
const FFT_N: usize = 2048;

/// Where `--trace` writes when it is given no path.
const DEFAULT_TRACE_PATH: &str = "ferrite-sdr.log";

/// Where `--iq-csv` writes when it is given no path.
const DEFAULT_IQ_CSV_PATH: &str = "ferrite-iq.csv";

/// Where `--iq-burst` writes when it is given no path.
const DEFAULT_IQ_BURST_PATH: &str = "ferrite-burst.csv";

/// `--flag [path]` → `Some(path)`, absent → `None`. The path is optional, so
/// the next argument counts as one only when it is not itself a flag.
fn optional_path(flag: &str, default: &str) -> Option<PathBuf> {
    let mut args = std::env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        if arg == flag {
            let path = args
                .next_if(|next| !next.starts_with('-'))
                .unwrap_or_else(|| default.into());
            return Some(path.into());
        }
    }
    None
}

/// `<flag> <MHz>` → Hz, e.g. `--freq 57.450` → 57_450_000. `None` when absent.
fn mhz_arg(args: &[String], flag: &str) -> Result<Option<u32>, String> {
    let Some(at) = args.iter().position(|a| a == flag) else {
        return Ok(None);
    };
    let raw = args
        .get(at + 1)
        .ok_or_else(|| format!("{flag} needs a value in MHz, e.g. {flag} 91.5"))?;
    let mhz: f64 = raw
        .parse()
        .map_err(|_| format!("{flag}: '{raw}' is not a number of MHz"))?;
    // f64 and a round, so 57.450 is exactly 57_450_000 rather than 57_449_999.
    let hz = (mhz * 1e6).round();
    if !(0.0..=u32::MAX as f64).contains(&hz) {
        return Err(format!("{flag}: {mhz} MHz is out of range"));
    }
    Ok(Some(hz as u32))
}

/// Startup `(center, tuned)` in Hz from `--center <MHz>` and `--freq <MHz>`.
///
/// - Neither flag: `saved`, the pair from the config file (or the defaults).
/// - `--freq` alone sets the *channel*; the LO sits `CHANNEL_OFFSET_HZ` below it
///   so the station does not open on the DC spike.
/// - `--center` alone sets the LO; the channel sits `CHANNEL_OFFSET_HZ` above.
/// - Both set each directly; the channel must be within `TUNE_SPAN_HZ` of the LO.
fn start_freqs(
    args: impl IntoIterator<Item = String>,
    saved: (u32, u32),
) -> Result<(u32, u32), String> {
    let args: Vec<String> = args.into_iter().collect();
    let center = mhz_arg(&args, "--center")?;
    let tuned = mhz_arg(&args, "--freq")?;
    let (center, tuned) = match (center, tuned) {
        (Some(c), Some(t)) => (c, t),
        (Some(c), None) => (c, c.saturating_add(CHANNEL_OFFSET_HZ)),
        (None, Some(t)) => (t.saturating_sub(CHANNEL_OFFSET_HZ), t),
        (None, None) => saved,
    };
    check_freqs(center, tuned)?;
    Ok((center, tuned))
}

/// Both have to land inside the Control panel's `FREQ_RANGE`, or the first
/// ←/→ press would clamp the centre and drag the channel with it, and the
/// channel has to be within `TUNE_SPAN_HZ` of the centre.
fn check_freqs(center: u32, tuned: u32) -> Result<(), String> {
    let (lo, hi) = tui::control_view::FREQ_RANGE;
    let mhz = |hz: u32| hz as f64 / 1e6;
    for (name, hz) in [("centre", center), ("tuned", tuned)] {
        if !(lo..=hi).contains(&hz) {
            return Err(format!(
                "{name} {:.3} MHz is outside {:.3}–{:.3} MHz",
                mhz(hz),
                mhz(lo),
                mhz(hi)
            ));
        }
    }
    if tuned.abs_diff(center) > TUNE_SPAN_HZ {
        return Err(format!(
            "tuned {:.3} MHz is more than {:.3} MHz from centre {:.3} MHz",
            mhz(tuned),
            mhz(TUNE_SPAN_HZ),
            mhz(center)
        ));
    }
    Ok(())
}

fn main() -> Result<(), CustomError> {
    // First, so anything that logs during setup — and any panic — is captured.
    let trace = optional_path("--trace", DEFAULT_TRACE_PATH);
    if let Err(e) = log::init(trace.as_deref()) {
        eprintln!("--trace: cannot open {}: {e}", trace.unwrap().display());
        std::process::exit(1);
    }
    if let Some(p) = &trace {
        println!("tracing to {}", p.display());
    }

    // Last run's settings. `--no-config` starts from the defaults and leaves
    // the file alone; flags below override individual values either way.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config_path = if args.iter().any(|a| a == "--no-config") {
        None
    } else {
        Config::default_path()
    };
    let cfg = config_path.as_deref().map(Config::load).unwrap_or_default();

    // A saved pair that no longer validates (hand edit, a narrower build)
    // falls back to the defaults rather than refusing to start.
    let saved = match check_freqs(cfg.center_hz, cfg.tuned_hz) {
        Ok(()) => (cfg.center_hz, cfg.tuned_hz),
        Err(e) => {
            log_warn!("saved frequencies ignored: {e}");
            let d = Config::default();
            (d.center_hz, d.tuned_hz)
        }
    };
    let (center, tuned) = start_freqs(args.iter().cloned(), saved).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(2);
    });

    // ── Device discovery ────────────────────────────────────────────────────
    println!("===RTL-SDR devices===");
    for (i, name) in rtlsdr_mt::devices().enumerate() {
        println!("#{i}: {}", name.to_string_lossy());
    }

    // Ring producer
    // Non-blocking: a slow DSP consumer must never stall the USB callback, so the ring overwrites and drags the reader forward to the freshest data.

    /* A shared ring for speaker and fft, stream of interleaving IQ, block size 16384
    The flow is like this:

    Two frequencies (`source.rs`). `center_freq` is the LO, written
    to the dongle verbatim; it is the centre of the sampled span and of the
    waterfall. `tuned_freq` is the channel, and the Xlator shifts it down to 0 Hz
    for the demodulator. They start CHANNEL_OFFSET_HZ apart so the channel does
    not open on the LO-leakage spike, and the channel may sit anywhere within
    TUNE_SPAN_HZ of the centre.

    The channel is pinned at a fixed *offset* from the centre, not at a fixed
    absolute frequency: retuning the dongle slides both together, so the cursor
    holds its place on the waterfall and the translator is never disturbed. The
    demodulated frequency does follow the centre — Tuned is what moves the
    channel relative to it.

    RTL-SDR at 2.4MHz, 15 queued blocks of 16384 interleaved IQ bytes, u8
    |―Preprocessing, per sample, inside the read_async callback (`source.rs`)
    | |―center_iq: u8 -> f32, (x - 127.4)/128
    | |―IqDcBlocker: leaky-integrator high-pass, ~8Hz corner, on I and Q
    |―Split to Audio/CPAL and FFT (TUI), [f32; 16384] interleaved
    |  The split is *ahead* of the Xlator, and has to be. Shifting a sampled
    |  signal rotates its spectrum circularly, so translating before the FFT
    |  wraps the bottom of the span around to the top, where it is drawn a whole
    |  sample rate away from its real frequency. The FFT leg therefore stays
    |  LO-centred and only the audio leg is translated.
      |―Audio/CPAL — decimators want I and Q as separate arrays, for SIMD,
      |               so this leg carries two [f32; 8192] rather than the
      |               interleaved block.
      | |―Xlator: shift down by (tuned_freq - center_freq), bringing the channel
      | |          to 0Hz. Offset arrives from the controller thread through a
      | |          shared atomic, read once per USB buffer.
      | `DSPFlow` in `source/dsp.rs`:
      | |―Multi-stage decimator: sliding window multiplied by precomputed taps.
      | | |                      Same shape as SDR++'s `plan_8`.
      | | |―WFM (the only mode implemented)
      | | | |―27 taps Hann, fc 100kHz @2.4MHz, step 4 -> 2x [f32; 2048] ~600kHz
      | | | |―69 taps Hann, fc 100kHz @600kHz,  step 2 -> 2x [f32; 1024] ~300kHz
      | | |―NFM `plan_32`, AM, SSB: not built. Needs the mode abstraction first
      | |                           — see PLAN.md R3.0, then R3.1/R3.2.
      | |―FM Demodulation — atan2 discriminator, deviation 75kHz @300kHz, so
      | |                   full deviation maps to +-1.0. Must run here, before
      | |                   any resampling: a 200kHz channel does not fit in
      | |                   48kHz of bandwidth. -> [f32; 1024] real, 300kHz
      | |―Polyphase resampler 4/25, 300kHz -> 48kHz. Its 1900-tap prototype is
      | |                     designed at interp x 300kHz = 1.2MHz with fc 15kHz,
      | |                     and is both the audio channel filter and the
      | |                     anti-alias. Taps are scaled by interp (4) because
      | |                     `create_taps` normalises DC gain to 1.0 and each
      | |                     of the 4 branches would otherwise carry a quarter.
      | |                     -> 163 or 164 samples (8192/50 = 163.84)
      | |―Stereo (R1.9): PLL on the 19kHz pilot gives a coherent 38kHz;
      | |                2·MPX·sin 2φ is L−R, resampled by a twin of the
      | |                above. L = sum + diff, R = sum − diff. No pilot ->
      | |                diff is silent and the output is plain mono.
      | |―De-emphasis, 50us one-pole, at 48kHz, per channel after the matrix
      | |―Audio ring carries L/R interleaved; CPAL_BLOCK is 164 frames
      |―FFT: convert to ComplexF32 for more graceful api. Untranslated, so bin
      |      centre is the LO and the MHz axis can be labelled on center_freq
      |      directly. Two cursors mark centre (cyan) and channel (orange).

    */

    // For IQ stream, blocking to backpressure to SDR
    let mut producer_iq = RingProducer::<u8, IQ_SLOTS, IQ_BLOCK>::new(true);

    // For speaker
    let producer_audio = RingProducer::<f32, IQ_SLOTS, CPAL_BLOCK>::new(false);

    // For FFT
    let producer_fft = RingProducer::<f32, IQ_SLOTS, IQ_BLOCK>::new(false);

    // Ring for TUI: spectrograme, etc., required u8 of raw IQ
    // let producer_iq = RingProducer::<u8, IQ_SLOTS, IQ_BLOCK>::new(false);

    // A consumer for dsp
    let consumer_iq = producer_iq.subscribe();

    // A consumer for cpal/audio stream
    let consumer_audio = producer_audio.subscribe();

    // A consumer for tui
    let consumer_fft = producer_fft.subscribe();

    // For controller
    let (ctrl_tx, ctrl_rx) = channel::<CtrlSignal>();

    // Health states is shared accross threads: source, fft, cpal, etc
    let health = Health::new(consumer_audio.lag(), consumer_fft.lag());

    let volumn_scale = Arc::new(AtomicU32::new(cfg.volume));
    let muted = Arc::new(AtomicBool::new(cfg.muted));

    // I/Q image cancellation. Toggled from the Control panel.
    let iq_balance = Arc::new(AtomicBool::new(cfg.iq_balance));

    // Squelch's open threshold
    let squelch = Arc::new(AtomicI32::new(cfg.squelch_db));

    // Speaker. Fills in both rates, since it is what asks cpal for one.
    let speaker = Speaker::new(
        consumer_audio,
        volumn_scale.clone(),
        muted.clone(),
        health.underruns.clone(),
    );
    let rtl_rate = speaker.rtl_rate;

    // Some initial states
    let states = TuiStates::new(
        speaker.rtl_rate,
        speaker.audio_rate,
        center,
        tuned,
        cfg.step_hz,
        cfg.gain_tenths,
        cfg.bandwidth_hz,
        cfg.ppm,
        cfg.floor_db,
        cfg.ceil_db,
        volumn_scale,
        muted,
        squelch.clone(),
        iq_balance.clone(),
        // `--offset-tuning` forces librtlsdr's hardware offset tuning on;
        // otherwise the saved state. Also a Control panel toggle.
        cfg.offset_tuning || args.iter().any(|a| a == "--offset-tuning"),
    );
    states.agc.set(cfg.agc);
    states.deemph_us.set(cfg.deemph_us);

    // DSP
    let dsp = DSPFlow::new_boxed(squelch);
    // Dev A/B: no filters at all, demod + keep every 50th sample.
    // let dsp = RawFlow::new_boxed();

    let source = SDR::new(
        rtl_rate,
        states.center_freq.get(),
        states.tuned_freq.get(),
        states.bandwidth.get(),
        cfg.gain_tenths,
        states.offset_tuning.get(),
        ctrl_rx,
    );

    // `SDR::new` opens in manual gain with no PPM correction; anything else
    // saved goes through the controller like a keypress would.
    if cfg.ppm != 0 {
        let _ = ctrl_tx.send(CtrlSignal::Ppm(cfg.ppm));
    }
    if cfg.agc {
        let _ = ctrl_tx.send(CtrlSignal::AgcOn);
    }

    // The tuner's gain table is discrete and its ceiling is tuner-specific, so
    // the request is rarely what lands. Reflect what the hardware took, and
    // hand the table itself to the Control panel — its Gain row steps that
    // table rather than whole dB, which is what keeps the displayed gain a gain
    // the device actually has.
    states.gain_tenths.set(source.applied_gain_tenths);
    // librtlsdr rounds the requested rate to what its divider can make.
    states.sample_rate.set(source.sample_rate);
    let gain_table = source.gain_table.clone();

    log_info!(
        "tuner gain {:.1} dB \u{b7} {} steps available",
        source.applied_gain_tenths as f32 / 10.0,
        gain_table.len()
    );
    log_info!(
        "{:.3} MS/s \u{b7} LO {:.3} MHz \u{b7} tuned {:.3} MHz",
        source.sample_rate as f64 / 1e6,
        states.center_freq.get() as f64 / 1e6,
        states.tuned_freq.get() as f64 / 1e6
    );

    // From here until the TUI exits, C-library chatter on stderr would draw
    // over the frame. Dropped last, after the terminal is restored.
    let _stderr = match log::StderrRedirect::new() {
        Ok(r) => Some(r),
        Err(e) => {
            log_warn!("cannot redirect stderr ({e}); librtlsdr messages may garble the screen");
            None
        }
    };

    // Let's run the whole thing. The TUI takes the speaker after starting it,
    // because pausing has to stop the audio stream too.

    // DSP goes first, consumes itself, return JoinHandler for SDR
    // no IQ yet, to DSP will park till waken up by SDR
    // `--iq-csv [path]`: slow CSV tap on the IQ front end, see `source::iq_csv`.
    let iq_tap = match optional_path("--iq-csv", DEFAULT_IQ_CSV_PATH) {
        None => None,
        Some(p) => match source::iq_csv::start(&p, source.sample_rate) {
            Ok((tap, _writer)) => {
                log_info!("IQ log to {}", p.display());
                Some(tap)
            }
            Err(e) => {
                log_error!("--iq-csv: cannot open {}: {e}", p.display());
                None
            }
        },
    };

    // `--iq-burst [path]`: one contiguous block a second, every stage up to
    // the FFT tap. The writer is not joined on exit, so the last burst may be
    // cut short; complete ones have exactly 8192 rows.
    let burst_tap = match optional_path("--iq-burst", DEFAULT_IQ_BURST_PATH) {
        None => None,
        Some(p) => match source::iq_csv::start_burst(&p, source.sample_rate) {
            Ok((tap, _writer)) => {
                log_info!("IQ bursts to {}", p.display());
                Some(tap)
            }
            Err(e) => {
                log_error!("--iq-burst: cannot open {}: {e}", p.display());
                None
            }
        },
    };

    let consumer_iq_cursor = consumer_iq.cursor();
    let handle_dsp = dsp.start(
        consumer_iq,
        producer_audio,
        producer_fft,
        source.control_gate(),
        source.xlator_offset.clone(),
        source.sample_rate,
        health.stereo.clone(),
        health.rssi_dbfs_x10.clone(),
        health.pilot_x10.clone(),
        iq_balance,
        iq_tap,
        burst_tap,
    )?;
    producer_iq.add_consumer(handle_dsp, consumer_iq_cursor);

    // Then SDR runs
    let (source_handle, ctrl_handle) = source.start_receive(producer_iq)?;

    // Speaker plays
    speaker.play()?;

    // TUI setups and renders
    let tui = Tui::<IQ_SLOTS, IQ_BLOCK, FFT_N>::new(
        states,
        gain_table,
        consumer_fft,
        ctrl_tx,
        health,
        speaker,
        config_path,
        cfg,
    );
    let _ = tui.run();

    let _ = source_handle.join();
    let _ = ctrl_handle.join();
    Ok(())
}

#[cfg(test)]
mod freq_arg_tests {
    use super::*;

    const SAVED: (u32, u32) = (90_000_000, 90_350_000);

    fn parse(args: &[&str]) -> Result<(u32, u32), String> {
        start_freqs(args.iter().map(|s| s.to_string()), SAVED)
    }

    /// Tuned channel only, for the `--freq` cases.
    fn tuned(args: &[&str]) -> Result<u32, String> {
        parse(args).map(|(_, t)| t)
    }

    /// No flag: whatever was saved (or the defaults, which `main` passes the
    /// same way).
    #[test]
    fn uses_the_saved_pair_without_a_flag() {
        assert_eq!(parse(&[]), Ok(SAVED));
        assert_eq!(parse(&["--trace"]), Ok(SAVED));
    }

    #[test]
    fn the_default_pair_is_valid() {
        let d = Config::default();
        assert!(check_freqs(d.center_hz, d.tuned_hz).is_ok());
        assert_eq!(d.tuned_hz - d.center_hz, CHANNEL_OFFSET_HZ);
    }

    /// Decimal MHz must round to the exact Hz, not truncate a hair below it.
    #[test]
    fn parses_decimal_mhz_exactly() {
        assert_eq!(tuned(&["--freq", "57.450"]), Ok(57_450_000));
        assert_eq!(tuned(&["--trace", "x.log", "--freq", "91.5"]), Ok(91_500_000));
        assert_eq!(tuned(&["--freq", "100"]), Ok(100_000_000));
    }

    #[test]
    fn freq_alone_puts_lo_below_the_channel() {
        assert_eq!(parse(&["--freq", "57.8"]), Ok((57_450_000, 57_800_000)));
    }

    #[test]
    fn center_alone_puts_channel_above_the_lo() {
        assert_eq!(parse(&["--center", "57.6"]), Ok((57_600_000, 57_950_000)));
    }

    #[test]
    fn center_and_freq_set_each_directly() {
        assert_eq!(
            parse(&["--center", "57.0", "--freq", "57.6"]),
            Ok((57_000_000, 57_600_000))
        );
        assert_eq!(
            parse(&["--freq", "57.6", "--center", "57.6"]),
            Ok((57_600_000, 57_600_000))
        );
    }

    #[test]
    fn rejects_bad_values() {
        assert!(parse(&["--freq"]).is_err());
        assert!(parse(&["--freq", "abc"]).is_err());
        assert!(parse(&["--center"]).is_err());
        assert!(parse(&["--center", "-5"]).is_err());
        // Below the range once the LO offset is taken off.
        assert!(parse(&["--freq", "24.1"]).is_err());
        assert!(parse(&["--freq", "2000"]).is_err());
        assert!(parse(&["--center", "20"]).is_err());
        // Channel out of the LO's reach.
        assert!(parse(&["--center", "57.0", "--freq", "58.5"]).is_err());
    }
}
