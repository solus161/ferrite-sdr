use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Condvar, Mutex};
use std::thread::{self, JoinHandle};

use rtlsdr_mt::Reader;

use sdr_core::control_signal::CtrlSignal;
use sdr_core::{
    exceptions::CustomError,
    spmc::RingProducer,
};

/// Audio sample rate is fixed at 48kHz, this set the RTL sample rate at 2.4MHz
/// pretty close to the hardware limit.
pub const AUDIO_DECIM: u32 = 50;

/// The audio ring carries L/R interleaved, `[L0, R0, L1, R1, ...]`.
pub const AUDIO_CHANNELS: usize = 2;

/// ceil(8192 / 50) = 164 frames — a transfer yields 163 or 164 — interleaved,
/// so 328 samples. Must stay a whole number of frames: the ring only ever drops
/// whole blocks, and that is what keeps L and R from swapping after a resync.
pub const CPAL_BLOCK: usize = 164 * AUDIO_CHANNELS;
pub const IQ_SLOTS: usize = 16;
pub const IQ_BLOCK: usize = 16384;

/// Startup gap between the centre (Freq) and the demodulated channel (Tuned),
/// applied in software by the `Xlator`. Keeps the channel off the DC spike at
/// the centre; Tuned can be moved anywhere within `TUNE_SPAN_HZ` afterwards.
///
/// Not librtlsdr's hardware *offset tuning* (`CtrlSignal::OffsetTuning`), which
/// moves the tuner's analogue LO and leaves the samples centred on Freq.
pub const CHANNEL_OFFSET_HZ: u32 = 350_000;

/// How far the tuned channel may sit from the centre, either side.
/// The invariant this has to satisfy is `TUNE_SPAN_HZ + bandwidth / 2 < sample_rate / 2`.
/// The whole channel must stay inside the digitised span, or
/// its far edge folds back across Nyquist.
pub const TUNE_SPAN_HZ: u32 = 1_000_000;

/// Hold `tuned` inside [`TUNE_SPAN_HZ`] of `center`.
pub fn clamp_tuned(center: u32, tuned: u32) -> u32 {
    tuned.clamp(
        center.saturating_sub(TUNE_SPAN_HZ),
        center.saturating_add(TUNE_SPAN_HZ),
    )
}

/// The tuner's IF filter width for a given channel width.
///
/// The filter is centred on the LO and the channel may sit anywhere within
/// [`TUNE_SPAN_HZ`] of it, so it has to reach past the whole tunable span
/// rather than merely span one channel.
///
/// Note this is a no-op on the FC0013 in this dongle: librtlsdr's
/// `fc0013_set_bw` is `{ return 0; }`, so the request is accepted and nothing
/// is programmed. It is kept correct for tuners that do honour it.
fn tuner_bandwidth(channel_hz: u32) -> u32 {
    2 * (TUNE_SPAN_HZ + channel_hz / 2)
}

/// Switch librtlsdr's hardware offset tuning, logging the outcome. Returns
/// whether the call succeeded.
///
/// With it on, the tuner's analogue LO sits about `rate/2 × 1.7` (≈2 MHz at
/// 2.4 MS/s) below the centre and the RTL2832 shifts the band back digitally.
/// That moves the mixer's LO-harmonic products — the moving "fat column" near
/// 57.6 MHz, PLAN.md §8.0 — out of view. Unsupported on R820T/R828D.
fn apply_offset_tuning(ctl: &mut rtlsdr_mt::Controller, on: bool) -> bool {
    match ctl.set_offset_tuning(on) {
        Ok(()) => {
            log_info!(
                "hardware offset tuning {} (librtlsdr reports {})",
                if on { "on" } else { "off" },
                if ctl.offset_tuning() { "on" } else { "off" }
            );
            true
        }
        Err(()) => {
            log_warn!("hardware offset tuning not supported by this tuner");
            false
        }
    }
}

/// Snap a request in librtlsdr's tenths of a dB to the nearest gain the tuner
/// actually supports.
///
/// The supported set is discrete and tuner-specific (an R820T offers 29 steps
/// from 0 to 49.6 dB, an FC0013 23 in three clusters with ~11 dB gaps), so an
/// arbitrary value is not generally settable. librtlsdr does not reject an
/// unsupported one — it quietly applies something else — so snapping here is
/// what makes the number the UI shows the number the hardware is using.
fn snap_gain_tenths(gains: &[i32], want: i32) -> i32 {
    gains
        .iter()
        .copied()
        .min_by_key(|g| (g - want).abs())
        .unwrap_or(want)
}

/// Whole dB. Only the tests use it now; startup passes tenths, since a saved
/// gain such as -9.9 dB is not a whole number.
#[cfg(test)]
fn snap_gain(gains: &[i32], db: u32) -> i32 {
    snap_gain_tenths(gains, db as i32 * 10)
}

/// Whether the reader thread should be streaming.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunState {
    Running,
    Paused,
    Quit,
}

/// The run state, shared by the controller (which writes it) and the reader
/// thread (which waits on it between `read_async` calls).
///
/// A condvar rather than a channel: the reader only ever needs the *latest*
/// state, never a backlog of transitions, and a pause/resume pair that both
/// land while it is still unwinding `read_async` should simply leave it
/// running.
#[derive(Clone)]
pub struct RunGate(Arc<(Mutex<RunState>, Condvar)>);

impl RunGate {
    pub fn new() -> Self {
        Self(Arc::new((Mutex::new(RunState::Running), Condvar::new())))
    }

    pub fn get(&self) -> RunState {
        *self.0.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set(&self, state: RunState) {
        *self.0.0.lock().unwrap_or_else(|p| p.into_inner()) = state;
        self.0.1.notify_all();
    }

    /// Block while paused. Returns `Running` or `Quit`, whichever ended it.
    pub fn wait_while_paused(&self) -> RunState {
        let (lock, cv) = &*self.0;
        let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let guard = cv
            .wait_while(guard, |s| *s == RunState::Paused)
            .unwrap_or_else(|p| p.into_inner());
        *guard
    }
}

pub struct SDR {
    /// rtl lib
    // ctl: Controller,
    reader: Reader,

    /// Handler for control signal threat
    ctrl_handle: JoinHandle<()>,

    /// Pause/resume/quit, from the controller to the reader thread.
    gate: RunGate,

    /// What librtlsdr's divider actually rounded the requested rate to. Not
    /// generally the value passed to [`new`](Self::new).
    pub sample_rate: u32,

    /// The gain the tuner actually accepted, in librtlsdr's tenths of a dB.
    /// Not necessarily what was asked for — see [`snap_gain`].
    pub applied_gain_tenths: i32,

    /// Every gain this tuner offers, tenths of a dB, ascending. Handed to the
    /// Control panel so its Gain row steps the real table instead of whole dB —
    /// on an FC0013 most whole-dB steps land in an ~11 dB dead zone and change
    /// nothing.
    pub gain_table: Vec<i32>,

    /// Translator offset in Hz, `tuned_freq - center_freq`. Signed: the channel
    /// may sit either side of the centre.
    ///
    /// The `Xlator` is moved into the SDR read callback, on a different thread
    /// from the one draining `ctrl_rx`, so a retune cannot reach it by method
    /// call. The controller stores here and the callback polls once per USB
    /// buffer, which is the same shape as every other DSP-applied setting.
    pub xlator_offset: Arc<AtomicI32>,
}

impl SDR {
    pub fn new(
        sample_rate: u32,
        center_freq: u32,
        tuned_freq: u32,
        bandwidth: u32,
        gain_tenths: i32,
        offset_tuning: bool,
        ctrl_rx: Receiver<CtrlSignal>,
    ) -> Self {
        // ── SDR setup (librtlsdr via rtlsdr_mt) ─────────────────────────────────
        let (mut ctl, reader) = rtlsdr_mt::open(0)
            .unwrap_or_else(|_| panic!("{}", CustomError::RtlOpenDevice(0).to_string()));

        // `center_freq` *is* the LO now. Nothing is derived from it, and it is
        // also what the waterfall is centred on, so the axis cannot drift out of
        // step with the hardware.
        ctl.set_center_freq(center_freq)
            .unwrap_or_else(|_| panic!("{}", CustomError::RtlSetFreq(center_freq).to_string()));

        let tuner_bw = tuner_bandwidth(bandwidth);
        ctl.set_bandwidth(tuner_bw)
            .unwrap_or_else(|_| panic!("{}", CustomError::RtlSetBandwidth(tuner_bw).to_string()));
        ctl.set_sample_rate(sample_rate).unwrap_or_else(|_| {
            panic!("{}", CustomError::RtlSetSampleRate(sample_rate).to_string())
        });

        // After the rate (librtlsdr derives the analogue LO shift from it,
        // `rate/2 × 1.7`) and after the bandwidth (in case setting it re-touches
        // the IF). Same order SDR++ uses.
        let mut offset_on = offset_tuning && apply_offset_tuning(&mut ctl, true);

        // ── Gain: manual, not AGC ───────────────────────────────────────────────
        // The RTL2832's AGC is *digital*, downstream of the ADC. It cannot improve
        // the front end's noise figure, and it rides the level up and down against
        // FM's constant envelope, which is exactly the wrong thing for a mode whose
        // information is entirely in the phase.
        //
        // Audio SNR out of the discriminator tracks input CNR roughly 1:1 well
        // above threshold, so tuner gain is the single largest lever on how this
        // sounds. `disable_agc` turns the digital AGC off *and* puts the tuner in
        // manual gain mode; `set_tuner_gain` would only do the latter.
        ctl.disable_agc()
            .unwrap_or_else(|_| panic!("{}", CustomError::RtlDisableAgc.to_string()));

        let mut gain_buf: rtlsdr_mt::TunerGains = [0; 32];
        let mut gains: Vec<i32> = ctl.tuner_gains(&mut gain_buf).to_vec();
        // The Control panel steps this by index, so ascending order is load
        // bearing, not cosmetic. librtlsdr's tables happen to be sorted; a
        // tuner whose table is not would otherwise make the Gain row jump
        // around.
        gains.sort_unstable();
        let gains_for_ui = gains.clone();

        let gain = snap_gain_tenths(&gains, gain_tenths);
        ctl.set_tuner_gain(gain)
            .unwrap_or_else(|_| panic!("{}", CustomError::RtlSetGain(gain).to_string()));

        println!(
            "tuner gain: {:.1} dB (asked {:.1} dB) | supported: {}",
            gain as f32 / 10.0,
            gain_tenths as f32 / 10.0,
            gains
                .iter()
                .map(|g| format!("{:.1}", *g as f32 / 10.0))
                .collect::<Vec<_>>()
                .join(", ")
        );

        // Flush stale USB buffers before streaming
        ctl.reset_buffer()
            .unwrap_or_else(|_| panic!("{}", CustomError::RtlResetBuffer.to_string()));

        let sample_rate = ctl.sample_rate();

        // How a retune reaches the translator: it is moved into the SDR read
        // callback, on a different thread from this one.
        let xlator_offset = Arc::new(AtomicI32::new(
            clamp_tuned(center_freq, tuned_freq) as i32 - center_freq as i32,
        ));
        let ctrl_offset = xlator_offset.clone();

        let gate = RunGate::new();
        let ctrl_gate = gate.clone();

        // Start a thread to receive control signal
        // better than checking within read_async
        let ctrl_handle = thread::spawn(move || {
            // Every arm logs rather than printing: stdout is the TUI's once
            // `ratatui::init()` runs. This thread is not on a deadline path, so
            // it is allowed to (see `crate::log`).
            //
            // `TunedHz` arrives as an absolute frequency, so converting it to the
            // offset the translator wants needs the current centre.
            let mut center = center_freq;

            while let Ok(sig) = ctrl_rx.recv() {
                // TODO: handle error, should not expect()
                match sig {
                    CtrlSignal::CenterHz(freq) => {
                        ctl.set_center_freq(freq).unwrap_or_else(|_| {
                            panic!("{}", CustomError::RtlSetFreq(freq).to_string())
                        });
                        // The channel is pinned relative to the centre and the UI
                        // moves it by the same delta, so the offset is unchanged
                        // and the atomic is deliberately not touched — retuning
                        // the dongle does not disturb the audio. Only the base
                        // for converting a later `TunedHz` moves.
                        center = freq;
                    }

                    // No device round trip: the translator is pure DSP, and the
                    // callback picks this up on its next USB buffer.
                    CtrlSignal::TunedHz(hz) => {
                        let tuned = clamp_tuned(center, hz);
                        ctrl_offset.store(tuned as i32 - center as i32, Ordering::Relaxed);
                    }

                    // The UI sends a *channel* width; the tuner's IF filter is
                    // centred on the LO and has to reach past the whole tunable
                    // span. Applying the channel width raw here — as this arm
                    // used to — sets a filter narrower than the span and cuts
                    // the station out entirely.
                    CtrlSignal::Bandwidth(bw) => {
                        let tuner_bw = tuner_bandwidth(bw);
                        ctl.set_bandwidth(tuner_bw).unwrap_or_else(|_| {
                            panic!("{}", CustomError::RtlSetBandwidth(tuner_bw).to_string())
                        });
                        // "requested", not "set": librtlsdr's fc0013_set_bw is
                        // a stub that returns success and programs nothing, so
                        // on this dongle the number below is what we asked for,
                        // not what the hardware is doing.
                        log_info!(
                            "IF filter {:.0} kHz requested for a {:.0} kHz channel",
                            tuner_bw as f32 / 1e3,
                            bw as f32 / 1e3
                        );
                        // librtlsdr may reprogram the IF along with the
                        // bandwidth; re-assert offset tuning so it survives.
                        if offset_on {
                            offset_on = apply_offset_tuning(&mut ctl, true);
                        }
                    }

                    CtrlSignal::OffsetTuning(on) => {
                        let ok = apply_offset_tuning(&mut ctl, on);
                        offset_on = on && ok;
                    }

                    // Snapped against the same table `new` used, so the TUI and
                    // the hardware never disagree about the current gain.
                    // `disable_agc` first because this signal means "manual, at
                    // this value" — see `CtrlSignal::GainTenths`.
                    CtrlSignal::GainTenths(tenths) => {
                        let g = snap_gain_tenths(&gains, tenths);
                        ctl.disable_agc().unwrap_or_else(|_| {
                            panic!("{}", CustomError::RtlDisableAgc.to_string())
                        });
                        ctl.set_tuner_gain(g).unwrap_or_else(|_| {
                            panic!("{}", CustomError::RtlSetGain(g).to_string())
                        });
                        if g != tenths {
                            log_warn!(
                                "tuner took {:.1} dB, not {:.1} dB",
                                g as f32 / 10.0,
                                tenths as f32 / 10.0
                            );
                        }
                    }

                    CtrlSignal::AgcOn => {
                        ctl.enable_agc().unwrap_or_else(|_| {
                            panic!("{}", CustomError::RtlEnableAgc.to_string())
                        });
                    }

                    CtrlSignal::Ppm(ppm) => ctl
                        .set_ppm(ppm)
                        .unwrap_or_else(|_| panic!("{}", CustomError::RtlSetPpm(ppm).to_string())),

                    // Cancelling returns the reader from `read_async`; the gate
                    // is what makes it park instead of restarting. Set first,
                    // so the reader cannot see `Running` on the way out.
                    CtrlSignal::Pause => {
                        if ctrl_gate.get() == RunState::Running {
                            ctrl_gate.set(RunState::Paused);
                            ctl.cancel_async_read();
                            log_info!("paused");
                        }
                    }

                    // Flush whatever librtlsdr buffered before the pause, so
                    // the first samples after it are new ones.
                    CtrlSignal::Resume => {
                        if ctrl_gate.get() == RunState::Paused {
                            if ctl.reset_buffer().is_err() {
                                log_warn!("resume: could not reset the USB buffer");
                            }
                            ctrl_gate.set(RunState::Running);
                            log_info!("resumed");
                        }
                    }

                    // The gate before the cancel, and the gate also wakes a
                    // reader parked by a pause — otherwise quitting while
                    // paused would hang on the join.
                    CtrlSignal::Quit => {
                        ctrl_gate.set(RunState::Quit);
                        ctl.cancel_async_read();
                        break;
                    }
                }
            }
        });

        Self {
            reader,
            ctrl_handle,
            sample_rate,
            applied_gain_tenths: gain,
            gain_table: gains_for_ui,
            xlator_offset,
            gate,
        }
    }

    /// Start receiving from USB, send the self to another thread
    /// so this will not block UI
    pub fn start_receive(
        mut self,
        mut producer_iq: RingProducer<u8, IQ_SLOTS, IQ_BLOCK>,
    ) -> Result<(JoinHandle<()>, JoinHandle<()>), CustomError> {
        // Thread for receiving stream from SDR
        let builder = thread::Builder::new()
            .stack_size(8 << 20)
            .name("thread-sdr".to_string());

        let gate = self.gate.clone();
        let handle_audio = builder
            .spawn(move || {
                // One `read_async` per running stretch. It returns when the
                // controller cancels it, for a pause or a quit, and the gate
                // says which.
                let mut dsp_callback = move |bytes: &[u8]| {
                    // TODO: write could fail due to slow consumer
                    let _ = producer_iq.write(bytes);
                };

                loop {
                    if gate.wait_while_paused() == RunState::Quit {
                        break;
                    }
                    if self
                        .reader
                        .read_async(15, IQ_BLOCK as u32, &mut dsp_callback)
                        .is_err()
                    {
                        log_error!("rtlsdr: read_async failed, streaming stopped");
                        break;
                    }
                }
            })
            .unwrap();

        Ok((handle_audio, self.ctrl_handle))
    }

    /// Give out its own RunGate so input/control signal could reach DSP
    pub fn control_gate(&self) -> RunGate {
        self.gate.clone()
    }
}

#[cfg(test)]
mod gate_test {
    use super::{RunGate, RunState};
    use std::thread;
    use std::time::Duration;

    /// Running passes straight through; the reader never blocks on it.
    #[test]
    fn running_does_not_block() {
        assert_eq!(RunGate::new().wait_while_paused(), RunState::Running);
    }

    /// A parked reader stays parked until resumed, then reports `Running`.
    #[test]
    fn paused_parks_until_resume() {
        let gate = RunGate::new();
        gate.set(RunState::Paused);
        let g = gate.clone();
        let reader = thread::spawn(move || g.wait_while_paused());

        thread::sleep(Duration::from_millis(50));
        assert!(!reader.is_finished(), "returned while still paused");

        gate.set(RunState::Running);
        assert_eq!(reader.join().unwrap(), RunState::Running);
    }

    /// Quitting while paused must wake the reader, or `main` hangs on the join.
    #[test]
    fn quit_wakes_a_paused_reader() {
        let gate = RunGate::new();
        gate.set(RunState::Paused);
        let g = gate.clone();
        let reader = thread::spawn(move || g.wait_while_paused());

        thread::sleep(Duration::from_millis(50));
        gate.set(RunState::Quit);
        assert_eq!(reader.join().unwrap(), RunState::Quit);
    }
}

#[cfg(test)]
mod test {
    use super::snap_gain;

    /// The R820T/R820T2, by far the most common tuner.
    const R820T: [i32; 29] = [
        0, 9, 14, 27, 37, 77, 87, 125, 144, 157, 166, 197, 207, 229, 254, 280, 297, 328, 338, 364,
        372, 386, 402, 421, 434, 439, 445, 480, 496,
    ];
    /// The FC0013 in this dongle, exactly as it reports itself. Note the shape:
    /// three switched-LNA clusters around -6, +7 and +19 dB with ~11 dB gaps,
    /// and a 19.7 dB ceiling. Any request above that clamps.
    const FC0013: [i32; 23] = [
        -99, -73, -65, -63, -60, -58, -54, 58, 61, 63, 65, 67, 68, 70, 71, 179, 181, 182, 184, 186,
        188, 191, 197,
    ];

    #[test]
    fn snaps_to_the_nearest_supported_value() {
        assert_eq!(snap_gain(&R820T, 40), 402, "40 dB is exact here");
        assert_eq!(snap_gain(&R820T, 41), 402, "41.0 -> 40.2, not 42.1");
        assert_eq!(snap_gain(&FC0013, 7), 70, "lands inside the middle cluster");
    }

    /// A request past either end must land on the end, never off the table.
    #[test]
    fn clamps_rather_than_extrapolating() {
        assert_eq!(snap_gain(&R820T, 0), 0);
        assert_eq!(snap_gain(&R820T, 99), 496, "above max -> max");
        assert_eq!(
            snap_gain(&FC0013, 40),
            197,
            "40 dB is above this tuner's ceiling"
        );
        assert_eq!(
            snap_gain(&FC0013, 0),
            -54,
            "below the lowest positive -> -5.4"
        );
    }

    /// A request landing in one of the ~11 dB dead zones must pick a real
    /// cluster rather than anything in between.
    #[test]
    fn a_request_inside_a_gap_picks_the_nearer_cluster() {
        assert_eq!(
            snap_gain(&FC0013, 1),
            58,
            "1 dB -> bottom of the middle cluster"
        );
        assert_eq!(
            snap_gain(&FC0013, 12),
            71,
            "12 dB -> top of the middle cluster"
        );
        assert_eq!(
            snap_gain(&FC0013, 14),
            179,
            "14 dB -> bottom of the high cluster"
        );
    }

    /// If the tuner reports nothing, fall through to the raw request rather
    /// than panicking on an empty `min_by_key`.
    #[test]
    fn empty_table_falls_back_to_the_request() {
        assert_eq!(snap_gain(&[], 40), 400);
    }
}
