//! Played-note view: shows what the guitar is sounding right now.
//!
//! * Single notes: YIN pitch (same algorithm as the tuner) -> note name, plus every
//!   fretboard position that produces that exact pitch in the selected tuning.
//! * Chords: a small multi-pitch estimator (FFT peak picking + harmonic salience with
//!   iterative cancellation) -> pitch classes -> chord name (major / minor / power,
//!   with slash bass), e.g. `C`, `Am`, `E5`, `C/E`.
//!
//! Everything here runs on the UI thread. The audio thread only pushes dry input
//! samples into the existing lock-free tuner ring buffer.

use std::sync::Arc;

use rustfft::num_complex::Complex32;
use rustfft::{Fft, FftPlanner};
use serde::{Deserialize, Serialize};

use crate::dsp::tuner::detect_pitch_yin;

/// Highest fret drawn and searched on the fretboard.
pub const MAX_FRET: u8 = 22;

/// Pitch-class names (sharps), index 0 = C.
pub const PITCH_CLASS_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

/// Analysis length for chords is the next power of two above this duration.
/// ~170 ms gives 5.9 Hz bins at 48 kHz (enough to separate low-register chord tones).
const CHORD_WINDOW_SECS: f32 = 0.17;
/// Analysis length for single-note YIN (same as the tuner: 2048 samples at 48 kHz).
const YIN_WINDOW_SECS: f32 = 0.0427;
/// Largest window we ever keep (16384 samples covers 96 kHz input).
const MAX_WINDOW: usize = 16_384;

/// RMS below this (about -50 dBFS) is treated as silence.
const SILENCE_RMS: f32 = 0.003;
/// Number of identical consecutive analyses required before the display changes.
const STABLE_FRAMES: u32 = 3;
/// Number of silent analyses before a held result is cleared (~0.6 s at 45 ms cadence).
const HOLD_FRAMES: u32 = 14;

// ---------------------------------------------------------------------------
// Tuning & fretboard
// ---------------------------------------------------------------------------

/// Common guitar tunings for the fretboard view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TuningPreset {
    #[default]
    Standard,
    HalfStepDown,
    DropD,
    WholeStepDown,
    DropC,
}

impl TuningPreset {
    pub const ALL: [Self; 5] = [
        Self::Standard,
        Self::HalfStepDown,
        Self::DropD,
        Self::WholeStepDown,
        Self::DropC,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "Standard (E A D G B E)",
            Self::HalfStepDown => "Half-step down (Eb)",
            Self::DropD => "Drop D",
            Self::WholeStepDown => "Whole-step down (D)",
            Self::DropC => "Drop C",
        }
    }

    /// MIDI note of each open string, index 0 = string 1 (highest, thinnest)
    /// through index 5 = string 6 (lowest).
    pub fn open_strings(self) -> [i32; 6] {
        match self {
            Self::Standard => [64, 59, 55, 50, 45, 40],
            Self::HalfStepDown => [63, 58, 54, 49, 44, 39],
            Self::DropD => [64, 59, 55, 50, 45, 38],
            Self::WholeStepDown => [62, 57, 53, 48, 43, 38],
            Self::DropC => [62, 57, 53, 48, 43, 36],
        }
    }
}

/// A position on the fretboard. `string` uses guitarist numbering: 1 = highest string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FretPos {
    pub string: u8,
    pub fret: u8,
}

/// A note the tab says to play now: where to fret it and the pitch it sounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedNote {
    pub pos: FretPos,
    pub midi: i32,
}

/// Every position (fret 0..=`max_fret`) that sounds exactly `midi` in the given tuning.
pub fn fret_candidates(midi: i32, open_strings: &[i32; 6], max_fret: u8) -> Vec<FretPos> {
    open_strings
        .iter()
        .enumerate()
        .filter_map(|(idx, &open)| {
            let fret = midi - open;
            (0..=max_fret as i32).contains(&fret).then_some(FretPos {
                string: idx as u8 + 1,
                fret: fret as u8,
            })
        })
        .collect()
}

/// MIDI note of a fretboard position.
#[cfg(test)]
pub fn fret_midi(pos: FretPos, open_strings: &[i32; 6]) -> i32 {
    open_strings[(pos.string.clamp(1, 6) - 1) as usize] + pos.fret as i32
}

/// Scientific pitch name, e.g. `E2`, `C#4`.
pub fn midi_name(midi: i32) -> String {
    format!(
        "{}{}",
        PITCH_CLASS_NAMES[midi.rem_euclid(12) as usize],
        midi.div_euclid(12) - 1
    )
}

fn midi_to_hz(midi: f32) -> f32 {
    440.0 * 2.0_f32.powf((midi - 69.0) / 12.0)
}

// ---------------------------------------------------------------------------
// Chords
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChordQuality {
    Major,
    Minor,
    Power,
}

impl ChordQuality {
    /// Templates tried in order: (quality, chord tones, fifth omitted?).
    const TEMPLATES: [(Self, &'static [u8], bool); 5] = [
        (Self::Major, &[0, 4, 7], false),
        (Self::Minor, &[0, 3, 7], false),
        (Self::Power, &[0, 7], false),
        (Self::Major, &[0, 4], true),
        (Self::Minor, &[0, 3], true),
    ];

    fn suffix(self) -> &'static str {
        match self {
            Self::Major => "",
            Self::Minor => "m",
            Self::Power => "5",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChordGuess {
    pub root_pc: u8,
    pub quality: ChordQuality,
    pub bass_pc: u8,
}

impl ChordGuess {
    /// Display name, with slash bass when the lowest note is not the root (`C/E`).
    pub fn name(&self) -> String {
        let root = PITCH_CLASS_NAMES[self.root_pc as usize % 12];
        let base = format!("{root}{}", self.quality.suffix());
        if self.bass_pc != self.root_pc {
            format!("{base}/{}", PITCH_CLASS_NAMES[self.bass_pc as usize % 12])
        } else {
            base
        }
    }
}

/// Picks the best major / minor / power-chord template for the weighted pitch classes.
/// `weights[pc]` must be normalized to a max of 1.0. Returns `None` when no template
/// fully explains the sounding pitch classes.
///
/// `bass_pc` is the pitch class of the lowest clearly-sounding note, if any.
/// `allow_no_fifth` enables root + third templates (used when the root is doubled,
/// e.g. `E2 E3 G3`), so a strummed chord whose fifth is faint still gets a name.
pub fn match_chord(
    weights: &[f32; 12],
    bass_pc: Option<u8>,
    allow_no_fifth: bool,
) -> Option<ChordGuess> {
    let present: Vec<u8> = (0..12u8).filter(|&pc| weights[pc as usize] > 0.0).collect();
    if present.len() < 2 {
        return None;
    }

    let mut best: Option<(f32, ChordGuess)> = None;
    for root in 0..12u8 {
        for (quality, intervals, no_fifth) in ChordQuality::TEMPLATES {
            if no_fifth && !allow_no_fifth {
                continue;
            }
            let tones: Vec<u8> = intervals.iter().map(|i| (root + i) % 12).collect();
            // Every template tone must be sounding.
            if tones.iter().any(|&t| weights[t as usize] <= 0.0) {
                continue;
            }
            let inside: f32 = tones.iter().map(|&t| weights[t as usize]).sum();
            let outside: f32 = present
                .iter()
                .filter(|pc| !tones.contains(pc))
                .map(|&pc| weights[pc as usize])
                .sum();
            // Unexplained tones are only tolerated when faint.
            if outside > 0.35 {
                continue;
            }
            let mut score = inside - 1.5 * outside;
            if bass_pc == Some(root) {
                score += 0.15;
            }
            // Prefer the fuller triad when both a triad and a power chord fit.
            score += 0.05 * tones.len() as f32;
            if no_fifth {
                score -= 0.2;
            }
            // Slash bass only for real chords with a clearly sounding bass tone.
            let slash = bass_pc.filter(|b| quality != ChordQuality::Power && tones.contains(b));
            let guess = ChordGuess {
                root_pc: root,
                quality,
                bass_pc: slash.unwrap_or(root),
            };
            if best.is_none_or(|(s, _)| score > s) {
                best = Some((score, guess));
            }
        }
    }
    best.map(|(_, g)| g)
}

// ---------------------------------------------------------------------------
// Multi-pitch estimation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct Peak {
    freq: f32,
    amp: f32,
}

/// Detected pitch with its relative strength.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PitchEstimate {
    pub midi: i32,
    pub salience: f32,
}

const MAX_PEAKS: usize = 48;
const HARMONICS: usize = 10;
const MAX_POLYPHONY: usize = 6;

fn pick_peaks(mags: &[f32], sample_rate: u32, fft_len: usize, out: &mut Vec<Peak>) {
    out.clear();
    let bin_hz = sample_rate as f32 / fft_len as f32;
    let lo = ((60.0 / bin_hz) as usize).max(2);
    let hi = ((4_000.0 / bin_hz) as usize).min(mags.len() - 2);
    if lo >= hi {
        return;
    }
    let max_mag = mags[lo..=hi].iter().copied().fold(0.0_f32, f32::max);
    if max_mag <= 0.0 {
        return;
    }
    let floor = max_mag * 0.02; // ~ -34 dB below the strongest partial
    for k in lo..=hi {
        let b = mags[k];
        if b < floor || b < mags[k - 1] || b < mags[k + 1] {
            continue;
        }
        // Parabolic interpolation on log magnitude for sub-bin frequency.
        let (la, lb, lc) = (
            (mags[k - 1] + 1e-12).ln(),
            (b + 1e-12).ln(),
            (mags[k + 1] + 1e-12).ln(),
        );
        let denom = la - 2.0 * lb + lc;
        let p = if denom.abs() > 1e-9 {
            (0.5 * (la - lc) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        out.push(Peak {
            freq: (k as f32 + p) * bin_hz,
            amp: b,
        });
    }
    if out.len() > MAX_PEAKS {
        out.sort_by(|a, b| b.amp.total_cmp(&a.amp));
        out.truncate(MAX_PEAKS);
    }
}

/// Index of the strongest remaining peak within ~45 cents of `freq`.
fn peak_near(peaks: &[Peak], remaining: &[f32], freq: f32) -> Option<usize> {
    const TOL_OCT: f32 = 0.0375; // 45 cents
    let mut best: Option<usize> = None;
    for (i, p) in peaks.iter().enumerate() {
        if (p.freq / freq).log2().abs() <= TOL_OCT
            && remaining[i] > 0.0
            && best.is_none_or(|b| remaining[i] > remaining[b])
        {
            best = Some(i);
        }
    }
    best
}

/// Estimates the sounding pitches in a magnitude spectrum.
/// `midi_range` limits candidates to what the guitar can actually play.
fn estimate_pitches(
    peaks: &[Peak],
    midi_range: std::ops::RangeInclusive<i32>,
) -> Vec<PitchEstimate> {
    let mut remaining: Vec<f32> = peaks.iter().map(|p| p.amp).collect();
    let global_max = remaining.iter().copied().fold(0.0_f32, f32::max);
    let mut found: Vec<PitchEstimate> = Vec::new();
    let mut first_salience = 0.0_f32;

    for _ in 0..MAX_POLYPHONY {
        let current_max = remaining.iter().copied().fold(0.0_f32, f32::max);
        let mut best: Option<(f32, i32, [Option<usize>; HARMONICS])> = None;

        for midi in midi_range.clone() {
            if found.iter().any(|f| f.midi == midi) {
                continue;
            }
            let f0 = midi_to_hz(midi as f32);
            let mut idx = [None; HARMONICS];
            for (h, slot) in idx.iter_mut().enumerate() {
                *slot = peak_near(peaks, &remaining, f0 * (h + 1) as f32);
            }
            // The fundamental (or, for low strings, the octave) must be clearly present.
            let a1 = idx[0].map_or(0.0, |i| remaining[i]);
            let a2 = idx[1].map_or(0.0, |i| remaining[i]);
            if a1 < 0.08 * current_max && !(midi < 52 && a1 > 0.0 && a2 > 0.25 * current_max) {
                continue;
            }
            let salience: f32 = idx
                .iter()
                .enumerate()
                .filter_map(|(h, i)| i.map(|i| remaining[i] / ((h + 1) as f32).sqrt()))
                .sum();
            if best.is_none_or(|(s, _, _)| salience > s) {
                best = Some((salience, midi, idx));
            }
        }

        let Some((salience, midi, idx)) = best else {
            break;
        };
        if found.is_empty() {
            first_salience = salience;
        } else if salience < 0.15 * first_salience {
            break;
        }
        found.push(PitchEstimate { midi, salience });

        // Cancel this note's partials using a spectral-smoothness estimate, so that
        // strong partials shared with other chord tones are only partly removed.
        let amps: Vec<f32> = idx
            .iter()
            .map(|i| i.map_or(0.0, |i| remaining[i]))
            .collect();
        for h in 0..HARMONICS {
            let Some(i) = idx[h] else { continue };
            let prev = if h > 0 { amps[h - 1] } else { amps[h] };
            let next = if h + 1 < HARMONICS {
                amps[h + 1]
            } else {
                amps[h]
            };
            let smooth = (prev + amps[h] + next) / 3.0;
            let cancel = if h == 0 {
                amps[h]
            } else {
                amps[h].min(smooth * 1.1)
            };
            remaining[i] = (remaining[i] - cancel).max(0.0);
        }

        if remaining.iter().copied().fold(0.0_f32, f32::max) < 0.04 * global_max {
            break;
        }
    }

    found.sort_by_key(|f| f.midi);
    found
}

// ---------------------------------------------------------------------------
// Result types
// ---------------------------------------------------------------------------

/// What the guitar is sounding.
#[derive(Debug, Clone, PartialEq)]
pub enum PlayedSound {
    Silence,
    /// One pitch (octave doublings collapse into this too).
    Note {
        midi: i32,
        cents: f32,
        frequency_hz: f32,
    },
    /// Several pitches that form a recognised chord.
    Chord {
        chord: ChordGuess,
        notes: Vec<i32>,
    },
    /// Several pitches that don't form a major / minor / power chord.
    Notes {
        notes: Vec<i32>,
    },
}

impl PlayedSound {
    /// Big label for the display (`E2`, `Am`, `C/E`, `C4 + E4`).
    pub fn label(&self) -> String {
        match self {
            Self::Silence => "--".to_string(),
            Self::Note { midi, .. } => midi_name(*midi),
            Self::Chord { chord, .. } => chord.name(),
            Self::Notes { notes } => notes
                .iter()
                .map(|&m| midi_name(m))
                .collect::<Vec<_>>()
                .join(" + "),
        }
    }

    /// The individual pitches that are sounding (MIDI).
    pub fn pitches(&self) -> Vec<i32> {
        match self {
            Self::Silence => Vec::new(),
            Self::Note { midi, .. } => vec![*midi],
            Self::Chord { notes, .. } | Self::Notes { notes } => notes.clone(),
        }
    }

    /// Identity used for display debouncing (ignores cents jitter).
    fn key(&self) -> String {
        match self {
            Self::Silence => String::new(),
            Self::Note { midi, .. } => format!("n{midi}"),
            Self::Chord { chord, .. } => format!("c{}", chord.name()),
            Self::Notes { notes } => format!("m{notes:?}"),
        }
    }
}

/// Classifies estimated pitches into a note, a chord, or a loose set of notes.
pub fn classify_pitches(pitches: &[PitchEstimate]) -> PlayedSound {
    let Some(lowest) = pitches.iter().map(|p| p.midi).min() else {
        return PlayedSound::Silence;
    };
    let mut weights = [0.0_f32; 12];
    for p in pitches {
        weights[p.midi.rem_euclid(12) as usize] += p.salience;
    }
    let max_w = weights.iter().copied().fold(0.0_f32, f32::max);
    if max_w <= 0.0 {
        return PlayedSound::Silence;
    }
    for w in weights.iter_mut() {
        *w /= max_w;
        if *w < 0.08 {
            *w = 0.0;
        }
    }
    let kept: Vec<i32> = pitches
        .iter()
        .map(|p| p.midi)
        .filter(|m| weights[m.rem_euclid(12) as usize] > 0.0)
        .collect();
    let distinct_pcs = weights.iter().filter(|&&w| w > 0.0).count();
    if distinct_pcs <= 1 {
        return PlayedSound::Note {
            midi: lowest,
            cents: 0.0,
            frequency_hz: midi_to_hz(lowest as f32),
        };
    }
    // Bass = lowest note that is clearly sounding (weak low partials are often
    // mis-estimates, and a wrong slash bass is worse than none).
    let max_sal = pitches.iter().map(|p| p.salience).fold(0.0_f32, f32::max);
    let bass_pc = pitches
        .iter()
        .filter(|p| p.salience >= 0.35 * max_sal)
        .map(|p| p.midi)
        .min()
        .filter(|&m| m == lowest)
        .map(|m| m.rem_euclid(12) as u8);
    let allow_no_fifth = kept.len() >= 3;
    match match_chord(&weights, bass_pc, allow_no_fifth) {
        Some(chord) => PlayedSound::Chord { chord, notes: kept },
        None => PlayedSound::Notes { notes: kept },
    }
}

// ---------------------------------------------------------------------------
// Stateful analyzer (UI thread)
// ---------------------------------------------------------------------------

/// Collects dry input and produces a debounced [`PlayedSound`].
pub struct NoteViewAnalyzer {
    ring: Vec<f32>,
    write_pos: usize,
    filled: usize,
    linear: Vec<f32>,
    yin_scratch: Vec<f32>,
    fft_len: usize,
    fft_rate: u32,
    fft: Option<Arc<dyn Fft<f32>>>,
    fft_buf: Vec<Complex32>,
    fft_scratch: Vec<Complex32>,
    window: Vec<f32>,
    mags: Vec<f32>,
    peaks: Vec<Peak>,
    shown: PlayedSound,
    candidate_key: String,
    candidate_count: u32,
    silent_frames: u32,
}

impl Default for NoteViewAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

impl NoteViewAnalyzer {
    pub fn new() -> Self {
        Self {
            ring: vec![0.0; MAX_WINDOW],
            write_pos: 0,
            filled: 0,
            linear: vec![0.0; MAX_WINDOW],
            yin_scratch: vec![0.0; MAX_WINDOW / 2],
            fft_len: 0,
            fft_rate: 0,
            fft: None,
            fft_buf: Vec::new(),
            fft_scratch: Vec::new(),
            window: Vec::new(),
            mags: Vec::new(),
            peaks: Vec::with_capacity(MAX_PEAKS * 4),
            shown: PlayedSound::Silence,
            candidate_key: String::new(),
            candidate_count: 0,
            silent_frames: 0,
        }
    }

    pub fn clear(&mut self) {
        self.ring.fill(0.0);
        self.write_pos = 0;
        self.filled = 0;
        self.shown = PlayedSound::Silence;
        self.candidate_key.clear();
        self.candidate_count = 0;
        self.silent_frames = 0;
    }

    pub fn push_samples(&mut self, samples: &[f32]) {
        for &s in samples {
            self.ring[self.write_pos] = if s.is_finite() { s } else { 0.0 };
            self.write_pos = (self.write_pos + 1) % MAX_WINDOW;
        }
        self.filled = (self.filled + samples.len()).min(MAX_WINDOW);
    }

    /// Latest debounced result.
    pub fn current(&self) -> &PlayedSound {
        &self.shown
    }

    /// Runs one analysis step (call every ~45 ms) and returns the debounced result.
    pub fn analyze(&mut self, sample_rate: u32, open_strings: &[i32; 6]) -> &PlayedSound {
        let raw = self.analyze_raw(sample_rate, open_strings);
        self.debounce(raw);
        &self.shown
    }

    fn debounce(&mut self, raw: PlayedSound) {
        if raw == PlayedSound::Silence {
            self.silent_frames += 1;
            self.candidate_count = 0;
            self.candidate_key.clear();
            if self.silent_frames >= HOLD_FRAMES {
                self.shown = PlayedSound::Silence;
            }
            return;
        }
        self.silent_frames = 0;
        let key = raw.key();
        if key == self.shown.key() {
            // Same result: refresh details such as cents without waiting.
            self.shown = raw;
            return;
        }
        if key == self.candidate_key {
            self.candidate_count += 1;
        } else {
            self.candidate_key = key;
            self.candidate_count = 1;
        }
        if self.candidate_count >= STABLE_FRAMES || self.shown == PlayedSound::Silence {
            self.shown = raw;
            self.candidate_count = 0;
            self.candidate_key.clear();
        }
    }

    fn ensure_fft(&mut self, sample_rate: u32) {
        let want = ((sample_rate as f32 * CHORD_WINDOW_SECS) as usize)
            .next_power_of_two()
            .clamp(2048, MAX_WINDOW);
        if self.fft.is_some() && self.fft_len == want && self.fft_rate == sample_rate {
            return;
        }
        let fft = FftPlanner::<f32>::new().plan_fft_forward(want);
        self.fft_scratch = vec![Complex32::new(0.0, 0.0); fft.get_inplace_scratch_len()];
        self.fft = Some(fft);
        self.fft_len = want;
        self.fft_rate = sample_rate;
        self.fft_buf = vec![Complex32::new(0.0, 0.0); want];
        self.mags = vec![0.0; want / 2];
        self.window = (0..want)
            .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (want - 1) as f32).cos())
            .collect();
    }

    /// Un-debounced analysis of the latest window.
    pub fn analyze_raw(&mut self, sample_rate: u32, open_strings: &[i32; 6]) -> PlayedSound {
        if sample_rate < 8_000 {
            return PlayedSound::Silence;
        }
        self.ensure_fft(sample_rate);
        let n = self.fft_len;
        if self.filled < n {
            return PlayedSound::Silence;
        }

        // Linearize the newest `n` samples.
        let start = (self.write_pos + MAX_WINDOW - n) % MAX_WINDOW;
        for i in 0..n {
            self.linear[i] = self.ring[(start + i) % MAX_WINDOW];
        }
        analyze_block(
            &self.linear[..n],
            sample_rate,
            open_strings,
            BlockScratch {
                fft: self.fft.as_ref().expect("fft planned"),
                fft_buf: &mut self.fft_buf,
                fft_scratch: &mut self.fft_scratch,
                window: &self.window,
                mags: &mut self.mags,
                peaks: &mut self.peaks,
                yin_scratch: &mut self.yin_scratch,
            },
        )
    }
}

struct BlockScratch<'a> {
    fft: &'a Arc<dyn Fft<f32>>,
    fft_buf: &'a mut Vec<Complex32>,
    fft_scratch: &'a mut Vec<Complex32>,
    window: &'a [f32],
    mags: &'a mut Vec<f32>,
    peaks: &'a mut Vec<Peak>,
    yin_scratch: &'a mut Vec<f32>,
}

fn analyze_block(
    block: &[f32],
    sample_rate: u32,
    open_strings: &[i32; 6],
    s: BlockScratch<'_>,
) -> PlayedSound {
    let n = block.len();
    // Judge loudness on the newest ~50 ms so released notes clear quickly.
    let recent = &block[n - (n / 4).max(1)..];
    let rms = (recent.iter().map(|x| x * x).sum::<f32>() / recent.len() as f32).sqrt();
    if rms < SILENCE_RMS {
        return PlayedSound::Silence;
    }

    // Spectrum of the whole (Hann-windowed) block.
    for ((dst, &x), &w) in s.fft_buf.iter_mut().zip(block).zip(s.window) {
        *dst = Complex32::new(x * w, 0.0);
    }
    s.fft.process_with_scratch(s.fft_buf, s.fft_scratch);
    for (m, c) in s.mags.iter_mut().zip(s.fft_buf.iter()) {
        *m = c.norm();
    }
    pick_peaks(s.mags, sample_rate, n, s.peaks);

    let lowest = open_strings.iter().copied().min().unwrap_or(40);
    let highest = open_strings.iter().copied().max().unwrap_or(64) + MAX_FRET as i32;
    let pitches = estimate_pitches(s.peaks, lowest..=highest);
    let sound = classify_pitches(&pitches);

    // For single notes, refine with YIN on the newest short window (sharper timing,
    // cent accuracy, reliable octave).
    if let PlayedSound::Note { midi, .. } = sound {
        let yin_len = ((sample_rate as f32 * YIN_WINDOW_SECS) as usize)
            .next_power_of_two()
            .min(n);
        if let Some(r) = detect_pitch_yin(&block[n - yin_len..], sample_rate, s.yin_scratch)
            && r.confidence > 0.8
            && (r.midi_note - midi).rem_euclid(12) == 0
            && (lowest..=highest).contains(&r.midi_note)
        {
            return PlayedSound::Note {
                midi: r.midi_note,
                cents: r.cents,
                frequency_hz: r.frequency_hz,
            };
        }
    }
    sound
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 48_000;
    const STD: [i32; 6] = [64, 59, 55, 50, 45, 40];

    /// Plucked-string-like tone: decaying partials with a guitar-ish spectrum.
    fn pluck(midi: i32, len: usize, gain: f32) -> Vec<f32> {
        let f0 = midi_to_hz(midi as f32);
        let partials = [1.0, 0.8, 0.5, 0.45, 0.3, 0.2, 0.15, 0.1];
        (0..len)
            .map(|i| {
                let t = i as f32 / SR as f32;
                let env = (-t * 2.0).exp();
                partials
                    .iter()
                    .enumerate()
                    .map(|(h, a)| {
                        a * (2.0 * std::f32::consts::PI * f0 * (h + 1) as f32 * t + h as f32 * 0.7)
                            .sin()
                    })
                    .sum::<f32>()
                    * env
                    * gain
            })
            .collect()
    }

    fn strum(midis: &[i32]) -> Vec<f32> {
        let len = 16_384;
        let mut out = vec![0.0_f32; len];
        for &m in midis {
            for (o, s) in out.iter_mut().zip(pluck(m, len, 0.05)) {
                *o += s;
            }
        }
        out
    }

    fn analyze(samples: &[f32]) -> PlayedSound {
        let mut a = NoteViewAnalyzer::new();
        a.push_samples(samples);
        a.analyze_raw(SR, &STD)
    }

    #[test]
    fn fret_candidates_for_e4_in_standard_tuning() {
        let c = fret_candidates(64, &STD, MAX_FRET);
        let got: Vec<(u8, u8)> = c.iter().map(|p| (p.string, p.fret)).collect();
        assert_eq!(got, vec![(1, 0), (2, 5), (3, 9), (4, 14), (5, 19)]);
        for p in c {
            assert_eq!(fret_midi(p, &STD), 64);
        }
        assert!(fret_candidates(39, &STD, MAX_FRET).is_empty());
        assert_eq!(
            fret_candidates(39, &TuningPreset::HalfStepDown.open_strings(), MAX_FRET),
            vec![FretPos { string: 6, fret: 0 }]
        );
    }

    #[test]
    fn names() {
        assert_eq!(midi_name(40), "E2");
        assert_eq!(midi_name(61), "C#4");
        let c = ChordGuess {
            root_pc: 0,
            quality: ChordQuality::Major,
            bass_pc: 4,
        };
        assert_eq!(c.name(), "C/E");
    }

    #[test]
    fn single_low_e_is_a_note_not_a_chord() {
        match analyze(&strum(&[40])) {
            PlayedSound::Note { midi, cents, .. } => {
                assert_eq!(midi, 40);
                assert!(cents.abs() < 5.0, "cents {cents}");
            }
            other => panic!("expected E2 note, got {other:?}"),
        }
    }

    #[test]
    fn single_high_notes() {
        for midi in [52, 57, 64, 69, 76, 81] {
            match analyze(&strum(&[midi])) {
                PlayedSound::Note { midi: m, .. } => assert_eq!(m, midi, "{}", midi_name(midi)),
                other => panic!("expected {} got {other:?}", midi_name(midi)),
            }
        }
    }

    #[test]
    fn open_chords() {
        let cases: &[(&[i32], &str)] = &[
            (&[48, 52, 55, 60, 64], "C"),      // open C: C3 E3 G3 C4 E4
            (&[45, 52, 57, 60, 64], "Am"),     // open Am: A2 E3 A3 C4 E4
            (&[40, 47, 52, 55, 59, 64], "Em"), // open Em
            (&[43, 47, 50, 55, 59, 67], "G"),  // open G: G2 B2 D3 G3 B3 G4
            (&[50, 57, 62, 66], "D"),          // open D: D3 A3 D4 F#4
            (&[40, 47, 52], "E5"),             // power chord E5
            (&[45, 52, 57], "A5"),             // power chord A5
            (&[40, 48, 55, 60, 64], "C/E"),    // C with E in the bass
        ];
        for (notes, want) in cases {
            let got = analyze(&strum(notes));
            assert_eq!(got.label(), *want, "notes {notes:?} -> {got:?}");
        }
    }

    #[test]
    fn silence_and_debounce() {
        let mut a = NoteViewAnalyzer::new();
        a.push_samples(&vec![0.0; 16_384]);
        assert_eq!(*a.analyze(SR, &STD), PlayedSound::Silence);

        // First non-silent result shows immediately.
        a.push_samples(&strum(&[45, 52, 57, 60, 64]));
        assert_eq!(a.analyze(SR, &STD).label(), "Am");

        // A different chord needs STABLE_FRAMES consistent frames.
        a.push_samples(&strum(&[48, 52, 55, 60, 64]));
        assert_eq!(a.analyze(SR, &STD).label(), "Am");
        a.analyze(SR, &STD);
        assert_eq!(a.analyze(SR, &STD).label(), "C");

        // Silence is held briefly, then cleared.
        a.push_samples(&vec![0.0; 16_384]);
        assert_eq!(a.analyze(SR, &STD).label(), "C");
        for _ in 0..HOLD_FRAMES {
            a.analyze(SR, &STD);
        }
        assert_eq!(*a.current(), PlayedSound::Silence);
    }

    #[test]
    fn works_at_44100_and_96000() {
        for sr in [44_100, 96_000] {
            let f0 = midi_to_hz(57.0);
            let tone: Vec<f32> = (0..16_384)
                .map(|i| 0.2 * (2.0 * std::f32::consts::PI * f0 * i as f32 / sr as f32).sin())
                .collect();
            let mut a = NoteViewAnalyzer::new();
            a.push_samples(&tone);
            assert_eq!(a.analyze_raw(sr, &STD).label(), "A3", "sr {sr}");
        }
    }
}
