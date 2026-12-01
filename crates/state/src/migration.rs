//! La copie des playlists d'un compte vers celles d'Ondelya. Ajout au projet Sonora
//! (GPL-3.0).

use std::sync::Arc;

use anyhow::{Result, bail};
use music::mine::{self, Entry};
use music::{MusicApi, Track};

/// Copie les titres likés, sous le nom `liked`, puis chaque playlist. Répond le nombre de
/// listes illisibles, et échoue si aucune n'a pu être lue.
pub(crate) async fn copy(client: Arc<dyn MusicApi>, liked: String) -> Result<usize> {
    let playlists = client.playlists().await?;
    let mut missed = 0;
    let mut read = 0;
    // La plus récente est rangée en tête : copier à rebours garde l'ordre du compte, et les
    // titres likés, copiés en dernier, viennent en premier.
    for playlist in playlists.into_iter().rev() {
        match tracks(&client, &playlist.id).await {
            Ok(tracks) => {
                let source = format!("spotify:{}", playlist.id);
                mine::create(
                    &playlist.name,
                    playlist.cover,
                    Some(source),
                    entries(tracks),
                )?;
                read += 1;
            }
            Err(error) => {
                log::warn!(
                    "migration: cannot read the playlist {}: {error:#}",
                    playlist.name
                );
                missed += 1;
            }
        }
    }
    match client.saved_tracks().await {
        Ok(tracks) if tracks.is_empty() => {}
        Ok(tracks) => {
            let source = Some("spotify:liked".to_owned());
            mine::create(&liked, None, source, entries(tracks))?;
            read += 1;
        }
        Err(error) => {
            log::warn!("migration: cannot read the liked songs: {error:#}");
            missed += 1;
        }
    }
    if read == 0 && missed > 0 {
        bail!("none of the {missed} playlists could be read");
    }
    Ok(missed)
}

async fn tracks(client: &Arc<dyn MusicApi>, id: &str) -> Result<Vec<Track>> {
    let detail = client.playlist(id).await?;
    let mut tracks = detail.tracks;
    let mut next = detail.continuation;
    while let Some(continuation) = next {
        let (more, following) = client.playlist_continuation(&continuation).await?;
        tracks.extend(more);
        next = following;
    }
    Ok(tracks)
}

fn entries(tracks: Vec<Track>) -> Vec<Entry> {
    tracks
        .into_iter()
        .filter(|track| !track.name.is_empty())
        .map(|track| Entry {
            // Le premier artiste suffit à la recherche et à la vérification.
            artist: track
                .artist_refs
                .first()
                .map_or_else(|| track.artists.clone(), |artist| artist.name.to_string()),
            title: track.name,
            cover: track.cover,
            track: None,
        })
        .collect()
}
