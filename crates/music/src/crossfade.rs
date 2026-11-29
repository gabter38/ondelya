//! La durée du mixage entre deux titres, réglée par l'interface et lue par le moteur audio.
//! Ajout au projet Sonora (GPL-3.0).

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

/// Les durées proposées, en secondes.
pub const CHOICES: [u8; 6] = [2, 4, 6, 8, 10, 12];

/// La valeur de réglage qui choisit AutoMix, le mix calé sur le rythme.
pub const AUTO: u8 = u8::MAX;

/// Le temps de préparation qu'AutoMix demande en plus avant la fin d'un titre.
const AUTO_LEAD: Duration = Duration::from_secs(40);

static SECONDS: AtomicU8 = AtomicU8::new(0);

/// Si AutoMix est choisi.
pub fn auto() -> bool {
    SECONDS.load(Ordering::Relaxed) == AUTO
}

/// Règle la durée du mixage ; zéro le désactive et [`AUTO`] choisit AutoMix. Prend effet à la prochaine fin de titre.
pub fn set(seconds: u8) {
    SECONDS.store(seconds, Ordering::Relaxed);
}

/// La durée du mixage, nulle quand il est désactivé.
pub fn duration() -> Duration {
    match SECONDS.load(Ordering::Relaxed) {
        AUTO => AUTO_LEAD,
        seconds => Duration::from_secs(u64::from(seconds)),
    }
}
