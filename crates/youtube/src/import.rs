//! L'import par lien : une playlist, un album ou un titre Spotify ou Deezer est lu sans compte,
//! puis chaque titre est retrouvé sur YouTube Music. Les playlists gardées dans la
//! bibliothèque sont notées dans un fichier local. Ajout au projet Sonora (GPL-3.0).
//!
//! La lecture de la page d'intégration de Spotify reprend la méthode de la bibliothèque
//! `spotify-url-info` (MIT) : le JSON de la balise `__NEXT_DATA__`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, PoisonError};

use anyhow::{Context as _, Result, bail};
use music::link::{self, Linked};
use music::{Playlist, PlaylistDetail, Track};
use serde::Deserialize;
use serde_json::Value;
use ytmusic::YtMusic;

use crate::tops::{self, Wanted};
use crate::wire;

/// Marque les identifiants venus d'un autre service.
const PREFIX: &str = "ext:";
const SPOTIFY_EMBED: &str = "https://open.spotify.com/embed";
const NEXT_DATA: &str = r#"<script id="__NEXT_DATA__" type="application/json">"#;
const DEEZER_SHORT: [&str; 3] = ["link.deezer.com", "deezer.page.link", "dzr.page.link"];
/// Le plus grand nombre de titres demandé à Deezer pour une playlist.
const DEEZER_LIMIT: usize = 1000;
const USER_AGENT: &str = "Mozilla/5.0";

/// Une collection lue chez un autre service, avant la recherche de ses titres.
struct Source {
    name: String,
    owner: String,
    cover: Option<String>,
    wanted: Vec<Wanted>,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
struct Song {
    title: String,
    artist: Named,
}

#[derive(Deserialize)]
struct Songs {
    data: Vec<Song>,
}

#[derive(Deserialize)]
struct DeezerPlaylist {
    title: String,
    picture_big: Option<String>,
    creator: Named,
}

#[derive(Deserialize)]
struct DeezerAlbum {
    title: String,
    cover_big: Option<String>,
    artist: Named,
    tracks: Songs,
}

/// Si `id` vient d'un autre service.
pub(crate) fn is_external(id: &str) -> bool {
    id.starts_with(PREFIX)
}

/// Reconnaît les liens Spotify et Deezer que YouTube Music peut importer.
pub(crate) fn read(text: &str) -> Option<Linked> {
    let url = link::address(text)?;
    let (service, parts): (&str, Vec<&str>) = match url.scheme() {
        "spotify" => ("spotify", url.path().split(':').collect()),
        "https" | "http" => {
            let host = link::host(&url)?;
            if host == "spotify.link" || DEEZER_SHORT.contains(&host) {
                return Some(Linked::Short);
            }
            let service = match host {
                "open.spotify.com" => "spotify",
                "deezer.com" => "deezer",
                _ => return None,
            };
            (service, link::segments(&url))
        }
        _ => return None,
    };
    // La langue qui précède parfois le genre (`intl-fr`, `fr`) est sautée.
    let at = parts
        .iter()
        .position(|part| matches!(*part, "track" | "album" | "playlist"))?;
    let kind = parts[at];
    let id = parts
        .get(at + 1)
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))?;
    let external = format!("{PREFIX}{service}:{kind}:{id}");
    match kind {
        "track" => Some(Linked::Track(external)),
        _ => Some(Linked::Playlist(external)),
    }
}

/// La playlist ou l'album `id`, titres retrouvés sur YouTube Music. Le résultat est gardé en
/// mémoire, car la page le redemande plusieurs fois.
pub(crate) async fn playlist(api: &YtMusic, id: &str) -> Result<PlaylistDetail> {
    static READ: OnceLock<tokio::sync::Mutex<HashMap<String, PlaylistDetail>>> = OnceLock::new();
    let mut read = READ.get_or_init(Default::default).lock().await;
    if let Some(detail) = read.get(id) {
        return Ok(detail.clone());
    }
    let source = source(id).await?;
    let tracks: Vec<Track> = tops::resolve(api, source.wanted)
        .await
        .into_iter()
        .enumerate()
        .map(|(index, song)| wire::track(song, index as u32))
        .collect();
    if tracks.is_empty() {
        bail!("no track of {id} could be found");
    }
    let detail = PlaylistDetail {
        playlist: Playlist {
            id: id.to_owned(),
            name: source.name,
            owner: source.owner,
            cover: source.cover,
            track_count: tracks.len() as u32,
            read_only: true,
            ..Playlist::default()
        },
        tracks,
        continuation: None,
    };
    read.insert(id.to_owned(), detail.clone());
    Ok(detail)
}

/// Le titre seul que désigne `id`.
pub(crate) async fn track(api: &YtMusic, id: &str) -> Result<Track> {
    let song = tops::resolve(api, source(id).await?.wanted)
        .await
        .into_iter()
        .next()
        .with_context(|| format!("cannot find {id} on youtube music"))?;
    Ok(wire::track(song, 0))
}

/// Les playlists importées et gardées dans la bibliothèque.
pub(crate) fn saved() -> Vec<Playlist> {
    let Ok(bytes) = std::fs::read(store()) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        log::warn!("youtube: cannot read the saved playlists: {error}");
        Vec::new()
    })
}

/// Garde `playlist` dans la bibliothèque, ou remplace celle de même identifiant.
pub(crate) fn save(playlist: Playlist) -> Result<()> {
    change(|kept| {
        kept.retain(|other| other.id != playlist.id);
        kept.insert(0, playlist);
    })
}

/// Retire `id` de la bibliothèque.
pub(crate) fn forget(id: &str) -> Result<()> {
    change(|kept| kept.retain(|playlist| playlist.id != id))
}

fn change(edit: impl FnOnce(&mut Vec<Playlist>)) -> Result<()> {
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut kept = saved();
    edit(&mut kept);
    let path = store();
    let folder = path.parent().context("cannot place the saved playlists")?;
    std::fs::create_dir_all(folder).context("cannot create the data folder")?;
    std::fs::write(&path, serde_json::to_vec_pretty(&kept)?)
        .context("cannot write the saved playlists")
}

fn store() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ondelya")
        .join("playlists.json")
}

async fn source(id: &str) -> Result<Source> {
    let mut parts = id.strip_prefix(PREFIX).unwrap_or(id).split(':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("spotify"), Some(kind), Some(key)) => spotify(kind, key).await,
        (Some("deezer"), Some(kind), Some(key)) => deezer(kind, key).await,
        _ => bail!("unknown imported id {id}"),
    }
}

async fn deezer(kind: &str, key: &str) -> Result<Source> {
    let http = reqwest::Client::new();
    let wanted = |song: Song| Wanted {
        title: song.title,
        artist: song.artist.name,
    };
    Ok(match kind {
        "playlist" => {
            let about: DeezerPlaylist = tops::get(&http, &format!("/playlist/{key}")).await?;
            let songs: Songs = tops::get(
                &http,
                &format!("/playlist/{key}/tracks?limit={DEEZER_LIMIT}"),
            )
            .await?;
            Source {
                name: about.title,
                owner: about.creator.name,
                cover: about.picture_big,
                wanted: songs.data.into_iter().map(wanted).collect(),
            }
        }
        "album" => {
            let album: DeezerAlbum = tops::get(&http, &format!("/album/{key}")).await?;
            Source {
                name: album.title,
                owner: album.artist.name,
                cover: album.cover_big,
                wanted: album.tracks.data.into_iter().map(wanted).collect(),
            }
        }
        _ => {
            let song: Song = tops::get(&http, &format!("/track/{key}")).await?;
            Source {
                name: song.title.clone(),
                owner: song.artist.name.clone(),
                cover: None,
                wanted: vec![wanted(song)],
            }
        }
    })
}

async fn spotify(kind: &str, key: &str) -> Result<Source> {
    let page = reqwest::Client::new()
        .get(format!("{SPOTIFY_EMBED}/{kind}/{key}"))
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    embedded(&page)
}

/// Lit la collection que porte une page d'intégration de Spotify.
fn embedded(page: &str) -> Result<Source> {
    let (_, rest) = page
        .split_once(NEXT_DATA)
        .context("the spotify page carries no data")?;
    let (data, _) = rest
        .split_once("</script>")
        .context("the spotify data is cut short")?;
    let data: Value = serde_json::from_str(data).context("cannot read the spotify data")?;
    let entity = data
        .pointer("/props/pageProps/state/data/entity")
        .context("the spotify data has no entity")?;
    let text = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .replace('\u{a0}', " ")
    };
    // Le premier artiste suffit à la recherche et à la vérification.
    let first = |artists: String| {
        artists
            .split(", ")
            .next()
            .map(str::to_owned)
            .unwrap_or(artists)
    };
    let wanted: Vec<Wanted> = match entity.get("trackList").and_then(Value::as_array) {
        Some(listed) => listed
            .iter()
            .map(|song| Wanted {
                title: text(song, "title"),
                artist: first(text(song, "subtitle").replace(",  ", ", ")),
            })
            .collect(),
        None => vec![Wanted {
            title: text(entity, "title"),
            artist: entity
                .pointer("/artists/0/name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }],
    };
    let cover = entity
        .pointer("/coverArt/sources/0/url")
        .or_else(|| {
            entity
                .pointer("/visualIdentity/image")
                .and_then(Value::as_array)
                .and_then(|images| images.last())
                .and_then(|image| image.get("url"))
        })
        .and_then(Value::as_str)
        .map(str::to_owned);

    Ok(Source {
        name: text(entity, "name"),
        owner: text(entity, "subtitle"),
        cover,
        wanted,
    })
}
