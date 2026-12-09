//! Collecting what the AI plays, and saving it as a .wav file.
//!
//! The AI hands every sample it sends to the DAC to an `AudioSink`: 16-bit
//! stereo frames (left, right), each with the sample rate it played at. Runs of
//! frames at the same rate are kept together in a `Segment`.
//!
//! Saving (`wav_data`):
//! - If the whole recording played at one rate, the .wav uses that rate (rounded
//!   to a whole number of Hz, as a .wav header needs) and the samples go in
//!   untouched.
//! - If the game changed the rate part-way, every segment is resampled to
//!   48000 Hz (see `resample`) so the whole file plays at the right speed.
//!
//! There's also `analyze`, which measures a recording (loudness, peaks, the
//! biggest jumps) so tests can check the sound without anyone listening to it.

use std::io;
use std::path::Path;

/// The rate we resample to when a recording mixes rates.
pub const MIXED_RATE: u32 = 48_000;

/// A run of frames that all played at the same rate.
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    /// Exact rate in Hz (VI clock / (DACRATE + 1)).
    pub rate: f64,
    /// Interleaved: left, right, left, right...
    pub samples: Vec<i16>,
}

#[derive(Default, Debug)]
pub struct AudioSink {
    pub segments: Vec<Segment>,
    /// Frame numbers (counted from the start) where one AI buffer ended and the next began.
    pub boundaries: Vec<usize>,
    /// Frames where the AI had nothing to play (it held the last sample).
    pub gap_frames: u64,
    /// The gaps: (first frame, how many frames) for each run of gap frames.
    pub gaps: Vec<(usize, usize)>,
    frames: usize,
    in_gap: bool,
}

impl AudioSink {
    pub fn new() -> AudioSink {
        AudioSink::default()
    }

    /// Record one stereo frame played at `rate` Hz. `gap` = the AI had nothing
    /// to play and this is the held last sample.
    pub fn push(&mut self, rate: f64, frame: [i16; 2], gap: bool) {
        match self.segments.last_mut() {
            Some(s) if s.rate == rate => s.samples.extend_from_slice(&frame),
            _ => self.segments.push(Segment { rate, samples: frame.to_vec() }),
        }
        if gap {
            self.gap_frames += 1;
            match self.gaps.last_mut() {
                Some(g) if self.in_gap => g.1 += 1,
                _ => self.gaps.push((self.frames, 1)),
            }
        }
        self.in_gap = gap;
        self.frames += 1;
    }

    /// The frame just pushed was the last of an AI buffer.
    pub fn mark_boundary(&mut self) {
        self.boundaries.push(self.frames);
    }

    /// Number of stereo frames recorded.
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// How long the recording lasts, in seconds (each segment at its own rate).
    pub fn duration(&self) -> f64 {
        self.segments.iter().map(|s| s.samples.len() as f64 / 2.0 / s.rate).sum()
    }

    /// All the samples back to back, as played (no resampling).
    pub fn all_samples(&self) -> Vec<i16> {
        self.segments.iter().flat_map(|s| s.samples.iter().copied()).collect()
    }

    /// What a .wav of this recording holds: (rate in the header, interleaved samples).
    pub fn wav_data(&self) -> (u32, Vec<i16>) {
        let first = self.segments.first().map(|s| s.rate.round() as u32);
        let one_rate = self.segments.iter().all(|s| Some(s.rate.round() as u32) == first);
        match first {
            None => (MIXED_RATE, Vec::new()),
            Some(rate) if one_rate => (rate, self.all_samples()),
            Some(_) => (MIXED_RATE, resample(&self.segments, MIXED_RATE)),
        }
    }

    /// Save as a 16-bit stereo .wav. Returns (rate, frames written).
    pub fn write_wav(&self, path: &Path) -> io::Result<(u32, usize)> {
        let (rate, samples) = self.wav_data();
        std::fs::write(path, wav_bytes(rate, &samples))?;
        Ok((rate, samples.len() / 2))
    }
}

/// A complete .wav file: 16-bit PCM, 2 channels, little-endian.
pub fn wav_bytes(rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_len = samples.len() as u32 * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // size of this chunk
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // stereo
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 4).to_le_bytes()); // bytes per second
    out.extend_from_slice(&4u16.to_le_bytes()); // bytes per frame
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Read back a .wav made by `wav_bytes`: (rate, samples). For tests and tools.
pub fn read_wav(bytes: &[u8]) -> Option<(u32, Vec<i16>)> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let rate = u32::from_le_bytes(bytes[24..28].try_into().ok()?);
    let len = u32::from_le_bytes(bytes[40..44].try_into().ok()?) as usize;
    let data = bytes.get(44..44 + len)?;
    Some((rate, data.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect()))
}

/// Resample segments that played at different rates onto one rate.
///
/// The segments are laid end to end in time: frame i of a segment that starts
/// at time T plays at T + i / rate. Each output frame n is at time n / out_rate,
/// and gets the straight-line blend (linear interpolation) of the two input
/// frames on either side of that moment. At a segment's end the blend reaches
/// into the next segment's first frame, so there's no step at the join; after
/// the very last frame it just holds that frame. The output covers the same
/// time as the input (total frames = duration * out_rate, rounded down).
///
/// Linear interpolation has no anti-alias filter, so going DOWN in rate could
/// fold some very high tones back down. N64 games play at 48 kHz or less, so
/// going to 48000 is almost always going up, where this is fine.
pub fn resample(segments: &[Segment], out_rate: u32) -> Vec<i16> {
    let mut out = Vec::new();
    let out_rate = out_rate as f64;
    let mut start = 0.0; // when the current segment starts, in seconds
    let mut n: u64 = 0; // next output frame
    for (k, seg) in segments.iter().enumerate() {
        let frames = seg.samples.len() / 2;
        if frames == 0 {
            continue;
        }
        let end = start + frames as f64 / seg.rate;
        let frame = |i: usize| -> [f64; 2] {
            if i < frames {
                [seg.samples[i * 2] as f64, seg.samples[i * 2 + 1] as f64]
            } else {
                // just past the end: the next segment's first frame, or hold
                match segments[k + 1..].iter().find(|s| s.samples.len() >= 2) {
                    Some(next) => [next.samples[0] as f64, next.samples[1] as f64],
                    None => [seg.samples[frames * 2 - 2] as f64, seg.samples[frames * 2 - 1] as f64],
                }
            }
        };
        loop {
            let t = n as f64 / out_rate;
            if t >= end {
                break;
            }
            let pos = ((t - start) * seg.rate).max(0.0);
            let i = pos.floor() as usize;
            let f = pos - i as f64;
            let (a, b) = (frame(i), frame(i + 1));
            for c in 0..2 {
                let v = a[c] + (b[c] - a[c]) * f;
                out.push(v.round().clamp(-32768.0, 32767.0) as i16);
            }
            n += 1;
        }
        start = end;
    }
    out
}

/// Measurements of a recording (one channel or interleaved, it doesn't matter
/// for the jump numbers as long as `channels` is right).
#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub frames: usize,
    /// Biggest |sample|, out of 32768.
    pub peak: i32,
    /// Root-mean-square level (both channels together).
    pub rms: f64,
    /// Frames where either channel isn't 0.
    pub nonzero_frames: usize,
    /// Biggest change from one frame to the next, in either channel.
    pub max_jump: i32,
    /// A typical change from one frame to the next (99.9th percentile).
    pub jump_p999: i32,
}

/// Measure interleaved stereo samples.
pub fn analyze(samples: &[i16]) -> Stats {
    let frames = samples.len() / 2;
    let mut st = Stats { frames, ..Default::default() };
    if frames == 0 {
        return st;
    }
    let mut sum = 0.0;
    let mut jumps = Vec::with_capacity(frames);
    for i in 0..frames {
        let (l, r) = (samples[i * 2] as i32, samples[i * 2 + 1] as i32);
        st.peak = st.peak.max(l.abs()).max(r.abs());
        sum += (l * l + r * r) as f64;
        if l != 0 || r != 0 {
            st.nonzero_frames += 1;
        }
        if i > 0 {
            let j = (l - samples[i * 2 - 2] as i32).abs().max((r - samples[i * 2 - 1] as i32).abs());
            jumps.push(j);
        }
    }
    st.rms = (sum / (frames * 2) as f64).sqrt();
    jumps.sort_unstable();
    st.max_jump = jumps.last().copied().unwrap_or(0);
    st.jump_p999 = jumps.get(jumps.len() * 999 / 1000).copied().unwrap_or(0);
    st
}

/// A click detector for the places where one AI buffer hands over to the next.
///
/// For each boundary frame b, it compares the step INTO frame b (from b-1)
/// with how much the sound normally moves around there: the biggest step among
/// the `window` frames before and after (not counting b). A click (a gap,
/// a sample from the wrong place, a buffer played twice) makes the step at the
/// join much bigger than its neighbours. Returns (boundary, step, neighbour max)
/// for the joins where step > factor * neighbour max + slack.
pub fn boundary_clicks(samples: &[i16], boundaries: &[usize], window: usize, factor: f64, slack: i32) -> Vec<(usize, i32, i32)> {
    let frames = samples.len() / 2;
    let step = |i: usize| -> i32 {
        let d = |c: usize| (samples[i * 2 + c] as i32 - samples[i * 2 - 2 + c] as i32).abs();
        d(0).max(d(1))
    };
    let mut bad = Vec::new();
    for &b in boundaries {
        if b < window + 1 || b + window >= frames {
            continue;
        }
        let here = step(b);
        let around = (b - window..b).chain(b + 1..=b + window).map(step).max().unwrap_or(0);
        if here as f64 > factor * around as f64 + slack as f64 {
            bad.push((b, here, around));
        }
    }
    bad
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: f64, hz: f64, frames: usize, t0: f64) -> Vec<i16> {
        let mut v = Vec::new();
        for i in 0..frames {
            let t = t0 + i as f64 / rate;
            let s = (10000.0 * (2.0 * std::f64::consts::PI * hz * t).sin()).round() as i16;
            v.extend_from_slice(&[s, -s]);
        }
        v
    }

    #[test]
    fn wav_header_and_round_trip() {
        let samples = vec![1, -1, 32767, -32768, 0, 5];
        let bytes = wav_bytes(32006, &samples);
        assert_eq!(bytes.len(), 44 + 12);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 36 + 12);
        assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().unwrap()), 2, "stereo");
        assert_eq!(u32::from_le_bytes(bytes[28..32].try_into().unwrap()), 32006 * 4);
        assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 16, "16-bit");
        assert_eq!(read_wav(&bytes), Some((32006, samples)));
    }

    #[test]
    fn one_rate_is_written_untouched() {
        let mut sink = AudioSink::new();
        let rate = 48_681_812.0 / 1521.0;
        for i in 0..100 {
            sink.push(rate, [i, -i], false);
        }
        let (r, s) = sink.wav_data();
        assert_eq!(r, 32006);
        assert_eq!(s, sink.all_samples());
        assert_eq!(s.len(), 200);
        assert!((sink.duration() - 100.0 / rate).abs() < 1e-12);
    }

    #[test]
    fn gaps_are_counted() {
        let mut sink = AudioSink::new();
        for g in [false, true, true, false, true] {
            sink.push(32000.0, [0, 0], g);
        }
        assert_eq!(sink.gap_frames, 3);
        assert_eq!(sink.gaps, vec![(1, 2), (4, 1)]);
    }

    #[test]
    fn resample_keeps_a_constant_constant_and_the_duration() {
        let segs = vec![
            Segment { rate: 32000.0, samples: [1000i16, -1000].repeat(3200) }, // 0.1 s
            Segment { rate: 22050.0, samples: [1000i16, -1000].repeat(2205) }, // 0.1 s
        ];
        let out = resample(&segs, 48000);
        assert_eq!(out.len() / 2, 9600, "0.2 s at 48 kHz");
        assert!(out.chunks(2).all(|f| f == [1000, -1000]));
    }

    #[test]
    fn resample_a_sine_matches_the_true_sine() {
        // 440 Hz at 32 kHz for 0.05 s, then at 24 kHz for 0.05 s, continuing the same wave.
        let mut a = sine(32000.0, 440.0, 1600, 0.0);
        let b = sine(24000.0, 440.0, 1200, 0.05);
        let segs = vec![Segment { rate: 32000.0, samples: std::mem::take(&mut a) }, Segment { rate: 24000.0, samples: b }];
        let out = resample(&segs, 48000);
        assert_eq!(out.len() / 2, 4800);
        let want = sine(48000.0, 440.0, 4800, 0.0);
        // (The last 2 output frames come after the last input frame, where it holds; skip them.)
        let n = out.len() - 4;
        let worst = out[..n].iter().zip(&want).map(|(x, y)| (*x as i32 - *y as i32).abs()).max().unwrap();
        // Linear interpolation's worst error is A * (2*pi*f/rate)^2 / 8: for 440 Hz at
        // 24 kHz and A = 10000 that's 16.6, plus 1 for rounding.
        assert!(worst <= 18, "worst error {worst}");
    }

    #[test]
    fn mixed_rates_write_48k() {
        let mut sink = AudioSink::new();
        for _ in 0..320 {
            sink.push(32000.0, [7, 7], false);
        }
        for _ in 0..441 {
            sink.push(44100.0, [7, 7], false);
        }
        let (r, s) = sink.wav_data();
        assert_eq!(r, 48000);
        assert_eq!(s.len() / 2, 960, "0.02 s at 48 kHz");
    }

    #[test]
    fn analysis_and_click_finder() {
        let mut s = sine(32000.0, 300.0, 3200, 0.0);
        let st = analyze(&s);
        assert_eq!(st.peak, 10000);
        assert!((st.rms - 10000.0 / 2f64.sqrt()).abs() < 20.0);
        // the biggest step of a 300 Hz sine at amplitude 10000 is 10000 * 2*pi*300/32000 ≈ 589
        assert!((585..=590).contains(&st.max_jump), "{}", st.max_jump);
        assert!(boundary_clicks(&s, &[500, 1000, 1500], 32, 2.0, 100).is_empty());
        // Put a click (half a buffer of silence) at frame 1000.
        for v in &mut s[2000..2200] {
            *v = 0;
        }
        let clicks = boundary_clicks(&s, &[500, 1000, 1500], 32, 2.0, 100);
        assert_eq!(clicks.len(), 1);
        assert_eq!(clicks[0].0, 1000);
    }
}
