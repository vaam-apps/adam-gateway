//! The segmenter of the live dictation session: PCM in, closed segments out, one open segment in memory and nothing else.
//!
//! Samples are 16 kHz mono signed 16-bit. They are looked at in windows of [`WINDOW_MS`] (20 ms, the size of an Opus packet of
//! the route's clients; a remainder under a window is carried to the next push). A window is **quiet** when its RMS is under
//! `silence_rms`.
//!
//! * No segment is open and a window is not quiet: a segment opens, with that window as its first.
//! * A segment is open: each window joins it. After `silence_ms` of quiet windows in a row it **closes**, and its trailing quiet is
//!   cut to [`KEEP_QUIET_MS`] (the upstream is not asked to read a second of silence). It also closes at `max_segment_ms`.
//! * Quiet windows with no segment open are dropped: they are not kept at all.
//!
//! The open segment is the only audio held. [`Segmenter::partial_due`] says when about `partial_interval_ms` of new audio has
//! joined it since the last partial, and [`Segmenter::open_pcm`] lends its samples to be sent upstream again.

/// The window the segmenter looks at, in milliseconds.
pub const WINDOW_MS: u64 = 20;
/// Samples in one window (16 kHz).
pub const WINDOW_SAMPLES: usize = 320;
/// Quiet kept at the end of a closed segment, in milliseconds.
pub const KEEP_QUIET_MS: u64 = 200;

/// The segmenter's timings and threshold (`speech.stream`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentSettings {
    /// Quiet that closes a segment, in milliseconds.
    pub silence_ms: u64,
    /// The longest a segment may grow, in milliseconds.
    pub max_segment_ms: u64,
    /// New audio in the open segment that makes a `partial` due, in milliseconds.
    pub partial_interval_ms: u64,
    /// A window whose RMS is under this (on the 16-bit scale) is quiet.
    pub silence_rms: u32,
}

/// A segment that closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closed {
    /// Its samples.
    pub pcm: Vec<i16>,
    /// Where it starts in the session's audio, in milliseconds.
    pub start_ms: u64,
}

struct Open {
    pcm: Vec<i16>,
    start_ms: u64,
    /// Quiet windows at the end, in samples.
    quiet: usize,
    /// The samples the last partial covered.
    partial_at: usize,
}

/// The segmenter. Cheap until audio joins a segment.
pub struct Segmenter {
    settings: SegmentSettings,
    carry: Vec<i16>,
    open: Option<Open>,
    /// The windows consumed so far, in samples.
    consumed: u64,
}

fn ms_of(samples: usize) -> u64 {
    u64::try_from(samples).unwrap_or(u64::MAX) * 1000 / 16_000
}

fn samples_of(ms: u64) -> usize {
    usize::try_from(ms * 16).unwrap_or(usize::MAX)
}

/// Whether the RMS of `window` is under `threshold`: compared as mean squares, so no root is taken.
fn quiet(window: &[i16], threshold: u32) -> bool {
    let sum: u64 = window
        .iter()
        .map(|s| u64::from(s.unsigned_abs()).pow(2))
        .sum();
    let count = u64::try_from(window.len().max(1)).unwrap_or(1);
    sum / count < u64::from(threshold).pow(2)
}

impl Segmenter {
    /// A segmenter with nothing open.
    #[must_use]
    pub fn new(settings: SegmentSettings) -> Self {
        Self {
            settings,
            carry: Vec::with_capacity(WINDOW_SAMPLES),
            open: None,
            consumed: 0,
        }
    }

    /// Add samples. Returns the segments they closed, oldest first.
    pub fn push(&mut self, samples: &[i16]) -> Vec<Closed> {
        let mut closed = Vec::new();
        let mut input = samples;
        // Fill the carried remainder to a whole window first.
        if !self.carry.is_empty() {
            let need = WINDOW_SAMPLES - self.carry.len();
            let take = need.min(input.len());
            self.carry.extend_from_slice(&input[..take]);
            input = &input[take..];
            if self.carry.len() == WINDOW_SAMPLES {
                let window = std::mem::take(&mut self.carry);
                self.window(&window, &mut closed);
                self.carry = Vec::with_capacity(WINDOW_SAMPLES);
            }
        }
        let (windows, remainder) = input.as_chunks::<WINDOW_SAMPLES>();
        for window in windows {
            self.window(window, &mut closed);
        }
        self.carry.extend_from_slice(remainder);
        closed
    }

    fn window(&mut self, window: &[i16], closed: &mut Vec<Closed>) {
        let is_quiet = quiet(window, self.settings.silence_rms);
        let start = self.consumed;
        self.consumed += u64::try_from(window.len()).unwrap_or(0);
        match (&mut self.open, is_quiet) {
            (None, true) => {}
            (None, false) => {
                self.open = Some(Open {
                    pcm: window.to_vec(),
                    start_ms: ms_of(usize::try_from(start).unwrap_or(usize::MAX)),
                    quiet: 0,
                    partial_at: 0,
                });
            }
            (Some(open), is_quiet) => {
                open.pcm.extend_from_slice(window);
                open.quiet = if is_quiet {
                    open.quiet + window.len()
                } else {
                    0
                };
            }
        }
        let done = self.open.as_ref().is_some_and(|open| {
            ms_of(open.quiet) >= self.settings.silence_ms
                || ms_of(open.pcm.len()) >= self.settings.max_segment_ms
        });
        if done && let Some(segment) = self.close() {
            closed.push(segment);
        }
    }

    /// Close the open segment, as at a `stop` or a limit: what is owed to the caller. `None` when none is open.
    pub fn close(&mut self) -> Option<Closed> {
        let mut open = self.open.take()?;
        let keep = samples_of(KEEP_QUIET_MS);
        if open.quiet > keep {
            let cut = open.pcm.len() - (open.quiet - keep);
            open.pcm.truncate(cut);
        }
        Some(Closed {
            pcm: open.pcm,
            start_ms: open.start_ms,
        })
    }

    /// Whether a partial is due: a segment is open and about `partial_interval_ms` of audio joined it since the last one (or
    /// since it opened).
    #[must_use]
    pub fn partial_due(&self) -> bool {
        self.open.as_ref().is_some_and(|open| {
            ms_of(open.pcm.len() - open.partial_at) >= self.settings.partial_interval_ms
        })
    }

    /// The open segment's samples and where it starts, to send upstream again.
    #[must_use]
    pub fn open_pcm(&self) -> Option<(&[i16], u64)> {
        self.open
            .as_ref()
            .map(|open| (&open.pcm[..], open.start_ms))
    }

    /// Note that a partial covering the open segment's samples so far was sent.
    pub fn partial_sent(&mut self) {
        if let Some(open) = self.open.as_mut() {
            open.partial_at = open.pcm.len();
        }
    }

    /// Where the open segment starts, in milliseconds, when one is open.
    #[must_use]
    pub fn open_start_ms(&self) -> Option<u64> {
        self.open.as_ref().map(|open| open.start_ms)
    }

    /// The milliseconds of a segment's samples.
    #[must_use]
    pub fn len_ms(pcm: &[i16]) -> u64 {
        ms_of(pcm.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: SegmentSettings = SegmentSettings {
        silence_ms: 600,
        max_segment_ms: 15_000,
        partial_interval_ms: 1000,
        silence_rms: 400,
    };

    fn tone(ms: u64) -> Vec<i16> {
        (0..samples_of(ms))
            .map(|i| if i % 2 == 0 { 3000 } else { -3000 })
            .collect()
    }

    fn quiet_audio(ms: u64) -> Vec<i16> {
        vec![0; samples_of(ms)]
    }

    #[test]
    fn quiet_with_no_segment_open_is_dropped_and_speech_opens_one() {
        let mut s = Segmenter::new(SETTINGS);
        assert!(s.push(&quiet_audio(1000)).is_empty());
        assert!(s.open_pcm().is_none());
        s.push(&tone(200));
        assert_eq!(s.open_start_ms(), Some(1000));
    }

    #[test]
    fn a_segment_closes_after_the_silence_and_keeps_only_a_little_of_it() {
        let mut s = Segmenter::new(SETTINGS);
        assert!(s.push(&tone(1000)).is_empty());
        assert!(s.push(&quiet_audio(580)).is_empty());
        let closed = s.push(&quiet_audio(20));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].start_ms, 0);
        assert_eq!(Segmenter::len_ms(&closed[0].pcm), 1000 + KEEP_QUIET_MS);
        assert!(s.open_pcm().is_none());
    }

    #[test]
    fn a_segment_closes_at_its_longest_and_the_next_one_follows() {
        let mut s = Segmenter::new(SETTINGS);
        let closed = s.push(&tone(16_000));
        assert_eq!(closed.len(), 1);
        assert_eq!(Segmenter::len_ms(&closed[0].pcm), 15_000);
        assert_eq!(s.open_start_ms(), Some(15_000));
    }

    #[test]
    fn a_remainder_under_a_window_is_carried_across_pushes() {
        let mut s = Segmenter::new(SETTINGS);
        let audio = tone(100);
        for piece in audio.chunks(77) {
            s.push(piece);
        }
        assert_eq!(s.open_pcm().map(|(pcm, _)| pcm.len()), Some(1600));
    }

    #[test]
    fn a_partial_is_due_each_interval_of_new_audio() {
        let mut s = Segmenter::new(SETTINGS);
        s.push(&tone(900));
        assert!(!s.partial_due());
        s.push(&tone(100));
        assert!(s.partial_due());
        s.partial_sent();
        assert!(!s.partial_due());
        s.push(&tone(1000));
        assert!(s.partial_due());
    }

    #[test]
    fn closing_by_hand_owes_the_open_segment_and_nothing_when_none_is_open() {
        let mut s = Segmenter::new(SETTINGS);
        assert!(s.close().is_none());
        s.push(&tone(300));
        let closed = s.close().unwrap();
        assert_eq!(Segmenter::len_ms(&closed.pcm), 300);
        assert!(s.close().is_none());
    }
}
