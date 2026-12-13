use gpui::{App, ElementId, PathPromptOptions};
use i18n::t;
use music::Playlist;
use state::{Outcome, Sonora, Toasts};
use ui::{Button, Vacancy};

/// The extension an exported playlist is saved with, read as UTF-8 by every player.
const PLAYLIST_EXTENSION: &str = "m3u8";

pub(crate) fn choose_button(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .label(t!("settings-choose-folder"))
        .on_click(|_, _, cx| choose_folder(cx))
}

pub(crate) fn unconfigured(id: impl Into<ElementId>) -> Vacancy {
    let id: ElementId = id.into();
    Vacancy::new(t!("library-local-unconfigured"))
        .spoken((id.clone(), "caption"))
        .icon("icons/folder-plus.svg")
        .action(choose_button(id).outline())
}

pub(crate) fn choose_folder(cx: &mut App) {
    prompt_folder(None, cx);
}

/// Chooses the folders for a local-only run and calls `then` once the app has switched to it.
/// Cancelling leaves the provider selection intact.
pub(crate) fn choose_offline_folder(then: fn(&mut App), cx: &mut App) {
    prompt_folder(Some(then), cx);
}

/// Opens the shared folder picker. With `offline` it also switches the app to the local source
/// and calls that function afterwards.
fn prompt_folder(offline: Option<fn(&mut App)>, cx: &mut App) {
    let receiver = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: true,
        prompt: None,
    });
    let library = Sonora::global(cx).library.clone();
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(paths))) = receiver.await else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        if let Some(then) = offline {
            cx.update(|cx| {
                let session = Sonora::global(cx).session.clone();
                session.update(cx, |session, cx| session.use_local(cx));
                then(cx);
            });
        }
        library.update(cx, |library, cx| library.add_local_folders(paths, cx));
    })
    .detach();
}

/// Asks for music files, or whole folders when `folders`, and imports them into the app. They
/// join the local playlist `playlist` when one is named.
pub(crate) fn import_music(folders: bool, playlist: Option<String>, cx: &mut App) {
    let receiver = cx.prompt_for_paths(PathPromptOptions {
        files: !folders,
        directories: folders,
        multiple: true,
        prompt: None,
    });
    let library = Sonora::global(cx).library.clone();
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(paths))) = receiver.await else {
            return;
        };
        library.update(cx, |library, cx| {
            library.import_music(paths, playlist, folders, cx)
        });
    })
    .detach();
}

/// The buttons that bring music in: files, a folder to copy, and a folder to read in place.
pub(crate) fn import_buttons(playlist: Option<String>) -> Vec<Button> {
    let files = playlist.clone();
    let mut buttons = vec![
        Button::new("import-music")
            .icon("icons/file-music.svg")
            .tooltip("menu-import-music")
            .on_click(move |_, _, cx| import_music(false, files.clone(), cx)),
    ];
    let folder = playlist.clone();
    buttons.push(
        Button::new("import-folder")
            .icon("icons/folder-plus.svg")
            .tooltip("menu-import-folder")
            .on_click(move |_, _, cx| import_music(true, folder.clone(), cx)),
    );
    if playlist.is_none() {
        buttons.push(
            Button::new("read-folder")
                .icon("icons/folder-open.svg")
                .tooltip("menu-read-folder")
                .on_click(|_, _, cx| choose_folder(cx)),
        );
    }
    buttons
}

/// Asks for an M3U or M3U8 file and reads it into a new local playlist.
pub(crate) fn import_playlist(cx: &mut App) {
    let receiver = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: None,
    });
    let library = Sonora::global(cx).library.clone();
    cx.spawn(async move |cx| {
        let path = match receiver.await {
            Ok(Ok(Some(paths))) => paths.into_iter().next(),
            Ok(Err(error)) => {
                log::warn!("library: cannot open the file dialog: {error:#}");
                cx.update(|cx| Toasts::show(Outcome::Failed, "toast-file-dialog-failed", cx));
                None
            }
            _ => None,
        };
        let Some(path) = path else {
            return;
        };
        library.update(cx, |library, cx| library.import_playlist(path, cx));
    })
    .detach();
}

/// Asks where to save a local playlist and writes it there as M3U8.
pub(crate) fn export_playlist(playlist: Playlist, cx: &mut App) {
    let name = playlist
        .name
        .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "-");
    let directory = dirs::audio_dir()
        .or_else(dirs::document_dir)
        .or_else(dirs::home_dir)
        .unwrap_or_default();
    let receiver =
        cx.prompt_for_new_path(&directory, Some(&format!("{name}.{PLAYLIST_EXTENSION}")));
    let library = Sonora::global(cx).library.clone();
    cx.spawn(async move |cx| {
        let path = match receiver.await {
            Ok(Ok(path)) => path,
            Ok(Err(error)) => {
                log::warn!("library: cannot open the file dialog: {error:#}");
                cx.update(|cx| Toasts::show(Outcome::Failed, "toast-file-dialog-failed", cx));
                None
            }
            Err(_) => None,
        };
        let Some(path) = path else {
            return;
        };
        library.update(cx, |library, cx| {
            library.export_playlist(playlist.id, path, cx)
        });
    })
    .detach();
}
