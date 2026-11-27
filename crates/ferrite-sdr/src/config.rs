//! Settings that survive a restart.
//!
//! Every Control panel value is written to `$XDG_CONFIG_HOME/ferrite-sdr/config.toml`
//! (`~/.config/ferrite-sdr/config.toml` when that is unset) shortly after it
//! changes, and read back at startup. Command-line flags (`--freq`, `--center`,
//! `--offset-tuning`) override what was saved; `--no-config` ignores the file
//! for one run and leaves it untouched.
//!
//! The format is a flat `key = value` subset of TOML, written and parsed by
//! hand: fifteen scalars do not justify `serde` + `toml` on a Pi's build time.
//! Unknown keys and unparseable values are skipped with a warning, so an old
//! or hand-edited file degrades to defaults field by field instead of failing.
//!
//! Only the UI thread touches the file (see [`crate::log`] for why nothing on
//! the USB, DSP or audio path may do I/O).

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use crate::tui::tui_states::TuiStates;

const FILE_NAME: &str = "config.toml";

/// Everything the Control panel can set, except Mode (only WFM exists).
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub center_hz: u32,
    pub tuned_hz: u32,
    pub step_hz: u32,
    /// librtlsdr's tenths of a dB; snapped to the tuner's table at startup.
    pub gain_tenths: i32,
    pub agc: bool,
    pub bandwidth_hz: u32,
    pub ppm: i32,
    pub offset_tuning: bool,
    pub iq_balance: bool,
    pub volume: u32,
    pub muted: bool,
    pub squelch_db: i32,
    pub deemph_us: u32,
    pub floor_db: f32,
    pub ceil_db: f32,
}

impl Default for Config {
    /// The values ferrite starts with when there is no file.
    fn default() -> Self {
        Self {
            center_hz: 91_000_000 - crate::source::CHANNEL_OFFSET_HZ,
            tuned_hz: 91_000_000,
            step_hz: 100_000,
            gain_tenths: 200,
            agc: false,
            bandwidth_hz: 300_000,
            ppm: 0,
            offset_tuning: false,
            iq_balance: true,
            volume: 100,
            muted: false,
            squelch_db: -30,
            deemph_us: 50,
            floor_db: -90.0,
            ceil_db: 0.0,
        }
    }
}

impl Config {
    /// `$XDG_CONFIG_HOME/ferrite-sdr/config.toml`, else `~/.config/…`. `None`
    /// when neither variable is set, in which case nothing is loaded or saved.
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("ferrite-sdr").join(FILE_NAME))
    }

    /// The saved settings, or the defaults when there is no file yet.
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                log_info!("settings from {}", path.display());
                Self::parse(&text)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                log_warn!("cannot read {}: {e}; using defaults", path.display());
                Self::default()
            }
        }
    }

    /// Write to a sibling temp file, then rename over the old one, so a crash
    /// mid-write cannot leave a truncated config behind.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, self.to_text())?;
        std::fs::rename(&tmp, path)
    }

    /// The current Control panel values.
    pub fn from_states(s: &TuiStates) -> Self {
        Self {
            center_hz: s.center_freq.get(),
            tuned_hz: s.tuned_freq.get(),
            step_hz: s.step.get(),
            gain_tenths: s.gain_tenths.get(),
            agc: s.agc.get(),
            bandwidth_hz: s.bandwidth.get(),
            ppm: s.ppm.get(),
            offset_tuning: s.offset_tuning.get(),
            iq_balance: s.iq_balance.load(Ordering::Relaxed),
            volume: s.volume.load(Ordering::Relaxed),
            muted: s.muted.load(Ordering::Relaxed),
            squelch_db: s.squelch.load(Ordering::Relaxed),
            deemph_us: s.deemph_us.get(),
            floor_db: s.floor_db.get(),
            ceil_db: s.ceil_db.get(),
        }
    }

    pub fn to_text(&self) -> String {
        format!(
            "# ferrite-sdr settings. Rewritten whenever a control changes.\n\
             center_hz = {}\n\
             tuned_hz = {}\n\
             step_hz = {}\n\
             gain_tenths = {}\n\
             agc = {}\n\
             bandwidth_hz = {}\n\
             ppm = {}\n\
             offset_tuning = {}\n\
             iq_balance = {}\n\
             volume = {}\n\
             muted = {}\n\
             squelch_db = {}\n\
             deemph_us = {}\n\
             floor_db = {:.1}\n\
             ceil_db = {:.1}\n",
            self.center_hz,
            self.tuned_hz,
            self.step_hz,
            self.gain_tenths,
            self.agc,
            self.bandwidth_hz,
            self.ppm,
            self.offset_tuning,
            self.iq_balance,
            self.volume,
            self.muted,
            self.squelch_db,
            self.deemph_us,
            self.floor_db,
            self.ceil_db,
        )
    }

    /// Defaults overlaid with whatever parses, then held to sane ranges.
    /// Frequencies are validated against the tuning range by `main`, which
    /// falls back to the defaults if the saved pair is unusable.
    pub fn parse(text: &str) -> Self {
        let mut c = Self::default();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                log_warn!("config line {}: expected `key = value`", n + 1);
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            let ok = match key {
                "center_hz" => set(&mut c.center_hz, value),
                "tuned_hz" => set(&mut c.tuned_hz, value),
                "step_hz" => set(&mut c.step_hz, value),
                "gain_tenths" => set(&mut c.gain_tenths, value),
                "agc" => set(&mut c.agc, value),
                "bandwidth_hz" => set(&mut c.bandwidth_hz, value),
                "ppm" => set(&mut c.ppm, value),
                "offset_tuning" => set(&mut c.offset_tuning, value),
                "iq_balance" => set(&mut c.iq_balance, value),
                "volume" => set(&mut c.volume, value),
                "muted" => set(&mut c.muted, value),
                "squelch_db" => set(&mut c.squelch_db, value),
                "deemph_us" => set(&mut c.deemph_us, value),
                "floor_db" => set(&mut c.floor_db, value),
                "ceil_db" => set(&mut c.ceil_db, value),
                _ => {
                    log_warn!("config line {}: unknown key `{key}`", n + 1);
                    true
                }
            };
            if !ok {
                log_warn!("config line {}: bad value for `{key}`: {value}", n + 1);
            }
        }
        c.sanitise();
        c
    }

    /// Clamp what the controls themselves clamp, so a hand-edited file cannot
    /// start the radio somewhere the panel could never reach.
    fn sanitise(&mut self) {
        let d = Self::default();
        self.volume = self.volume.min(100);
        self.squelch_db = self.squelch_db.clamp(-100, 0);
        self.ppm = self.ppm.clamp(-100, 100);
        if self.step_hz == 0 {
            self.step_hz = d.step_hz;
        }
        if self.bandwidth_hz == 0 {
            self.bandwidth_hz = d.bandwidth_hz;
        }
        if !matches!(self.deemph_us, 50 | 75) {
            self.deemph_us = d.deemph_us;
        }
        if !(self.floor_db.is_finite() && self.ceil_db.is_finite())
            || self.ceil_db - self.floor_db < 10.0
        {
            self.floor_db = d.floor_db;
            self.ceil_db = d.ceil_db;
        }
    }
}

/// Parse into `field`, leaving it alone on failure. Returns whether it parsed.
fn set<T: std::str::FromStr>(field: &mut T, value: &str) -> bool {
    match value.parse() {
        Ok(v) => {
            *field = v;
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_text() {
        let c = Config {
            center_hz: 57_450_000,
            tuned_hz: 57_800_000,
            step_hz: 10_000,
            gain_tenths: -99,
            agc: true,
            bandwidth_hz: 200_000,
            ppm: -3,
            offset_tuning: true,
            iq_balance: false,
            volume: 55,
            muted: true,
            squelch_db: -42,
            deemph_us: 75,
            floor_db: -84.0,
            ceil_db: -6.0,
        };
        assert_eq!(Config::parse(&c.to_text()), c);
    }

    #[test]
    fn missing_keys_keep_their_defaults() {
        let c = Config::parse("tuned_hz = 99500000\n");
        assert_eq!(c.tuned_hz, 99_500_000);
        assert_eq!(c.volume, Config::default().volume);
    }

    /// One bad line costs that field only, not the whole file.
    #[test]
    fn bad_and_unknown_lines_are_skipped() {
        let c = Config::parse("volume = loud\nwhatever = 3\nnot a pair\nppm = 7 # trailing\n");
        assert_eq!(c.volume, Config::default().volume);
        assert_eq!(c.ppm, 7);
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        let c = Config::parse(
            "volume = 400\nsquelch_db = 20\nppm = -900\ndeemph_us = 60\nstep_hz = 0\n\
             floor_db = -5\nceil_db = 0\n",
        );
        assert_eq!(c.volume, 100);
        assert_eq!(c.squelch_db, 0);
        assert_eq!(c.ppm, -100);
        assert_eq!(c.deemph_us, 50);
        assert_eq!(c.step_hz, Config::default().step_hz);
        assert_eq!((c.floor_db, c.ceil_db), (-90.0, 0.0), "span under 10 dB");
    }

    #[test]
    fn saves_atomically_and_loads_back() {
        let dir = std::env::temp_dir().join(format!("ferrite-cfg-test-{}", std::process::id()));
        let path = dir.join("sub").join(FILE_NAME);
        let mut c = Config::default();
        c.tuned_hz = 88_100_000;
        c.save(&path).unwrap();
        assert!(!path.with_extension("toml.tmp").exists(), "temp file left behind");
        assert_eq!(Config::load(&path), c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_is_the_defaults() {
        assert_eq!(Config::load(Path::new("/nonexistent/ferrite/config.toml")), Config::default());
    }
}
