//! Le mixage de fin de titre : la queue du titre sortant est superposée au début du suivant,
//! à puissance constante, pendant qu'un filtre passe-haut retire peu à peu les basses du
//! sortant pour que les deux grosses caisses ne se marchent pas dessus. Ajout au projet
//! Sonora (GPL-3.0). Les coefficients du filtre reprennent ceux de `rodio` (`source/blt.rs`,
//! MIT ou Apache-2.0).

use std::f32::consts::{FRAC_1_SQRT_2, FRAC_PI_2, PI};
use std::time::Duration;

/// En dessous de ce niveau (environ -50 dB), la fin d'un titre compte comme du silence.
const SILENCE: f32 = 0.003;
/// La fréquence de coupure du sortant au début et à la fin du mixage, en hertz.
const CUT_FROM: f32 = 20.0;
const CUT_TO: f32 = 450.0;
/// Combien d'images passent avant que le filtre soit recalculé.
const SWEEP_STEP: usize = 256;

/// La marge gardée en plus de la durée du mixage, pour pouvoir sauter un silence final.
pub(crate) const MARGIN: Duration = Duration::from_secs(8);

/// Un filtre passe-haut du second ordre, avec la mémoire d'un canal.
#[derive(Clone, Copy, Default)]
pub(crate) struct Memory {
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct HighPass {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl HighPass {
    pub(crate) fn new(frequency: f32, rate: u32) -> Self {
        let w0 = 2.0 * PI * frequency / rate.max(1) as f32;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * FRAC_1_SQRT_2);
        let b0 = (1.0 + cos_w0) / 2.0;
        let b1 = -1.0 - cos_w0;
        let a0 = 1.0 + alpha;
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b0 / a0,
            a1: -2.0 * cos_w0 / a0,
            a2: (1.0 - alpha) / a0,
        }
    }

    pub(crate) fn apply(&self, memory: &mut Memory, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * memory.x1 + self.b2 * memory.x2
            - self.a1 * memory.y1
            - self.a2 * memory.y2;
        *memory = Memory {
            x1: x,
            x2: memory.x1,
            y1: y,
            y2: memory.y1,
        };
        y
    }
}

/// Un mixage en cours : ce qui reste du titre sortant.
pub(crate) struct Fade {
    outgoing: Vec<f32>,
    /// Le prochain échantillon du sortant à mêler.
    at: usize,
    channels: usize,
    rate: u32,
    filter: HighPass,
    memory: Vec<Memory>,
}

impl Fade {
    /// Un mixage qui fait disparaître `outgoing`, des échantillons entrelacés au même format
    /// que le titre entrant.
    pub(crate) fn new(outgoing: Vec<f32>, channels: u16, rate: u32) -> Self {
        let channels = usize::from(channels).max(1);
        Self {
            outgoing,
            at: 0,
            channels,
            rate,
            filter: HighPass::default(),
            memory: vec![Memory::default(); channels],
        }
    }

    pub(crate) fn done(&self) -> bool {
        self.at >= self.outgoing.len()
    }

    /// Mêle la suite du sortant à `incoming`, qui monte pendant que le sortant descend. Ce qui
    /// dépasse la fin du mixage reste tel quel.
    pub(crate) fn apply(&mut self, incoming: &mut [f32]) {
        let frames = (self.outgoing.len() / self.channels).max(1);
        for frame in incoming.chunks_mut(self.channels) {
            if self.done() {
                return;
            }
            let index = self.at / self.channels;
            let (falling, rising) = self.gains(index, frames);
            for (channel, sample) in frame.iter_mut().enumerate() {
                let old = self.outgoing.get(self.at + channel).copied().unwrap_or(0.0);
                let old = self.filter.apply(&mut self.memory[channel], old);
                *sample = (*sample * rising + old * falling).clamp(-1.0, 1.0);
            }
            self.at += self.channels;
        }
    }

    /// Ce qui reste du sortant, fondu seul, quand le titre entrant s'arrête avant la fin.
    pub(crate) fn rest(mut self) -> Vec<f32> {
        let mut silence = vec![0.0; self.outgoing.len().saturating_sub(self.at)];
        self.apply(&mut silence);
        silence
    }

    /// Les gains du sortant et de l'entrant à l'image `index` : un quart de cercle, dont la
    /// somme des carrés vaut un, pour un volume perçu stable.
    fn gains(&mut self, index: usize, frames: usize) -> (f32, f32) {
        let progress = index as f32 / frames as f32;
        if index.is_multiple_of(SWEEP_STEP) {
            let cut = CUT_FROM * (CUT_TO / CUT_FROM).powf(progress);
            self.filter = HighPass::new(cut, self.rate);
        }
        let angle = progress * FRAC_PI_2;
        (angle.cos(), angle.sin())
    }
}

/// Retire le silence à la fin de `samples`, en gardant des images entières.
pub(crate) fn trim_silence(samples: &mut Vec<f32>, channels: u16) {
    let channels = usize::from(channels).max(1);
    let kept = samples
        .iter()
        .rposition(|sample| sample.abs() > SILENCE)
        .map_or(0, |last| (last / channels + 1) * channels);
    samples.truncate(kept);
}

/// Combien d'échantillons durent `length` à ce format.
pub(crate) fn samples_in(length: Duration, channels: u16, rate: u32) -> usize {
    let frames = (length.as_secs_f64() * f64::from(rate)) as usize;
    frames * usize::from(channels).max(1)
}
