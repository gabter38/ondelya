//! Les Tops : les classements publics de Deezer (sans compte), chaque titre étant retrouvé sur
//! YouTube Music pour être lu, comme le font les bots de musique. Ajout au projet Sonora
//! (GPL-3.0).

use anyhow::{Context as _, Result};
use futures::{StreamExt as _, stream};
use music::{Genre, GenreDetail, GenreItem, GenreSection};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use ytmusic::YtMusic;

use crate::{search, wire};

/// Marque les genres qui sont des Tops, face aux catégories de YouTube.
pub(crate) const PREFIX: &str = "tops:";
const DEEZER: &str = "https://api.deezer.com";
/// Combien de titres un classement affiche.
const LIMIT: usize = 50;
/// Combien de titres par rangée.
const ROW: usize = 10;
/// Recherches YouTube menées en même temps.
const AT_ONCE: usize = 6;

#[derive(Deserialize)]
struct Listed<T> {
    data: Vec<T>,
}

#[derive(Deserialize)]
struct DeezerGenre {
    id: u64,
    name: String,
    picture_medium: Option<String>,
}

#[derive(Deserialize)]
struct DeezerTrack {
    title: String,
    artist: DeezerArtist,
}

#[derive(Deserialize)]
struct DeezerArtist {
    name: String,
}

pub(crate) async fn get<T: DeserializeOwned>(http: &reqwest::Client, path: &str) -> Result<T> {
    http.get(format!("{DEEZER}{path}"))
        .header("Accept-Language", "fr")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .with_context(|| format!("cannot read the deezer answer for {path}"))
}

/// Un titre à retrouver sur YouTube Music.
pub(crate) struct Wanted {
    pub(crate) title: String,
    pub(crate) artist: String,
}

/// Retrouve chaque titre, dans l'ordre demandé. Un titre introuvable est laissé de côté.
pub(crate) async fn resolve(api: &YtMusic, wanted: Vec<Wanted>) -> Vec<ytmusic::Track> {
    resolve_each(api, wanted)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// La réponse pour chaque titre voulu, à sa place.
pub(crate) async fn resolve_each(
    api: &YtMusic,
    wanted: Vec<Wanted>,
) -> Vec<Option<ytmusic::Track>> {
    stream::iter(wanted)
        .map(|wanted| async move {
            let query = format!("{} {}", wanted.title, wanted.artist);
            match search::tracks(api, &query).await {
                Ok(candidates) => pick(candidates, &wanted),
                Err(error) => {
                    log::warn!("youtube: cannot search the wanted track {query}: {error:#}");
                    None
                }
            }
        })
        .buffered(AT_ONCE)
        .collect()
        .await
}

fn title(id: u64, name: &str) -> String {
    match id {
        0 => "Top général".to_owned(),
        _ => format!("Top {name}"),
    }
}

/// Le résultat qui correspond au titre voulu : même titre et même artiste, sinon un titre
/// identique. Rien plutôt qu'un autre morceau.
fn pick(candidates: Vec<ytmusic::Track>, wanted: &Wanted) -> Option<ytmusic::Track> {
    let title = plain(core(&wanted.title));
    let artist = plain(&wanted.artist);
    if title.is_empty() {
        return None;
    }
    let playable: Vec<ytmusic::Track> = candidates
        .into_iter()
        .filter(|song| song.video_id.is_some())
        .collect();
    let at = playable
        .iter()
        .position(|song| {
            let found = plain(&song.title);
            found.contains(&title)
                && (found.contains(&artist)
                    || song
                        .artists
                        .iter()
                        .any(|by| plain(&by.name).contains(&artist)))
        })
        .or_else(|| {
            playable
                .iter()
                .position(|song| plain(core(&song.title)) == title)
        })?;
    playable.into_iter().nth(at)
}

/// Le titre sans ses mentions entre parenthèses ou crochets.
fn core(title: &str) -> &str {
    match title.find(['(', '[']) {
        Some(at) if at > 0 => &title[..at],
        _ => title,
    }
}

/// Les lettres et chiffres en minuscules, pour comparer sans la ponctuation.
fn plain(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Une carte par genre que Deezer classe.
pub(crate) async fn genres() -> Result<Vec<Genre>> {
    let listed: Listed<DeezerGenre> = get(&reqwest::Client::new(), "/genre").await?;

    Ok(listed
        .data
        .into_iter()
        .map(|genre| Genre {
            id: format!("{PREFIX}{}", genre.id),
            name: title(genre.id, &genre.name),
            cover: genre.picture_medium,
        })
        .collect())
}

/// Le classement d'un genre, dans l'ordre de Deezer. Un titre introuvable sur YouTube est
/// laissé de côté.
pub(crate) async fn chart(api: &YtMusic, genre_id: &str) -> Result<GenreDetail> {
    let id: u64 = genre_id.parse().context("invalid chart id")?;
    let http = reqwest::Client::new();
    let genre_path = format!("/genre/{id}");
    let chart_path = format!("/chart/{id}/tracks?limit={LIMIT}");
    let (genre, ranked) = tokio::join!(
        get::<DeezerGenre>(&http, &genre_path),
        get::<Listed<DeezerTrack>>(&http, &chart_path),
    );

    let wanted = ranked?
        .data
        .into_iter()
        .map(|track| Wanted {
            title: track.title,
            artist: track.artist.name,
        })
        .collect();
    let items: Vec<GenreItem> = resolve(api, wanted)
        .await
        .into_iter()
        .enumerate()
        .map(|(index, song)| GenreItem::Track(wire::track(song, index as u32)))
        .collect();

    Ok(GenreDetail {
        name: genre
            .map(|genre| title(id, &genre.name))
            .unwrap_or_default(),
        sections: items
            .chunks(ROW)
            .enumerate()
            .map(|(row, items)| GenreSection {
                title: format!("Titres {} à {}", row * ROW + 1, row * ROW + items.len()),
                items: items.to_vec(),
            })
            .collect(),
    })
}
