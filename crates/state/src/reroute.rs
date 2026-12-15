//! La lecture des titres d'un compte Spotify : Spotify ne donne que la liste, l'audio vient de
//! YouTube Music. Chaque titre est cherché là-bas (même titre, même artiste) au moment de le
//! jouer, et les événements du lecteur reviennent sous l'identifiant Spotify, si bien que la file
//! et les playlists restent celles de Spotify. Ajout au projet Sonora (GPL-3.0).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures::future::BoxFuture;
use music::{
    Fraction, MusicApi, Offer, PlaybackConfig, PlaybackEvent, PlaybackEvents, PlaybackFactory,
    MusicProvider, Player, ProviderSession, SignIn, Spectrum, Track,
};
use tokio::sync::mpsc;

use crate::Io;

/// Le temps laissé à chaque recherche sur YouTube Music.
const SEARCH: Duration = Duration::from_secs(12);
/// L'écart de durée toléré quand ni le titre ni l'artiste ne se ressemblent assez.
const CLOSE: Duration = Duration::from_secs(6);

/// Une session YouTube Music pour chercher et lire : celle du compte si elle est gardée, sinon
/// une session sans compte, qui suffit aux titres publics. Spotify n'a donc jamais besoin d'un
/// compte YouTube Music. Un compte gardé qui ne se rouvre pas, même après un second essai,
/// n'est jamais remplacé par la session sans compte, qui effacerait ses cookies.
pub(crate) async fn youtube_session(provider: Arc<dyn MusicProvider>) -> Result<ProviderSession> {
    if provider.stored() {
        for _ in 0..2 {
            if let Ok(Some(session)) = provider.restore().await {
                return Ok(session);
            }
        }
        if !provider.stored_guest() {
            anyhow::bail!("the stored youtube music account cannot be restored");
        }
    }
    let (_input, source) = mpsc::unbounded_channel();
    provider
        .sign_in(SignIn::Anonymous, Arc::new(|_| {}), source)
        .await
}

/// La session de Spotify, dont la lecture passe par YouTube Music.
pub(crate) fn reroute(spotify: ProviderSession, youtube: ProviderSession, io: Io) -> ProviderSession {
    let playback = Arc::new(Rerouted {
        source: spotify.api.clone(),
        finder: youtube.api,
        youtube: youtube.playback,
        io,
    });
    ProviderSession {
        playback,
        ..spotify
    }
}

struct Rerouted {
    /// Le compte Spotify, qui dit ce qu'est un titre.
    source: Arc<dyn MusicApi>,
    /// YouTube Music, où on le cherche.
    finder: Arc<dyn MusicApi>,
    youtube: Arc<dyn PlaybackFactory>,
    io: Io,
}

impl PlaybackFactory for Rerouted {
    fn start(&self, config: PlaybackConfig) -> (Box<dyn Player>, Box<dyn PlaybackEvents>) {
        let (inner, events) = self.youtube.start(config);
        let routes = Arc::new(Routes::default());
        let (failed, failures) = mpsc::unbounded_channel();
        let player = Routed {
            inner: Arc::from(inner),
            routes: routes.clone(),
            failed,
            source: self.source.clone(),
            finder: self.finder.clone(),
            io: self.io.clone(),
        };
        (
            Box::new(player),
            Box::new(RoutedEvents {
                inner: events,
                routes,
                failures,
            }),
        )
    }

    fn qualities(&self) -> Option<&'static [Offer]> {
        self.youtube.qualities()
    }
}

/// Les titres déjà retrouvés : de Spotify vers YouTube Music, et le chemin inverse.
#[derive(Default)]
struct Routes {
    pairs: Mutex<(HashMap<String, String>, HashMap<String, String>)>,
}

impl Routes {
    fn remember(&self, spotify: &str, video: &str) {
        let mut pairs = self.pairs.lock().unwrap_or_else(PoisonError::into_inner);
        pairs.0.insert(spotify.to_owned(), video.to_owned());
        pairs.1.insert(video.to_owned(), spotify.to_owned());
    }

    fn video_of(&self, spotify: &str) -> Option<String> {
        let pairs = self.pairs.lock().unwrap_or_else(PoisonError::into_inner);
        pairs.0.get(spotify).cloned()
    }

    fn spotify_of(&self, video: &str) -> Option<String> {
        let pairs = self.pairs.lock().unwrap_or_else(PoisonError::into_inner);
        pairs.1.get(video).cloned()
    }

    /// Rend à un événement l'identifiant Spotify de son titre.
    fn restore(&self, event: PlaybackEvent) -> PlaybackEvent {
        use PlaybackEvent::{
            Downloaded, Ended, Length, Loading, OutputChanged, Paused, Playing, Position, Seeked,
            Signal, SteppedBack, Throttled, Unavailable,
        };
        let back = |id: Option<String>| id.map(|id| self.spotify_of(&id).unwrap_or(id));
        match event {
            Loading { id, at } => Loading { id: back(id), at },
            Playing { id, at } => Playing { id: back(id), at },
            Paused { id, at } => Paused { id: back(id), at },
            Position { id, at } => Position { id: back(id), at },
            Seeked { id, at } => Seeked { id: back(id), at },
            Length { id, duration } => Length {
                id: back(id),
                duration,
            },
            Downloaded { id } => Downloaded { id: back(id) },
            Ended { id } => Ended { id: back(id) },
            SteppedBack { id } => SteppedBack { id: back(id) },
            Unavailable { id, timed_out } => Unavailable {
                id: back(id),
                timed_out,
            },
            Throttled { id } => Throttled { id: back(id) },
            OutputChanged { heard } => OutputChanged {
                heard: heard.map(|(id, at)| (self.spotify_of(&id).unwrap_or(id), at)),
            },
            Signal { id, track } => Signal {
                id: self.spotify_of(&id).unwrap_or(id),
                track,
            },
            other => other,
        }
    }
}

struct RoutedEvents {
    inner: Box<dyn PlaybackEvents>,
    routes: Arc<Routes>,
    /// Les titres qu'on n'a pas retrouvés sur YouTube Music.
    failures: mpsc::UnboundedReceiver<String>,
}

#[async_trait]
impl PlaybackEvents for RoutedEvents {
    async fn next(&mut self) -> Option<PlaybackEvent> {
        tokio::select! {
            event = self.inner.next() => event.map(|event| self.routes.restore(event)),
            Some(id) = self.failures.recv() => Some(PlaybackEvent::Unavailable {
                id: Some(id),
                timed_out: false,
            }),
        }
    }
}

struct Routed {
    inner: Arc<dyn Player>,
    routes: Arc<Routes>,
    failed: mpsc::UnboundedSender<String>,
    source: Arc<dyn MusicApi>,
    finder: Arc<dyn MusicApi>,
    io: Io,
}

impl Routed {
    /// Fait `then` avec le titre YouTube Music qui correspond à `id`, en le cherchant d'abord
    /// s'il ne l'est pas encore. La recherche se fait hors du fil de l'appelant.
    fn resolve_then<F>(&self, id: &str, then: F) -> Result<()>
    where
        F: FnOnce(&dyn Player, &str) -> Result<()> + Send + 'static,
    {
        if let Some(video) = self.routes.video_of(id) {
            return then(&*self.inner, &video);
        }
        let inner = self.inner.clone();
        let routes = self.routes.clone();
        let failed = self.failed.clone();
        let source = self.source.clone();
        let finder = self.finder.clone();
        let id = id.to_owned();
        self.io.spawn(async move {
            match find(&source, &finder, &id).await {
                Some(video) => {
                    routes.remember(&id, &video);
                    if let Err(error) = then(&*inner, &video) {
                        log::warn!("reroute: cannot play {id} as {video}: {error:#}");
                        failed.send(id).ok();
                    }
                }
                None => {
                    log::info!("reroute: nothing on youtube music for {id}");
                    failed.send(id).ok();
                }
            }
        });
        Ok(())
    }
}

impl Player for Routed {
    fn load(&self, track_id: &str, at: Duration, seamless: bool) -> Result<()> {
        self.resolve_then(track_id, move |player, video| {
            player.load(video, at, seamless)
        })
    }

    fn load_paused_at(&self, track_id: &str, at: Duration) -> Result<()> {
        self.resolve_then(track_id, move |player, video| {
            player.load_paused_at(video, at)
        })
    }

    fn preload(&self, track_id: &str, segue: bool) -> Result<()> {
        self.resolve_then(track_id, move |player, video| player.preload(video, segue))
    }

    fn unline(&self) {
        self.inner.unline();
    }

    fn within(&self, collection: Option<&music::connect::Collection>) {
        self.inner.within(collection);
    }

    fn play(&self) {
        self.inner.play();
    }

    fn pause(&self) {
        self.inner.pause();
    }

    fn seek(&self, position: Duration) {
        self.inner.seek(position);
    }

    fn set_gain(&self, gain: f32) {
        self.inner.set_gain(gain);
    }

    fn spectrum(&self) -> Option<Spectrum> {
        self.inner.spectrum()
    }

    fn download(&self, track_id: &str, progress: Fraction) -> BoxFuture<'static, Result<()>> {
        let inner = self.inner.clone();
        let routes = self.routes.clone();
        let source = self.source.clone();
        let finder = self.finder.clone();
        let id = track_id.to_owned();
        Box::pin(async move {
            let video = match routes.video_of(&id) {
                Some(video) => video,
                None => find(&source, &finder, &id)
                    .await
                    .ok_or_else(|| anyhow!("no match on youtube music for {id}"))?,
            };
            routes.remember(&id, &video);
            inner.download(&video, progress).await
        })
    }

    fn downloaded(&self, track_id: &str) -> bool {
        self.routes
            .video_of(track_id)
            .is_some_and(|video| self.inner.downloaded(&video))
    }

    fn plays_offline(&self, track_id: &str) -> bool {
        self.routes
            .video_of(track_id)
            .is_some_and(|video| self.inner.plays_offline(&video))
    }

    fn discard(&self, track_id: &str) {
        if let Some(video) = self.routes.video_of(track_id) {
            self.inner.discard(&video);
        }
    }

    fn unseal(&self, track_ids: Vec<String>) -> BoxFuture<'static, ()> {
        let videos = track_ids
            .iter()
            .filter_map(|id| self.routes.video_of(id))
            .collect();
        self.inner.unseal(videos)
    }
}

/// Le titre YouTube Music qui correspond au titre Spotify `id` : même titre et même artiste de
/// préférence, sinon même titre, sinon une durée presque égale. Rien si rien ne ressemble.
async fn find(
    source: &Arc<dyn MusicApi>,
    finder: &Arc<dyn MusicApi>,
    id: &str,
) -> Option<String> {
    let wanted = source.track(id).await.ok()?;
    let artist = wanted
        .artist_refs
        .first()
        .map_or_else(|| wanted.artists.clone(), |artist| artist.name.to_string());
    let artist_key = artist.to_lowercase();
    let core = core_title(&wanted.name);
    let queries = [
        format!("{} {artist}", wanted.name),
        format!("{core} {artist}"),
        core.clone(),
    ];
    for query in queries {
        let found = match tokio::time::timeout(SEARCH, finder.search(&query)).await {
            Ok(Ok(found)) => found,
            _ => continue,
        };
        let usable: Vec<&Track> = found
            .iter()
            .filter(|track| track.playable && track.id.is_some())
            .collect();
        let same_title = |track: &&Track| {
            let title = core_title(&track.name);
            !core.is_empty() && (title.contains(&core) || core.contains(&title))
        };
        let best = usable
            .iter()
            .copied()
            .find(|track| same_title(track) && track.artists.to_lowercase().contains(&artist_key))
            .or_else(|| usable.iter().copied().find(|track| same_title(track)))
            .or_else(|| {
                usable
                    .iter()
                    .copied()
                    .find(|track| track.duration.abs_diff(wanted.duration) <= CLOSE)
            });
        if let Some(track) = best {
            return track.id.clone();
        }
    }
    None
}

/// Le titre sans ce qui est entre parenthèses ou après un tiret (feat., remaster, live...).
fn core_title(title: &str) -> String {
    let title = title.to_lowercase();
    let title = title.split('(').next().unwrap_or(&title);
    let title = title.split('[').next().unwrap_or(title);
    let title = title.split(" - ").next().unwrap_or(title);
    title.split_whitespace().collect::<Vec<_>>().join(" ")
}
