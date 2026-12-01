use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use futures::{StreamExt as _, stream};
use music::connect::Connect;
use music::cover::{self, CoverLimits};
use music::mine::{self as kept, Entry};
use music::{
    Album, AlbumCatalogue, AlbumDetail, Artist, ArtistCatalogue, ArtistProfile, Feed, Genre,
    GenreDetail, HomeFeed, MediaKind, MusicApi, Playlist, PlaylistDetail, PlaylistMembership,
    RadioSeed, SUGGESTIONS, SavedArtist, Track, UserProfile, escape,
};
use tokio::task::JoinSet;
use ytmusic::YtMusic;
use ytmusic::dedup;
use ytmusic::library::LIKED_SONGS;

use crate::{genres, import, mine, radio, search, subscriptions, tops, wire};

const PORTRAIT_LIMIT: usize = 24;
/// Limits concurrent album reads while building an artist's queue.
const ALBUM_READS: usize = 4;
/// YouTube documents no limit for a playlist thumbnail, so this stays near what its own upload
/// sends.
const COVER_LIMITS: CoverLimits = CoverLimits {
    side: 1200,
    bytes: 1024 * 1024,
};
const EPISODES: &str = "SE";

pub struct YouTubeClient {
    api: Arc<YtMusic>,
    account: String,
    /// The handle of the Cast devices playback can be handed to, for a client a session hands
    /// out.
    remote: Option<Arc<Connect>>,
}

impl YouTubeClient {
    pub fn new(api: Arc<YtMusic>) -> Self {
        Self {
            api,
            account: String::new(),
            remote: None,
        }
    }

    /// Hands out `remote` as the devices this client casts to. It must be called on the tokio
    /// runtime, since the handle's worker is already running.
    pub(crate) fn with_remote(mut self, remote: Arc<Connect>) -> Self {
        self.remote = Some(remote);
        self
    }

    pub fn owned_by(mut self, account: impl Into<String>) -> Self {
        self.account = account.into();
        self
    }

    async fn hydrate_durations(&self, tracks: &mut [ytmusic::Track]) {
        let mut tasks = JoinSet::new();
        for (index, track) in tracks.iter().enumerate() {
            if track.duration.is_some() {
                continue;
            }
            let Some(video_id) = track.video_id.clone() else {
                continue;
            };
            let api = self.api.clone();
            tasks.spawn(async move { (index, api.track_duration(&video_id).await) });
        }
        while let Some(result) = tasks.join_next().await {
            if let Ok((index, Some(duration))) = result {
                tracks[index].duration = Some(duration);
            }
        }
    }

    /// The liked entries that the favorites list shows as `track_id`. A liked video is listed
    /// as the song it resolves to, and likes of one song fold into a single row, so unliking the
    /// shown id alone would leave the song liked. Falls back to `track_id` when the likes cannot
    /// be read.
    async fn liked_entries(&self, track_id: &str) -> Vec<String> {
        let liked = match self.api.playlist(LIKED_SONGS).await {
            Ok(detail) => detail.tracks,
            Err(error) => {
                log::warn!("youtube: cannot read the liked songs to unlike {track_id}: {error:#}");
                return vec![track_id.to_owned()];
            }
        };
        let resolved = self.api.resolve_videos(liked.clone()).await;
        if resolved.len() != liked.len() {
            return vec![track_id.to_owned()];
        }
        let shown = resolved
            .iter()
            .chain(&liked)
            .find(|track| track.video_id.as_deref() == Some(track_id))
            .cloned();
        let mut entries: Vec<String> = match shown {
            Some(shown) => liked
                .into_iter()
                .zip(resolved)
                .filter(|(_, song)| dedup::collapse(vec![shown.clone(), song.clone()]).len() == 1)
                .filter_map(|(entry, _)| entry.video_id)
                .collect(),
            None => Vec::new(),
        };
        if !entries.iter().any(|id| id == track_id) {
            entries.push(track_id.to_owned());
        }
        entries
    }
}

#[async_trait]
impl MusicApi for YouTubeClient {
    fn connect(&self) -> Option<Arc<Connect>> {
        self.remote.clone()
    }

    fn share_url(&self, kind: MediaKind, id: &str) -> Option<String> {
        let id = escape::component(id);
        let url = match kind {
            MediaKind::Track => format!("https://music.youtube.com/watch?v={id}"),
            MediaKind::Album => format!("https://music.youtube.com/browse/{id}"),
            MediaKind::Artist => format!("https://music.youtube.com/channel/{id}"),
            MediaKind::Playlist => format!("https://music.youtube.com/playlist?list={id}"),
        };
        Some(url)
    }

    async fn profile(&self) -> Result<UserProfile> {
        Ok(wire::profile(self.api.profile().await?))
    }

    async fn artist(&self, artist_id: &str) -> Result<Artist> {
        let mut artist = self.api.artist(artist_id).await?;
        self.hydrate_durations(&mut artist.top_tracks).await;
        Ok(wire::artist(artist))
    }

    /// The whole discography, since the artist page `artist` reads holds only ten albums and
    /// ten singles.
    async fn artist_catalogue(&self, artist_id: &str, _known: &[Track]) -> Result<ArtistCatalogue> {
        let albums = self
            .api
            .discography(artist_id)
            .await
            .with_context(|| format!("cannot load the discography of artist {artist_id}"))?;
        Ok(ArtistCatalogue {
            albums: albums.into_iter().map(wire::album).collect(),
            ..ArtistCatalogue::default()
        })
    }

    /// Starts with YouTube's ranked songs, then adds album tracks newest first.
    /// The ranked playlist is capped by YouTube, so album reads supply the remaining songs.
    async fn artist_tracks(&self, artist_id: &str) -> Result<Vec<Track>> {
        let (artist, albums) =
            tokio::join!(self.api.artist(artist_id), self.api.discography(artist_id));
        let mut artist = artist?;
        self.hydrate_durations(&mut artist.top_tracks).await;
        let mut tracks: Vec<Track> = artist
            .top_tracks
            .into_iter()
            .enumerate()
            .map(|(index, track)| wire::track(track, index as u32))
            .collect();
        let ranked = async {
            match artist.songs {
                Some(songs) => self.playlist_tracks(&songs).await,
                None => Ok(Vec::new()),
            }
        };
        let albums = match albums {
            Ok(albums) => albums,
            Err(error) => {
                log::warn!("youtube: cannot read the discography of {artist_id}: {error:#}");
                artist.albums.into_iter().chain(artist.singles).collect()
            }
        };
        let mut albums: Vec<Album> = albums.into_iter().map(wire::album).collect();
        albums.sort_by_key(|album| std::cmp::Reverse(album.release_date));
        let releases = stream::iter(albums)
            .map(|album| async move { (self.album_tracks(&album.id).await, album.id) })
            .buffered(ALBUM_READS)
            .collect::<Vec<_>>();
        let (ranked, releases) = tokio::join!(ranked, releases);
        match ranked {
            Ok(ranked) => tracks.extend(ranked),
            Err(error) => {
                log::warn!("youtube: cannot read the songs of artist {artist_id}: {error:#}")
            }
        }
        for (read, album) in releases {
            match read {
                Ok(songs) => tracks.extend(songs),
                Err(error) => {
                    log::warn!("youtube: cannot read the album {album}: {error:#}");
                }
            }
        }
        Ok(music::artist_songs(tracks, artist_id))
    }

    async fn artist_profile(&self, artist_id: &str) -> Result<ArtistProfile> {
        Ok(wire::artist_profile(&self.api.artist(artist_id).await?))
    }

    async fn artist_images(&self, ids: Vec<String>) -> Result<HashMap<String, String>> {
        let mut tasks = JoinSet::new();
        for id in ids.into_iter().take(PORTRAIT_LIMIT) {
            let api = self.api.clone();
            tasks.spawn(async move {
                let artist = api.artist(&id).await.ok()?;
                let image = wire::cover_large(&artist.thumbnails)?;
                Some((id, image))
            });
        }
        let mut images = HashMap::new();
        while let Some(result) = tasks.join_next().await {
            if let Ok(Some((id, image))) = result {
                images.insert(id, image);
            }
        }
        Ok(images)
    }

    async fn saved_tracks(&self) -> Result<Vec<Track>> {
        if self.account.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .api
            .liked_songs_resolved()
            .await?
            .into_iter()
            .enumerate()
            .map(|(index, track)| wire::track(track, index as u32))
            .collect())
    }

    async fn set_track_saved(&self, track_id: &str, saved: bool) -> Result<()> {
        if saved {
            return self.api.rate_track(track_id, true).await;
        }
        for video_id in self.liked_entries(track_id).await {
            self.api.rate_track(&video_id, false).await?;
        }
        Ok(())
    }

    async fn track(&self, track_id: &str) -> Result<Track> {
        if import::is_external(track_id) {
            return import::track(&self.api, track_id).await;
        }
        let response = self
            .api
            .player_response(track_id, ytmusic::Client::Music)
            .await?;
        let details = response
            .get("videoDetails")
            .context("player response has no video details")?;
        let title = details
            .get("title")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let author = details
            .get("author")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let seconds: u64 = details
            .get("lengthSeconds")
            .and_then(serde_json::Value::as_str)
            .and_then(|length| length.parse().ok())
            .unwrap_or(0);
        let channel = details
            .get("channelId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let source = ytmusic::Track {
            video_id: Some(track_id.to_string()),
            title,
            artists: vec![ytmusic::ArtistRef {
                name: author,
                id: channel,
                channel: false,
            }],
            album: None,
            duration: Some(std::time::Duration::from_secs(seconds)),
            thumbnails: Vec::new(),
            explicit: false,
            available: true,
            kind: ytmusic::TrackKind::Song,
            set_video_id: None,
            liked: None,
            views: None,
        };
        let mut track = wire::track(source, 0);
        track.cover = details
            .get("thumbnail")
            .map(|thumbnail| {
                let thumbs = collect_thumbnails(thumbnail);
                wire::cover(&thumbs)
            })
            .unwrap_or_default();
        Ok(track)
    }

    /// Les playlists gardées sur cet ordinateur, puis celles du compte. Un invité n'a pas de
    /// compte : un refus de YouTube lui laisse ses playlists locales.
    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let mut listed: Vec<Playlist> = match kept::all() {
            Ok(all) => all.iter().map(kept::Kept::listed).collect(),
            Err(error) => {
                log::warn!("youtube: {error:#}");
                Vec::new()
            }
        };
        listed.extend(import::saved());
        if self.account.is_empty() {
            return Ok(listed);
        }
        match self.api.library_playlists().await {
            Ok(playlists) => {
                for playlist in playlists
                    .into_iter()
                    .filter_map(|playlist| library_playlist(playlist, &self.account))
                {
                    if !listed.iter().any(|kept| kept.id == playlist.id) {
                        listed.push(playlist);
                    }
                }
            }
            Err(error) => return Err(error),
        }
        Ok(listed)
    }

    async fn create_playlist(&self, name: &str) -> Result<String> {
        if self.account.is_empty() {
            return kept::create(name, None, None, Vec::new())?
                .context("the playlist was not created");
        }
        self.api.create_playlist(name).await
    }

    async fn rename_playlist(&self, playlist_id: &str, name: &str) -> Result<()> {
        if kept::is_mine(playlist_id) {
            return kept::edit(playlist_id, |held| {
                held.playlist.name = name.to_owned();
                Ok(())
            });
        }
        self.api.rename_playlist(playlist_id, name).await
    }

    async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        if kept::is_mine(playlist_id) {
            return kept::change(|all| {
                all.retain(|held| held.playlist.id != playlist_id);
                Ok(())
            });
        }
        self.api.delete_playlist(playlist_id).await
    }

    async fn remove_playlist_from_library(&self, playlist_id: &str) -> Result<()> {
        if kept::is_mine(playlist_id) {
            return kept::change(|all| {
                all.retain(|held| held.playlist.id != playlist_id);
                Ok(())
            });
        }
        if import::saved().iter().any(|kept| kept.id == playlist_id) {
            return import::forget(playlist_id);
        }
        self.api.rate_playlist(playlist_id, false).await
    }

    /// Un lien importé, ou toute playlist ajoutée par un invité, est gardé sur cet ordinateur.
    async fn add_playlist_to_library(&self, playlist_id: &str) -> Result<()> {
        if kept::is_mine(playlist_id) {
            return Ok(());
        }
        if !import::is_external(playlist_id) && !self.account.is_empty() {
            return self.api.rate_playlist(playlist_id, true).await;
        }
        let mut playlist = self.playlist(playlist_id).await?.playlist;
        playlist.owned = false;
        import::save(playlist)
    }

    async fn set_playlist_public(&self, playlist_id: &str, public: bool) -> Result<()> {
        self.api.set_playlist_privacy(playlist_id, public).await
    }

    async fn set_playlist_cover(&self, playlist_id: &str, image: Option<&[u8]>) -> Result<()> {
        match image {
            Some(image) => {
                let jpeg = cover::square_jpeg(image, COVER_LIMITS)?;
                self.api.set_playlist_thumbnail(playlist_id, jpeg).await
            }
            None => self.api.remove_playlist_thumbnail(playlist_id).await,
        }
    }

    async fn add_track_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        if kept::is_mine(playlist_id) {
            let track = self.track(track_id).await?;
            return kept::edit(playlist_id, |held| {
                held.entries.push(Entry {
                    title: track.name.clone(),
                    artist: track.artists.clone(),
                    cover: track.cover.clone(),
                    track: Some(track),
                });
                Ok(())
            });
        }
        self.api.add_playlist_track(playlist_id, track_id).await
    }

    async fn remove_track_from_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        if kept::is_mine(playlist_id) {
            return kept::edit(playlist_id, |held| {
                let before = held.entries.len();
                held.entries.retain(|entry| {
                    entry.track.as_ref().and_then(|track| track.id.as_deref()) != Some(track_id)
                });
                ensure!(held.entries.len() < before, "track is not in the playlist");
                Ok(())
            });
        }
        let tracks = self.api.playlist(playlist_id).await?.tracks;
        let resolved = self.api.swap_playable(tracks.clone()).await;
        let entries: Vec<(&str, &str)> = tracks
            .iter()
            .enumerate()
            .filter(|(index, track)| {
                track.video_id.as_deref() == Some(track_id)
                    || resolved
                        .get(*index)
                        .and_then(|swapped| swapped.video_id.as_deref())
                        == Some(track_id)
            })
            .map(|(_, track)| {
                let video_id = track.video_id.as_deref().context("track has no video id")?;
                let set_video_id = track
                    .set_video_id
                    .as_deref()
                    .context("track cannot be removed from this playlist")?;
                Ok((video_id, set_video_id))
            })
            .collect::<Result<_>>()?;
        ensure!(!entries.is_empty(), "track is not in the playlist");
        for (video_id, set_video_id) in entries {
            self.api
                .remove_playlist_track(playlist_id, video_id, set_video_id)
                .await?;
        }
        Ok(())
    }

    async fn saved_albums(&self) -> Result<Vec<Album>> {
        if self.account.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .api
            .library_albums()
            .await?
            .into_iter()
            .map(wire::album)
            .collect())
    }

    async fn set_album_saved(&self, album_id: &str, saved: bool) -> Result<()> {
        let detail = self.api.album(album_id).await?;
        let playlist_id = detail
            .album
            .playlist_id
            .context("album has no audio playlist")?;
        self.api
            .rate_playlist(&playlist_id, saved)
            .await
            .with_context(|| format!("cannot rate the album {album_id} as {playlist_id}"))
    }

    async fn saved_artists(&self) -> Result<Vec<SavedArtist>> {
        if self.account.is_empty() {
            return Ok(Vec::new());
        }
        subscriptions::saved(&self.api).await
    }

    async fn set_artist_saved(&self, artist_id: &str, saved: bool) -> Result<()> {
        subscriptions::set_saved(&self.api, artist_id, saved).await
    }

    async fn album(&self, album_id: &str) -> Result<AlbumDetail> {
        let mut detail = self.api.album(album_id).await?;
        detail.tracks = self.api.swap_playable(detail.tracks).await;
        Ok(wire::album_detail(detail))
    }

    async fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>> {
        Ok(self.album(album_id).await?.tracks)
    }

    /// The artist's own releases without the album the page is already showing. Similar
    /// artists stay out: the client library reads no similarity off artist pages.
    async fn album_catalogue(
        &self,
        album_id: &str,
        artist_id: Option<&str>,
    ) -> Result<AlbumCatalogue> {
        let Some(artist_id) = artist_id else {
            return Ok(AlbumCatalogue::default());
        };
        let artist = self
            .api
            .artist(artist_id)
            .await
            .with_context(|| format!("cannot load more from artist {artist_id}"))?;
        let also_like = artist
            .albums
            .into_iter()
            .chain(artist.singles)
            .map(wire::album)
            .filter(|album| album.id != album_id)
            .take(SUGGESTIONS)
            .collect();
        Ok(AlbumCatalogue {
            also_like,
            similar: Vec::new(),
        })
    }

    async fn playlist(&self, playlist_id: &str) -> Result<PlaylistDetail> {
        if kept::is_mine(playlist_id) {
            return mine::playlist(&self.api, playlist_id).await;
        }
        if import::is_external(playlist_id) {
            return import::playlist(&self.api, playlist_id).await;
        }
        let mut detail = self.api.playlist_page(playlist_id).await?;
        detail.tracks = self.api.swap_playable(detail.tracks).await;
        let mut detail = wire::playlist_detail(detail);
        name_owned_playlist(&mut detail.playlist, &self.account);
        Ok(detail)
    }

    async fn playlist_continuation(
        &self,
        continuation: &str,
    ) -> Result<(Vec<Track>, Option<String>)> {
        let mut page = self.api.playlist_continuation(continuation).await?;
        page.tracks = self.api.swap_playable(page.tracks).await;
        Ok(wire::playlist_page(page))
    }

    async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>> {
        if import::is_external(playlist_id) {
            return Ok(self.playlist(playlist_id).await?.tracks);
        }
        let mut detail = self.api.playlist(playlist_id).await?;
        detail.tracks = self.api.swap_playable(detail.tracks).await;
        Ok(wire::playlist_detail(detail).tracks)
    }

    /// Une playlist gardée ici répond sans rien chercher : la bibliothèque les lit toutes.
    async fn playlist_memberships(
        &self,
        requests: &[(String, usize)],
    ) -> Vec<Result<PlaylistMembership>> {
        stream::iter(requests.iter().cloned())
            .map(|(id, wanted)| async move {
                let (tracks, covers) = match kept::is_mine(&id) {
                    true => (
                        mine::found(&kept::get(&id)?),
                        self.playlist_covers(&id, wanted).await?,
                    ),
                    false => {
                        let tracks = self.playlist_tracks(&id).await?;
                        let covers = music::distinct_covers(&tracks, wanted);
                        (tracks, covers)
                    }
                };
                Ok(PlaylistMembership {
                    tracks: tracks.into_iter().filter_map(|track| track.id).collect(),
                    covers,
                    revision: None,
                })
            })
            .buffered(4)
            .collect()
            .await
    }

    async fn playlist_covers(&self, playlist_id: &str, wanted: usize) -> Result<Vec<String>> {
        if kept::is_mine(playlist_id) {
            let held = kept::get(playlist_id)?;
            let urls = held
                .entries
                .iter()
                .filter_map(|entry| entry.cover.as_deref());
            return Ok(music::distinct_cover_urls(urls, wanted));
        }
        if import::is_external(playlist_id) {
            let tracks = self.playlist_tracks(playlist_id).await?;
            return Ok(music::distinct_covers(&tracks, wanted));
        }
        let mut tracks = self.api.playlist_page(playlist_id).await?.tracks;
        tracks = self.api.swap_playable(tracks).await;
        let tracks: Vec<Track> = tracks
            .into_iter()
            .enumerate()
            .map(|(index, track)| wire::track(track, index as u32))
            .collect();
        Ok(music::distinct_covers(&tracks, wanted))
    }

    async fn track_radio(
        &self,
        track_id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        radio::station(&self.api, track_id, from).await
    }

    async fn collection_radio(
        &self,
        seed: RadioSeed,
        id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        let playlist = match seed {
            RadioSeed::Playlist => format!("RDAMPL{}", id.strip_prefix("VL").unwrap_or(id)),
            RadioSeed::Album => {
                let album = self.api.album(id).await?.album;
                let playlist = album.playlist_id.context("album has no playlist")?;
                format!("RDAMPL{playlist}")
            }
            RadioSeed::Artist => radio::artist_seed(&self.api, id).await?,
        };
        radio::collection(&self.api, &playlist, from).await
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>> {
        Ok(search::tracks(&self.api, query)
            .await?
            .into_iter()
            .enumerate()
            .map(|(index, track)| wire::track(track, index as u32))
            .collect())
    }

    async fn search_albums(&self, query: &str) -> Result<Vec<Album>> {
        Ok(self
            .api
            .search_albums_with(query, false)
            .await?
            .into_iter()
            .map(wire::album)
            .collect())
    }

    async fn search_artists(&self, query: &str) -> Result<Vec<SavedArtist>> {
        subscriptions::search(&self.api, query).await
    }

    async fn search_playlists(&self, query: &str) -> Result<Vec<Playlist>> {
        Ok(self
            .api
            .search_playlists_with(query, false)
            .await?
            .into_iter()
            .map(|playlist| wire::playlist(playlist, false, false))
            .collect())
    }

    async fn home(&self) -> Result<HomeFeed> {
        let mut feed = genres::home(self.api.clone(), self.account.clone());
        let mut whole = HomeFeed::default();
        while let Some(lot) = feed.recv().await {
            whole = lot?;
        }
        Ok(whole)
    }

    async fn home_paged(&self) -> Result<Feed> {
        Ok(genres::home(self.api.clone(), self.account.clone()))
    }

    /// Les Tops d'abord, puis les catégories de YouTube. Si Deezer ne répond pas, les
    /// catégories restent.
    async fn genres(&self) -> Result<Vec<Genre>> {
        let (tops, categories) = tokio::join!(tops::genres(), genres::genres(&self.api));
        let mut listed = tops.unwrap_or_else(|error| {
            log::warn!("youtube: cannot list the charts: {error:#}");
            Vec::new()
        });
        listed.extend(categories?);
        Ok(listed)
    }

    async fn genre(&self, genre_id: &str) -> Result<GenreDetail> {
        match genre_id.strip_prefix(tops::PREFIX) {
            Some(chart) => tops::chart(&self.api, chart).await,
            None => genres::genre(&self.api, genre_id).await,
        }
    }

    /// The first cover on the category's own page, since the category buttons carry only a colour.
    async fn genre_cover(&self, genre_id: &str) -> Result<Option<String>> {
        Ok(self.genre(genre_id).await?.cover())
    }
}

fn collect_thumbnails(node: &serde_json::Value) -> Vec<ytmusic::Thumbnail> {
    node.get("thumbnails")
        .and_then(serde_json::Value::as_array)
        .map(|thumbs| {
            thumbs
                .iter()
                .filter_map(|thumb| {
                    Some(ytmusic::Thumbnail {
                        url: thumb.get("url")?.as_str()?.to_string(),
                        width: thumb.get("width").and_then(serde_json::Value::as_u64)? as u32,
                        height: thumb.get("height").and_then(serde_json::Value::as_u64)? as u32,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A playlist of the library as Sonora lists it: one the user made is theirs by name, and the
/// saved-episodes list YouTube keeps for podcasts is left out. A playlist made before the
/// account had a channel comes back with no author and no delete action, while a playlist
/// saved from someone else always names its author, so a missing author marks it as owned.
pub(crate) fn library_playlist(source: ytmusic::Playlist, account: &str) -> Option<Playlist> {
    if source.id == EPISODES {
        return None;
    }
    let mut playlist = wire::playlist(source, false, false);
    if playlist.owner.is_empty() {
        playlist.owned = true;
        playlist.owner = account.to_owned();
    }

    Some(playlist)
}

/// Names an owned playlist after the account, as the library listing does. YouTube leaves the
/// author out of an owned playlist's page, so without this its creator line vanishes once the
/// page loads. A playlist that is not the listener's keeps whatever author the page names.
fn name_owned_playlist(playlist: &mut Playlist, account: &str) {
    if playlist.owned && playlist.owner.is_empty() {
        playlist.owner = account.to_owned();
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use ytmusic::parse;

    use super::*;

    /// A library grid tile the way YouTube Music sends it, with the given subtitle texts and
    /// the icons of its menu actions.
    fn tile(id: &str, subtitle: &[&str], icons: &[&str]) -> Value {
        let runs: Vec<Value> = subtitle
            .iter()
            .map(|text| json!({ "text": text }))
            .collect();
        let items: Vec<Value> = icons
            .iter()
            .map(|icon| json!({ "menuNavigationItemRenderer": { "icon": { "iconType": icon } } }))
            .collect();
        json!({
            "musicTwoRowItemRenderer": {
                "title": { "runs": [{ "text": "plis dije" }] },
                "subtitle": { "runs": runs },
                "navigationEndpoint": { "browseEndpoint": { "browseId": format!("VL{id}") } },
                "menu": { "menuRenderer": { "items": items } },
            }
        })
    }

    fn read(tile: &Value) -> Playlist {
        let source = parse::two_row_playlist(tile).expect("the tile is a playlist");
        library_playlist(source, "Zefanya").expect("the playlist is listed")
    }

    #[test]
    fn a_playlist_made_before_the_channel_is_the_listeners_own() {
        let playlist = read(&tile("PLold", &["18 songs"], &["QUEUE_PLAY_NEXT"]));

        assert!(playlist.owned);
        assert_eq!(playlist.owner, "Zefanya");
        assert_eq!(playlist.track_count, 18);
    }

    #[test]
    fn a_playlist_with_a_delete_action_is_the_listeners_own() {
        let playlist = read(&tile(
            "PLnew",
            &["Zefanya", " • ", "21 songs"],
            &["EDIT", "DELETE"],
        ));

        assert!(playlist.owned);
        assert_eq!(playlist.owner, "Zefanya");
    }

    #[test]
    fn a_saved_playlist_stays_its_authors() {
        let playlist = read(&tile(
            "PLsaved",
            &["Someone Else", " • ", "40 songs"],
            &["QUEUE_PLAY_NEXT"],
        ));

        assert!(!playlist.owned);
        assert_eq!(playlist.owner, "Someone Else");
    }

    #[test]
    fn the_saved_episodes_list_is_left_out() {
        let source = parse::two_row_playlist(&tile(EPISODES, &["Auto playlist"], &[]))
            .expect("the tile is a playlist");

        assert!(library_playlist(source, "Zefanya").is_none());
    }

    /// The page of a playlist as the provider reports it, with the author it names.
    fn page(author: Option<&str>, owned: bool) -> Playlist {
        wire::playlist(
            ytmusic::Playlist {
                id: "PLpage".into(),
                title: "Page".into(),
                author: author.map(str::to_string),
                owned,
                public: None,
                track_count: Some(3),
                thumbnails: Vec::new(),
            },
            owned,
            false,
        )
    }

    #[test]
    fn an_owned_playlist_page_names_the_listener() {
        let mut playlist = page(None, true);
        name_owned_playlist(&mut playlist, "Zefanya");

        assert_eq!(playlist.owner, "Zefanya");
    }

    #[test]
    fn a_saved_playlist_page_keeps_its_author() {
        let mut playlist = page(Some("Someone Else"), false);
        name_owned_playlist(&mut playlist, "Zefanya");

        assert!(!playlist.owned);
        assert_eq!(playlist.owner, "Someone Else");
    }

    #[test]
    fn a_playlist_page_without_a_creator_names_nobody() {
        let mut playlist = page(None, false);
        name_owned_playlist(&mut playlist, "Zefanya");

        assert!(playlist.owner.is_empty());
    }
}
