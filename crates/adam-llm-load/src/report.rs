//! Percentiles from the gateway's histogram, and the pass targets of the study ("Targets").

/// The bucket bounds of `llm_flush_delay_seconds` and the counts of each bucket (one more than bounds).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Histogram {
    /// Upper bounds, ascending, in seconds.
    pub bounds: Vec<f64>,
    /// Observations per bucket; the last is above the final bound.
    pub counts: Vec<u64>,
}

impl Histogram {
    /// `self - earlier`, bucket by bucket (both are cumulative since the gateway started).
    #[must_use]
    pub fn since(&self, earlier: &Self) -> Self {
        let counts = self
            .counts
            .iter()
            .enumerate()
            .map(|(i, c)| c.saturating_sub(earlier.counts.get(i).copied().unwrap_or(0)))
            .collect();
        Self {
            bounds: self.bounds.clone(),
            counts,
        }
    }

    /// Observations in all.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.counts.iter().sum()
    }

    /// The upper bound of the bucket that holds the `q` quantile (so the true value is at most this):
    /// `Some(f64::INFINITY)` past the last bound; `None` with no observations.
    #[must_use]
    pub fn quantile_upper_bound(&self, q: f64) -> Option<f64> {
        let total = self.total();
        if total == 0 {
            return None;
        }
        let need = (q * total as f64).ceil() as u64;
        let mut seen = 0;
        for (i, count) in self.counts.iter().enumerate() {
            seen += count;
            if seen >= need {
                return Some(self.bounds.get(i).copied().unwrap_or(f64::INFINITY));
            }
        }
        Some(f64::INFINITY)
    }
}

/// The pass targets of one size, from the study.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Targets {
    /// Cores of the gateway process.
    pub max_cores: f64,
    /// RSS in bytes.
    pub max_rss_bytes: u64,
    /// p99 flush delay, seconds.
    pub max_p99_seconds: f64,
}

/// The study's targets for exactly 1,000 and 10,000 streams; none for another size.
#[must_use]
pub fn targets_for(streams: usize) -> Option<Targets> {
    match streams {
        1_000 => Some(Targets {
            max_cores: 0.45,
            max_rss_bytes: 100 * 1_000_000,
            max_p99_seconds: 0.010,
        }),
        10_000 => Some(Targets {
            max_cores: 4.5,
            max_rss_bytes: 1_000_000_000,
            max_p99_seconds: 0.025,
        }),
        _ => None,
    }
}

/// Whether `after` is within 20 % of `before` (the drain target).
#[must_use]
pub fn within_twenty_percent(before: u64, after: u64) -> bool {
    let (b, a) = (before as f64, after as f64);
    (a - b).abs() <= 0.2 * b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(counts: &[u64]) -> Histogram {
        Histogram {
            bounds: vec![0.0, 0.001, 0.005, 0.010, 0.025],
            counts: counts.to_vec(),
        }
    }

    #[test]
    fn p99_is_the_upper_bound_of_its_bucket() {
        let hist = h(&[900, 50, 45, 4, 1, 0]);
        assert_eq!(hist.quantile_upper_bound(0.99), Some(0.005));
        let hist = h(&[900, 50, 30, 16, 4, 0]);
        assert_eq!(hist.quantile_upper_bound(0.99), Some(0.010));
        let hist = h(&[900, 40, 20, 20, 20, 0]);
        assert_eq!(hist.quantile_upper_bound(0.99), Some(0.025));
        assert_eq!(h(&[0; 6]).quantile_upper_bound(0.99), None);
        assert_eq!(
            h(&[0, 0, 0, 0, 0, 5]).quantile_upper_bound(0.99),
            Some(f64::INFINITY)
        );
    }

    #[test]
    fn a_window_is_the_difference_of_two_cumulative_readings() {
        let delta = h(&[10, 5, 0, 0, 0, 0]).since(&h(&[4, 5, 0, 0, 0, 0]));
        assert_eq!(delta.counts, [6, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn the_targets_exist_for_the_two_sizes_of_the_study_only() {
        assert_eq!(targets_for(1_000).map(|t| t.max_cores), Some(0.45));
        assert_eq!(
            targets_for(10_000).map(|t| t.max_rss_bytes),
            Some(1_000_000_000)
        );
        assert_eq!(targets_for(5_000), None);
    }

    #[test]
    fn the_drain_window_is_twenty_percent() {
        assert!(within_twenty_percent(100, 120));
        assert!(!within_twenty_percent(100, 121));
        assert!(within_twenty_percent(100, 80));
        assert!(!within_twenty_percent(100, 79));
    }
}
