//! What the listener likes, learned from the play history, and the ordering of suggested tracks
//! by it.

use std::collections::{HashMap, HashSet};

use music::Track;

/// After how many days a play counts half as much.
const HALF_LIFE_DAYS: f64 = 21.;
/// A track left before this many seconds, and before 40 % of its length, was skipped.
const SKIP_SECONDS: i64 = 30;
/// How many of the latest plays are not suggested again.
const FRESH: usize = 80;
/// How many places up a favorite artist can lift a track.
const PULL: f64 = 12.;

/// The listener's habits, summed up from the history.
#[derive(Default)]
pub struct Taste {
    artists: HashMap<String, f64>,
    recent: HashSet<String>,
    seeds: Vec<String>,
}

impl Taste {
    /// Learns from `plays`, newest first, each dated by `added_at` in Unix seconds, as of `now`.
    /// Plays made around the same hour of the day as `now` weigh a little more, and a skipped
    /// track counts against its artist.
    pub fn learn(plays: &[Track], now: i64) -> Self {
        let mut taste = Self::default();
        let mut tracks: HashMap<&str, f64> = HashMap::new();
        let mut next_start = None;
        for (at, play) in plays.iter().enumerate() {
            let Some(id) = play.id.as_deref() else {
                continue;
            };
            let started = play.added_at.unwrap_or_default();
            let skipped = next_start.is_some_and(|next: i64| {
                let listened = next - started;
                listened < SKIP_SECONDS && listened * 5 < play.duration.as_secs() as i64 * 2
            });
            next_start = Some(started);
            if at < FRESH {
                taste.recent.insert(id.to_owned());
            }
            let age = (now - started).max(0) as f64 / 86_400.;
            let apart = (now - started).rem_euclid(86_400) / 3_600;
            let hour = match apart.min(24 - apart) <= 2 {
                true => 1.3,
                false => 1.,
            };
            let weight = 0.5_f64.powf(age / HALF_LIFE_DAYS)
                * match skipped {
                    true => -0.6,
                    false => hour,
                };
            for artist in artists(play) {
                *taste.artists.entry(artist).or_default() += weight;
            }
            *tracks.entry(id).or_default() += weight;
        }
        let mut best: Vec<_> = tracks
            .into_iter()
            .filter(|(_, score)| *score > 0.)
            .collect();
        best.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        taste.seeds = best
            .into_iter()
            .take(12)
            .map(|(id, _)| id.to_owned())
            .collect();
        taste
    }

    /// The ids of the tracks played most and latest, best first.
    pub fn favorites(&self) -> &[String] {
        &self.seeds
    }

    /// Orders suggestions for this listener. A provider's own order still counts, favorite
    /// artists move up, what was just heard is left for later, and one artist does not play
    /// twice in a row when another can go between.
    pub fn arrange(&self, tracks: Vec<Track>) -> Vec<Track> {
        let top = self
            .artists
            .values()
            .fold(1_f64, |top, &score| top.max(score));
        let mut scored: Vec<(f64, Track)> = tracks
            .into_iter()
            .enumerate()
            .map(|(place, track)| {
                let liking = artists(&track)
                    .filter_map(|artist| self.artists.get(&artist))
                    .fold(None, |best: Option<f64>, &score| {
                        Some(best.map_or(score, |best| best.max(score)))
                    })
                    .map_or(0., |score| (score / top).clamp(-1., 1.) * PULL);
                let heard = track.id.as_ref().is_some_and(|id| self.recent.contains(id));
                let penalty = match heard {
                    true => 1_000.,
                    false => 0.,
                };
                (liking - place as f64 - penalty, track)
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut waiting: Vec<Track> = scored.into_iter().map(|(_, track)| track).collect();
        let mut arranged: Vec<Track> = Vec::with_capacity(waiting.len());
        while !waiting.is_empty() {
            let last = arranged.last().and_then(|track| artists(track).next());
            let at = waiting
                .iter()
                .position(|track| artists(track).next() != last)
                .unwrap_or(0);
            arranged.push(waiting.remove(at));
        }
        arranged
    }
}

/// The lowercased names a track is credited to.
fn artists(track: &Track) -> impl Iterator<Item = String> + '_ {
    track
        .artists
        .split(',')
        .map(|artist| artist.trim().to_lowercase())
        .filter(|artist| !artist.is_empty())
}
