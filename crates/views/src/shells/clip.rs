//! The "Titre / Clip" tabs of the fullscreen player and the music video they put over the cover.
//!
//! The video has no controls of its own: it follows the player of the app, which plays it, pauses
//! it, seeks it and sets its volume. The song goes on silently beside it.

use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{App, Bounds, Context, Entity, Pixels, Task, Window, div, px};
use i18n::t;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use state::{Io, Playback, PlaybackState};
use ui::{ActiveTheme as _, Motion, Motioned as _};

use super::fullscreen::FullscreenView;

const TAB: f32 = 96.;
/// How long the cover takes to become the video, and back.
const FLIGHT: Duration = Duration::from_millis(340);
/// Music videos are mastered louder than the songs the app plays after its own levelling: this
/// brings the video down to about the same loudness.
const TRIM: f32 = 0.55;

/// Whether this build can draw a video inside the window.
pub(super) const SUPPORTED: bool = cfg!(target_os = "windows");

#[derive(Default)]
pub(super) struct Clip {
    /// The song a search was made for, or is being made for.
    looked: Option<String>,
    finding: Option<Task<()>>,
    /// The official video of that song. Without one, the tabs are not offered at all.
    found: Option<String>,
    /// Whether the video tab is the chosen one.
    on: bool,
    video: Option<webview::Inset>,
    /// When the cover started to become the video, or the video the cover.
    flight: Option<(Instant, bool)>,
    /// What the video was last told: playing, and its volume in percent.
    told: Option<(bool, i32)>,
    /// The seeks the video has followed.
    seeks: u64,
    /// Whether the video was last seen full screen, and whether the window went full screen
    /// with it, so that it is the window that goes back.
    fs_seen: bool,
    os: bool,
}

impl Clip {
    pub(super) fn on(&self) -> bool {
        self.on
    }

    /// Whether the video tab is worth offering for the song that is shown.
    pub(super) fn offered(&self) -> bool {
        self.found.is_some() || self.on
    }

    /// How much of the cover shows, 1 on the title tab and 0 once the video has replaced it.
    pub(super) fn cover_opacity(&self) -> f32 {
        1. - self.progress()
    }

    /// How far the cover has become the video, from 0 to 1.
    fn progress(&self) -> f32 {
        let Some((since, opening)) = self.flight else {
            return if self.on { 1. } else { 0. };
        };
        let t = (since.elapsed().as_secs_f32() / FLIGHT.as_secs_f32()).min(1.);
        let eased = 1. - (1. - t).powi(3);
        if opening { eased } else { 1. - eased }
    }

    /// Goes back to the song at once, with no flight, and gives it its sound back.
    pub(super) fn close(&mut self, playback: &Entity<Playback>, cx: &mut App) {
        let was_on = self.on || self.video.is_some();
        self.on = false;
        self.flight = None;
        self.told = None;
        self.video = None;
        self.fs_seen = false;
        self.os = false;
        if was_on {
            playback.update(cx, |playback, _| playback.set_clip_silence(false));
        }
    }

    pub(super) fn open(&mut self, playback: &Entity<Playback>, cx: &mut App) {
        if self.on || self.found.is_none() {
            return;
        }
        self.on = true;
        self.told = None;
        self.seeks = playback.read(cx).seeks();
        self.flight = Some((Instant::now(), true));
        playback.update(cx, |playback, _| playback.set_clip_silence(true));
    }

    /// The video tab is left: the video flies back to the cover, then goes.
    pub(super) fn leave(&mut self, playback: &Entity<Playback>, cx: &mut App) {
        if !self.on {
            return;
        }
        self.on = false;
        self.flight = Some((Instant::now(), false));
        playback.update(cx, |playback, _| playback.set_clip_silence(false));
    }

    /// Looks for the official video of the song that is shown, and keeps the video over the cover.
    pub(super) fn sync(
        &mut self,
        playback: &Entity<Playback>,
        cover: Bounds<Pixels>,
        hidden: bool,
        window: &mut Window,
        cx: &mut Context<FullscreenView>,
    ) {
        if !SUPPORTED {
            return;
        }
        let track = playback.read(cx).shown_track(cx);
        let key = track.as_ref().map(|track| {
            track
                .id
                .clone()
                .unwrap_or_else(|| format!("{}|{}", track.name, track.artists))
        });
        if key != self.looked {
            self.close(playback, cx);
            self.looked = key;
            self.found = None;
            self.finding = None;
            if let Some(track) = track.as_ref()
                && !track.id.as_deref().is_some_and(music::is_local_id)
            {
                self.look_for(track.name.clone(), track.artists.clone(), cx);
            }
            return;
        }

        // The video is loaded as soon as the song has one, hidden and paused, so that the tab
        // shows it at once instead of after the page has started up.
        if self.video.is_none()
            && let Some(id) = self.found.clone()
        {
            match parent(window).map(|parent| webview::Inset::open(parent, &id)) {
                Some(Ok(video)) => self.video = Some(video),
                Some(Err(error)) => {
                    log::warn!("clip: {error:#}");
                    self.found = None;
                    self.close(playback, cx);
                }
                None => log::warn!("clip: the window has no handle"),
            }
        }
        let Some(video) = &self.video else {
            return;
        };
        if video.failed() {
            log::warn!("clip: the video cannot be played in the page");
            self.found = None;
            return self.close(playback, cx);
        }

        // The window goes full screen with the video, and back with it, unless it already was.
        let full = video.fullscreen();
        if full != self.fs_seen {
            self.fs_seen = full;
            match (full, window.is_fullscreen()) {
                (true, false) => {
                    window.toggle_fullscreen();
                    self.os = true;
                }
                (false, true) if self.os => {
                    window.toggle_fullscreen();
                    self.os = false;
                }
                _ => self.os = false,
            }
        }
        if full || video.moving() {
            window.request_animation_frame();
        }

        let progress = self.progress();
        if self
            .flight
            .is_some_and(|(since, _)| since.elapsed() >= FLIGHT)
        {
            self.flight = None;
            if !self.on {
                // Back on the cover: the video waits, paused and hidden, for the next visit.
                self.told = None;
                video.drive(false, 0., None);
            }
        }
        if !self.on && self.flight.is_none() {
            video.place(0, 0, 1, 1, 0, false);
            return;
        }
        if self.flight.is_some() || !video.ready() {
            window.request_animation_frame();
        }

        // The square cover turns into a 16:9 frame of the same width, with the same corners.
        let scale = window.scale_factor();
        let width = cover.size.width.as_f32() * scale;
        let side = cover.size.height.as_f32() * scale;
        let height = side + (width * 9. / 16. - side) * progress;
        let top = cover.origin.y.as_f32() * scale + (side - height) / 2.;
        let radius = cx.theme().radius.as_f32() * 2. * scale;
        video.place(
            (cover.origin.x.as_f32() * scale) as i32,
            top as i32,
            width as i32,
            height as i32,
            radius as i32,
            !hidden,
        );

        if !video.ready() || !self.on {
            return;
        }
        let (playing, level, seeks, fraction) = {
            let playback = playback.read(cx);
            let fraction = playback
                .shown_track(cx)
                .map(|track| track.duration)
                .filter(|total| !total.is_zero())
                .map(|total| playback.live_position().as_secs_f32() / total.as_secs_f32());
            (
                matches!(
                    playback.state(),
                    PlaybackState::Playing | PlaybackState::Loading
                ),
                playback.volume_gain() * TRIM,
                playback.seeks(),
                fraction,
            )
        };
        let percent = (level.clamp(0., 1.) * 100.).round() as i32;
        let first = self.told.is_none();
        let seek = (first || seeks != self.seeks).then_some(fraction).flatten();
        if self.told != Some((playing, percent)) || seek.is_some() {
            video.drive(playing, percent as f32 / 100., seek);
            self.told = Some((playing, percent));
            self.seeks = seeks;
        }
    }

    fn look_for(&mut self, title: String, artists: String, cx: &mut Context<FullscreenView>) {
        let search = Io::global(cx).spawn(state::clip::find(title, artists));
        let wanted = self.looked.clone();
        self.finding = Some(cx.spawn(async move |this, cx| {
            let found = search.await;
            this.update(cx, |this, cx| {
                if this.clip.looked != wanted {
                    return;
                }
                this.clip.finding = None;
                match found {
                    Ok(Ok(found)) => this.clip.found = found,
                    Ok(Err(error)) => log::warn!("clip: {error:#}"),
                    Err(error) => log::warn!("clip: the search stopped: {error}"),
                }
                cx.notify();
            })
            .ok();
        }));
    }
}

fn parent(window: &Window) -> Option<isize> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

/// The two tabs above the cover, with a pill that slides to the chosen one. They fade out as the
/// controls go to rest, since the cover then grows over the place they stand in.
pub(super) fn tabs(
    clip: &Clip,
    playback: &Entity<Playback>,
    hide: f32,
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
    div()
        .flex()
        .flex_none()
        .relative()
        .p(px(4.))
        .opacity((1. - hide * 2.).max(0.))
        .mb_3()
        .rounded_full()
        .border_1()
        .border_color(theme.foreground.opacity(0.14))
        .child(pill)
        .child(
            tab("clip-song", t!("player-tab-song"), !on).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.clip.leave(&song, cx);
                    cx.notify();
                },
            )),
        )
        .child(
            tab("clip-video", t!("player-tab-clip"), on).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.clip.open(&video, cx);
                    cx.notify();
                },
            )),
        )
}
