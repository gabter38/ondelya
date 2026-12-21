//! The "Titre / Clip" tabs of the fullscreen player and the video they put over the cover.

use gpui::prelude::*;
use gpui::{App, Bounds, Context, Entity, Pixels, Task, Window, div, px};
use i18n::t;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use state::{Io, Playback, PlaybackState};
use ui::{ActiveTheme as _, Motion, Motioned as _};

use super::fullscreen::FullscreenView;

const TAB: f32 = 96.;

/// Whether this build can draw a video inside the window.
pub(super) const SUPPORTED: bool = cfg!(target_os = "windows");

#[derive(Default)]
pub(super) struct Clip {
    on: bool,
    /// The song the clip belongs to. Another one playing closes the clip.
    track: Option<String>,
    video: Option<webview::Inset>,
    /// The video found and not yet on screen.
    id: Option<String>,
    missing: bool,
    finding: Option<Task<()>>,
    /// Whether the song was playing and should resume when the clip closes.
    resume: bool,
    /// Set once the pause has taken effect, so that playing again afterwards means the user
    /// asked for the song back.
    paused: bool,
}

impl Clip {
    pub(super) fn on(&self) -> bool {
        self.on
    }

    /// Drops the video and, when `resume` asks for it, carries on with the song.
    pub(super) fn close(&mut self, playback: &Entity<Playback>, resume: bool, cx: &mut App) {
        if !self.on {
            return;
        }
        let was_playing = std::mem::take(self).resume;
        if resume && was_playing {
            playback.update(cx, |playback, cx| playback.resume(cx));
        }
    }

    pub(super) fn open(&mut self, playback: &Entity<Playback>, cx: &mut Context<FullscreenView>) {
        if self.on {
            return;
        }
        let Some(track) = playback.read(cx).shown_track(cx) else {
            return;
        };
        let playing = matches!(playback.read(cx).state(), PlaybackState::Playing);
        self.on = true;
        self.track = track.id.clone();
        self.resume = playing;
        self.paused = false;
        if playing {
            playback.update(cx, |playback, cx| playback.pause(cx));
        }
        let search = Io::global(cx).spawn(state::clip::find(track.name, track.artists));
        let playback = playback.clone();
        self.finding = Some(cx.spawn(async move |this, cx| {
            let found = search.await;
            this.update(cx, |this, cx| {
                match found {
                    Ok(Ok(Some(id))) => this.clip.found(Some(id)),
                    Ok(Ok(None)) => this.clip.found(None),
                    Ok(Err(error)) => {
                        log::warn!("clip: {error:#}");
                        this.clip.close(&playback, true, cx);
                    }
                    Err(error) => {
                        log::warn!("clip: the search stopped: {error}");
                        this.clip.close(&playback, true, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Remembers the answer of the search. The window of the video is made on the next render.
    fn found(&mut self, id: Option<String>) {
        self.finding = None;
        self.missing = id.is_none();
        self.id = id;
    }

    /// Keeps the video over the cover, and closes it once it no longer fits what is playing.
    pub(super) fn sync(
        &mut self,
        playback: &Entity<Playback>,
        cover: Bounds<Pixels>,
        hidden: bool,
        window: &Window,
        cx: &mut App,
    ) {
        if !self.on {
            return;
        }
        let (track, playing) = {
            let playback = playback.read(cx);
            (
                playback.shown_track(cx).and_then(|track| track.id),
                matches!(playback.state(), PlaybackState::Playing),
            )
        };
        self.paused |= !playing;
        if track != self.track {
            return self.close(playback, false, cx);
        }
        if playing && self.paused {
            return self.close(playback, false, cx);
        }
        if self.video.is_none()
            && let Some(id) = self.id.take()
        {
            match parent(window).map(|parent| webview::Inset::open(parent, &id)) {
                Some(Ok(video)) => self.video = Some(video),
                Some(Err(error)) => log::warn!("clip: {error:#}"),
                None => log::warn!("clip: the window has no handle"),
            }
        }
        if let Some(video) = &self.video {
            let scale = window.scale_factor();
            let width = cover.size.width.as_f32() * scale;
            let height = width * 9. / 16.;
            let top = cover.origin.y.as_f32() * scale + (cover.size.height.as_f32() * scale - height) / 2.;
            video.place(
                (cover.origin.x.as_f32() * scale) as i32,
                top as i32,
                width as i32,
                height as i32,
                !hidden,
            );
        }
    }

    pub(super) fn missing(&self) -> bool {
        self.missing
    }
}

fn parent(window: &Window) -> Option<isize> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

/// The two tabs above the cover, with a pill that slides to the chosen one.
pub(super) fn tabs(
    clip: &Clip,
    playback: &Entity<Playback>,
    cx: &mut Context<FullscreenView>,
) -> impl IntoElement {
    let theme = *cx.theme();
    let on = clip.on();
    let tab = |id: &'static str, label, chosen: bool| {
        div()
            .id(id)
            .w(px(TAB))
            .py_1()
            .flex()
            .justify_center()
            .cursor_pointer()
            .opacity(if chosen { 1. } else { 0.55 })
            .child(label)
    };
    let song = playback.clone();
    let video = playback.clone();
    let pill = div()
        .absolute()
        .top(px(4.))
        .bottom(px(4.))
        .w(px(TAB))
        .rounded_full()
        .bg(theme.foreground.opacity(0.14))
        .motion(("clip-pill", on as usize), Motion::Slow, move |this, t| {
            let at = if on { t } else { 1. - t };
            this.left(px(4. + TAB * at))
        });
    let pair = div()
        .relative()
        .flex()
        .p(px(4.))
        .rounded_full()
        .border_1()
        .border_color(theme.foreground.opacity(0.14))
        .child(pill)
        .child(tab("clip-song", t!("player-tab-song"), !on).on_click(cx.listener(
            move |this, _, _, cx| {
                this.clip.close(&song, true, cx);
                cx.notify();
            },
        )))
        .child(tab("clip-video", t!("player-tab-clip"), on).on_click(cx.listener(
            move |this, _, _, cx| {
                this.clip.open(&video, cx);
                cx.notify();
            },
        )));
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .child(pair)
        .when(clip.missing(), |this| {
            this.child(div().opacity(0.6).child(t!("player-clip-missing")))
        })
}
