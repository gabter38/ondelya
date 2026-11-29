//! AutoMix : un mix calé sur le rythme entre la fin d'un titre et le début du suivant. Les
//! débuts de mesure des deux titres sont repérés par le modèle « Beat This! » (crate
//! `beat-this`, MIT), le titre sortant est amené en douceur au tempo de l'entrant sans changer
//! de hauteur (crate `timestretch`, MIT), puis les deux sont superposés mesure sur mesure avec
//! un échange des basses au milieu. Ajout au projet Sonora (GPL-3.0).

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use beat_this::{BeatThis, RtenRuntime, Runtime};
use timestretch::{
    Parameters, PreparedSession, ProcessStatus, SessionConfig, SourceAccess, TempoRate,
};

use crate::mix::{self, HighPass, Memory};

/// À quelle distance de la fin la préparation commence.
pub(crate) const LEAD: Duration = Duration::from_secs(70);
/// La fin du sortant qui est analysée, et dans laquelle le mix se place.
pub(crate) const WINDOW: Duration = Duration::from_secs(45);
/// Le début de l'entrant qui est analysé.
pub(crate) const HEAD: Duration = Duration::from_secs(45);
/// La part de la fenêtre qui peut partir vers la sortie pendant que le calcul tourne. Le rendu
/// ne touche jamais à ce qui précède.
pub(crate) const SAFE: Duration = Duration::from_secs(10);

/// Le plus tôt, dans la fenêtre, où le changement de tempo peut commencer, en secondes.
const RAMP_FROM: f64 = 12.0;
/// La durée sur laquelle le sortant glisse vers le nouveau tempo, en secondes.
const RAMP: f64 = 8.0;
const RAMP_STEPS: u32 = 16;
/// Les longueurs de mix essayées, en mesures de l'entrant.
const BARS: [usize; 3] = [8, 4, 2];
/// L'écart de tempo le plus grand qui soit rattrapé.
const STRETCH: f64 = 0.08;
/// En dessous de cet écart, le sortant n'est pas retouché.
const SAME_TEMPO: f64 = 0.004;
/// L'écart toléré entre une mesure et la moyenne pour que le rythme compte comme régulier.
const JITTER: f64 = 0.06;
/// Le plus de fin qui puisse être coupée après le mix, en secondes.
const CUT_AT_MOST: f64 = 22.0;
/// Le plus tard où la première mesure de l'entrant peut se trouver, en secondes.
const INTRO_AT_MOST: f64 = 20.0;
/// La coupure qui sépare les basses échangées, en hertz.
const BASS: f32 = 200.0;
/// La durée du simple fondu utilisé quand les rythmes ne s'accordent pas.
const PLAIN: Duration = Duration::from_secs(8);

const MEL_MODEL: &[u8] = include_bytes!("../models/mel_spectrogram.onnx");
const BEAT_MODEL: &[u8] = include_bytes!("../models/beat_this_small.onnx");

type Tracker = BeatThis<<RtenRuntime as Runtime>::Model>;

/// La transition calculée, en échantillons entrelacés.
pub(crate) struct Rendered {
    /// Jusqu'où la fenêtre du sortant se joue telle quelle.
    pub(crate) cut: usize,
    /// La suite du sortant, qui glisse vers le tempo de l'entrant.
    pub(crate) lead: Vec<f32>,
    /// Les deux titres superposés ; l'entrant devient le titre courant à son premier
    /// échantillon.
    pub(crate) mixed: Vec<f32>,
    /// Où, dans le début de l'entrant, la superposition commence.
    pub(crate) cue: usize,
}

/// Calcule la transition sur un autre fil, car l'analyse prend plus de temps que la sortie n'a
/// d'avance.
pub(crate) fn spawn(
    window: Vec<f32>,
    head: Vec<f32>,
    channels: u16,
    rate: u32,
) -> Receiver<Rendered> {
    let (done, answer) = channel();
    let spawned = std::thread::Builder::new()
        .name("automix".to_owned())
        .spawn(move || {
            done.send(render(&window, &head, channels, rate)).ok();
        });
    if let Err(error) = spawned {
        log::warn!("playback: cannot spawn the automix thread: {error}");
    }
    answer
}

/// Le mix calé sur le rythme, ou un simple fondu quand les deux titres ne s'y prêtent pas.
fn render(window: &[f32], head: &[f32], channels: u16, rate: u32) -> Rendered {
    let started = Instant::now();
    match beat_mix(window, head, channels, rate) {
        Ok(rendered) => {
            log::info!("playback: automix ready in {:?}", started.elapsed());
            rendered
        }
        Err(error) => {
            log::info!("playback: automix falls back to a fade: {error:#}");
            plain(window, head, channels, rate)
        }
    }
}

fn plain(window: &[f32], head: &[f32], channels: u16, rate: u32) -> Rendered {
    let width = usize::from(channels).max(1);
    let mut audible = window.to_vec();
    mix::trim_silence(&mut audible, channels);
    let safe = mix::samples_in(SAFE, channels, rate).min(window.len());
    let length = mix::samples_in(PLAIN, channels, rate).min(head.len() / width * width);
    let cut = audible.len().saturating_sub(length).max(safe);
    let outgoing = audible.get(cut..).unwrap_or_default().to_vec();
    let mut mixed = head[..outgoing.len().min(head.len())].to_vec();
    mix::Fade::new(outgoing, channels, rate).apply(&mut mixed);
    Rendered {
        cut,
        lead: Vec::new(),
        mixed,
        cue: 0,
    }
}

/// Les mesures retenues pour la superposition, en secondes.
#[derive(Debug, PartialEq)]
struct Plan {
    /// Le début et la fin du mix dans la fenêtre du sortant.
    out: (f64, f64),
    /// Le début et la fin du mix dans le début de l'entrant.
    incoming: (f64, f64),
}

impl Plan {
    /// La vitesse à laquelle le sortant doit jouer pour que les deux durées coïncident.
    fn tempo(&self) -> f64 {
        (self.out.1 - self.out.0) / (self.incoming.1 - self.incoming.0)
    }
}

/// Choisit le mix le plus long, placé le plus près de la fin, dont les deux rythmes sont
/// réguliers et assez proches. Les listes sont les débuts de mesure en secondes.
fn plan(out: &[f64], incoming: &[f64], end: f64) -> Option<Plan> {
    for bars in BARS {
        // À tempo double ou moitié, une mesure d'un côté en vaut deux de l'autre.
        for (out_bars, in_bars) in [(bars, bars), (bars * 2, bars), (bars, bars * 2)] {
            let Some(head) = incoming.get(..=in_bars) else {
                continue;
            };
            if head[0] > INTRO_AT_MOST || !steady(head) {
                continue;
            }
            for first in (0..out.len().saturating_sub(out_bars)).rev() {
                let span = &out[first..=first + out_bars];
                let plan = Plan {
                    out: (span[0], span[out_bars]),
                    incoming: (head[0], head[in_bars]),
                };
                if plan.out.0 >= RAMP_FROM + 1.0
                    && plan.out.1 <= end + 0.25
                    && plan.out.1 >= end - CUT_AT_MOST
                    && (plan.tempo() - 1.0).abs() <= STRETCH
                    && steady(span)
                {
                    return Some(plan);
                }
            }
        }
    }
    None
}

fn steady(downbeats: &[f64]) -> bool {
    let (Some(first), Some(last)) = (downbeats.first(), downbeats.last()) else {
        return false;
    };
    let mean = (last - first) / (downbeats.len() - 1).max(1) as f64;
    mean > 0.0
        && downbeats
            .windows(2)
            .all(|pair| ((pair[1] - pair[0]) / mean - 1.0).abs() <= JITTER)
}

fn beat_mix(window: &[f32], head: &[f32], channels: u16, rate: u32) -> Result<Rendered> {
    let width = usize::from(channels).max(1);
    let out = downbeats(window, width, rate)?;
    let incoming = downbeats(head, width, rate)?;
    let mut audible = window.to_vec();
    mix::trim_silence(&mut audible, channels);
    let seconds = |samples: usize| (samples / width) as f64 / f64::from(rate);
    let end = seconds(audible.len());
    let plan = plan(&out, &incoming, end).with_context(|| {
        format!(
            "no compatible bars ({} outgoing and {} incoming downbeats)",
            out.len(),
            incoming.len()
        )
    })?;
    let tempo = plan.tempo();
    log::info!("playback: automix {plan:?} at tempo {tempo:.4}");

    let frame = |at: f64| (at * f64::from(rate)).round() as usize;
    let cue = frame(plan.incoming.0) * width;
    let until = (frame(plan.incoming.1) * width).min(head.len());
    let entering = head
        .get(cue..until)
        .context("the incoming bars are cut short")?;
    let (cut, lead, mut leaving) = if (tempo - 1.0).abs() < SAME_TEMPO {
        let start = (frame(plan.out.0) * width).min(window.len());
        (start, Vec::new(), window[start..].to_vec())
    } else {
        let from = (plan.out.0 - RAMP).max(RAMP_FROM);
        let start = frame(from) * width;
        let stop = (frame(plan.out.1 + 1.0) * width).min(window.len());
        let source = window
            .get(start..stop)
            .context("the outgoing bars are cut short")?;
        let before = frame(plan.out.0) - frame(from);
        let (mut stretched, at) = stretch(source, width, rate, tempo, before)?;
        let leaving = stretched.split_off((at * width).min(stretched.len()));
        // Quelques millisecondes de raccord évitent un clic entre l'original et le retouché.
        let join = frame(0.02).min(stretched.len() / width);
        for (index, sample) in stretched.iter_mut().take(join * width).enumerate() {
            let share = (index / width) as f32 / join as f32;
            *sample = source[index] * (1.0 - share) + *sample * share;
        }
        (start, stretched, leaving)
    };
    leaving.resize(entering.len(), 0.0);
    Ok(Rendered {
        cut,
        lead,
        mixed: blend(&leaving, entering, width, rate),
        cue,
    })
}

/// Fait glisser `source` jusqu'à `tempo` avant sa trame `before`, sans changer sa hauteur. Rend
/// le son et la trame de sortie qui correspond à `before`. La boucle reprend celle de
/// `timestretch::render`.
fn stretch(
    source: &[f32],
    width: usize,
    rate: u32,
    tempo: f64,
    before: usize,
) -> Result<(Vec<f32>, usize)> {
    let config = SessionConfig {
        channels: width,
        source_sample_rate: rate,
        output_sample_rate: rate,
        source_frames: Some((source.len() / width) as u64),
        source_access: SourceAccess::Seekable,
        parameters: Parameters::keylock(TempoRate::new(1.0)?),
        ..SessionConfig::default()
    };
    let mut session = PreparedSession::new(config)?.activate();
    let ramp = before as f64 / tempo.max(1.0) * 0.85;
    for step in 1..=RAMP_STEPS {
        let share = f64::from(step) / f64::from(RAMP_STEPS);
        session.schedule(
            u64::from(step),
            (ramp * share) as u64,
            Parameters::keylock(TempoRate::new(1.0 + (tempo - 1.0) * share)?),
        )?;
    }

    let mut samples = Vec::with_capacity(source.len() * 2);
    let mut block = vec![0.0; 1024 * width];
    let mut found = None;
    let (mut heard, mut read) = (0usize, 0.0f64);
    while !session.finished() {
        match session.advance(32).status {
            ProcessStatus::Fault => bail!("the time stretch failed: {:?}", session.fault()),
            ProcessStatus::NeedSource => {
                let request = session.source_request().context("no source request")?;
                let start = request.start_frame as usize * width;
                let end = (start + request.frames * width).min(source.len());
                match start >= end {
                    true => session.finish_input()?,
                    false => {
                        session.supply(request, &source[start..end])?;
                    }
                }
            }
            _ => {}
        }
        let stamp = session.read_output(&mut block)?;
        samples.extend_from_slice(&block[..stamp.frames * width]);
        session.acknowledge(stamp.consumed(stamp.frames)?)?;
        let (frames, position) = (samples.len() / width, session.position());
        if found.is_none() && position >= before as f64 && position > read {
            let share = (before as f64 - read) / (position - read);
            found = Some(heard + (share * (frames - heard) as f64).round() as usize);
        }
        (heard, read) = (frames, position);
    }
    let at = found.context("the stretched audio stops before the mix")?;
    Ok((samples, at))
}

/// Superpose deux passages de même longueur : l'entrant monte pendant la première moitié, le
/// sortant descend pendant la seconde, et les basses passent de l'un à l'autre au milieu pour
/// que les deux grosses caisses ne se cumulent pas.
fn blend(leaving: &[f32], entering: &[f32], width: usize, rate: u32) -> Vec<f32> {
    let filter = HighPass::new(BASS, rate);
    let mut memories = vec![(Memory::default(), Memory::default()); width];
    let frames = (entering.len() / width).max(1);
    let mut mixed = Vec::with_capacity(entering.len());
    for (index, (old, new)) in leaving
        .chunks_exact(width)
        .zip(entering.chunks_exact(width))
        .enumerate()
    {
        let progress = index as f32 / frames as f32;
        let rising = curve(&[(0.0, 0.0), (0.25, 0.7), (0.5, 1.0), (1.0, 1.0)], progress);
        let falling = curve(&[(0.0, 1.0), (0.5, 1.0), (0.75, 0.7), (1.0, 0.0)], progress);
        // La puissance totale reste celle d'un seul titre.
        let level = (rising + falling).max(1.0).sqrt().recip();
        let swapped = ((progress - 0.45) / 0.1).clamp(0.0, 1.0);
        for channel in 0..width {
            let (old_memory, new_memory) = &mut memories[channel];
            let (old, new) = (old[channel], new[channel]);
            let old_thin = filter.apply(old_memory, old);
            let new_thin = filter.apply(new_memory, new);
            let old = old + (old_thin - old) * swapped;
            let new = new_thin + (new - new_thin) * swapped;
            let sample = (old * falling.sqrt() + new * rising.sqrt()) * level;
            mixed.push(sample.clamp(-1.0, 1.0));
        }
    }
    mixed
}

/// La valeur en `at` d'une courbe faite de segments droits.
fn curve(points: &[(f32, f32)], at: f32) -> f32 {
    points
        .windows(2)
        .find(|pair| at <= pair[1].0)
        .map_or(0.0, |pair| {
            let ((from, low), (to, high)) = (pair[0], pair[1]);
            low + (high - low) * ((at - from) / (to - from)).clamp(0.0, 1.0)
        })
}

/// Les débuts de mesure de `samples`, en secondes.
fn downbeats(samples: &[f32], width: usize, rate: u32) -> Result<Vec<f64>> {
    static TRACKER: Mutex<Option<Tracker>> = Mutex::new(None);
    let mono: Vec<f32> = samples
        .chunks_exact(width)
        .map(|frame| frame.iter().sum::<f32>() / width as f32)
        .collect();
    let mut held = TRACKER.lock().unwrap_or_else(PoisonError::into_inner);
    let tracker = match &mut *held {
        Some(tracker) => tracker,
        empty => empty.insert(load()?),
    };
    let analysis = tracker.analyze_owned(mono, rate)?;
    Ok(analysis.downbeats.into_iter().map(f64::from).collect())
}

fn load() -> Result<Tracker> {
    let mel = place("mel_spectrogram.onnx", MEL_MODEL)?;
    let beat = place("beat_this_small.onnx", BEAT_MODEL)?;
    BeatThis::new(&RtenRuntime, &mel, &beat)
}

/// Écrit un modèle embarqué sur le disque, d'où `beat-this` le charge.
fn place(name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let folder = dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ondelya")
        .join("models");
    let path = folder.join(name);
    if std::fs::metadata(&path).is_ok_and(|found| found.len() == bytes.len() as u64) {
        return Ok(path);
    }
    std::fs::create_dir_all(&folder).context("cannot create the model folder")?;
    std::fs::write(&path, bytes).context("cannot write the beat model")?;
    Ok(path)
}
