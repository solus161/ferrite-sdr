//! `--iq-csv [path]`: a slow CSV tap on the IQ front end, for offline digging.
//!
//! About [`ROWS_PER_SEC`] rows a second. Each row is one sample followed
//! through every stage *ahead of* the demod chain — raw u8, centred, after DC
//! blocking, after the I/Q balancer, after the translator — plus statistics
//! over the whole 8192-sample block it came from:
//!
//! - `dc_i`, `dc_q`: mean of the centred samples, i.e. what the DC blocker
//!   removes.
//! - `alpha`, `psi_deg`, `irr_db`: Ellingson's gain and phase imbalance and the
//!   image level they predict, measured after DC removal (`*_pre`) and again
//!   after the balancer (`*_post`). A working balancer drives `alpha_post`
//!   to 1, `psi_post` to 0 and `irr_post` far negative.
//! - `w_re`, `w_im`: the balancer's tap.
//!
//! # Off the hot path
//!
//! The DSP thread never touches the file. On a block that is due it fills a
//! `Copy` [`IqRow`] and `try_send`s it down a bounded channel, which neither
//! blocks nor allocates; a row the writer has not caught up with is dropped.
//! The writer thread owns the file and ends when the DSP thread drops the tap.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::{self, JoinHandle};

/// Target row rate. Rounded to a whole number of USB blocks, so the real rate
/// is `sample_rate / 8192 / every`, about 20.9 at 2.4 MS/s.
pub const ROWS_PER_SEC: u32 = 20;

/// Samples per USB block (IQ pairs).
const BLOCK: usize = 8192;

/// One CSV row. Plain `Copy` data, so sending it costs a memcpy.
#[derive(Clone, Copy, Default)]
pub struct IqRow {
    pub block: u64,
    pub idx: u32,
    pub balance_on: bool,
    pub raw_i: u8,
    pub raw_q: u8,
    pub c_i: f32,
    pub c_q: f32,
    pub dc_out_i: f32,
    pub dc_out_q: f32,
    pub bal_i: f32,
    pub bal_q: f32,
    pub x_i: f32,
    pub x_q: f32,
    pub w_re: f32,
    pub w_im: f32,
    pub stats: BlockStats,
}

/// Running sums over one block, turned into the CSV's statistics at the end.
#[derive(Clone, Copy, Default)]
pub struct BlockStats {
    /// Centred, before DC removal.
    pub sum_ci: f64,
    pub sum_cq: f64,
    /// After DC removal, before the balancer.
    pub pre_ii: f64,
    pub pre_qq: f64,
    pub pre_iq: f64,
    /// After the balancer (equal to `pre_*` when it is off).
    pub post_ii: f64,
    pub post_qq: f64,
    pub post_iq: f64,
}

impl BlockStats {
    #[inline]
    pub fn add(&mut self, c: (f32, f32), dc: (f32, f32), bal: (f32, f32)) {
        self.sum_ci += c.0 as f64;
        self.sum_cq += c.1 as f64;
        self.pre_ii += (dc.0 * dc.0) as f64;
        self.pre_qq += (dc.1 * dc.1) as f64;
        self.pre_iq += (dc.0 * dc.1) as f64;
        self.post_ii += (bal.0 * bal.0) as f64;
        self.post_qq += (bal.1 * bal.1) as f64;
        self.post_iq += (bal.0 * bal.1) as f64;
    }
}

/// Ellingson's normalised estimates from `⟨I²⟩`, `⟨Q²⟩`, `⟨IQ⟩`:
/// `α = sqrt(⟨I²⟩/⟨Q²⟩)`, `sin ψ = ⟨IQ⟩ / sqrt(⟨I²⟩⟨Q²⟩)`, and the image
/// rejection they imply, `|1 − α e^{jψ}|² / |1 + α e^{jψ}|²`, in dB.
fn imbalance(ii: f64, qq: f64, iq: f64) -> (f64, f64, f64) {
    if ii <= 0.0 || qq <= 0.0 {
        return (f64::NAN, f64::NAN, f64::NAN);
    }
    let alpha = (ii / qq).sqrt();
    let sin_psi = (iq / (ii * qq).sqrt()).clamp(-1.0, 1.0);
    let cos_psi = (1.0 - sin_psi * sin_psi).sqrt();
    let num = 1.0 + alpha * alpha - 2.0 * alpha * cos_psi;
    let den = 1.0 + alpha * alpha + 2.0 * alpha * cos_psi;
    let irr_db = 10.0 * (num.max(1e-15) / den).log10();
    (alpha, sin_psi.asin().to_degrees(), irr_db)
}

const HEADER: &str = "block,idx,balance_on,raw_i,raw_q,c_i,c_q,dc_out_i,dc_out_q,\
bal_i,bal_q,x_i,x_q,dc_i,dc_q,alpha_pre,psi_pre_deg,irr_pre_db,\
alpha_post,psi_post_deg,irr_post_db,w_re,w_im";

fn write_row(out: &mut impl Write, r: &IqRow) -> std::io::Result<()> {
    let n = BLOCK as f64;
    let s = &r.stats;
    let (a0, p0, irr0) = imbalance(s.pre_ii, s.pre_qq, s.pre_iq);
    let (a1, p1, irr1) = imbalance(s.post_ii, s.post_qq, s.post_iq);
    writeln!(
        out,
        "{},{},{},{},{},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},\
         {:.6},{:.6},{:.5},{:.3},{:.1},{:.5},{:.3},{:.1},{:.6},{:.6}",
        r.block,
        r.idx,
        r.balance_on as u8,
        r.raw_i,
        r.raw_q,
        r.c_i,
        r.c_q,
        r.dc_out_i,
        r.dc_out_q,
        r.bal_i,
        r.bal_q,
        r.x_i,
        r.x_q,
        s.sum_ci / n,
        s.sum_cq / n,
        a0,
        p0,
        irr0,
        a1,
        p1,
        irr1,
        r.w_re,
        r.w_im,
    )
}

/// The DSP thread's end: decides which blocks are logged and ships rows.
pub struct IqTap {
    tx: SyncSender<IqRow>,
    every: u64,
    block: u64,
}

impl IqTap {
    /// Advance the block counter. `Some(block, idx)` when this block is logged,
    /// with the sample index to record. The index walks through the block
    /// (stride coprime to 8192) so rows do not all sample the same phase.
    #[inline]
    pub fn next_block(&mut self) -> Option<(u64, usize)> {
        let b = self.block;
        self.block += 1;
        (b % self.every == 0).then(|| (b, ((b / self.every) as usize * 2731) % BLOCK))
    }

    /// Never blocks: a row the writer is not ready for is dropped.
    #[inline]
    pub fn send(&self, row: IqRow) {
        let _ = self.tx.try_send(row);
    }
}

/// Open `path`, write the header, and start the writer thread.
pub fn start(path: &Path, sample_rate: u32) -> std::io::Result<(IqTap, JoinHandle<()>)> {
    let mut out = BufWriter::new(File::create(path)?);
    writeln!(out, "{HEADER}")?;
    out.flush()?;

    let blocks_per_sec = (sample_rate as u64 / BLOCK as u64).max(1);
    let every = (blocks_per_sec / ROWS_PER_SEC as u64).max(1);
    let (tx, rx) = sync_channel::<IqRow>(64);

    let handle = thread::Builder::new()
        .name("iq-csv".into())
        .spawn(move || writer(out, rx))?;

    Ok((IqTap { tx, every, block: 0 }, handle))
}

/// Flushes after every row: ~20 a second is nothing, and it keeps the file
/// complete for `tail -f` and after a Ctrl-C.
fn writer(mut out: BufWriter<File>, rx: Receiver<IqRow>) {
    for row in rx {
        if write_row(&mut out, &row).and_then(|_| out.flush()).is_err() {
            log_warn!("iq-csv: write failed, stopping the IQ log");
            return;
        }
    }
}

// ── Burst dump ──────────────────────────────────────────────────────────────
//
// `--iq-burst [path]`: one *contiguous* 8192-sample block about once a second,
// every sample at every stage up to the FFT tap. The rows above are spaced
// 50 ms apart, which is fine for statistics but useless for a spectrum; a
// burst can be FFT'd offline to see whether a mirror is already in the bytes
// the dongle sent (`raw_*`) or only appears in what ferrite hands the FFT
// (`bal_*`).
//
// No allocation on the DSP thread: `BURST_BUFFERS` buffers are allocated here
// and cycle DSP → writer → back. With none free, a burst is skipped.

/// Buffers in flight. Two: one filling while the writer drains the other.
const BURST_BUFFERS: usize = 2;

/// One contiguous block, interleaved I/Q at each stage. `bal` is exactly the
/// FFT input (equal to `dc` when the balancer is off).
pub struct Burst {
    pub block: u64,
    pub balance_on: bool,
    pub raw: Vec<u8>,
    pub c: Vec<f32>,
    pub dc: Vec<f32>,
    pub bal: Vec<f32>,
}

impl Burst {
    fn new() -> Box<Self> {
        Box::new(Self {
            block: 0,
            balance_on: false,
            raw: vec![0; 2 * BLOCK],
            c: vec![0.0; 2 * BLOCK],
            dc: vec![0.0; 2 * BLOCK],
            bal: vec![0.0; 2 * BLOCK],
        })
    }

    /// Record sample `idx` at every stage.
    #[inline]
    pub fn set(&mut self, idx: usize, raw: (u8, u8), c: (f32, f32), dc: (f32, f32), bal: (f32, f32)) {
        let k = 2 * idx;
        (self.raw[k], self.raw[k + 1]) = raw;
        (self.c[k], self.c[k + 1]) = c;
        (self.dc[k], self.dc[k + 1]) = dc;
        (self.bal[k], self.bal[k + 1]) = bal;
    }
}

const BURST_HEADER: &str = "burst,block,balance_on,n,raw_i,raw_q,c_i,c_q,dc_i,dc_q,bal_i,bal_q";

fn write_burst(out: &mut impl Write, seq: u64, b: &Burst) -> std::io::Result<()> {
    for n in 0..BLOCK {
        let k = 2 * n;
        writeln!(
            out,
            "{seq},{},{},{n},{},{},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6}",
            b.block,
            b.balance_on as u8,
            b.raw[k],
            b.raw[k + 1],
            b.c[k],
            b.c[k + 1],
            b.dc[k],
            b.dc[k + 1],
            b.bal[k],
            b.bal[k + 1],
        )?;
    }
    Ok(())
}

/// The DSP thread's end of the burst dump.
pub struct BurstTap {
    filled: SyncSender<Box<Burst>>,
    free: Receiver<Box<Burst>>,
    every: u64,
    block: u64,
}

impl BurstTap {
    /// Advance the block counter. On a due block with a free buffer, hand it
    /// out to be filled; otherwise `None`.
    #[inline]
    pub fn begin(&mut self) -> Option<Box<Burst>> {
        let b = self.block;
        self.block += 1;
        if b % self.every != 0 {
            return None;
        }
        let mut burst = self.free.try_recv().ok()?;
        burst.block = b;
        Some(burst)
    }

    /// Ship a filled buffer to the writer. Never blocks.
    #[inline]
    pub fn finish(&self, burst: Box<Burst>) {
        let _ = self.filled.try_send(burst);
    }
}

/// Open `path`, write the header, and start the burst writer.
pub fn start_burst(path: &Path, sample_rate: u32) -> std::io::Result<(BurstTap, JoinHandle<()>)> {
    let mut out = BufWriter::new(File::create(path)?);
    writeln!(out, "{BURST_HEADER}")?;
    out.flush()?;

    let (filled_tx, filled_rx) = sync_channel::<Box<Burst>>(BURST_BUFFERS);
    let (free_tx, free_rx) = sync_channel::<Box<Burst>>(BURST_BUFFERS);
    for _ in 0..BURST_BUFFERS {
        let _ = free_tx.send(Burst::new());
    }

    let handle = thread::Builder::new()
        .name("iq-burst".into())
        .spawn(move || {
            for (seq, burst) in filled_rx.into_iter().enumerate() {
                if write_burst(&mut out, seq as u64, &burst)
                    .and_then(|_| out.flush())
                    .is_err()
                {
                    log_warn!("iq-burst: write failed, stopping the burst dump");
                    return;
                }
                // Back to the pool. Fails only once the DSP thread is gone.
                let _ = free_tx.send(burst);
            }
        })?;

    let every = (sample_rate as u64 / BLOCK as u64).max(1);
    Ok((
        BurstTap { filled: filled_tx, free: free_rx, every, block: 0 },
        handle,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One burst a second, and a buffer comes back after the writer is done
    /// with it — the pool must not leak, or the dump stops after two bursts.
    #[test]
    fn burst_buffers_cycle_through_the_writer() {
        let dir = std::env::temp_dir().join(format!("ferrite-burst-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("b.csv");

        // 8192 * 3 → one burst every 3 blocks.
        let (mut tap, writer) = start_burst(&path, 8192 * 3).unwrap();
        let mut sent = 0;
        for _ in 0..30 {
            if let Some(mut b) = tap.begin() {
                b.set(0, (1, 2), (0.1, 0.2), (0.3, 0.4), (0.5, 0.6));
                tap.finish(b);
                sent += 1;
                // Let the writer return the buffer before the next due block.
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        drop(tap);
        writer.join().unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let rows = text.lines().count() - 1;
        assert_eq!(sent, 10);
        assert_eq!(rows, sent * BLOCK);
        assert_eq!(
            text.lines().nth(1).unwrap(),
            "0,0,0,0,1,2,0.100000,0.200000,0.300000,0.400000,0.500000,0.600000"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn balanced_reads_as_balanced() {
        let (a, p, irr) = imbalance(1.0, 1.0, 0.0);
        assert!((a - 1.0).abs() < 1e-12 && p.abs() < 1e-9 && irr < -100.0);
    }

    /// 10 % gain error alone: α = 1.1, image at 20·log10(0.1/2.1) ≈ −26.4 dB.
    #[test]
    fn gain_error_predicts_its_image() {
        let (a, p, irr) = imbalance(1.21, 1.0, 0.0);
        assert!((a - 1.1).abs() < 1e-9 && p.abs() < 1e-9);
        assert!((irr - (-26.44)).abs() < 0.05, "{irr}");
    }

    #[test]
    fn tap_logs_every_nth_block() {
        let (tx, _rx) = sync_channel(1);
        let mut tap = IqTap { tx, every: 14, block: 0 };
        let due: Vec<u64> = (0..50).filter_map(|_| tap.next_block().map(|(b, _)| b)).collect();
        assert_eq!(due, vec![0, 14, 28, 42]);
    }

    #[test]
    fn csv_row_has_one_value_per_column() {
        let mut buf = Vec::new();
        write_row(&mut buf, &IqRow::default()).unwrap();
        let line = String::from_utf8(buf).unwrap();
        assert_eq!(line.trim_end().split(',').count(), HEADER.split(',').count());
    }
}
