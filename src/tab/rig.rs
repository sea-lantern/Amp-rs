//! Plays tabs through the guitar's own rig: renders the clean synthesized guitar of a tab
//! through a second instance of the DSP chain with the current settings.
//!
//! Rendering happens ahead of playback on background threads, so it never competes with the
//! real-time audio callback.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::dsp::processor::{DspParams, Processor, ProcessorConfig};

/// Rate of all audio exchanged with the player window (the usual rate of NAM models).
pub const SAMPLE_RATE: u32 = 48_000;

/// Level the clean guitar is brought to, as a guitar plugged into the interface would be.
const DI_PEAK_DB: f32 = -9.0;
/// Attenuation while passing between and out of processors, to stay clear of their limiters.
const HEADROOM_DB: f32 = 30.0;
/// Highest peak of a rendered track.
const MAX_PEAK: f32 = 0.98;

const BLOCK: usize = 4096;

/// Which parts of the guitar's rig a tab is played through. A part that is switched off in
/// the rig itself stays off.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabRigConfig {
    pub enabled: bool,
    pub gate: bool,
    pub pedals: bool,
    pub amp: bool,
    pub eq: bool,
    pub cab: bool,
    pub delay: bool,
    pub reverb: bool,
}

impl Default for TabRigConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            gate: true,
            pedals: true,
            amp: true,
            eq: true,
            cab: true,
            delay: true,
            reverb: true,
        }
    }
}

/// State of the rig switches in the player window.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RigStatus {
    pub enabled: bool,
    pub parts: Vec<RigPart>,
    /// Percentage of a render in progress.
    pub progress: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RigPart {
    pub name: PartName,
    /// Chosen for tabs.
    pub used: bool,
    /// On, and loaded, in the rig itself.
    pub in_rig: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PartName {
    Gate,
    Pedals,
    Amp,
    Eq,
    Cab,
    Delay,
    Reverb,
}

impl PartName {
    /// In the order of the signal.
    pub const ALL: [Self; 7] = [
        Self::Gate,
        Self::Pedals,
        Self::Amp,
        Self::Eq,
        Self::Cab,
        Self::Delay,
        Self::Reverb,
    ];
}

impl TabRigConfig {
    pub fn part(&mut self, name: PartName) -> &mut bool {
        match name {
            PartName::Gate => &mut self.gate,
            PartName::Pedals => &mut self.pedals,
            PartName::Amp => &mut self.amp,
            PartName::Eq => &mut self.eq,
            PartName::Cab => &mut self.cab,
            PartName::Delay => &mut self.delay,
            PartName::Reverb => &mut self.reverb,
        }
    }

    pub fn status(
        mut self,
        config: &ProcessorConfig,
        params: &DspParams,
        progress: Option<f32>,
    ) -> RigStatus {
        let in_rig = |name| match name {
            PartName::Gate => params.gate.enabled,
            PartName::Pedals => config
                .pedal_paths
                .iter()
                .zip(&params.pedals)
                .any(|(path, pedal)| path.is_some() && pedal.enabled),
            PartName::Amp => config.nam_path.is_some() && !params.amp_bypass,
            PartName::Eq => params.eq.enabled,
            PartName::Cab => config.ir_path.is_some() && !params.ir_bypass,
            PartName::Delay => params.delay.enabled,
            PartName::Reverb => params.reverb.enabled,
        };
        RigStatus {
            enabled: self.enabled,
            parts: PartName::ALL
                .into_iter()
                .map(|name| RigPart {
                    name,
                    used: *self.part(name),
                    in_rig: in_rig(name),
                })
                .collect(),
            progress: progress.map(|p| (p * 100.0) as u8),
        }
    }
}

/// Everything that decides how a rendered tab sounds.
#[derive(Debug, Clone, PartialEq)]
pub struct Rig {
    config: ProcessorConfig,
    params: DspParams,
}

impl Rig {
    /// The guitar's current rig, reduced to the parts chosen for tabs.
    pub fn new(config: &ProcessorConfig, params: &DspParams, parts: &TabRigConfig) -> Self {
        let mut config = config.clone();
        let mut params = *params;
        params.gate.enabled &= parts.gate;
        for (path, pedal) in config.pedal_paths.iter_mut().zip(&mut params.pedals) {
            pedal.enabled &= parts.pedals;
            if !pedal.enabled || path.is_none() {
                *path = None;
                *pedal = Default::default();
            }
        }
        if !parts.amp || params.amp_bypass {
            config.nam_path = None;
        }
        params.amp_bypass = false;
        params.eq.enabled &= parts.eq;
        if !parts.cab || params.ir_bypass {
            config.ir_path = None;
        }
        params.ir_bypass = false;
        params.delay.enabled &= parts.delay;
        params.reverb.enabled &= parts.reverb;
        // The volume of a tab has its own control.
        params.output_volume_db = 0.0;
        // Settings of parts that are off make no difference.
        if !params.gate.enabled {
            params.gate = Default::default();
        }
        if !params.eq.enabled {
            params.eq = Default::default();
        }
        if !params.delay.enabled {
            params.delay = Default::default();
        }
        if !params.reverb.enabled {
            params.reverb = Default::default();
        }
        Self { config, params }
    }

    /// Input gain, gate, pedals and amp: the slow part.
    fn front(&self) -> Self {
        let mut front = self.clone();
        front.config.ir_path = None;
        front.params.eq = Default::default();
        front.params.delay = Default::default();
        front.params.reverb = Default::default();
        front
    }

    /// EQ, cabinet, delay and reverb.
    fn back(&self) -> Self {
        let mut back = self.clone();
        back.config.pedal_paths = Default::default();
        back.config.nam_path = None;
        back.params.input_gain_db = 0.0;
        back.params.gate = Default::default();
        back.params.pedals = Default::default();
        back
    }

    /// Runs `input` through this part of the rig. `None` if `cancelled` became true.
    fn process(
        &self,
        input: &[f32],
        gain_db: f32,
        output_db: f32,
        cancelled: &dyn Fn() -> bool,
        progress: &dyn Fn(usize),
    ) -> Result<Option<Vec<f32>>> {
        let mut processor = Processor::build(&self.config, SAMPLE_RATE)?;
        let mut params = self.params;
        params.input_gain_db += gain_db;
        params.output_volume_db = output_db;
        let mut samples = input.to_vec();
        for block in samples.chunks_mut(BLOCK) {
            if cancelled() {
                return Ok(None);
            }
            processor.process_block(block, &params);
            progress(block.len());
        }
        Ok(Some(samples))
    }
}

type Tracks<T> = BTreeMap<usize, Arc<T>>;

/// Audio exchanged with the player window: clean guitars in, rendered guitars out.
#[derive(Default)]
pub struct TabAudio(Mutex<Shared>);

#[derive(Default)]
struct Shared {
    /// Identifies the tab the audio belongs to; counts up with every tab loaded.
    song: u64,
    clean: Tracks<Vec<f32>>,
    version: u64,
    /// 16-bit little-endian samples.
    rendered: Tracks<Vec<u8>>,
}

impl TabAudio {
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Appends 32-bit float samples to a clean guitar track. `false` if they are of no use.
    pub fn add_clean(&self, song: u64, track: usize, bytes: &[u8]) -> bool {
        let mut shared = self.lock();
        let (samples, rest) = bytes.as_chunks::<4>();
        if song < shared.song || !rest.is_empty() {
            return false;
        }
        if song > shared.song {
            *shared = Shared {
                song,
                version: shared.version,
                ..Shared::default()
            };
        }
        let samples = samples.iter().map(|&b| f32::from_le_bytes(b));
        Arc::make_mut(shared.clean.entry(track).or_default()).extend(samples);
        true
    }

    pub fn rendered(&self, version: u64, track: usize) -> Option<Arc<Vec<u8>>> {
        let shared = self.lock();
        (shared.version == version)
            .then(|| shared.rendered.get(&track).cloned())
            .flatten()
    }

    /// Frees everything; a page that was reloaded starts counting songs from 1 again.
    pub fn clear(&self) {
        let mut shared = self.lock();
        *shared = Shared {
            version: shared.version,
            ..Shared::default()
        };
    }
}

/// Output of [`Rig::front`], kept so that changing the EQ or an effect behind the amp does
/// not run the amp again.
struct FrontCache {
    song: u64,
    front: Rig,
    tracks: Tracks<Vec<f32>>,
}

#[derive(Default)]
struct Job {
    /// Counts up to abandon a render in progress.
    latest: AtomicU64,
    done_samples: AtomicU64,
    total_samples: AtomicU64,
    active: AtomicU32,
    cache: Mutex<Option<FrontCache>>,
    results: Mutex<Vec<RenderResult>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderResult {
    /// The tracks can be fetched with [`TabAudio::rendered`].
    Ready {
        song: u64,
        version: u64,
    },
    Failed(String),
}

/// Renders the guitars of the current tab on background threads, one request at a time.
#[derive(Default)]
pub struct RigRenderer {
    audio: Arc<TabAudio>,
    job: Arc<Job>,
}

impl RigRenderer {
    pub fn audio(&self) -> Arc<TabAudio> {
        self.audio.clone()
    }

    /// Starts rendering, abandoning any render in progress.
    pub fn start(&self, song: u64, rig: Rig) {
        let request = self.job.latest.fetch_add(1, Ordering::SeqCst) + 1;
        let (audio, job) = (self.audio.clone(), self.job.clone());
        job.active.fetch_add(1, Ordering::SeqCst);
        let spawned = std::thread::Builder::new()
            .name("amp-rs-tab-rig".to_string())
            .spawn(move || {
                let result = render(&audio, &job, request, song, &rig);
                if let Some(result) = result.unwrap_or_else(|err| {
                    warn!(error = %format!("{err:#}"), "Could not play the tab through the rig");
                    Some(RenderResult::Failed(format!("{err:#}")))
                }) && job.is_latest(request)
                {
                    lock(&job.results).push(result);
                }
                job.active.fetch_sub(1, Ordering::SeqCst);
            });
        if let Err(err) = spawned {
            self.job.active.fetch_sub(1, Ordering::SeqCst);
            lock(&self.job.results).push(RenderResult::Failed(err.to_string()));
        }
    }

    pub fn cancel(&self) {
        self.job.latest.fetch_add(1, Ordering::SeqCst);
    }

    /// Abandons any render and frees the audio of the tab.
    pub fn clear(&self) {
        self.cancel();
        self.audio.clear();
        *lock(&self.job.cache) = None;
        lock(&self.job.results).clear();
    }

    /// Result of the latest request, once.
    pub fn poll(&self) -> Option<RenderResult> {
        lock(&self.job.results).drain(..).next_back()
    }

    /// Progress of the render in progress (0..1).
    pub fn progress(&self) -> Option<f32> {
        if self.job.active.load(Ordering::SeqCst) == 0 {
            return None;
        }
        let total = self.job.total_samples.load(Ordering::Relaxed).max(1);
        let done = self.job.done_samples.load(Ordering::Relaxed);
        Some((done as f32 / total as f32).min(1.0))
    }
}

impl Drop for RigRenderer {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Job {
    fn is_latest(&self, request: u64) -> bool {
        self.latest.load(Ordering::SeqCst) == request
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `Ok(None)` if the request was abandoned or its tab is no longer loaded.
fn render(
    audio: &TabAudio,
    job: &Job,
    request: u64,
    song: u64,
    rig: &Rig,
) -> Result<Option<RenderResult>> {
    let clean: Vec<(usize, Arc<Vec<f32>>)> = {
        let shared = audio.lock();
        if shared.song != song {
            return Ok(None);
        }
        shared.clean.clone().into_iter().collect()
    };
    let front = rig.front();
    let cached = match &*lock(&job.cache) {
        Some(cache) if cache.song == song && cache.front == front => cache.tracks.clone(),
        _ => BTreeMap::new(),
    };

    let samples = |todo: &dyn Fn(usize) -> bool| -> u64 {
        clean
            .iter()
            .filter(|(track, _)| todo(*track))
            .map(|(_, samples)| samples.len() as u64)
            .sum()
    };
    job.done_samples.store(0, Ordering::Relaxed);
    job.total_samples.store(
        samples(&|_| true) + FRONT_WEIGHT * samples(&|track| !cached.contains_key(&track)),
        Ordering::Relaxed,
    );

    // Leave cores free for the real-time audio and the player window.
    let workers = (std::thread::available_parallelism().map_or(1, usize::from) / 2)
        .clamp(1, clean.len().max(1));
    let next = AtomicU64::new(0);
    let fronts = Mutex::new(cached);
    let rendered = Mutex::new(BTreeMap::new());
    let cancelled = || !job.is_latest(request);
    let add_progress = |weight: u64, samples: usize| {
        if !cancelled() {
            job.done_samples
                .fetch_add(weight * samples as u64, Ordering::Relaxed);
        }
    };

    let work = || -> Result<()> {
        while let Some((track, clean)) = clean.get(next.fetch_add(1, Ordering::Relaxed) as usize) {
            let hit = lock(&fronts).get(track).cloned();
            let amped = match hit {
                Some(amped) => amped,
                None => {
                    let gain_db = DI_PEAK_DB - to_db(peak(clean));
                    let Some(amped) =
                        front.process(clean, gain_db, -HEADROOM_DB, &cancelled, &|n| {
                            add_progress(FRONT_WEIGHT, n)
                        })?
                    else {
                        return Ok(());
                    };
                    let amped = Arc::new(amped);
                    lock(&fronts).insert(*track, amped.clone());
                    amped
                }
            };
            let Some(mut wet) =
                rig.back()
                    .process(&amped, HEADROOM_DB, -HEADROOM_DB, &cancelled, &|n| {
                        add_progress(1, n)
                    })?
            else {
                return Ok(());
            };
            match_loudness(&mut wet, clean);
            lock(&rendered).insert(*track, Arc::new(to_i16_bytes(&wet)));
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..workers).map(|_| scope.spawn(work)).collect();
        threads.into_iter().try_for_each(|thread| {
            thread
                .join()
                .map_err(|_| anyhow!("The renderer stopped unexpectedly"))?
        })
    })?;
    if cancelled() {
        return Ok(None);
    }

    let tracks = fronts.into_inner().unwrap_or_else(PoisonError::into_inner);
    *lock(&job.cache) = Some(FrontCache {
        song,
        front,
        tracks,
    });
    let mut shared = audio.lock();
    if shared.song != song {
        return Ok(None);
    }
    shared.version += 1;
    shared.rendered = rendered
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    Ok(Some(RenderResult::Ready {
        song,
        version: shared.version,
    }))
}

/// Rough cost of [`Rig::front`] relative to [`Rig::back`], for the progress display.
const FRONT_WEIGHT: u64 = 8;

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0, |max, s| s.abs().max(max))
}

fn rms(samples: &[f32]) -> f32 {
    let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum / samples.len().max(1) as f64).sqrt() as f32
}

fn to_db(level: f32) -> f32 {
    20.0 * level.max(1e-6).log10()
}

/// Amps differ a lot in output level: play the guitar as loud as it was without one, so it
/// stays in balance with the other tracks.
fn match_loudness(wet: &mut [f32], clean: &[f32]) {
    let (level, peak) = (rms(wet), peak(wet));
    if level <= 1e-7 {
        return;
    }
    let gain = (rms(clean) / level).min(MAX_PEAK / peak);
    for sample in wet {
        *sample *= gain;
    }
}

fn to_i16_bytes(samples: &[f32]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|s| ((s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16).to_le_bytes())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn tone(level: f32) -> Vec<f32> {
        (0..SAMPLE_RATE)
            .map(|i| (i as f32 * 0.05).sin() * level)
            .collect()
    }

    fn bytes(samples: &[f32]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    fn played(audio: &TabAudio, version: u64, track: usize) -> Option<Vec<f32>> {
        let bytes = audio.rendered(version, track)?;
        Some(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| f32::from(i16::from_le_bytes(b)) / f32::from(i16::MAX))
                .collect(),
        )
    }

    fn wait(renderer: &RigRenderer) -> RenderResult {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(result) = renderer.poll() {
                return result;
            }
            assert!(Instant::now() < deadline, "no result");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn rig_with(params: DspParams) -> Rig {
        Rig::new(
            &ProcessorConfig::default(),
            &params,
            &TabRigConfig::default(),
        )
    }

    fn all_on() -> (ProcessorConfig, DspParams) {
        let config = ProcessorConfig {
            pedal_paths: [Some("p.nam".into()), None, None],
            nam_path: Some("a.nam".into()),
            ir_path: Some("c.wav".into()),
            ..ProcessorConfig::default()
        };
        let mut params = DspParams::default();
        params.gate.enabled = true;
        params.pedals[0].enabled = true;
        params.eq.enabled = true;
        params.delay.enabled = true;
        params.reverb.enabled = true;
        (config, params)
    }

    #[test]
    fn parts_can_be_left_out() {
        let (config, params) = all_on();
        let full = Rig::new(&config, &params, &TabRigConfig::default());
        assert_eq!(full.config, config);
        assert!(full.params.gate.enabled && full.params.eq.enabled);
        assert!(full.params.delay.enabled && full.params.reverb.enabled);

        let none = TabRigConfig {
            enabled: true,
            gate: false,
            pedals: false,
            amp: false,
            eq: false,
            cab: false,
            delay: false,
            reverb: false,
        };
        assert_eq!(
            Rig::new(&config, &params, &none),
            Rig::new(
                &ProcessorConfig::default(),
                &DspParams::default(),
                &TabRigConfig::default()
            )
        );
    }

    #[test]
    fn status_tells_choice_and_rig_apart() {
        let (config, mut params) = all_on();
        params.delay.enabled = false;
        params.amp_bypass = true;
        let mut parts = TabRigConfig::default();
        *parts.part(PartName::Eq) = false;
        assert!(!parts.eq && parts.amp);
        let status = parts.status(&config, &params, Some(0.426));
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            serde_json::json!({
                "enabled": false,
                "parts": [
                    {"name": "gate", "used": true, "in_rig": true},
                    {"name": "pedals", "used": true, "in_rig": true},
                    {"name": "amp", "used": true, "in_rig": false},
                    {"name": "eq", "used": false, "in_rig": true},
                    {"name": "cab", "used": true, "in_rig": true},
                    {"name": "delay", "used": true, "in_rig": false},
                    {"name": "reverb", "used": true, "in_rig": true},
                ],
                "progress": 42,
            })
        );
    }

    #[test]
    fn settings_that_change_nothing_do_not_render_again() {
        let (config, mut params) = all_on();
        params.eq.enabled = false;
        params.amp_bypass = true;
        let parts = TabRigConfig::default();
        let before = Rig::new(&config, &params, &parts);
        params.eq.bass_db = 5.0;
        params.output_volume_db = -20.0;
        let other_amp = ProcessorConfig {
            nam_path: Some("b.nam".into()),
            ..config.clone()
        };
        assert_eq!(Rig::new(&other_amp, &params, &parts), before);
        params.amp_bypass = false;
        assert_ne!(Rig::new(&other_amp, &params, &parts), before);
    }

    #[test]
    fn effects_behind_the_amp_are_not_part_of_the_front() {
        let (config, mut params) = all_on();
        let parts = TabRigConfig::default();
        let before = Rig::new(&config, &params, &parts);
        params.delay.time_ms = 500.0;
        params.eq.mid_db = 3.0;
        let after = Rig::new(&config, &params, &parts);
        assert_ne!(after, before);
        assert_eq!(after.front(), before.front());
        params.input_gain_db = 6.0;
        assert_ne!(Rig::new(&config, &params, &parts).front(), before.front());
    }

    #[test]
    fn renders_every_track_at_its_own_loudness() {
        let renderer = RigRenderer::default();
        let audio = renderer.audio();
        let (loud, quiet) = (tone(0.5), tone(0.1));
        // In pieces, as the page sends them.
        for piece in loud.chunks(10_000) {
            assert!(audio.add_clean(1, 0, &bytes(piece)));
        }
        assert!(audio.add_clean(1, 3, &bytes(&quiet)));
        let params = DspParams {
            input_gain_db: 12.0,
            output_volume_db: -40.0,
            ..DspParams::default()
        };
        renderer.start(1, rig_with(params));
        let RenderResult::Ready { song: 1, version } = wait(&renderer) else {
            panic!("not rendered");
        };
        for (track, clean) in [(0, &loud), (3, &quiet)] {
            let wet = played(&audio, version, track).unwrap();
            assert_eq!(wet.len(), clean.len());
            assert!((rms(&wet) / rms(clean) - 1.0).abs() < 0.01);
        }
        assert!(played(&audio, version, 1).is_none());
        assert!(played(&audio, version + 1, 0).is_none());

        // The next version replaces it, and sounds different.
        let before = played(&audio, version, 0).unwrap();
        let mut params = DspParams::default();
        params.delay.enabled = true;
        params.delay.time_ms = 100.0;
        renderer.start(1, rig_with(params));
        assert_eq!(
            wait(&renderer),
            RenderResult::Ready {
                song: 1,
                version: version + 1
            }
        );
        assert!(played(&audio, version, 0).is_none());
        assert_ne!(played(&audio, version + 1, 0).unwrap(), before);
        assert_eq!(renderer.poll(), None);
    }

    #[test]
    fn a_missing_file_is_reported() {
        let renderer = RigRenderer::default();
        renderer.audio().add_clean(1, 0, &bytes(&tone(0.5)));
        let config = ProcessorConfig {
            nam_path: Some("does-not-exist.nam".into()),
            ..ProcessorConfig::default()
        };
        let rig = Rig::new(&config, &DspParams::default(), &TabRigConfig::default());
        renderer.start(1, rig);
        assert!(matches!(wait(&renderer), RenderResult::Failed(_)));
    }

    #[test]
    fn audio_of_an_earlier_tab_is_dropped() {
        let audio = TabAudio::default();
        assert!(audio.add_clean(1, 0, &bytes(&[0.1, 0.2])));
        assert!(audio.add_clean(2, 1, &bytes(&[0.3])));
        assert!(!audio.add_clean(1, 0, &bytes(&[0.1])));
        assert!(!audio.add_clean(2, 1, &[1, 2, 3]));
        let shared = audio.lock();
        assert_eq!(shared.clean.len(), 1);
        assert_eq!(*shared.clean[&1], vec![0.3]);
    }

    #[test]
    fn silence_stays_silent() {
        let renderer = RigRenderer::default();
        renderer.audio().add_clean(1, 0, &bytes(&[0.0; 5000]));
        renderer.start(1, rig_with(DspParams::default()));
        let RenderResult::Ready { version, .. } = wait(&renderer) else {
            panic!("not rendered");
        };
        let wet = played(&renderer.audio(), version, 0).unwrap();
        assert!(wet.iter().all(|&s| s == 0.0));
    }
}
