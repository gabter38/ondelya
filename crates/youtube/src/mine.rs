//! La lecture des playlists gardées par Ondelya : leurs titres importés sont retrouvés sur
//! YouTube Music à la première ouverture. Ajout au projet Sonora (GPL-3.0).

use anyhow::{Result, bail};
use music::mine::{self, Kept};
use music::{PlaylistDetail, Track};
use ytmusic::YtMusic;

use crate::tops::{self, Wanted};
use crate::wire;

/// Le nombre de titres retrouvés entre deux enregistrements.
const BATCH: usize = 24;

/// La playlist `id`, après avoir cherché les titres qui ne sont pas encore retrouvés.
pub(crate) async fn playlist(api: &YtMusic, id: &str) -> Result<PlaylistDetail> {
    // Une seule recherche à la fois : la page redemande la playlist plusieurs fois.
    static SEARCHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _searching = SEARCHING.lock().await;
    let pending: Vec<(String, String)> = mine::get(id)?
        .entries
        .into_iter()
        .filter(|entry| entry.track.is_none())
        .map(|entry| (entry.title, entry.artist))
        .collect();
    for batch in pending.chunks(BATCH) {
        let wanted = batch
            .iter()
            .map(|(title, artist)| Wanted {
                title: title.clone(),
                artist: artist.clone(),
            })
            .collect();
        let found = tops::resolve_each(api, wanted).await;
        mine::edit(id, |kept| {
            for ((title, artist), song) in batch.iter().zip(found) {
                let Some(song) = song else { continue };
                let track = wire::track(song, 0);
                for entry in kept.entries.iter_mut().filter(|entry| {
                    entry.track.is_none() && &entry.title == title && &entry.artist == artist
                }) {
                    entry.track = Some(track.clone());
                }
            }
            Ok(())
        })?;
    }
    let kept = mine::get(id)?;
    let tracks = found(&kept);
    if tracks.is_empty() && !kept.entries.is_empty() {
        bail!("no track of {id} could be found");
    }
    let mut playlist = kept.listed();
    playlist.track_count = tracks.len() as u32;
    Ok(PlaylistDetail {
        playlist,
        tracks,
        continuation: None,
    })
}

/// Les titres déjà retrouvés, sans aucune recherche.
pub(crate) fn found(kept: &Kept) -> Vec<Track> {
    kept.entries
        .iter()
        .filter_map(|entry| entry.track.clone())
        .collect()
}
