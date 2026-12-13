//! The app's own music folder: one sub-folder per local playlist, and the copying of imported
//! files into them.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

/// The sub-folder that receives music imported outside any playlist.
const LOOSE: &str = "Importations";

/// What a music file ends in, matching what the local library scans.
const AUDIO: &[&str] = &[
    "mp3", "flac", "m4a", "mp4", "aac", "ogg", "oga", "opus", "wav", "aiff", "aif", "aifc", "wv",
    "ape", "webm", "mka",
];

/// Files that travel with music and are copied along with it: lyrics and cover pictures.
const COMPANIONS: &[&str] = &["lrc", "jpg", "jpeg", "png"];

/// Where the app keeps the music imported into it.
pub fn root() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ondelya")
        .join("Musique")
}

/// The folder of the playlist called `name`, or the loose imports folder without a usable name.
pub fn folder(name: Option<&str>) -> PathBuf {
    let clean: String = name
        .unwrap_or_default()
        .chars()
        .map(|letter| match letter {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            letter if letter.is_control() => '-',
            letter => letter,
        })
        .collect();
    let clean = clean.trim().trim_end_matches('.');
    match clean.is_empty() {
        true => root().join(LOOSE),
        false => root().join(clean),
    }
}

/// Copies the music among `sources`, files or whole folders, into the folder of `name`. The
/// originals are left alone. Answers where each music file now is, in a stable order. A file
/// already there with the same size is not copied twice.
pub fn copy(sources: &[PathBuf], name: Option<&str>) -> Result<Vec<PathBuf>> {
    let target = folder(name);
    std::fs::create_dir_all(&target)
        .with_context(|| format!("cannot create {}", target.display()))?;
    let mut found = Vec::new();
    for source in sources {
        walk(source, &mut found);
    }
    let mut copied = Vec::new();
    for file in found {
        let audio = has_extension(&file, AUDIO);
        // a file already inside the app's folder stays where it is
        if file.starts_with(root()) {
            if audio {
                copied.push(file);
            }
            continue;
        }
        match place(&file, &target) {
            Ok(placed) if audio => copied.push(placed),
            Ok(_) => {}
            Err(error) => log::warn!("import: {error:#}"),
        }
    }
    Ok(copied)
}

/// Gathers the music and companion files under `path`, without following folder links.
fn walk(path: &Path, found: &mut Vec<PathBuf>) {
    if path.is_dir() {
        let Ok(entries) = std::fs::read_dir(path) else {
            log::warn!("import: cannot read {}", path.display());
            return;
        };
        let mut inside: Vec<_> = entries
            .flatten()
            .filter(|entry| !entry.file_type().is_ok_and(|kind| kind.is_symlink()))
            .map(|entry| entry.path())
            .collect();
        inside.sort();
        for entry in inside {
            walk(&entry, found);
        }
    } else if has_extension(path, AUDIO) || has_extension(path, COMPANIONS) {
        found.push(path.to_path_buf());
    }
}

fn has_extension(path: &Path, wanted: &[&str]) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| wanted.contains(&extension.to_ascii_lowercase().as_str()))
}

/// Copies `file` into `target`, numbering the name when another file already holds it.
fn place(file: &Path, target: &Path) -> Result<PathBuf> {
    let size = std::fs::metadata(file)
        .with_context(|| format!("cannot read {}", file.display()))?
        .len();
    let stem = file.file_stem().unwrap_or_default().to_string_lossy();
    let extension = file.extension().unwrap_or_default().to_string_lossy();
    let mut number = 1;
    loop {
        let name = match number {
            1 => format!("{stem}.{extension}"),
            _ => format!("{stem} ({number}).{extension}"),
        };
        let candidate = target.join(name);
        match std::fs::metadata(&candidate) {
            Ok(held) if held.len() == size => return Ok(candidate),
            Ok(_) => number += 1,
            Err(_) => {
                std::fs::copy(file, &candidate)
                    .with_context(|| format!("cannot copy {}", file.display()))?;
                return Ok(candidate);
            }
        }
    }
}
