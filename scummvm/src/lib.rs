//! C interface to Ruffle for ScummVM's Director engine.
//!
//! One `RufflePlayer` plays one SWF (a Flash cast member on a sprite). The
//! host advances it with `ruffle_player_tick`, reads the frame back with
//! `ruffle_player_render`, and polls `getURL` requests with
//! `ruffle_player_next_url` (polled, so Lingo handlers can call back into
//! the player without re-entering it). Audio is pulled from any thread with
//! `ruffle_player_mix_audio`.

use std::any::Any;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_void};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::executor::{LocalPool, LocalSpawner};
use futures::task::LocalSpawnExt;
use ruffle_core::backend::audio::{
    AudioBackend, AudioMixer, AudioMixerProxy, DecodeError, RegisterError, SoundHandle,
    SoundInstanceHandle, SoundStreamInfo, SoundTransform, swf,
};
use ruffle_core::backend::navigator::{
    ErrorResponse, NavigationMethod, NavigatorBackend, OwnedFuture, Request, SuccessResponse,
    async_return, create_fetch_error,
};
use ruffle_core::events::{MouseButton, PlayerEvent};
use ruffle_core::external::FsCommandProvider;
use ruffle_core::indexmap::IndexMap;
use ruffle_core::loader::Error as LoaderError;
use ruffle_core::socket::{ConnectionState, SocketAction, SocketHandle};
use ruffle_core::tag_utils::SwfMovieData;
use ruffle_core::{FloatDuration, Player, PlayerBuilder, ViewportDimensions, host};
use ruffle_core::impl_audio_mixer_backend;
use ruffle_render_wgpu::backend::{
    WgpuRenderBackend, create_wgpu_instance, request_adapter_and_device,
};
use ruffle_render_wgpu::descriptors::Descriptors;
use ruffle_render_wgpu::target::TextureTarget;
use ruffle_render_wgpu::wgpu;
use url::{ParseError, Url};

// ---------------------------------------------------------------------------
// Shared GPU device

fn descriptors() -> Option<Arc<Descriptors>> {
    static DESCRIPTORS: OnceLock<Option<Arc<Descriptors>>> = OnceLock::new();
    DESCRIPTORS
        .get_or_init(|| {
            let backends = wgpu::Backends::all();
            let instance = create_wgpu_instance(backends, wgpu::BackendOptions::default(), None);
            match futures::executor::block_on(request_adapter_and_device(
                backends,
                &instance,
                None,
                wgpu::PowerPreference::LowPower,
            )) {
                Ok((adapter, device, queue)) => Some(Arc::new(Descriptors::new(
                    instance, adapter, device, queue,
                ))),
                Err(e) => {
                    eprintln!("ruffle_scummvm: no wgpu device: {e}");
                    None
                }
            }
        })
        .clone()
}

// ---------------------------------------------------------------------------
// Navigator: queues getURL / FSCommand requests for the host to poll

struct HostRequest {
    url: String,
    target: String,
}

type RequestQueue = Rc<RefCell<VecDeque<HostRequest>>>;

struct HostNavigator {
    spawner: LocalSpawner,
    queue: RequestQueue,
    base_url: Url,
}

// ---------------------------------------------------------------------------
// File loading through the host

/// Called with the requested URL; the host answers by calling
/// `ruffle_fetch_supply(ctx, data, len)` before returning, or not at all.
pub type FetchCallback = unsafe extern "C" fn(user: *mut c_void, url: *const c_char, ctx: *mut c_void);

static FETCH_CALLBACK: Mutex<Option<(FetchCallback, usize)>> = Mutex::new(None);

#[unsafe(no_mangle)]
pub extern "C" fn ruffle_set_fetch_callback(cb: Option<FetchCallback>, user: *mut c_void) {
    *FETCH_CALLBACK.lock().unwrap() = cb.map(|cb| (cb, user as usize));
}

/// # Safety
/// `ctx` must be the value passed to the fetch callback, `data` must point to `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_fetch_supply(ctx: *mut c_void, data: *const u8, len: usize) {
    let slot = unsafe { &mut *(ctx as *mut Option<Vec<u8>>) };
    let bytes = if len == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(data, len) }.to_vec() };
    *slot = Some(bytes);
}

fn host_fetch(url: &str) -> Option<Vec<u8>> {
    let (cb, user) = (*FETCH_CALLBACK.lock().unwrap())?;
    let curl = CString::new(url).ok()?;
    let mut result: Option<Vec<u8>> = None;
    unsafe { cb(user as *mut c_void, curl.as_ptr(), &mut result as *mut _ as *mut c_void) };
    result
}

struct BytesResponse {
    url: String,
    body: Option<Vec<u8>>,
}

impl SuccessResponse for BytesResponse {
    fn url(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.url)
    }
    fn set_url(&mut self, url: String) {
        self.url = url;
    }
    fn body(self: Box<Self>) -> OwnedFuture<Vec<u8>, LoaderError> {
        let body = self.body.unwrap_or_default();
        Box::pin(async move { Ok(body) })
    }
    fn text_encoding(&self) -> Option<&'static encoding_rs::Encoding> {
        None
    }
    fn status(&self) -> u16 {
        200
    }
    fn redirected(&self) -> bool {
        false
    }
    fn next_chunk(&mut self) -> OwnedFuture<Option<Vec<u8>>, LoaderError> {
        let chunk = self.body.take();
        Box::pin(async move { Ok(chunk) })
    }
    fn expected_length(&self) -> Result<Option<u64>, LoaderError> {
        Ok(self.body.as_ref().map(|b| b.len() as u64))
    }
}

impl NavigatorBackend for HostNavigator {
    fn navigate_to_url(
        &self,
        url: &str,
        target: &str,
        _vars_method: Option<(NavigationMethod, IndexMap<String, String>)>,
    ) {
        self.queue.borrow_mut().push_back(HostRequest {
            url: url.to_string(),
            target: target.to_string(),
        });
    }

    fn fetch(&self, request: Request) -> OwnedFuture<Box<dyn SuccessResponse>, ErrorResponse> {
        // Files are read by the host (from the game's data), synchronously.
        let url = request.url().to_string();
        match host_fetch(&url) {
            Some(body) => async_return(Ok(Box::new(BytesResponse { url, body: Some(body) }))),
            None => async_return(Err(create_fetch_error(&url, "file not found"))),
        }
    }

    fn resolve_url(&self, url: &str) -> Result<Url, ParseError> {
        self.base_url.join(url)
    }

    fn spawn_future(&mut self, future: OwnedFuture<(), LoaderError>) {
        let _ = self.spawner.spawn_local(async move {
            if let Err(e) = future.await {
                eprintln!("ruffle_scummvm: async error: {e}");
            }
        });
    }

    fn pre_process_url(&self, url: Url) -> Url {
        url
    }

    fn connect_socket(
        &mut self,
        _host: String,
        _port: u16,
        _timeout: Duration,
        handle: SocketHandle,
        _receiver: async_channel::Receiver<Vec<u8>>,
        sender: async_channel::Sender<SocketAction>,
    ) {
        let _ = sender.try_send(SocketAction::Connect(handle, ConnectionState::Failed));
    }
}

struct HostFsCommands {
    queue: RequestQueue,
}

impl FsCommandProvider for HostFsCommands {
    fn on_fs_command(&self, command: &str, args: &str) -> bool {
        // Reported to the host as an "FSCommand:" URL with the arguments as
        // target, like Flash Player's getURL encoding.
        self.queue.borrow_mut().push_back(HostRequest {
            url: format!("FSCommand:{command}"),
            target: args.to_string(),
        });
        true
    }
}

// ---------------------------------------------------------------------------
// Audio: the mixer output is pulled by the host

struct HostAudio {
    mixer: AudioMixer,
}

impl AudioBackend for HostAudio {
    impl_audio_mixer_backend!(mixer);

    fn play(&mut self) {}
    fn pause(&mut self) {}
}

// ---------------------------------------------------------------------------
// Player

pub struct RufflePlayer {
    player: Arc<Mutex<Player>>,
    executor: LocalPool,
    queue: RequestQueue,
    audio: AudioMixerProxy,
    current_url: Option<CString>,
    current_target: Option<CString>,
    width: u32,
    height: u32,
    // Frame 1 has run. The Flash Asset Xtra runs it after the sprite's
    // beginSprite, so variables set there are seen by frame 1's actions.
    started: bool,
    // Lingo stopped the movie before frame 1 ran
    stop_at_start: bool,
}

/// Runs frame 1 the first time the player is ticked or sent to a frame.
fn start(rp: &mut RufflePlayer) -> bool {
    if rp.started {
        return false;
    }
    rp.started = true;
    {
        // Frame 1 runs even when Lingo stopped the movie before it
        let mut player = rp.player.lock().unwrap();
        player.run_frame();
        if rp.stop_at_start {
            host::root_stop(&mut player);
        }
    }
    run_executor(rp);
    true
}

unsafe fn c_str<'a>(s: *const c_char) -> &'a str {
    if s.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(s) }.to_str().unwrap_or("")
    }
}

fn catch<R>(default: R, f: impl FnOnce() -> R) -> R {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| {
        eprintln!("ruffle_scummvm: Ruffle panicked");
        default
    })
}

/// Create a player for SWF data. `url` names the movie (used for relative
/// URLs); `width`/`height` is the render size; `sample_rate` the host's
/// stereo output rate. Returns NULL on failure.
///
/// # Safety
/// `data` must point to `len` readable bytes; `url` must be NULL or a
/// NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_new(
    data: *const u8,
    len: usize,
    url: *const c_char,
    width: u32,
    height: u32,
    sample_rate: u32,
) -> *mut RufflePlayer {
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    let url = unsafe { c_str(url) };
    catch(std::ptr::null_mut(), || {
        let Some(descriptors) = descriptors() else {
            return std::ptr::null_mut();
        };
        let base = Url::parse("file:///scummvm/").unwrap();
        let movie_url = base.join(url).unwrap_or(base.clone());
        let movie = match SwfMovieData::from_data(bytes, movie_url.to_string(), None, None) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("ruffle_scummvm: invalid SWF: {e}");
                return std::ptr::null_mut();
            }
        };
        let (width, height) = (width.max(1), height.max(1));
        let target = match TextureTarget::new(&descriptors.device, (width, height)) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("ruffle_scummvm: render target: {e}");
                return std::ptr::null_mut();
            }
        };
        let renderer = match WgpuRenderBackend::new(descriptors, target) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("ruffle_scummvm: renderer: {e}");
                return std::ptr::null_mut();
            }
        };
        let executor = LocalPool::new();
        let queue: RequestQueue = Rc::new(RefCell::new(VecDeque::new()));
        let navigator = HostNavigator {
            spawner: executor.spawner(),
            queue: queue.clone(),
            base_url: movie_url,
        };
        let mixer = AudioMixer::new(2, sample_rate.max(8000));
        let audio = mixer.proxy();
        let player = PlayerBuilder::new()
            .with_renderer(renderer)
            .with_navigator(navigator)
            .with_audio(HostAudio { mixer })
            .with_video(ruffle_video_software::backend::SoftwareVideoBackend::new())
            .with_fs_commands(Box::new(HostFsCommands {
                queue: queue.clone(),
            }))
            .with_movie(movie)
            .with_viewport_dimensions(width, height, 1.0)
            .with_autoplay(true)
            .build();
        // Load the movie now; frame 1 runs at the first tick or draw
        player
            .lock()
            .unwrap()
            .preload(&mut ruffle_core::limits::ExecutionLimit::none());
        Box::into_raw(Box::new(RufflePlayer {
            player,
            executor,
            queue,
            audio,
            current_url: None,
            current_target: None,
            started: false,
            stop_at_start: false,
            width,
            height,
        }))
    })
}

/// # Safety
/// `p` must come from `ruffle_player_new` and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_free(p: *mut RufflePlayer) {
    if !p.is_null() {
        catch((), || drop(unsafe { Box::from_raw(p) }));
    }
}

macro_rules! player {
    ($p:expr, $default:expr) => {{
        if $p.is_null() {
            return $default;
        }
        unsafe { &mut *$p }
    }};
}

/// The SWF's stage size in pixels and frame rate.
///
/// # Safety
/// `p` must be a live player; out pointers may be NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_movie_info(
    p: *mut RufflePlayer,
    width: *mut u32,
    height: *mut u32,
    frame_rate: *mut f64,
) {
    let rp = player!(p, ());
    catch((), || {
        let mut player = rp.player.lock().unwrap();
        let (w, h, r) = (player.movie_width(), player.movie_height(), player.frame_rate());
        unsafe {
            if !width.is_null() {
                *width = w;
            }
            if !height.is_null() {
                *height = h;
            }
            if !frame_rate.is_null() {
                *frame_rate = r;
            }
        }
    })
}

/// Set the render size (the sprite's size).
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_set_size(p: *mut RufflePlayer, width: u32, height: u32) {
    let rp = player!(p, ());
    let (width, height) = (width.max(1), height.max(1));
    if (width, height) == (rp.width, rp.height) {
        return;
    }
    rp.width = width;
    rp.height = height;
    catch((), || {
        rp.player
            .lock()
            .unwrap()
            .set_viewport_dimensions(ViewportDimensions {
                width,
                height,
                scale_factor: 1.0,
            })
    })
}

/// Render the stage background (`transparent` = 0) or leave it clear.
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_set_transparent(p: *mut RufflePlayer, transparent: i32) {
    let rp = player!(p, ());
    catch((), || {
        let mut player = rp.player.lock().unwrap();
        player.set_window_mode(if transparent != 0 { "transparent" } else { "opaque" });
    })
}

/// Pause or resume the whole player (timeline and sounds).
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_set_running(p: *mut RufflePlayer, running: i32) {
    let rp = player!(p, ());
    catch((), || rp.player.lock().unwrap().set_is_playing(running != 0))
}

fn run_executor(rp: &mut RufflePlayer) {
    rp.executor.run_until_stalled();
}

/// Advance time by `dt_ms` milliseconds, running frames at the SWF's rate.
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_tick(p: *mut RufflePlayer, dt_ms: f64) {
    let rp = player!(p, ());
    catch((), || {
        if start(rp) {
            return;
        }
        rp.player
            .lock()
            .unwrap()
            .tick(FloatDuration::from_millis(dt_ms));
        run_executor(rp);
    })
}

/// Whether the player has something new to draw since the last render.
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_needs_render(p: *mut RufflePlayer) -> i32 {
    let rp = player!(p, 0);
    catch(1, || rp.player.lock().unwrap().needs_render() as i32)
}

/// Render the current frame into `rgba` (straight alpha, R,G,B,A bytes),
/// `pitch` bytes per row, at the size set with `ruffle_player_set_size`.
/// Returns 1 on success.
///
/// # Safety
/// `p` must be a live player; `rgba` must hold `pitch * height` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_render(
    p: *mut RufflePlayer,
    rgba: *mut u8,
    pitch: usize,
) -> i32 {
    let rp = player!(p, 0);
    // Nothing to draw before frame 1 has run
    if !rp.started {
        return 0;
    }
    catch(0, || {
        let mut player = rp.player.lock().unwrap();
        player.render();
        let renderer = <dyn Any>::downcast_mut::<WgpuRenderBackend<TextureTarget>>(
            player.renderer_mut(),
        )
        .expect("wgpu renderer");
        let Some(image) = renderer.capture_frame() else {
            return 0;
        };
        let (w, h) = (image.width() as usize, image.height() as usize);
        let src = image.as_raw();
        for y in 0..h.min(rp.height as usize) {
            let row = &src[y * w * 4..(y + 1) * w * 4];
            let n = row.len().min(pitch);
            unsafe { std::ptr::copy_nonoverlapping(row.as_ptr(), rgba.add(y * pitch), n) };
        }
        1
    })
}

fn send_event(rp: &mut RufflePlayer, event: PlayerEvent) -> i32 {
    catch(0, || {
        let handled = rp.player.lock().unwrap().handle_event(event);
        run_executor(rp);
        handled as i32
    })
}

/// Mouse moved to (x, y) in render pixels.
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_mouse_move(p: *mut RufflePlayer, x: f64, y: f64) -> i32 {
    let rp = player!(p, 0);
    send_event(rp, PlayerEvent::MouseMove { x, y })
}

/// Left mouse button pressed (`down` = 1) or released at (x, y).
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_mouse_button(
    p: *mut RufflePlayer,
    x: f64,
    y: f64,
    down: i32,
) -> i32 {
    let rp = player!(p, 0);
    let button = MouseButton::Left;
    let event = if down != 0 {
        PlayerEvent::MouseDown {
            x,
            y,
            button,
            index: None,
        }
    } else {
        PlayerEvent::MouseUp { x, y, button }
    };
    send_event(rp, event)
}

/// Mouse left the sprite.
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_mouse_leave(p: *mut RufflePlayer) -> i32 {
    let rp = player!(p, 0);
    send_event(rp, PlayerEvent::MouseLeave)
}

/// A typed character.
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_text_input(p: *mut RufflePlayer, codepoint: u32) -> i32 {
    let rp = player!(p, 0);
    match char::from_u32(codepoint) {
        Some(codepoint) => send_event(rp, PlayerEvent::TextInput { codepoint }),
        None => 0,
    }
}

/// Root timeline: current frame (1-based).
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_current_frame(p: *mut RufflePlayer) -> u32 {
    let rp = player!(p, 0);
    catch(0, || host::root_current_frame(&mut rp.player.lock().unwrap()) as u32)
}

/// Root timeline: frame count.
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_total_frames(p: *mut RufflePlayer) -> u32 {
    let rp = player!(p, 0);
    catch(0, || host::root_total_frames(&mut rp.player.lock().unwrap()) as u32)
}

/// Root timeline: playing?
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_is_playing(p: *mut RufflePlayer) -> i32 {
    let rp = player!(p, 0);
    catch(0, || host::root_playing(&mut rp.player.lock().unwrap()) as i32)
}

/// Root timeline: play.
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_play(p: *mut RufflePlayer) {
    let rp = player!(p, ());
    if !rp.started {
        rp.stop_at_start = false;
        return;
    }
    catch((), || host::root_play(&mut rp.player.lock().unwrap()));
    run_executor(rp);
}

/// Root timeline: stop.
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_stop(p: *mut RufflePlayer) {
    let rp = player!(p, ());
    if !rp.started {
        rp.stop_at_start = true;
        return;
    }
    catch((), || host::root_stop(&mut rp.player.lock().unwrap()));
    run_executor(rp);
}

/// Root timeline: go to a frame (1-based), keeping the play state.
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_goto_frame(p: *mut RufflePlayer, frame: u32) {
    let rp = player!(p, ());
    let frame = frame.clamp(1, u16::MAX as u32) as u16;
    start(rp);
    catch((), || host::root_goto_frame(&mut rp.player.lock().unwrap(), frame));
    run_executor(rp);
}

/// Root timeline: frame number of a label, or 0.
///
/// # Safety
/// `p` must be a live player; `label` a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_frame_of_label(
    p: *mut RufflePlayer,
    label: *const c_char,
) -> u32 {
    let rp = player!(p, 0);
    let label = unsafe { c_str(label) };
    catch(0, || {
        host::root_frame_of_label(&mut rp.player.lock().unwrap(), label) as u32
    })
}

/// Flash Player's SetVariable. Returns 1 on success.
///
/// # Safety
/// `p` must be a live player; strings NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_set_variable(
    p: *mut RufflePlayer,
    path: *const c_char,
    value: *const c_char,
) -> i32 {
    let rp = player!(p, 0);
    let (path, value) = unsafe { (c_str(path), c_str(value)) };
    let ok = catch(0, || {
        host::set_variable(&mut rp.player.lock().unwrap(), path, value) as i32
    });
    run_executor(rp);
    ok
}

/// Flash Player's GetVariable. Returns a string to release with
/// `ruffle_string_free`, or NULL when the variable is undefined.
///
/// # Safety
/// `p` must be a live player; `path` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_get_variable(
    p: *mut RufflePlayer,
    path: *const c_char,
) -> *mut c_char {
    let rp = player!(p, std::ptr::null_mut());
    let path = unsafe { c_str(path) };
    catch(std::ptr::null_mut(), || {
        match host::get_variable(&mut rp.player.lock().unwrap(), path) {
            Some(s) => CString::new(s.replace('\0', ""))
                .map(CString::into_raw)
                .unwrap_or(std::ptr::null_mut()),
            None => std::ptr::null_mut(),
        }
    })
}

/// # Safety
/// `s` must come from `ruffle_player_get_variable`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_string_free(s: *mut c_char) {
    if !s.is_null() {
        drop(unsafe { CString::from_raw(s) });
    }
}

/// Take the next queued getURL request (or "FSCommand:cmd" with the
/// arguments as target). Returns 0 when there is none. The strings stay
/// valid until the next call.
///
/// # Safety
/// `p` must be a live player; out pointers must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_next_url(
    p: *mut RufflePlayer,
    url: *mut *const c_char,
    target: *mut *const c_char,
) -> i32 {
    let rp = player!(p, 0);
    let Some(req) = rp.queue.borrow_mut().pop_front() else {
        return 0;
    };
    rp.current_url = CString::new(req.url.replace('\0', "")).ok();
    rp.current_target = CString::new(req.target.replace('\0', "")).ok();
    unsafe {
        *url = rp.current_url.as_ref().map_or(c"".as_ptr(), |s| s.as_ptr());
        *target = rp
            .current_target
            .as_ref()
            .map_or(c"".as_ptr(), |s| s.as_ptr());
    }
    1
}

/// Mix `frames` stereo frames of the player's sound into `out` (interleaved
/// signed 16-bit). Safe to call from the audio thread while the player is
/// alive.
///
/// # Safety
/// `p` must be a live player; `out` must hold `frames * 2` samples.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_mix_audio(
    p: *const RufflePlayer,
    out: *mut i16,
    frames: usize,
) {
    if p.is_null() || out.is_null() {
        return;
    }
    let rp = unsafe { &*p };
    let buf = unsafe { std::slice::from_raw_parts_mut(out, frames * 2) };
    buf.fill(0);
    catch((), || rp.audio.mix::<i16>(buf));
}

#[allow(dead_code)]
fn _assert_ptr_types(_: *mut c_void) {}

/// A key going down (`down` != 0) or up. `named` picks a special key:
/// 1 left, 2 up, 3 right, 4 down, 5 enter, 6 escape, 7 backspace, 8 tab,
/// 9 shift, 10 control, 11 alt, 12 delete, 13 home, 14 end, 15 page up,
/// 16 page down; 0 means the character `codepoint`.
///
/// # Safety
/// `p` must be a live player.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ruffle_player_key(
    p: *mut RufflePlayer,
    named: u32,
    codepoint: u32,
    down: i32,
) -> i32 {
    use ruffle_core::events::{KeyDescriptor, KeyLocation, LogicalKey, NamedKey, PhysicalKey};
    let rp = player!(p, 0);
    let (logical_key, physical_key) = match named {
        1 => (LogicalKey::Named(NamedKey::ArrowLeft), PhysicalKey::ArrowLeft),
        2 => (LogicalKey::Named(NamedKey::ArrowUp), PhysicalKey::ArrowUp),
        3 => (LogicalKey::Named(NamedKey::ArrowRight), PhysicalKey::ArrowRight),
        4 => (LogicalKey::Named(NamedKey::ArrowDown), PhysicalKey::ArrowDown),
        5 => (LogicalKey::Named(NamedKey::Enter), PhysicalKey::Enter),
        6 => (LogicalKey::Named(NamedKey::Escape), PhysicalKey::Escape),
        7 => (LogicalKey::Named(NamedKey::Backspace), PhysicalKey::Backspace),
        8 => (LogicalKey::Named(NamedKey::Tab), PhysicalKey::Tab),
        9 => (LogicalKey::Named(NamedKey::Shift), PhysicalKey::ShiftLeft),
        10 => (LogicalKey::Named(NamedKey::Control), PhysicalKey::ControlLeft),
        11 => (LogicalKey::Named(NamedKey::Alt), PhysicalKey::AltLeft),
        12 => (LogicalKey::Named(NamedKey::Delete), PhysicalKey::Delete),
        13 => (LogicalKey::Named(NamedKey::Home), PhysicalKey::Home),
        14 => (LogicalKey::Named(NamedKey::End), PhysicalKey::End),
        15 => (LogicalKey::Named(NamedKey::PageUp), PhysicalKey::PageUp),
        16 => (LogicalKey::Named(NamedKey::PageDown), PhysicalKey::PageDown),
        _ => match char::from_u32(codepoint) {
            Some(' ') => (LogicalKey::Character(' '), PhysicalKey::Space),
            Some(c) => (LogicalKey::Character(c), PhysicalKey::Unknown),
            None => return 0,
        },
    };
    let key = KeyDescriptor {
        physical_key,
        logical_key,
        key_location: KeyLocation::Standard,
    };
    let event = if down != 0 {
        PlayerEvent::KeyDown { key }
    } else {
        PlayerEvent::KeyUp { key }
    };
    send_event(rp, event)
}
