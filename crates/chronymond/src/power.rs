//! The `SoC`'s power, from a sysfs file that reports it in microwatts, such
//! as the `fam15h_power` driver's `power1_average`.  That file is measured
//! by the read itself, over a 10 ms window (`power1_average_interval`, in
//! milliseconds): a window that misses an update of the driver's energy
//! count reads near zero, and one that catches a catch-up reads high.  So
//! the file is read every second, and each record is the average of the
//! readings over the interval, with any reading far from the interval's
//! median left out.

use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use chronymon_log::writer::Batch;
use jiff::Timestamp;

/// The sysfs file's unit: microwatts, per watt.
const MICROWATTS_PER_WATT: f64 = 1e6;

/// How long after each read the next is due.
const READ_EVERY: Duration = Duration::from_secs(1);

/// How far from the median a reading may be, as a fraction of it, and
/// still be averaged.  Clear of the spikes and dips the 10 ms window gives
/// (about 1 read in 60), and of the few percent a steady load varies.
const OUTLIER_FRACTION: f64 = 0.1;

/// A sysfs file of power, read every `READ_EVERY` and recorded as the
/// average over each `interval`.
#[derive(Debug)]
pub(crate) struct Power {
    /// The file reporting power in microwatts.
    path: PathBuf,
    /// The span of readings each record averages.
    interval: Duration,
    /// When the file was last read; none before the first poll.
    read_at: Option<Instant>,
    /// When the readings of the current record began.
    window_start: Option<Instant>,
    /// The readings of the current record, in watts.
    readings: Vec<f64>,
    /// Whether the last read failed, so that the failure is said once.
    failing: bool,
}

impl Power {
    /// Watch the power file at `path`, recording the average over each
    /// `interval`.
    pub(crate) const fn new(path: PathBuf, interval: Duration) -> Self {
        Self {
            path,
            interval,
            read_at: None,
            window_start: None,
            readings: Vec::new(),
            failing: false,
        }
    }

    /// Read the file if a second has passed, and when an interval's
    /// readings are in, record their average as of `at`.  A failed read
    /// is said once, and not recorded; an interval without any reading
    /// is a gap.
    pub(crate) fn poll(
        &mut self,
        batch: &Batch<'_>,
        at: Timestamp,
    ) -> chronymon_log::error::Result<()> {
        if self.read_at.is_some_and(|read| read.elapsed() < READ_EVERY) {
            return Ok(());
        }
        let now = Instant::now();
        self.read_at = Some(now);
        self.window_start.get_or_insert(now);
        match read_watts(&self.path) {
            Ok(watts) => {
                if self.failing {
                    eprintln!("chronymond: power: {} read again", self.path.display());
                    self.failing = false;
                }
                self.readings.push(watts);
            }
            Err(e) => {
                if !self.failing {
                    eprintln!("chronymond: power: {}: {e}", self.path.display());
                    self.failing = true;
                }
            }
        }
        if self
            .window_start
            .is_some_and(|start| start.elapsed() >= self.interval)
        {
            if let Some(watts) = trimmed_mean(&self.readings) {
                batch.power(at, watts)?;
            }
            self.readings.clear();
            self.window_start = Some(now);
        }
        Ok(())
    }
}

/// The power `path` reports, in watts.
fn read_watts(path: &Path) -> io::Result<f64> {
    let text = fs::read_to_string(path)?;
    let microwatts: u64 = text
        .trim()
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(microwatts as f64 / MICROWATTS_PER_WATT)
}

/// The mean of `values` that lie within `OUTLIER_FRACTION` of their
/// median; none if there are no values.
fn trimmed_mean(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = *sorted.get(sorted.len() / 2)?;
    let kept: Vec<f64> = values
        .iter()
        .copied()
        .filter(|watts| (watts - middle).abs() <= OUTLIER_FRACTION * middle)
        .collect();
    let count = u32::try_from(kept.len()).ok()?;
    Some(kept.iter().sum::<f64>() / f64::from(count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_microwatts_as_watts() {
        let path = std::env::temp_dir().join(format!("chronymond-power-{}", std::process::id()));
        fs::write(&path, "6891658\n").expect("written");
        let watts = read_watts(&path).expect("read");
        let _ = fs::remove_file(&path);
        assert!((watts - 6.891_658).abs() < 1e-9, "{watts}");
    }

    #[test]
    fn a_file_not_a_number_is_an_error() {
        let path =
            std::env::temp_dir().join(format!("chronymond-power-bad-{}", std::process::id()));
        fs::write(&path, "six\n").expect("written");
        let error = read_watts(&path).expect_err("refused");
        let _ = fs::remove_file(&path);
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn averages_readings_and_leaves_out_a_dip_and_a_spike() {
        // A steady 6.4 W, with the dip and the spike the driver's window gives.
        let readings = [6.38, 6.41, 0.0016, 6.36, 7.63, 6.40];
        let mean = trimmed_mean(&readings).expect("some readings");
        let expected = (6.38 + 6.41 + 6.36 + 6.40) / 4.0;
        assert!((mean - expected).abs() < 1e-12, "{mean}");
    }

    #[test]
    fn no_readings_is_no_record() {
        assert_eq!(trimmed_mean(&[]), None);
    }

    #[test]
    fn a_steady_reading_is_itself() {
        assert_eq!(trimmed_mean(&[6.5; 10]), Some(6.5));
    }
}
