//! Les playlists propres à Ondelya : gardées sur cet ordinateur et modifiables sans compte.
//! Celles d'un compte importé y sont copiées une fois, rien n'est renvoyé vers le service
//! d'origine. Ajout au projet Sonora (GPL-3.0).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::{Playlist, Track};

/// Marque les identifiants de ces playlists.
pub const PREFIX: &str = "ext:ondelya:";

/// Un titre d'une playlist. Un titre importé n'a que son nom et son artiste jusqu'à ce que le
/// lecteur le retrouve.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Entry {
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub cover: Option<String>,
    #[serde(default)]
    pub track: Option<Track>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Kept {
    pub playlist: Playlist,
    pub entries: Vec<Entry>,
    /// L'identifiant de la playlist d'origine, pour ne pas l'importer deux fois.
    #[serde(default)]
    pub source: Option<String>,
}

impl Kept {
    /// La playlist, nombre de titres et pochette à jour.
    pub fn listed(&self) -> Playlist {
        let mut playlist = self.playlist.clone();
        playlist.track_count = self.entries.len() as u32;
        if playlist.cover.is_none() {
            playlist.cover = self.entries.iter().find_map(|entry| entry.cover.clone());
        }
        playlist
    }
}

/// Si `id` désigne une playlist gardée ici.
pub fn is_mine(id: &str) -> bool {
    id.starts_with(PREFIX)
}

/// Toutes les playlists, la plus récente d'abord.
pub fn all() -> Result<Vec<Kept>> {
    read(&store())
}

pub fn get(id: &str) -> Result<Kept> {
    all()?
        .into_iter()
        .find(|kept| kept.playlist.id == id)
        .with_context(|| format!("no kept playlist {id}"))
}

/// Applique `edit` à toutes les playlists et les enregistre. Un fichier illisible est laissé
/// tel quel plutôt qu'écrasé.
pub fn change<T>(edit: impl FnOnce(&mut Vec<Kept>) -> Result<T>) -> Result<T> {
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let path = store();
    let mut kept = read(&path)?;
    let answer = edit(&mut kept)?;
    let folder = path.parent().context("cannot place the kept playlists")?;
    std::fs::create_dir_all(folder).context("cannot create the data folder")?;
    let draft = path.with_extension("tmp");
    std::fs::write(&draft, serde_json::to_vec(&kept)?)
        .and_then(|()| std::fs::rename(&draft, &path))
        .context("cannot write the kept playlists")?;
    Ok(answer)
}

/// Applique `edit` à la playlist `id`.
pub fn edit<T>(id: &str, edit: impl FnOnce(&mut Kept) -> Result<T>) -> Result<T> {
    change(|all| {
        let kept = all
            .iter_mut()
            .find(|kept| kept.playlist.id == id)
            .with_context(|| format!("no kept playlist {id}"))?;
        edit(kept)
    })
}

/// Crée une playlist et répond son identifiant. Une `source` déjà importée n'est pas copiée de
/// nouveau, pour garder les changements faits ici : la réponse est alors `None`.
pub fn create(
    name: &str,
    cover: Option<String>,
    source: Option<String>,
    entries: Vec<Entry>,
) -> Result<Option<String>> {
    change(|all| {
        if source.is_some() && all.iter().any(|kept| kept.source == source) {
            return Ok(None);
        }
        let id = format!("{PREFIX}playlist:{:032x}", fresh(all.len()));
        all.insert(
            0,
            Kept {
                playlist: Playlist {
                    id: id.clone(),
                    name: name.to_owned(),
                    owner: "Ondelya".to_owned(),
                    owned: true,
                    cover,
                    ..Playlist::default()
                },
                entries,
                source,
            },
        );
        Ok(Some(id))
    })
}

/// Un identifiant qui ne revient pas : l'heure, et le rang pour deux créations simultanées.
fn fresh(rank: usize) -> u128 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    (now << 16) | (rank as u128 & 0xffff)
}

fn read(path: &Path) -> Result<Vec<Kept>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("cannot read the kept playlists"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).context("cannot open the kept playlists"),
    }
}

fn store() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ondelya")
        .join("mes-playlists.json")
}
