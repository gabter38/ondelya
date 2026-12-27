//! The Windows backend: a Win32 window hosting an InPrivate WebView2 controller. WebView2 and the
//! window both live on GPUI's main STA thread; its asynchronous setup and cookie callbacks are
//! dispatched by that thread's existing message loop.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_HOST_RESOURCE_ACCESS_KIND_ALLOW, CreateCoreWebView2EnvironmentWithOptions,
    ICoreWebView2, ICoreWebView2_2, ICoreWebView2_3, ICoreWebView2Controller,
    ICoreWebView2Environment10,
};
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, CoTaskMemPWSTR,
    ContainsFullScreenElementChangedEventHandler, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, ExecuteScriptCompletedHandler,
    GetCookiesCompletedHandler, WebMessageReceivedEventHandler,
};
use windows::Win32::Foundation::{E_POINTER, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, SetWindowRgn};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow,
    GetClientRect, GetParent, GetSystemMetrics, IsWindow, MINMAXINFO, MoveWindow, RegisterClassW,
    SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW, ShowWindow, WINDOW_EX_STYLE, WM_CLOSE,
    WM_GETMINMAXINFO, WM_NCDESTROY, WM_SIZE, WNDCLASSW, WS_CHILD, WS_CLIPSIBLINGS,
    WS_OVERLAPPEDWINDOW,
};
use windows::core::{BOOL, GUID, Interface as _, PCWSTR, PWSTR, w};

use crate::native::{Fetch, HEIGHT, MIN_HEIGHT, MIN_WIDTH, Reading, WIDTH};
use crate::{Cookie, Target};

pub(crate) fn supported() -> bool {
    true
}

thread_local! {
    /// Controllers are keyed by their host window so the Win32 callback can resize them.
    static CONTROLLERS: RefCell<HashMap<isize, ICoreWebView2Controller>> = RefCell::new(HashMap::new());
}

pub(crate) struct Window {
    hwnd: HWND,
    browser: Rc<RefCell<Option<Browser>>>,
    fetch: Rc<RefCell<Fetch>>,
}

/// COM objects that must stay alive for as long as the sign-in window is usable.
struct Browser {
    controller: ICoreWebView2Controller,
    view: ICoreWebView2,
    cookies: webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2CookieManager,
}

impl Window {
    pub(crate) fn open(target: &Target) -> Result<Self> {
        let hwnd = create_window(&target.title)?;
        let browser = Rc::new(RefCell::new(None));
        let begun = begin_environment(
            hwnd,
            &target.url,
            target.script.clone(),
            Rc::downgrade(&browser),
        );
        if let Err(error) = begun {
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(error);
        }
        // A scripted window is never looked at. WebView2 renders into a host that was never
        // shown all the same, so it stays hidden.
        if !target.scripted() {
            let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
        }

        Ok(Self {
            hwnd,
            browser,
            fetch: Rc::new(RefCell::new(Fetch::Idle)),
        })
    }

    /// True once the user closed and destroyed the host window.
    pub(crate) fn closed(&self) -> bool {
        !unsafe { IsWindow(Some(self.hwnd)) }.as_bool()
    }

    pub(crate) fn host(&self) -> Option<String> {
        let view = self.browser.borrow().as_ref()?.view.clone();
        let mut source = PWSTR::null();
        unsafe { view.Source(&mut source) }.ok()?;
        let source = CoTaskMemPWSTR::from(source).to_string();
        crate::native::host(&source)
    }

    /// Hands back a finished cookie fetch, or starts one when none is in flight.
    pub(crate) fn fetch(&mut self) -> Option<Vec<Cookie>> {
        let reading = self.fetch.borrow_mut().take();
        match reading {
            Reading::Done(cookies) => return Some(cookies),
            Reading::Waiting => return None,
            Reading::Start => {}
        }
        // The controller may not have arrived yet; the claimed slot goes back if it has not.
        let Some(cookies) = self
            .browser
            .borrow()
            .as_ref()
            .map(|browser| browser.cookies.clone())
        else {
            *self.fetch.borrow_mut() = Fetch::Idle;
            return None;
        };
        let slot = self.fetch.clone();
        let handler = GetCookiesCompletedHandler::create(Box::new(move |result, found| {
            let cookies = match result
                .and_then(|()| found.ok_or_else(|| windows::core::Error::from(E_POINTER)))
            {
                Ok(found) => read_cookies(&found),
                Err(error) => {
                    log::warn!("webview: cannot read sign-in cookies: {error}");
                    *slot.borrow_mut() = Fetch::Idle;
                    return Ok(());
                }
            };
            match cookies {
                Ok(cookies) => *slot.borrow_mut() = Fetch::Done(cookies),
                Err(error) => {
                    log::warn!("webview: cannot decode sign-in cookies: {error}");
                    *slot.borrow_mut() = Fetch::Idle;
                }
            }
            Ok(())
        }));
        if let Err(error) = unsafe { cookies.GetCookies(w!(""), &handler) } {
            log::warn!("webview: cannot start sign-in cookie fetch: {error}");
            *self.fetch.borrow_mut() = Fetch::Idle;
        }
        None
    }

    /// Navigates the view to `url`. Nothing happens before the controller has arrived.
    pub(crate) fn load(&self, url: &str) {
        let Some(view) = self
            .browser
            .borrow()
            .as_ref()
            .map(|browser| browser.view.clone())
        else {
            return;
        };
        let url = wide(url);
        if let Err(error) = unsafe { view.Navigate(PCWSTR(url.as_ptr())) } {
            log::warn!("webview: cannot load the sign-in url again: {error}");
        }
    }

    /// Runs `script` in the page, in the world the document-created script runs in. Nothing
    /// happens before the controller has arrived.
    pub(crate) fn run(&self, script: &str) {
        let Some(view) = self
            .browser
            .borrow()
            .as_ref()
            .map(|browser| browser.view.clone())
        else {
            return;
        };
        let script = wide(script);
        let handler = ExecuteScriptCompletedHandler::create(Box::new(|result, _value| {
            if let Err(error) = result {
                log::warn!("webview: the page refused a script: {error}");
            }
            Ok(())
        }));
        if let Err(error) = unsafe { view.ExecuteScript(PCWSTR(script.as_ptr()), &handler) } {
            log::warn!("webview: cannot run a script in the page: {error}");
        }
    }

    pub(crate) fn close(&self) {
        if let Some(browser) = self.browser.borrow_mut().take() {
            let _ = unsafe { browser.controller.Close() };
        }
        if !self.closed() {
            let _ = unsafe { DestroyWindow(self.hwnd) };
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.close();
    }
}

/// The made-up host the clip page is served from. YouTube refuses to play in a page that has no
/// web address of its own.
const CLIP_HOST: &str = "clip.ondelya.local";
const CLIP_ORIGIN: &str = "https://clip.ondelya.local/";
/// The clip page: YouTube's player with none of its own controls, and nothing to click on. The
/// song's player drives it through `sync`; the page only tells the app that it is ready, that
/// the video cannot be played, and offers a full screen button. A picture of the video covers
/// the player whenever it is not playing, so that nothing of YouTube's own interface, which
/// shows up on every pause, start and seek, is ever seen.
const CLIP_PAGE: &str = r#"<!doctype html><meta charset="utf-8"><meta name="referrer" content="strict-origin-when-cross-origin">
<style>
html,body{margin:0;height:100%;background:#000;overflow:hidden;user-select:none}
body:not(.awake){cursor:none}
#box{position:absolute;inset:0;overflow:hidden}
#box iframe,#p{position:absolute;left:0;top:0;width:100%;height:100%;border:0;pointer-events:none;transform:scale(1.16)}
#cv{position:absolute;inset:0;background:#000 center/cover no-repeat;opacity:1;transition:opacity .3s ease;pointer-events:none}
#cv.off{opacity:0}
#fs{position:absolute;right:14px;bottom:14px;width:44px;height:44px;padding:0;border:1px solid rgba(255,255,255,.22);border-radius:50%;background:rgba(18,18,18,.55);-webkit-backdrop-filter:blur(14px);backdrop-filter:blur(14px);color:#fff;cursor:pointer;opacity:0;transform:scale(.88);transition:opacity .22s,transform .22s,background .15s;display:grid;place-items:center;outline:0}
body.awake #fs{opacity:1;transform:none}
#fs:hover{background:rgba(40,40,40,.8)}
#fs:active{transform:scale(.94)}
svg{width:20px;height:20px;fill:none;stroke:#fff;stroke-width:2;stroke-linecap:round;stroke-linejoin:round}
#fs .co,#fs.in .ex{display:none}
#fs.in .co{display:block}
</style>
<div id="box"><div id="p"></div><div id="cv"></div></div>
<button id="fs"><svg class="ex" viewBox="0 0 24 24"><path d="M15 3h6v6M9 21H3v-6M21 3l-7 7M3 21l7-7"/></svg><svg class="co" viewBox="0 0 24 24"><path d="M4 14h6v6M20 10h-6V4M14 10l7-7M3 21l7-7"/></svg></button>
<script>
const post=m=>{try{chrome.webview.postMessage(m)}catch(e){}};
const id=decodeURIComponent(location.hash.slice(1));
const cv=document.getElementById('cv'),fs=document.getElementById('fs');
let pl=null,ready=false,want={play:false,vol:50,seek:null};
function still(name,next){const a=new Image();a.onload=()=>{if(a.naturalWidth>200)cv.style.backgroundImage='url('+a.src+')';else if(next)next()};a.onerror=()=>{if(next)next()};a.src='https://i.ytimg.com/vi/'+id+'/'+name+'.jpg'}
still('maxresdefault',()=>still('mqdefault'));
function apply(){
  if(!ready)return;
  pl.setVolume(want.vol);
  if(want.seek!==null){const d=pl.getDuration();if(d>0){pl.seekTo(want.seek*d,true);want.seek=null}}
  want.play?pl.playVideo():pl.pauseVideo();
}
window.sync=(play,vol,seek)=>{want.play=play;want.vol=vol;if(seek>=0)want.seek=seek;apply()};
function onYouTubeIframeAPIReady(){
  pl=new YT.Player('p',{videoId:id,
    playerVars:{controls:0,disablekb:1,fs:0,rel:0,modestbranding:1,playsinline:1,iv_load_policy:3,autoplay:0,cc_load_policy:0},
    events:{onReady:()=>{ready=true;post('ready');apply()},
            onStateChange:e=>{
              if(e.data===1){
                if(want.seek!==null)apply();
                if(!want.play){pl.pauseVideo();return}
                setTimeout(()=>{if(pl.getPlayerState()===1&&want.play)cv.classList.add('off')},220);
              }else cv.classList.remove('off');
            },
            onError:()=>post('error')}});
}
const s=document.createElement('script');s.src='https://www.youtube.com/iframe_api';s.onerror=()=>post('error');document.head.appendChild(s);
fs.onclick=()=>{document.fullscreenElement?document.exitFullscreen():document.documentElement.requestFullscreen()};
document.addEventListener('fullscreenchange',()=>fs.classList.toggle('in',!!document.fullscreenElement));
let calm=0;const wake=()=>{document.body.classList.add('awake');clearTimeout(calm);calm=setTimeout(()=>document.body.classList.remove('awake'),2500)};
document.addEventListener('mousemove',wake);wake();
</script>
"#;

/// Writes the clip page beside the browser state and lets the view load it from [`CLIP_HOST`].
fn serve_clip_page(view: &ICoreWebView2) -> Result<()> {
    let folder = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ondelya")
        .join("clip");
    std::fs::create_dir_all(&folder)
        .with_context(|| format!("cannot create {}", folder.display()))?;
    std::fs::write(folder.join("index.html"), CLIP_PAGE).context("cannot write the clip page")?;
    let view = view
        .cast::<ICoreWebView2_3>()
        .context("the installed WebView2 runtime cannot serve a folder")?;
    let host = wide(CLIP_HOST);
    let folder = wide(&folder.to_string_lossy());
    unsafe {
        view.SetVirtualHostNameToFolderMapping(
            PCWSTR(host.as_ptr()),
            PCWSTR(folder.as_ptr()),
            COREWEBVIEW2_HOST_RESOURCE_ACCESS_KIND_ALLOW,
        )
    }
    .context("cannot serve the clip page")
}

/// What the clip view remembers, keyed by its window: where it sits, and what its page said.
#[derive(Clone, Copy, Default)]
struct ClipView {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    radius: i32,
    visible: bool,
    /// One of the page's elements is full screen: the view grows to the whole window.
    full: bool,
    /// When `full` last changed, for the view to grow or shrink over [`FULL_FLIGHT`].
    full_at: Option<Instant>,
    ready: bool,
    failed: bool,
}

/// How long the view takes to grow to the window, and back.
const FULL_FLIGHT: Duration = Duration::from_millis(320);

impl ClipView {
    /// How far the view has grown to the whole window, from 0 to 1.
    fn grown(&self) -> f32 {
        let Some(since) = self.full_at else {
            return if self.full { 1. } else { 0. };
        };
        let t = (since.elapsed().as_secs_f32() / FULL_FLIGHT.as_secs_f32()).min(1.);
        let eased = 1. - (1. - t).powi(3);
        if self.full { eased } else { 1. - eased }
    }

    fn moving(&self) -> bool {
        self.full_at
            .is_some_and(|since| since.elapsed() < FULL_FLIGHT)
    }
}

thread_local! {
    static CLIPS: RefCell<HashMap<isize, ClipView>> = RefCell::new(HashMap::new());
}

fn clip_view(hwnd: HWND) -> ClipView {
    CLIPS.with(|clips| clips.borrow().get(&key(hwnd)).copied().unwrap_or_default())
}

fn change_clip(hwnd: HWND, change: impl FnOnce(&mut ClipView)) {
    CLIPS.with(|clips| change(clips.borrow_mut().entry(key(hwnd)).or_default()));
}

/// Puts the clip view where it belongs: rounded in its place, over the whole window, or on the
/// way between the two.
fn fit_clip(hwnd: HWND) {
    let view = clip_view(hwnd);
    let grown = view.grown();
    let mut window = RECT::default();
    let has_window = grown > 0.
        && unsafe { GetParent(hwnd) }
            .is_ok_and(|parent| unsafe { GetClientRect(parent, &mut window) }.is_ok());
    let (x, y, width, height, radius) = match has_window {
        true => {
            let towards = |from: i32, to: i32| from + ((to - from) as f32 * grown).round() as i32;
            (
                towards(view.x, 0),
                towards(view.y, 0),
                towards(view.width, window.right),
                towards(view.height, window.bottom),
                (view.radius as f32 * (1. - grown)).round() as i32,
            )
        }
        false => (view.x, view.y, view.width, view.height, view.radius),
    };
    let _ = unsafe { MoveWindow(hwnd, x, y, width, height, true) };
    match radius > 0 {
        true => {
            let round =
                unsafe { CreateRoundRectRgn(0, 0, width + 1, height + 1, radius * 2, radius * 2) };
            // The window owns the region once it is set.
            let _ = unsafe { SetWindowRgn(hwnd, Some(round), true) };
        }
        false => {
            let _ = unsafe { SetWindowRgn(hwnd, None, true) };
        }
    }
    if has_window {
        let _ = unsafe { BringWindowToTop(hwnd) };
    }
    let shown = view.visible || has_window;
    let _ = unsafe { ShowWindow(hwnd, if shown { SW_SHOW } else { SW_HIDE }) };
}

/// Follows the page: its messages, and its full screen requests.
fn watch_clip(view: &ICoreWebView2, hwnd: HWND) -> Result<()> {
    let mut token = 0_i64;
    let messages = WebMessageReceivedEventHandler::create(Box::new(move |_sender, args| {
        let mut text = PWSTR::null();
        if let Some(args) = args
            && unsafe { args.TryGetWebMessageAsString(&mut text) }.is_ok()
        {
            match CoTaskMemPWSTR::from(text).to_string().as_str() {
                "ready" => change_clip(hwnd, |view| view.ready = true),
                _ => change_clip(hwnd, |view| view.failed = true),
            }
        }
        Ok(())
    }));
    unsafe { view.add_WebMessageReceived(&messages, &mut token) }
        .context("cannot listen to the clip page")?;
    let screen =
        ContainsFullScreenElementChangedEventHandler::create(Box::new(move |sender, _| {
            if let Some(sender) = sender {
                let mut full = BOOL(0);
                if unsafe { sender.ContainsFullScreenElement(&mut full) }.is_ok() {
                    change_clip(hwnd, |view| {
                        view.full = full.as_bool();
                        view.full_at = Some(Instant::now());
                    });
                    fit_clip(hwnd);
                }
            }
            Ok(())
        }));
    unsafe { view.add_ContainsFullScreenElementChanged(&screen, &mut token) }
        .context("cannot follow the full screen button")
}

/// A video drawn inside another window's client area.
pub struct Inset {
    hwnd: HWND,
    browser: Rc<RefCell<Option<Browser>>>,
}

impl Inset {
    /// Opens the player for a YouTube video id as a hidden child of `parent`. Must run on the
    /// main thread.
    pub fn open(parent: isize, video: &str) -> Result<Self> {
        let parent = HWND(parent as *mut core::ffi::c_void);
        let instance = unsafe { GetModuleHandleW(None) }.context("cannot find the app module")?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: HINSTANCE(instance.0),
            lpszClassName: w!("OndelyaClipView"),
            ..Default::default()
        };
        unsafe { RegisterClassW(&class) };
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("OndelyaClipView"),
                w!(""),
                WS_CHILD | WS_CLIPSIBLINGS,
                0,
                0,
                1,
                1,
                Some(parent),
                None,
                Some(HINSTANCE(instance.0)),
                None,
            )
        }
        .context("cannot create the clip view")?;
        let browser = Rc::new(RefCell::new(None));
        let url = format!("{CLIP_ORIGIN}index.html#{video}");
        if let Err(error) = begin_environment(hwnd, &url, None, Rc::downgrade(&browser)) {
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(error);
        }
        CLIPS.with(|clips| clips.borrow_mut().insert(key(hwnd), ClipView::default()));
        Ok(Self { hwnd, browser })
    }

    /// Moves the view, in physical pixels of the parent's client area, rounds its corners by
    /// `radius`, and shows or hides it.
    pub fn place(&self, x: i32, y: i32, width: i32, height: i32, radius: i32, visible: bool) {
        change_clip(self.hwnd, |view| {
            (view.x, view.y, view.width, view.height) = (x, y, width, height);
            view.radius = radius;
            view.visible = visible;
        });
        fit_clip(self.hwnd);
    }

    /// Whether the page has loaded the video and listens to `drive`.
    pub fn ready(&self) -> bool {
        clip_view(self.hwnd).ready
    }

    /// Whether the page is full screen, which the window should follow.
    pub fn fullscreen(&self) -> bool {
        clip_view(self.hwnd).full
    }

    /// Whether the view is still growing or shrinking, and needs another frame.
    pub fn moving(&self) -> bool {
        clip_view(self.hwnd).moving()
    }

    /// Whether the video cannot be played in the page.
    pub fn failed(&self) -> bool {
        clip_view(self.hwnd).failed
    }

    /// Plays or pauses the video, sets its volume (0 to 1), and moves it to `seek`, a fraction of
    /// its length, when one is given.
    pub fn drive(&self, playing: bool, volume: f32, seek: Option<f32>) {
        let Some(view) = self
            .browser
            .borrow()
            .as_ref()
            .map(|browser| browser.view.clone())
        else {
            return;
        };
        let script = format!(
            "window.sync&&window.sync({playing},{},{})",
            (volume.clamp(0., 1.) * 100.).round(),
            seek.map_or(-1., |fraction| fraction.clamp(0., 1.)),
        );
        let script = wide(&script);
        let handler = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
        if let Err(error) = unsafe { view.ExecuteScript(PCWSTR(script.as_ptr()), &handler) } {
            log::warn!("clip: cannot drive the video: {error}");
        }
    }
}

impl Drop for Inset {
    fn drop(&mut self) {
        CLIPS.with(|clips| clips.borrow_mut().remove(&key(self.hwnd)));
        if let Some(browser) = self.browser.borrow_mut().take() {
            let _ = unsafe { browser.controller.Close() };
        }
        if unsafe { IsWindow(Some(self.hwnd)) }.as_bool() {
            let _ = unsafe { DestroyWindow(self.hwnd) };
        }
    }
}

/// Starts WebView2 without pumping a nested message loop inside GPUI's click handler.
fn begin_environment(
    hwnd: HWND,
    url: &str,
    script: Option<String>,
    browser: Weak<RefCell<Option<Browser>>>,
) -> Result<()> {
    let url = url.to_string();
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |result, environment| {
            let result = result
                .context("WebView2 could not create an environment")
                .and_then(|()| environment.context("WebView2 returned no environment"))
                .and_then(|environment| begin_controller(environment, hwnd, url, script, browser));
            if let Err(error) = result {
                fail(hwnd, error);
            }
            Ok(())
        },
    ));
    let folder = user_data_folder()?;
    unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            PCWSTR(folder.as_ptr()),
            None,
            &handler,
        )
    }
    .context("cannot start the WebView2 environment")
}

/// Sonora's own cache folder for WebView2's browser state, as a wide string. WebView2 otherwise
/// writes beside the executable, which an installed copy under Program Files cannot do.
fn user_data_folder() -> Result<Vec<u16>> {
    let folder = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ondelya")
        .join("webview2");
    std::fs::create_dir_all(&folder)
        .with_context(|| format!("cannot create {}", folder.display()))?;
    Ok(wide(&folder.to_string_lossy()))
}

/// Gives each controller its own InPrivate profile so sign-in and background pages never
/// share cookies, even while their browser processes overlap.
fn begin_controller(
    environment: webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment,
    hwnd: HWND,
    url: String,
    script: Option<String>,
    browser: Weak<RefCell<Option<Browser>>>,
) -> Result<()> {
    let environment = environment
        .cast::<ICoreWebView2Environment10>()
        .context("the installed WebView2 runtime does not support private profiles")?;
    let options = unsafe { environment.CreateCoreWebView2ControllerOptions() }
        .context("cannot configure the private sign-in profile")?;
    let profile = GUID::new().context("cannot identify the private sign-in profile")?;
    let profile = wide(&format!("Sonora-{profile:?}"));
    unsafe { options.SetProfileName(PCWSTR(profile.as_ptr())) }
        .context("cannot name the sign-in profile")?;
    unsafe { options.SetIsInPrivateModeEnabled(true) }
        .context("cannot make the sign-in profile private")?;

    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |result, controller| {
            let result = result
                .context("WebView2 could not create a controller")
                .and_then(|()| controller.context("WebView2 returned no controller"))
                .and_then(|controller| {
                    finish_controller(controller, hwnd, &url, script.as_deref(), &browser)
                });
            if let Err(error) = result {
                fail(hwnd, error);
            }
            Ok(())
        },
    ));
    unsafe { environment.CreateCoreWebView2ControllerWithOptions(hwnd, &options, &handler) }
        .context("cannot start the private WebView2 controller")
}

/// Attaches a completed controller to the live window and starts navigation.
fn finish_controller(
    controller: ICoreWebView2Controller,
    hwnd: HWND,
    url: &str,
    script: Option<&str>,
    browser: &Weak<RefCell<Option<Browser>>>,
) -> Result<()> {
    let Some(browser) = browser.upgrade() else {
        let _ = unsafe { controller.Close() };
        return Ok(());
    };
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        let _ = unsafe { controller.Close() };
        return Ok(());
    }

    let view = unsafe { controller.CoreWebView2() }.context("cannot open the sign-in webview")?;
    // A scripted page keeps the runtime's own agent. Google's attestation checks the agent
    // against the engine, and a rewritten one gets tokens the stream host refuses.
    if script.is_none() {
        let settings = unsafe { view.Settings() }.context("cannot read webview settings")?;
        let settings = settings
            .cast::<webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings2>()
            .context("the installed WebView2 runtime cannot set a user agent")?;
        let user_agent = browser_user_agent(&settings)?;
        unsafe { settings.SetUserAgent(PCWSTR(user_agent.as_ptr())) }
            .context("cannot set the sign-in user agent")?;
    }
    let view2 = view
        .cast::<ICoreWebView2_2>()
        .context("the installed WebView2 runtime cannot read cookies")?;
    let cookies = unsafe { view2.CookieManager() }.context("cannot open the cookie store")?;

    if let Some(script) = script {
        inject(&view, script)?;
    }
    if url.starts_with(CLIP_ORIGIN) {
        serve_clip_page(&view)?;
        watch_clip(&view, hwnd)?;
    }
    resize(controller.clone(), hwnd);
    unsafe { controller.SetIsVisible(true) }.context("cannot show the sign-in webview")?;
    let url = wide(url);
    unsafe { view.Navigate(PCWSTR(url.as_ptr())) }.context("cannot load the sign-in url")?;
    CONTROLLERS.with(|controllers| {
        controllers
            .borrow_mut()
            .insert(key(hwnd), controller.clone());
    });
    *browser.borrow_mut() = Some(Browser {
        controller,
        view,
        cookies,
    });
    Ok(())
}

/// Adds a script to run in every page the view loads, before the page's own scripts. WebView2
/// registers it asynchronously, and the navigation that follows waits on the same message loop,
/// so the script is in place by the time the first page parses.
fn inject(view: &ICoreWebView2, script: &str) -> Result<()> {
    let script = wide(script);
    let handler =
        AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|result, _id| {
            if let Err(error) = result {
                log::warn!("webview: the page script was refused: {error}");
            }
            Ok(())
        }));
    unsafe { view.AddScriptToExecuteOnDocumentCreated(PCWSTR(script.as_ptr()), &handler) }
        .context("cannot add the page script")
}

/// Closes an unusable host after an asynchronous setup failure.
fn fail(hwnd: HWND, error: anyhow::Error) {
    log::error!("webview: cannot prepare the sign-in window: {error:#}");
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// Registers and creates the standalone Win32 host window with a centered client area.
fn create_window(title: &str) -> Result<HWND> {
    let instance = unsafe { GetModuleHandleW(None) }.context("cannot find the app module")?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: HINSTANCE(instance.0),
        lpszClassName: w!("SonoraSignInWebView"),
        ..Default::default()
    };
    unsafe { RegisterClassW(&class) };

    let mut bounds = RECT {
        left: 0,
        top: 0,
        right: WIDTH,
        bottom: HEIGHT,
    };
    unsafe { AdjustWindowRectEx(&mut bounds, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE(0)) }
        .context("cannot size the sign-in window")?;
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    let x = (unsafe { GetSystemMetrics(SM_CXSCREEN) } - width) / 2;
    let y = (unsafe { GetSystemMetrics(SM_CYSCREEN) } - height) / 2;
    let title = wide(title);
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("SonoraSignInWebView"),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(HINSTANCE(instance.0)),
            None,
        )
    }
    .context("cannot create the sign-in window")?;
    Ok(hwnd)
}

/// Copies the WebView2 cookie list before its completion callback returns.
fn read_cookies(
    found: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2CookieList,
) -> Result<Vec<Cookie>> {
    let mut count = 0;
    unsafe { found.Count(&mut count) }.context("cannot count cookies")?;
    (0..count)
        .map(|index| {
            let cookie = unsafe { found.GetValueAtIndex(index) }.context("cannot read a cookie")?;
            Ok(Cookie {
                name: cookie_string(|value| unsafe { cookie.Name(value) })?,
                value: cookie_string(|value| unsafe { cookie.Value(value) })?,
                domain: cookie_string(|value| unsafe { cookie.Domain(value) })?,
            })
        })
        .collect()
}

/// Takes one COM-allocated string property from a WebView2 cookie.
fn cookie_string(read: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> Result<String> {
    let mut value = PWSTR::null();
    read(&mut value).context("cannot read a cookie property")?;
    Ok(CoTaskMemPWSTR::from(value).to_string())
}

/// Keeps the runtime's current Chromium version while removing the Edge token Google uses to
/// reject an otherwise capable embedded browser.
fn browser_user_agent(
    settings: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings2,
) -> Result<Vec<u16>> {
    let mut value = PWSTR::null();
    unsafe { settings.UserAgent(&mut value) }.context("cannot read the WebView2 user agent")?;
    let value = CoTaskMemPWSTR::from(value).to_string();
    let value = value
        .split_whitespace()
        .filter(|part| !part.starts_with("Edg/"))
        .collect::<Vec<_>>()
        .join(" ");
    Ok(wide(&value))
}

fn resize(controller: ICoreWebView2Controller, hwnd: HWND) {
    let mut bounds = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut bounds) }.is_ok() {
        let _ = unsafe { controller.SetBounds(bounds) };
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn key(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_SIZE => {
            CONTROLLERS.with(|controllers| {
                if let Some(controller) = controllers.borrow().get(&key(hwnd)) {
                    resize(controller.clone(), hwnd);
                }
            });
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let limits = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            limits.ptMinTrackSize.x = MIN_WIDTH;
            limits.ptMinTrackSize.y = MIN_HEIGHT;
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_NCDESTROY => {
            CONTROLLERS.with(|controllers| {
                controllers.borrow_mut().remove(&key(hwnd));
            });
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}
