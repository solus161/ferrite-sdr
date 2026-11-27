use std::ops::Deref;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, Ordering},
};
use std::thread::{Builder, JoinHandle};
use std::time::Duration;
use std::{array, thread};

use sdr_core::dsp::{
    DcBlocker, DecimFIR, Deemphasis, Demodulation, FilterType, PilotPll, PolyphaseResampler,
    Squelch, Window, create_taps, rssi_dbfs_x10,
};
use sdr_core::spmc::RingConsumer;
use sdr_core::{
    dsp::{IqBalancer, IqDcBlocker, Xlator},
    exceptions::CustomError,
    spmc::RingProducer,
};

use sdr_core::dsp::center_iq;
use crate::source::iq_csv::{BurstTap, IqRow, IqTap};
use crate::source::RunGate;
use crate::source::sdr::RunState;

use super::sdr::CPAL_BLOCK;
use crate::{IQ_BLOCK, IQ_SLOTS};

/// De-emphasis time constant. 50 µs everywhere except the Americas and South
/// Korea, which use 75 µs. Broadcast FM pre-emphasises treble by up to ~14 dB
/// at 15 kHz; undoing it is what removes the hiss, because the discriminator's
/// own noise floor rises at 6 dB/octave and this cuts it back down.
const DEEMPHASIS_TAU: f32 = 50e-6;

/// The WFM chain, from one USB transfer to one block of audio.
///
/// Input: [f32; 8192] I and Q at 2.4 MHz
/// Stage 1:  27 taps, step 4, -> [f32; 2048] ~ 600 kHz
/// Stage 2:  69 taps, step 2, -> [f32; 1024] ~ 300 kHz
/// Demod:    at 300 kHz, while the 200 kHz channel still fits. The output is
///           the full stereo multiplex (MPX), up to 57 kHz.
/// Pilot:    PLL on the 19 kHz pilot, 2·MPX·sin 2φ -> L−R at baseband
/// Resample: 4/25 -> 48 kHz, twice (sum and diff), 163 or 164 samples
///           (8192/50 = 163.84). The 15 kHz prototype is both the mono
///           channel filter and the L−R baseband filter.
/// Matrix:   L = sum + diff, R = sum − diff
/// De-emph:  50 us one-pole at 48 kHz, per channel *after* the matrix —
///           pre-emphasis was applied to L and R, not to sum and diff
///
/// Roughly 93 KB of buffers, so construct it with [`new_boxed`](Self::new_boxed):
/// this ends up inside two nested `move` closures on the SDR thread, and the
/// intermediate copies of an inline version overflow a default stack in debug.
pub struct DSPFlow {
    stage_1: DecimFIR<8218, 8192, 27>, // 26 + 8192, 27 taps, 2048 output
    stage_2: DecimFIR<2116, 2048, 69>, // 68 + 2048, 69 taps, 1024 output
    squelch: Squelch,
    demod: Demodulation,
    pll: PilotPll,                      // 19 kHz pilot -> coherent 38 kHz
    resampler_sum: PolyphaseResampler,  // 1024, up 4 down 25, L+R
    resampler_diff: PolyphaseResampler, // same prototype, L−R
    deemph_l: Deemphasis,               // runs last, at 48 kHz
    deemph_r: Deemphasis,
    dc_blocker: DcBlocker, // on the sum only; L−R has no DC
    out_i_decim: [f32; 1024],
    out_q_decim: [f32; 1024],
    out_squelch: [f32; 1024],
    out_demod: [f32; 1024],
    out_diff: [f32; 1024],
    /// Only `[..n]` is live, where `n` is what [`process`](Self::process) returns.
    pub out_l: [f32; 164],
    pub out_r: [f32; 164],
}

impl DSPFlow {
    pub fn new(squelch: Arc<AtomicI32>) -> Self {
        // Generate lowpass filters
        // TODO: This could be half-band filter
        // Half-band FIR — every even tap (except center) is exactly 0.0
        // You only store and compute the non-zero taps
        // For a 27-tap half-band, only 14 taps matter:
        // [h0, 0, h2, 0, h4, 0, ..., h12, 0, 0.5, 0, h12, ..., h0]
        //                                       ↑ center tap = 0.5
        // So only 14 multiplication for 27 taps
        let lpf_taps_1 = create_taps::<27>(
            FilterType::Lowpass,
            110_000.0,
            2_400_000.0,
            Window::Kaiser,
            None,
        );
        let lpf_taps_2 = create_taps::<69>(
            FilterType::Lowpass,
            85_000.0,
            600_000.0,
            Window::Kaiser,
            None,
        );
        let mut lpf_taps_resampler = create_taps::<1901>(
            FilterType::Lowpass,
            15_000.0,
            1_200_000.0,
            Window::Kaiser,
            None,
        );

        // Resampler has 4 branch, each holds 1/4 of the original normalized DC gain of 1.0
        // so need to add DC gain for each branch
        lpf_taps_resampler.iter_mut().for_each(|h| *h *= 4.0);
        Self {
            stage_1: DecimFIR::<8218, 8192, 27>::new(&lpf_taps_1),
            stage_2: DecimFIR::<2116, 2048, 69>::new(&lpf_taps_2),
            squelch: Squelch::new(squelch, 5.0, 0.01, 0.001),
            demod: Demodulation::new(75_000.0, 300_000.0),
            // 50 Hz loop noise bandwidth is 6000:1 against the MPX rate, so
            // programme and RDS average out of the detector. ±100 Hz pull-in
            // covers dongle ppm error (50 ppm is ~1 Hz at 19 kHz) many times.
            pll: PilotPll::new(300_000.0, 50.0, 100.0),
            resampler_sum: PolyphaseResampler::new(4, 25, &lpf_taps_resampler),
            resampler_diff: PolyphaseResampler::new(4, 25, &lpf_taps_resampler),
            deemph_l: Deemphasis::new(DEEMPHASIS_TAU, 48_000.0),
            deemph_r: Deemphasis::new(DEEMPHASIS_TAU, 48_000.0),
            dc_blocker: DcBlocker::new(48_000),
            out_i_decim: array::from_fn(|_| 0.0f32),
            out_q_decim: array::from_fn(|_| 0.0f32),
            out_squelch: array::from_fn(|_| 0.0f32),
            out_demod: array::from_fn(|_| 0.0f32),
            out_diff: array::from_fn(|_| 0.0f32),
            out_l: array::from_fn(|_| 0.0f32),
            out_r: array::from_fn(|_| 0.0f32),
        }
    }

    pub fn new_boxed(squelch: Arc<AtomicI32>) -> Box<Self> {
        Box::new(Self::new(squelch))
    }
}

/// One audio chain: 8192 translated I/Q samples at 2.4 MHz in, 163 or 164
/// stereo frames at 48 kHz out (8192/50 = 163.84).
///
/// The thread loop in [`start`](Self::start) is shared, so swapping
/// [`DSPFlow`] for [`RawFlow`] in `main.rs` changes only the audio maths —
/// the IQ conversion, DC blocker, translator and FFT tap stay identical.
pub trait AudioChain: Send + 'static {
    /// Process one block. Returns the live frame count `n` and the RSSI.
    fn process(&mut self, i: &[f32; 8192], q: &[f32; 8192]) -> (usize, i32);
    /// Left channel; only `[..n]` is live.
    fn out_l(&self) -> &[f32];
    /// Right channel; only `[..n]` is live.
    fn out_r(&self) -> &[f32];
    /// Stereo indicator state, as of the end of the last block.
    fn is_stereo(&self) -> bool {
        false
    }
    /// Pilot injection as a fraction of full deviation.
    fn pilot_level(&self) -> f32 {
        0.0
    }

    fn start(
        mut self: Box<Self>,
        mut consumer_iq: RingConsumer<u8, IQ_SLOTS, IQ_BLOCK>,
        mut producer_audio: RingProducer<f32, IQ_SLOTS, CPAL_BLOCK>,
        mut producer_fft: RingProducer<f32, IQ_SLOTS, IQ_BLOCK>,
        gate: RunGate,
        xlator_offset: Arc<AtomicI32>,
        sample_rate: u32,
        stereo: Arc<AtomicBool>,
        rssi_dbfs_x10: Arc<AtomicI32>,
        pilot_x10: Arc<AtomicI32>,
        iq_balance: Arc<AtomicBool>,
        mut iq_tap: Option<IqTap>,
        mut burst_tap: Option<BurstTap>,
    ) -> Result<JoinHandle<()>, CustomError>
    where
        Self: Sized,
    {
        // TODO
        // ── DSP: runs inside librtlsdr's async read callback ────────────────────
        // read_async blocks this (main) thread and invokes the closure per USB
        // buffer, on this same thread. cpal's callback runs on its own thread, so
        // only finished audio crosses the ring.
        //
        // Audio goes into the ring one sample at a time via `push`, which
        // publishes once CPAL_BLOCK of them have accumulated. No staging array:
        // a block is 163 or 164 samples so it never aligns with a USB transfer,
        // and `push` keeps the fill position in the producer — which is exactly
        // what makes the misalignment harmless.

        // DC blocker on I and Q, ahead of the FFT tap so the tuner's LO spike
        // is removed from the waterfall's centre bin as well as the audio leg.
        let mut dc_blocker = IqDcBlocker::new(sample_rate);

        // I/Q image cancellation, after the DC blocker (DC would bias it) and
        // ahead of the FFT tap, so the waterfall and the audio both lose the
        // mirror image. 200 ms settling: no ripple into the audio, and it
        // still follows a gain change in well under a second.
        let mut iq_balancer = IqBalancer::new(sample_rate, 0.2);

        // Brings the tuned channel down to DC for the demodulator. Positive
        // offset = shift down; see `Xlator::new`, whose delta carries the minus
        // sign. The offset is `tuned_freq - center_freq` and is refreshed from
        // the shared atomic once per USB buffer.
        let mut applied_offset = xlator_offset.load(Ordering::Relaxed);
        let mut xlator = Xlator::new(applied_offset as f32, sample_rate as f32);
        // Multi phase decimator

        let mut buf: [f32; IQ_BLOCK] = array::from_fn(|_| 0.0f32);
        let mut buf_i: [f32; 8192] = array::from_fn(|_| 0.0f32);
        let mut buf_q: [f32; 8192] = array::from_fn(|_| 0.0f32);

        // Thread for receiving stream from SDR
        let builder = Builder::new()
            .stack_size(8 << 20)
            .name("thread-dsp".to_string());

        builder
            .spawn(move || {
                loop {
                    if gate.wait_while_paused() == RunState::Quit {
                        break
                    };

                    match consumer_iq.read_guard() {
                        Ok(guard) => {
                            // Once per buffer rather than per sample: a retune is a
                            // UI-rate event, and `set_offset` leaves the phasor
                            // untouched, so the change is phase-continuous and makes
                            // no click in the audio.
                            let want = xlator_offset.load(Ordering::Relaxed);
                            if want != applied_offset {
                                xlator.set_offset(want as f32);
                                applied_offset = want;
                            }

                            // Once per block, like the offset. Off means pass
                            // through with the tap frozen, so switching back
                            // on is instant rather than re-converging.
                            let balance = iq_balance.load(Ordering::Relaxed);

                            // `--iq-csv`: about 20 blocks a second are logged.
                            // Off, or on a block that is not due, this is one
                            // predictable branch per sample.
                            let tap_now = iq_tap.as_mut().and_then(|t| t.next_block());
                            let mut row = IqRow::default();
                            // `--iq-burst`: about one whole block a second.
                            let mut burst = burst_tap.as_mut().and_then(|t| t.begin());

                            // bytes: interleaved u8 IQ [I0,Q0,I1,Q1,...] at rtl_rate
                            // DSP right here
                            for (idx, pair) in guard.deref().chunks_exact(2).enumerate() {
                                // u8 → centered f32 in ~[-1, 1]
                                let c = center_iq(pair[0], pair[1]);
                                let dc = dc_blocker.process(c.0, c.1);
                                let bal = if balance {
                                    iq_balancer.process(dc.0, dc.1)
                                } else {
                                    dc
                                };
                                let (i, q) = bal;

                                if let Some((_, pick)) = tap_now {
                                    row.stats.add(c, dc, bal);
                                    if idx == pick {
                                        (row.raw_i, row.raw_q) = (pair[0], pair[1]);
                                        (row.c_i, row.c_q) = c;
                                        (row.dc_out_i, row.dc_out_q) = dc;
                                        (row.bal_i, row.bal_q) = bal;
                                    }
                                }
                                if let Some(b) = burst.as_mut() {
                                    b.set(idx, (pair[0], pair[1]), c, dc, bal);
                                }

                                // The FFT tap sits *ahead* of the translator, and has
                                // to. Shifting a sampled signal is a circular rotation
                                // of its spectrum, so translating first wraps the
                                // bottom of the span around to the top, where it gets
                                // drawn under labels a whole sample rate off its real
                                // frequency. Tapping here keeps the waterfall over the
                                // true digitised span, centred on the LO.
                                (buf[2 * idx], buf[2 * idx + 1]) = (i, q);

                                // Audio leg: bring the tuned channel down to DC.
                                let (i, q) = xlator.process_sample(i, q);
                                buf_i[idx] = i;
                                buf_q[idx] = q;
                            }

                            if let (Some(tap), Some((block, pick))) = (iq_tap.as_ref(), tap_now) {
                                row.block = block;
                                row.idx = pick as u32;
                                row.balance_on = balance;
                                (row.x_i, row.x_q) = (buf_i[pick], buf_q[pick]);
                                (row.w_re, row.w_im) = iq_balancer.weight();
                                tap.send(row);
                            }
                            if let (Some(tap), Some(mut b)) = (burst_tap.as_ref(), burst.take()) {
                                b.balance_on = balance;
                                tap.finish(b);
                            }
                            // 2.4 MHz -> 300 kHz, demodulate, resample to 48 kHz.
                            // Returns 163 or 164 live samples.
                            let (n, rssi) = self.process(&buf_i, &buf_q);
                            rssi_dbfs_x10.store(rssi, Ordering::Relaxed);
                            stereo.store(self.is_stereo(), Ordering::Relaxed);
                            // Tenths of a percent of full deviation.
                            pilot_x10.store(
                                (self.pilot_level() * 1000.0).round() as i32,
                                Ordering::Relaxed,
                            );

                            // Feed speaker, one interleaved frame at a time.
                            for (l, r) in self.out_l()[..n].iter().zip(self.out_r()[..n].iter()) {
                                let _ = producer_audio.push(*l);
                                let _ = producer_audio.push(*r);
                            }

                            // Feed FFT
                            let _ = producer_fft.write(&buf);
                        }
                        Err(_) => thread::park_timeout(Duration::from_secs(1)),
                    };
                }
            })
            .map_err(|_| CustomError::Internal)
    }
}

impl AudioChain for DSPFlow {
    fn process(&mut self, i: &[f32; 8192], q: &[f32; 8192]) -> (usize, i32) {
        assert_eq!(8192, i.len());
        assert_eq!(8192, q.len());
        // Returned number of sample processed
        self.stage_1.read_to_buf(i, q);

        // Write output directly to next stage buf
        self.stage_1.process(
            4,
            &mut self.stage_2.buf_i[68..],
            &mut self.stage_2.buf_q[68..],
        );
        self.stage_2
            .process(2, &mut self.out_i_decim, &mut self.out_q_decim);

        // Squelch must be before demod
        self.squelch
            .process(&self.out_i_decim, &self.out_q_decim, &mut self.out_squelch);

        // Demod must run before resampling
        self.demod
            .process(&self.out_i_decim, &self.out_q_decim, &mut self.out_demod);

        // Demod output at 300kHz, afterwards, the stereo decoder requires different bands:
        // - 0-15kHz, L+R, "sum", for mono compatibility
        // - 19kHz, stereo pilot tone, triggers the stereo indicator and acts as a phase reference
        // - 23-53kHz, L-R, "diff"
        // - 57kHz, RDS/RBDS data, station names, text, etc. at 1187.5bps

        // Apply squelch filter. Before the PLL, so a closed squelch also
        // starves the lock detector and the indicator drops with the audio.
        self.out_demod
            .iter_mut()
            .zip(self.out_squelch.iter())
            .for_each(|(o, f)| *o *= *f);

        // Update RSSI at bandwidth 300kHz
        // let mut acc = 0.0f32;
        // for (i, q) in self.out_i_decim.iter().zip(self.out_q_decim.iter()) {
        //     acc += i * i + q * q;
        // };
        // let mean_pow = acc / self.out_q_decim.len() as f32;
        // let dbfs = 10.0 * mean_pow.max(1e-12).log10();
        // let rssi_dbfs_x10 = (dbfs * 10.0).round() as i32;
        let rssi = rssi_dbfs_x10(&self.out_i_decim, &self.out_q_decim);

        // L−R down from 38 kHz to baseband, still at 300 kHz. Silent when
        // there is no pilot, which makes everything below plain mono.
        self.pll.process(&self.out_demod, &mut self.out_diff);

        // Twin resamplers. They start from the same state and see the same
        // block length, so they produce the same count on every call and the
        // sum and diff stay sample-aligned — the matrix depends on that.
        let n = self.resampler_sum.process(&self.out_demod, &mut self.out_l);
        let n_diff = self.resampler_diff.process(&self.out_diff, &mut self.out_r);
        debug_assert_eq!(n, n_diff);

        // DC block the sum, then matrix in place: out_l holds sum, out_r diff.
        for (l, r) in self.out_l[..n].iter_mut().zip(self.out_r[..n].iter_mut()) {
            let sum = self.dc_blocker.process(*l);
            let diff = *r;
            *l = sum + diff;
            *r = sum - diff;
        }

        // De-emphasis, at the audio rate and on the live samples only. The
        // one-pole state carries across calls, so the varying block length
        // (163 or 164) is harmless — what matters is that the stream stays
        // contiguous, which `push` on the ring guarantees.
        self.deemph_l.process(&mut self.out_l[..n]);
        self.deemph_r.process(&mut self.out_r[..n]);

        (n, rssi)
    }

    fn out_l(&self) -> &[f32] {
        &self.out_l
    }

    fn out_r(&self) -> &[f32] {
        &self.out_r
    }

    fn is_stereo(&self) -> bool {
        self.pll.is_stereo()
    }

    fn pilot_level(&self) -> f32 {
        self.pll.pilot_level()
    }
}

/// Dev-only chain with **no filters at all**, for A/B against [`DSPFlow`].
///
/// FM demod at the full 2.4 MHz, then keep every 50th sample → 48 kHz mono.
/// No channel filter, no anti-alias, no resampler, no de-emphasis, no PLL,
/// no squelch. Expect it to sound hissy and to pick up neighbouring stations:
/// the whole 2.4 MHz span aliases into the audio. Its job is to produce the
/// same 163.84 frames per block at almost no CPU, so audio lag can be watched
/// with the DSP cost taken out of the picture.
pub struct RawFlow {
    demod: Demodulation,
    out_demod: [f32; 8192],
    /// Index of the next sample to keep, carried across blocks so the output
    /// is exactly 1/50 of the input — 163 or 164 frames per block.
    phase: usize,
    out_l: [f32; 164],
    out_r: [f32; 164],
}

impl RawFlow {
    const DECIM: usize = 50;

    pub fn new_boxed() -> Box<Self> {
        Box::new(Self {
            // Full deviation still maps to ±1.0, just at the 2.4 MHz rate.
            demod: Demodulation::new(75_000.0, 2_400_000.0),
            out_demod: [0.0; 8192],
            phase: 0,
            out_l: [0.0; 164],
            out_r: [0.0; 164],
        })
    }
}

impl AudioChain for RawFlow {
    fn process(&mut self, i: &[f32; 8192], q: &[f32; 8192]) -> (usize, i32) {
        self.demod.process(i, q, &mut self.out_demod);

        let mut n = 0;
        let mut k = self.phase;
        while k < self.out_demod.len() {
            self.out_l[n] = self.out_demod[k];
            n += 1;
            k += Self::DECIM;
        }
        self.phase = k - self.out_demod.len();

        // Mono: both channels carry the same signal.
        self.out_r[..n].copy_from_slice(&self.out_l[..n]);

        // Whole 2.4 MHz span, so this reads higher than DSPFlow's 300 kHz RSSI.
        (n, rssi_dbfs_x10(i, q))
    }

    fn out_l(&self) -> &[f32] {
        &self.out_l
    }

    fn out_r(&self) -> &[f32] {
        &self.out_r
    }
}
