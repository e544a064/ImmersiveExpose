//! The full-screen overlay: state machine, animation, painting and input.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::desktops::Desktops;
use crate::draw::{Canvas, Fonts, THEME};
use crate::ffi::*;
use crate::layout::{self, Item};
use crate::thumbs::{self, Capture};
use crate::topwin::{self, WinInfo};
use crate::wallpaper::Wallpaper;
use crate::util::{ease_in_out, wide, Rect};

/// Distinct wallpaper images kept in memory at once.
const MAX_WALLPAPERS: usize = 8;

/// How far past the screen edge the strip travels, so its border is fully gone.
const STRIP_SLIDE_EXTRA: f64 = 16.0;

#[derive(Clone)]
pub struct Settings {
	pub duration_ms: f64,
	pub hold_ms: f64,
	pub gap: f64,
	pub strip_w: f64,
	pub start_view: Option<usize>,
}

pub struct Geometry {
	pub strip: Rect,
	pub container: Rect,
}

/// Shared between the overlay and the `--list` diagnostics so both agree.
pub fn geometry(screen: Rect, dpi: f64, strip_w: f64) -> Geometry {
	let s = |v: f64| v * dpi / 96.0;
	let strip_w = s(strip_w).min(screen.w() * 0.35);
	let strip = Rect::new(
		screen.left,
		screen.top,
		screen.left + strip_w,
		screen.bottom,
	);
	let container = Rect::new(
		screen.left + strip_w + s(36.0),
		screen.top + s(80.0),
		screen.right - s(30.0),
		screen.bottom - s(30.0),
	);
	Geometry { strip, container }
}

pub(crate) fn debug_log(msg: &str) {
	if let Ok(path) = std::env::var("IMMERSIVE_DEBUG") {
		use std::sync::atomic::{AtomicU64, Ordering};
		use std::sync::OnceLock;
		static START: OnceLock<std::time::Instant> = OnceLock::new();
		static SEQ: AtomicU64 = AtomicU64::new(0);
		let start = START.get_or_init(std::time::Instant::now);
		let seq = SEQ.fetch_add(1, Ordering::Relaxed);
		if let Ok(mut f) = (
			std::fs::OpenOptions::new()
			. create(true)
			. append(true)
			. open(path)
		) {
			use std::io::Write;
			let _ = writeln!(
				f,
				"{:>6.1}ms #{:<6} {msg}",
				start.elapsed().as_secs_f64() * 1000.0,
				seq
			);
		}
	}
}

impl Default for Settings {
	fn default() -> Self {
		Settings {
			duration_ms: 420.0,
			hold_ms: 80.0,
			gap: 24.0,
			strip_w: 300.0,
			start_view: None,
		}
	}
}

struct Thumb {
	win: WinInfo,
	/// Where the real window is: the reverse animation returns here.
	start: Rect,
	/// Where the layout wants the thumbnail.
	target: Rect,
	/// Current animated rectangle.
	cur: Rect,
	dwm: Option<HTHUMBNAIL>,
	capture: Option<Rc<Capture>>,
}

impl Drop for Thumb {
	fn drop(&mut self) {
		if let Some(h) = self.dwm.take() {
			thumbs::unregister(h);
		}
	}
}

/// A window asked to close via its thumbnail; the overlay polls until it
/// really disappears (or a prompt has had time to appear).
#[derive(Clone, Copy)]
struct PendingClose {
	hwnd: HWND,
	desktop: Option<usize>,
	started: Instant,
}

const CLOSE_TIMER: usize = 1;

/// Where a drag started: a window in the main view, or a window inside one of
/// the desktop miniatures.
#[derive(Clone, Copy)]
enum DragSource {
	Thumb(usize),
	Mini { desktop: usize, thumb: usize },
}

/// A window thumbnail picked up and dragged towards a desktop miniature.
struct Drag {
	source: DragSource,
	/// Where the thumbnail was before it was picked up (screen coordinates).
	origin: Rect,
	/// Press position, for the click/drag threshold.
	start: (f64, f64),
	active: bool,
	/// Desktop currently under the pointer, when it is a valid target.
	target: Option<usize>,
	/// Current proxy rectangle (screen coordinates).
	proxy: Rect,
	/// Extra DWM thumbnail used as the proxy when dragging out of a
	/// miniature (the miniature's own thumbnail stays in the strip).
	proxy_handle: Option<HTHUMBNAIL>,
}

/// Off-screen copy of the whole overlay. Everything is painted here and then
/// blitted to the window in a single operation, so a repaint can never expose a
/// half-drawn frame (which looked like flicker, especially on hover changes).
/// Everything that only changes when the view, the desktop list or the hover
/// state changes: background, wallpaper, the left strip and the header. Kept in
/// its own memory bitmap so an animation frame is just one blit plus the
/// thumbnail chrome, instead of repainting the whole overlay.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SceneKey {
	width: i32,
	height: i32,
	view: usize,
	current: usize,
	exiting: bool,
	diving: bool,
	rev: u64,
}

struct Scene {
	dc: HDC,
	bitmap: HBITMAP,
	key: SceneKey,
}

/// Offscreen buffer for the strip's swept band. The wallpaper and the strip
/// at its new position are composed here and then put on screen in one blit,
/// so DWM never samples a frame with the strip half moved.
struct Band {
	dc: HDC,
	bitmap: HBITMAP,
	width: i32,
	height: i32,
}

impl Drop for Band {
	fn drop(&mut self) {
		unsafe {
			DeleteDC(self.dc);
			DeleteObject(self.bitmap);
		}
	}
}

/// The state the last painted frame represented. Comparing it to the current
/// state gives the small set of rectangles that actually have to be redrawn.
#[derive(Default)]
struct Painted {
	scene: Option<SceneKey>,
	strip: Option<StripKey>,
	strip_dx: f64,
	thumbs: Vec<Rect>,
	dive: Vec<Rect>,
	hover_thumb: Option<usize>,
	/// Opacity used for minimised thumbnails in the last frame.
	alpha: f64,
	/// Proxy rectangle of a miniature drag in the last frame.
	drag: Option<Rect>,
}

impl Drop for Scene {
	fn drop(&mut self) {
		unsafe {
			DeleteDC(self.dc);
			DeleteObject(self.bitmap);
		}
	}
}

/// The left strip is cached separately from the rest of the background so that
/// it can slide in and out of the screen while the wallpaper stays put.
#[derive(Clone, Copy, PartialEq, Eq)]
struct StripKey {
	width: i32,
	height: i32,
	view: usize,
	current: usize,
	hover_mini: Option<(usize, usize)>,
	hover_card: Option<usize>,
	drag_target: Option<usize>,
	rev: u64,
}

struct StripLayer {
	dc: HDC,
	bitmap: HBITMAP,
	key: StripKey,
}

impl Drop for StripLayer {
	fn drop(&mut self) {
		unsafe {
			DeleteDC(self.dc);
			DeleteObject(self.bitmap);
		}
	}
}

/// Pixels of the captured taskbar, painted by the helper window below.
struct TaskbarGfx {
	dc: HDC,
	bitmap: HBITMAP,
}

impl Drop for TaskbarGfx {
	fn drop(&mut self) {
		unsafe {
			DeleteDC(self.dc);
			DeleteObject(self.bitmap);
		}
	}
}

/// The taskbar of the overlaid monitor. A still is painted into a helper window
/// (behind the overlay) and shown as one more DWM thumbnail, so the bar keeps
/// its real stacking order - above normal windows, below a topmost game - while
/// it slides out of the way and back. A live thumbnail of the taskbar itself is
/// not usable: the shell hides the bar while a fullscreen window is up, and the
/// thumbnail then renders nothing.
struct Taskbar {
	/// The real taskbar, only used to find its z-order position.
	source: HWND,
	/// The helper window that paints the still.
	hwnd: HWND,
	rect: Rect,
	thumb: Option<HTHUMBNAIL>,
	/// Kept alive for its Drop; the helper window paints from it.
	_gfx: Box<TaskbarGfx>,
}

impl Drop for Taskbar {
	fn drop(&mut self) {
		unsafe {
			if let Some(h) = self.thumb.take() {
				thumbs::unregister(h);
			}
			SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
			DestroyWindow(self.hwnd);
		}
	}
}

/// A window drawn inside a desktop miniature in the left strip.
struct MiniThumb {
	win: WinInfo,
	/// Scaled-down position inside the miniature card (screen coordinates).
	rect: Rect,
	dwm: Option<HTHUMBNAIL>,
	capture: Option<Rc<Capture>>,
}

impl Drop for MiniThumb {
	fn drop(&mut self) {
		if let Some(h) = self.dwm.take() {
			thumbs::unregister(h);
		}
	}
}

/// A desktop preview card: a scaled copy of the layout we would see after
/// navigating to that desktop, with live window thumbnails inside it.
struct DesktopMini {
	desktop: usize,
	label: Rect,
	card: Rect,
	thumbs: Vec<MiniThumb>,
}

/// What the exit animation should focus when it finishes.
#[derive(Copy, Clone)]
struct Activate {
	hwnd: HWND,
	desktop: Option<usize>,
	iconic: bool,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Kind {
	Intro,
	Exit,
	/// Re-pack the current view after a window has moved to another desktop.
	/// Only thumbnail positions change: nothing fades, slides or switches.
	Relayout,
}

struct Anim {
	start_at: Instant,
	dur: f64,
	from: Vec<Rect>,
	to: Vec<Rect>,
	kind: Kind,
	/// Index of the raised thumbnail, when one of the main thumbnails was hit.
	chosen: Option<usize>,
	fade_in: bool,
	/// Slide the strip and the taskbar snapshot with this animation (only for
	/// opening the overlay and closing it, not for view switches).
	slide: bool,
	strip_from: f64,
	taskbar_from: f64,
	/// Eased progress 0..1; 1 means the animation has landed.
	progress: f64,
}

/// What an overlay's input asks the whole session to do.
enum Request {
	/// Close every overlay, flying the thumbnails back; `chosen` is the
	/// thumbnail of this overlay to raise (and focus when the close finishes).
	/// With `switch_to_view`, an empty-space click lands on the desktop being
	/// viewed rather than staying on the one the overlay was opened on.
	Exit {
		chosen: Option<usize>,
		switch_to_view: bool,
	},
	/// Dive into the desktop of a window clicked inside one of this overlay's
	/// miniatures.
	Dive { mini: usize, win: WinInfo },
	/// Show another desktop on every overlay.
	View(usize),
}

/// The "dive into a desktop" transition used when a window is clicked inside a
/// miniature of a non-current desktop: the current desktop's windows slide off
/// one edge, the strip slides away, and the clicked desktop's windows fly out
/// of the miniature to their real on-screen rectangles. The instant desktop
/// switch at the end then reveals the real windows exactly there.
struct Dive {
	start_at: Instant,
	dur: f64,
	/// Index into `minis` of the desktop being zoomed into.
	desktop: usize,
	/// The main view's thumbnails: from their packed rectangles to off-screen.
	leave_from: Vec<Rect>,
	leave_to: Vec<Rect>,
	/// The clicked miniature's windows: from the strip to their real places.
	from: Vec<Rect>,
	to: Vec<Rect>,
	cur: Vec<Rect>,
	/// DWM thumbnails for the dive's own copy of each miniature window; `None`
	/// for snapshotted (minimised) ones, which are drawn from the miniature.
	flight: Vec<Option<HTHUMBNAIL>>,
	/// Strip and taskbar positions when the dive started, so an interrupted
	/// opening animation does not make them jump.
	strip_from: f64,
	taskbar_from: f64,
	/// Eased progress 0..1; 1 means the animation has landed.
	progress: f64,
}

impl Drop for Dive {
	fn drop(&mut self) {
		for handle in self.flight.iter_mut().flatten() {
			thumbs::unregister(*handle);
		}
	}
}

/// Guards against re-entering the window procedure while application state is
/// already borrowed. Windows sends several messages synchronously from inside
/// calls like `ShowWindow` and `SetCursor`; handling those re-entrantly would
/// alias the `&mut App`.
static IN_WNDPROC: AtomicBool = AtomicBool::new(false);

/// Immutable inputs shared by every monitor's App during one overlay session.
struct AppContext<'a> {
	settings: &'a Settings,
	gdiplus: bool,
	desktops: &'a Desktops,
	captures: PreparedCaptures,
}

/// Snapshot images prepared in parallel before the overlays are built.
type PreparedCaptures = Rc<HashMap<HWND, Option<Rc<Capture>>>>;

fn prepared_capture(
	captures: &HashMap<HWND, Option<Rc<Capture>>>,
	hwnd: HWND,
) -> Option<Rc<Capture>> {
	// An explicit `None` means a worker already tried and failed; do not run
	// PrintWindow again for it.
	match captures.get(&hwnd) {
		Some(capture) => capture.clone(),
		None => Capture::grab(hwnd).map(Rc::new),
	}
}

/// Grab snapshots for all minimised windows in parallel. `PrintWindow` can be
/// slow, so a few workers share the batch and overlap the wallpaper decode.
fn grab_captures(hwnds: Vec<HWND>) -> HashMap<HWND, Option<Rc<Capture>>> {
	let mut out: HashMap<HWND, Option<Rc<Capture>>> =
		hwnds.iter().map(|hwnd| (*hwnd, None)).collect();
	if hwnds.is_empty() {
		return out;
	}
	let started = Instant::now();
	let workers = hwnds.len().min(4);
	let chunk = hwnds.len().div_ceil(workers);
	let (tx, rx) = mpsc::channel();
	let mut handles = Vec::with_capacity(workers);
	for slice in hwnds.chunks(chunk) {
		let tx = tx.clone();
		let slice = slice.to_vec();
		handles.push(std::thread::spawn(move || {
			for hwnd in slice {
				let capture = Capture::grab(hwnd);
				let _ = tx.send((hwnd, capture));
			}
		}));
	}
	drop(tx);
	for (hwnd, capture) in rx {
		out.insert(hwnd, capture.map(Rc::new));
	}
	for handle in handles {
		let _ = handle.join();
	}
	debug_log(&format!(
		"captures: {} window(s), {workers} worker(s), {:.1}ms",
		hwnds.len(),
		started.elapsed().as_secs_f64() * 1000.0
	));
	out
}

pub struct App {
	hwnd: HWND,
	screen: Rect,
	dpi: f64,
	strip: Rect,
	container: Rect,
	fonts: Fonts,
	desktops: Desktops,
	all: Vec<WinInfo>,
	view: usize,
	/// True when GDI+ was started (used for the antialiased close button).
	gdiplus: bool,
	/// Snapshots grabbed in parallel before this overlay was built.
	prepared_captures: PreparedCaptures,
	thumbs: Vec<Thumb>,
	minis: Vec<DesktopMini>,
	anim: Option<Anim>,
	dive: Option<Dive>,
	hover_thumb: Option<usize>,
	hover_mini: Option<(usize, usize)>,
	hover_card: Option<usize>,
	/// A thumbnail being dragged onto a desktop miniature.
	drag: Option<Drag>,
	/// Windows that were asked to close and are being polled for completion.
	pending_close: Vec<PendingClose>,
	/// A global action requested by this overlay's input, picked up by the
	/// session after the message is dispatched.
	request: Option<Request>,
	/// Set by a mouse move so the session can clear the other overlays' hover
	/// state (all monitors are covered by their own overlay).
	got_mouse_move: bool,
	duration_ms: f64,
	gap: f64,
	wallpapers: Vec<Rc<Wallpaper>>,
	wallpaper_for: Vec<Option<usize>>,
	/// What the last painted frame left on the window; the next frame only
	/// invalidates the parts that differ.
	painted: Painted,
	logged_first_paint: bool,
	scene: Option<Scene>,
	/// Bumped whenever the static layer's content changes (layout rebuilds,
	/// miniatures added or removed).
	scene_rev: u64,
	strip_layer: Option<StripLayer>,
	strip_band: Option<Band>,
	taskbar: Option<Taskbar>,
	/// Windows that were above the taskbar when the overlay opened (usually
	/// just topmost ones); the taskbar thumbnail is inserted below them.
	taskbar_above: Vec<HWND>,
	/// Horizontal offset of the strip and vertical offset of the taskbar
	/// snapshot, both driven by the intro/exit animation.
	strip_dx: f64,
	taskbar_dy: f64,
	/// Rounded strip offset currently applied to the miniature thumbnails.
	mini_dx: f64,
}

/// One overlay per monitor: the session owns them all and turns the input of
/// any single overlay into an action on every monitor at once.
struct Session {
	apps: Vec<App>,
	/// A close animation in flight; when it lands, the source app reveals the
	/// target and every overlay hides.
	close: Option<Close>,
	quit: bool,
	/// Frames drawn for the current close, for the debug log.
	frames: u32,
}

struct Close {
	source: usize,
	target: Option<Activate>,
	started_at: Instant,
	end_at: Instant,
}

impl Session {
	fn animating(&self) -> bool {
		self.close.is_some() || self.apps.iter().any(|a| a.animating())
	}

	fn is_overlay(&self, hwnd: HWND) -> bool {
		self.apps.iter().any(|a| a.hwnd == hwnd)
	}

	fn take_request(&mut self) {
		// All monitors are covered, so moving the pointer onto another overlay
		// must clear the highlights the previous one still has.
		if let Some(i) = self.apps.iter().position(|a| a.got_mouse_move) {
			for (j, app) in self.apps.iter_mut().enumerate() {
				app.got_mouse_move = false;
				if j != i {
					app.clear_hover();
				}
			}
		}

		let request = (
			self
			. apps
			. iter_mut()
			. enumerate()
			. find_map(|(i, app)| app.request.take().map(|r| (i, r)))
		);
		if let Some((source, request)) = request {
			self.handle(source, request);
		}
	}

	fn handle(&mut self, source: usize, request: Request) {
		match request {
			Request::View(view) => self.show_view(view),
			Request::Exit {
				chosen,
				switch_to_view,
			} => {
				let mut target = self.apps[source].target_of(chosen);
				if target.is_none() && switch_to_view {
					let view = self.apps[source].view;
					if view != self.apps[source].desktops.current {
						target = Some(Activate {
							hwnd: 0,
							desktop: Some(view),
							iconic: false,
						});
					}
				}
				self.begin_close(source, chosen, target, 0.85);
			}
			Request::Dive { mini, win } => self.dive(source, mini, win),
		}
	}

	fn show_view(&mut self, view: usize) {
		if self.close.is_some() {
			return;
		}
		if self.apps.iter().any(|a| a.exit_started() || a.dive.is_some()) {
			return;
		}
		let Some(first) = self.apps.first() else {
			return;
		};
		if view >= first.desktops.list.len() || first.view == view {
			return;
		}
		let start = Instant::now();
		for app in &mut self.apps {
			app.show_view(view, start);
		}
	}

	fn dive(&mut self, source: usize, mini: usize, win: WinInfo) {
		if self.close.is_some() {
			return;
		}
		let target = Activate {
			hwnd: win.hwnd,
			desktop: win.desktop,
			iconic: win.iconic,
		};
		let dur = (self.apps[source].duration_ms * 1.05 / 1000.0).max(0.16);
		let start = Instant::now();
		let desktop = win.desktop.unwrap_or(0);
		if let Some(up) = self.apps[source].begin_dive(mini, &win, start, dur) {
			for (i, app) in self.apps.iter_mut().enumerate() {
				if i != source {
					app.start_leave(start, dur, up, desktop);
				}
			}
			self.frames = 0;
			self.close = Some(Close {
				source,
				target: Some(target),
				started_at: start,
				end_at: start + Duration::from_secs_f64(dur),
			});
			return;
		}
		let chosen = (
			self.apps[source]
			. thumbs
			. iter()
			. position(|t| t.win.hwnd == win.hwnd)
		);
		self.begin_close(source, chosen, Some(target), 0.6);
	}

	fn begin_close(
		&mut self,
		source: usize,
		chosen: Option<usize>,
		target: Option<Activate>,
		factor: f64,
	) {
		if self.close.is_some() {
			return;
		}
		if !self.apps[source].can_animate_exit(target) {
			self.finish_now(source, target);
			return;
		}
		let dur = (self.apps[source].duration_ms * factor / 1000.0).max(0.14);
		let start = Instant::now();
		for (i, app) in self.apps.iter_mut().enumerate() {
			app.start_exit(if i == source { chosen } else { None }, start, dur);
		}
		debug_log(&format!(
			"close on {} overlay(s), chosen={chosen:?}",
			self.apps.len()
		));
		self.frames = 0;
		self.close = Some(Close {
			source,
			target,
			started_at: start,
			end_at: start + Duration::from_secs_f64(dur),
		});
	}

	/// Hide before switching, so the shell's own desktop transition is the
	/// only animation the user sees.
	fn finish_now(&mut self, source: usize, target: Option<Activate>) {
		debug_log("dismiss immediately");
		for app in &mut self.apps {
			app.hide();
		}
		if let Some(app) = self.apps.get_mut(source) {
			app.activate_target(target);
		}
		self.quit = true;
	}

	/// Focus before hiding: our process is still the foreground process, so
	/// the foreground lock allows the switch.
	fn finish(&mut self) {
		let Some(close) = self.close.take() else {
			return;
		};
		let secs = close
			.end_at
			.saturating_duration_since(close.started_at)
			.as_secs_f64();
		debug_log(&format!(
			"close complete ({} frames in {:.2}s, {:.0} fps)",
			self.frames,
			secs,
			if secs > 0.0 {
				self.frames as f64 / secs
			} else {
				0.0
			}
		));
		if let Some(app) = self.apps.get_mut(close.source) {
			app.activate_target(close.target);
		}
		for app in &mut self.apps {
			app.hide();
		}
		self.quit = true;
	}

	fn message_loop(&mut self) -> i32 {
		let mut msg = MSG::default();
		loop {
			if self.quit {
				return 0;
			}
			if self.animating() {
				loop {
					let more = unsafe { PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) };
					if more == 0 {
						break;
					}
					if msg.message == WM_QUIT {
						return msg.wParam as i32;
					}
					if msg.message == WM_PAINT && self.is_overlay(msg.hwnd) {
						// The newest frame is painted by UpdateWindow below;
						// painting here too would double the per-frame cost.
						unsafe {
							ValidateRect(msg.hwnd, core::ptr::null());
						}
						continue;
					}
					unsafe {
						TranslateMessage(&msg);
						DispatchMessageW(&msg);
					}
					self.take_request();
					if self.quit {
						return 0;
					}
				}
				let now = Instant::now();
				// Messages raised synchronously by the calls inside `tick`
				// (ShowWindow, SetCursor, ...) must not re-enter the app state.
				{
					let prev = IN_WNDPROC.swap(true, Ordering::Relaxed);
					for app in &mut self.apps {
						app.tick(now);
					}
					IN_WNDPROC.store(prev, Ordering::Relaxed);
				}
				for app in &self.apps {
					unsafe {
						UpdateWindow(app.hwnd);
					}
				}
				unsafe {
					GdiFlush();
					DwmFlush();
				}
				self.frames = self.frames.saturating_add(1);
				let due = self.close.as_ref().is_some_and(|c| now >= c.end_at);
				if due {
					self.finish();
					return 0;
				}
			} else {
				let r = unsafe { GetMessageW(&mut msg, 0, 0, 0) };
				if r == 0 || r == -1 {
					return 0;
				}
				unsafe {
					TranslateMessage(&msg);
					DispatchMessageW(&msg);
				}
				self.take_request();
			}
		}
	}
}

/// Every monitor, as screen rectangles.
fn monitor_rects() -> Vec<Rect> {
	unsafe extern "system" fn visit(
		mon: HMONITOR,
		_dc: HDC,
		_clip: *mut RECT,
		data: LPARAM,
	) -> BOOL {
		let list = &mut *(data as *mut Vec<Rect>);
		let mut mi = MONITORINFO {
			cbSize: core::mem::size_of::<MONITORINFO>() as u32,
			..Default::default()
		};
		if GetMonitorInfoW(mon, &mut mi) != 0 {
			list.push(Rect::new(
				mi.rcMonitor.left as f64,
				mi.rcMonitor.top as f64,
				mi.rcMonitor.right as f64,
				mi.rcMonitor.bottom as f64,
			));
		}
		1
	}

	let mut list = Vec::new();
	unsafe {
		EnumDisplayMonitors(
			0,
			core::ptr::null(),
			visit,
			&mut list as *mut Vec<Rect> as LPARAM,
		);
	}
	if list.is_empty() {
		// Fall back to the monitor under the cursor, as a single-monitor build
		// would have used.
		let mut pt = POINT::default();
		let mon = if unsafe { GetCursorPos(&mut pt) } != 0 {
			unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) }
		} else {
			0
		};
		let mut mi = MONITORINFO {
			cbSize: core::mem::size_of::<MONITORINFO>() as u32,
			..Default::default()
		};
		if mon != 0 && unsafe { GetMonitorInfoW(mon, &mut mi) } != 0 {
			list.push(Rect::new(
				mi.rcMonitor.left as f64,
				mi.rcMonitor.top as f64,
				mi.rcMonitor.right as f64,
				mi.rcMonitor.bottom as f64,
			));
		}
	}
	list
}

fn monitor_under_cursor(monitors: &[Rect]) -> usize {
	let mut pt = POINT::default();
	if unsafe { GetCursorPos(&mut pt) } == 0 {
		return 0;
	}
	let (x, y) = (pt.x as f64, pt.y as f64);
	monitors.iter().position(|m| m.contains(x, y)).unwrap_or(0)
}

/// The monitor a window belongs to: the one it overlaps most. Windows that are
/// completely off every monitor go to the nearest one by centre.
fn monitor_of(monitors: &[Rect], rect: Rect) -> usize {
	let mut best = 0;
	let mut best_area = 0.0;
	for (i, monitor) in monitors.iter().enumerate() {
		let area = monitor.intersection(&rect).area();
		if area > best_area {
			best_area = area;
			best = i;
		}
	}
	if best_area > 1.0 {
		return best;
	}
	let (cx, cy) = rect.center();
	let mut best_dist = f64::INFINITY;
	for (i, monitor) in monitors.iter().enumerate() {
		let (mx, my) = monitor.center();
		let dist = (mx - cx).powi(2) + (my - cy).powi(2);
		if dist < best_dist {
			best_dist = dist;
			best = i;
		}
	}
	best
}

/// A hot-corner open that is already being built but must not appear before
/// `not_before`. If `still_inside` turns false in the meantime the hidden
/// overlay is thrown away and nothing is shown.
pub struct Gate {
	pub not_before: Instant,
	pub still_inside: Box<dyn Fn() -> bool>,
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Open {
	Shown,
	Cancelled,
}

fn gate_cancelled(gate: &Option<Gate>) -> bool {
	gate.as_ref().is_some_and(|g| !(g.still_inside)())
}

/// Convert a COLORREF (0x00BBGGRR) to a GDI+ ARGB value.
fn argb(color: u32) -> u32 {
	0xFF00_0000
	| ((color & 0x0000_00FF) << 16)
	| (color & 0x0000_FF00)
	| ((color >> 16) & 0x0000_00FF)
}

/// Whether clicking a window inside a desktop miniature should play the dive.
/// The transition belongs to the *viewed* desktop, which is not necessarily
/// the real OS current desktop. An OS switch is only needed when the target is
/// not already current; only then is the instant switcher required.
fn dive_allowed(view: usize, target: Option<usize>, current: usize, instant: bool) -> bool {
	let Some(target) = target else {
		return false;
	};
	target != view && (target == current || instant)
}

/// Opacity used by the DWM thumbnails' view-switch fade. The initial slide-in
/// keeps live windows opaque because they have a real window to travel from.
fn fade_alpha(fade_in: bool, t: f64) -> f64 {
	if fade_in {
		(t / 0.3).clamp(0.0, 1.0)
	} else {
		1.0
	}
}

/// Opacity of a minimised window's thumbnail.
///
/// Unlike a live window, a minimised window has nothing on the real desktop to
/// slide in from: the thumbnail appears at its restored position out of nowhere.
/// During the opening slide it therefore starts fully transparent and fades in
/// over the animation, instead of popping into view at full strength. A view
/// switch follows the DWM fade, and the reverse animation stays opaque.
fn minimized_alpha(opening_slide: bool, fade_in: bool, t: f64) -> f64 {
	if opening_slide {
		t.clamp(0.0, 1.0)
	} else {
		fade_alpha(fade_in, t)
	}
}

/// Opacity of one thumbnail. Minimised windows follow the snapshot curve;
/// ordinary windows are opaque during the opening slide and use the DWM fade
/// only when switching views.
fn anim_alpha(kind: Kind, fade_in: bool, t: f64, iconic: bool, selected: bool) -> f64 {
	if kind == Kind::Relayout {
		return 1.0;
	}
	if iconic {
		if kind == Kind::Exit && !selected {
			return (1.0 - t).clamp(0.0, 1.0);
		}
		minimized_alpha(kind == Kind::Intro && !fade_in, fade_in, t)
	} else {
		fade_alpha(fade_in, t)
	}
}

pub fn run(settings: Settings, gate: Option<Gate>) -> Result<Open, String> {
	let started = Instant::now();
	unsafe {
		SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
	}

	let monitors = monitor_rects();
	if monitors.is_empty() {
		return Err("could not enumerate the monitors".into());
	}
	let focus = monitor_under_cursor(&monitors);
	debug_log(&format!(
		"monitors: {}",
		monitors
		. iter()
		. map(|m| format!(
			"{:.0}x{:.0} at {:.0},{:.0}",
			m.w(),
			m.h(),
			m.left,
			m.top
		))
		. collect::<Vec<_>>()
		. join(", ")
	));

	// One scan for every monitor; each overlay only gets the windows that sit
	// on its own screen.
	let desktops = Desktops::load();

	// Start GDI+ and the wallpaper decoders early; they run while the window
	// scan and the snapshot captures are happening.
	let gdiplus = crate::wallpaper::Gdiplus::start();
	let wallpaper_requests = if gdiplus.is_some() {
		let mut requests = Vec::new();
		for screen in &monitors {
			let (width, height) = (screen.w() as i32, screen.h() as i32);
			for i in 0..desktops.list.len() {
				if let Some(path) = desktops.wallpaper_path(i) {
					requests.push(crate::wallpaper::Request {
						path,
						width,
						height,
					});
				}
			}
		}
		requests
	} else {
		Vec::new()
	};
	let preload = crate::wallpaper::start_preload(wallpaper_requests);

	let pid = unsafe { GetCurrentProcessId() };
	let scan = topwin::scan(&desktops, pid, unsafe { GetConsoleWindow() });
	let view = (
		settings.start_view.unwrap_or(desktops.current)
		. min(desktops.list.len().saturating_sub(1))
	);
	let iconic_hwnds: Vec<HWND> = (
		scan
		. windows
		. iter()
		. filter(|w| w.iconic)
		. map(|w| w.hwnd)
		. collect()
	);
	let mut buckets: Vec<Vec<WinInfo>> = (0..monitors.len()).map(|_| Vec::new()).collect();
	for win in scan.windows {
		let monitor = monitor_of(&monitors, win.rect);
		buckets[monitor].push(win);
	}
	if gate_cancelled(&gate) {
		preload.finish();
		return Ok(Open::Cancelled);
	}
	let captures: PreparedCaptures = Rc::new(grab_captures(iconic_hwnds));
	preload.finish();
	if gate_cancelled(&gate) {
		return Ok(Open::Cancelled);
	}

	let instance = unsafe { GetModuleHandleW(core::ptr::null()) };
	let class_name = wide("ImmersiveExposeOverlay");
	let window_name = wide("ImmersiveExposé");
	let wc = WNDCLASSEXW {
		style: 0x0002 | 0x0001, // CS_HREDRAW | CS_VREDRAW
		lpfnWndProc: Some(wndproc),
		hInstance: instance,
		hCursor: unsafe { LoadCursorW(0, make_int_resource(IDC_ARROW)) },
		hbrBackground: unsafe { GetStockObject(BLACK_BRUSH) } as HBRUSH,
		lpszClassName: class_name.as_ptr(),
		..Default::default()
	};
	if (
		unsafe { RegisterClassExW(&wc) } == 0
		&& unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS
	) {
		return Err("RegisterClassExW failed".into());
	}

	// One desktop manager and one COM switcher for the whole session; every
	// monitor gets a small snapshot of the list plus shared Rc handles.
	let ctx = AppContext {
		settings: &settings,
		gdiplus: gdiplus.is_some(),
		desktops: &desktops,
		captures,
	};
	let mut apps: Vec<App> = Vec::with_capacity(monitors.len());
	let mut hwnds: Vec<HWND> = Vec::with_capacity(monitors.len());
	for (i, screen) in monitors.iter().enumerate() {
		let hwnd = unsafe {
			CreateWindowExW(
				WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
				class_name.as_ptr(),
				window_name.as_ptr(),
				WS_POPUP,
				screen.left as i32,
				screen.top as i32,
				screen.w() as i32,
				screen.h() as i32,
				0,
				0,
				instance,
				core::ptr::null_mut(),
			)
		};
		if hwnd == 0 {
			teardown(&mut apps, &hwnds);
			return Err("CreateWindowExW failed".into());
		}
		hwnds.push(hwnd);

		let mut dpi = unsafe { GetDpiForWindow(hwnd) } as f64;
		if dpi < 48.0 {
			dpi = 96.0;
		}
		let windows = core::mem::take(&mut buckets[i]);
		apps.push(App::new(
			hwnd,
			*screen,
			dpi,
			&ctx,
			windows,
			view,
		));
		if gate_cancelled(&gate) {
			debug_log("hot corner: cancelled while loading");
			teardown(&mut apps, &hwnds);
			return Ok(Open::Cancelled);
		}
	}

	// The vector is complete now, so the window procedures can point at the
	// apps: nothing moves them after this.
	for app in &apps {
		unsafe {
			SetWindowLongPtrW(app.hwnd, GWLP_USERDATA, app as *const App as isize);
			// Put the first frame on the window's surface before any overlay
			// is visible.
			InvalidateRect(app.hwnd, core::ptr::null(), 0);
			UpdateWindow(app.hwnd);
		}
	}

	// The overlay is built and painted, but still hidden. Wait for the corner's
	// dwell to finish; if the pointer leaves before that, drop the lot.
	if let Some(gate) = &gate {
		loop {
			if !(gate.still_inside)() {
				debug_log("hot corner: cancelled before showing");
				teardown(&mut apps, &hwnds);
				return Ok(Open::Cancelled);
			}
			let now = Instant::now();
			if now >= gate.not_before {
				break;
			}
			let remaining = gate.not_before.saturating_duration_since(now);
			std::thread::sleep(remaining.min(Duration::from_millis(5)));
		}
	}
	debug_log(&format!(
		"overlay ready in {:.0}ms",
		started.elapsed().as_secs_f64() * 1000.0
	));

	for app in &apps {
		unsafe {
			ShowWindow(app.hwnd, SW_SHOW);
			SetWindowPos(
				app.hwnd,
				HWND_TOPMOST,
				0,
				0,
				0,
				0,
				SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_NOACTIVATE,
			);
		}
	}
	// Keyboard input has to land on one of the overlays; use the one under the
	// pointer, which is also the one the hot corner came from.
	if let Some(app) = apps.get(focus) {
		unsafe {
			force_foreground(app.hwnd);
		}
	}
	// Paint the first frame now that the windows are visible, so the very first
	// composited frame already has the artwork (wallpaper included).
	for app in &apps {
		unsafe {
			InvalidateRect(app.hwnd, core::ptr::null(), 0);
			UpdateWindow(app.hwnd);
		}
	}
	unsafe {
		GdiFlush();
		DwmFlush();
	}

	// Every monitor starts the intro on the same instant, now that all of them
	// are painted and visible.
	let start = Instant::now() + Duration::from_millis(settings.hold_ms as u64);
	for app in &mut apps {
		app.sync_anim_start(start);
	}

	let mut session = Session {
		apps,
		close: None,
		quit: false,
		frames: 0,
	};
	let code = session.message_loop();

	teardown(&mut session.apps, &hwnds);
	if code == 0 {
		Ok(Open::Shown)
	} else {
		Err(format!("window loop exited with {code}"))
	}
}

/// Drop a partially or fully built overlay without showing it.
fn teardown(apps: &mut Vec<App>, hwnds: &[HWND]) {
	for app in apps.iter() {
		unsafe {
			SetWindowLongPtrW(app.hwnd, GWLP_USERDATA, 0);
		}
	}
	apps.clear();
	for hwnd in hwnds {
		unsafe {
			if IsWindow(*hwnd) != 0 {
				DestroyWindow(*hwnd);
			}
		}
	}
}

impl App {
	fn new(
		hwnd: HWND,
		screen: Rect,
		dpi: f64,
		ctx: &AppContext<'_>,
		windows: Vec<WinInfo>,
		view: usize,
	) -> App {
		let settings = ctx.settings;
		let can_load_wallpaper = ctx.gdiplus;
		let geo = geometry(screen, dpi, settings.strip_w);
		let (strip, container) = (geo.strip, geo.container);

		let desktops = ctx.desktops.for_overlay();
		// The session picked one view for all monitors; clamp it to the shared
		// desktop snapshot.
		let view = view.min(desktops.list.len().saturating_sub(1));
		let desktop_count = desktops.list.len();
		let mut app = App {
			hwnd,
			screen,
			dpi,
			strip,
			container,
			fonts: Fonts::create(dpi),
			desktops,
			all: windows,
			view,
			gdiplus: can_load_wallpaper,
			prepared_captures: ctx.captures.clone(),
			thumbs: Vec::new(),
			minis: Vec::new(),
			anim: None,
			dive: None,
			hover_thumb: None,
			hover_mini: None,
			hover_card: None,
			drag: None,
			pending_close: Vec::new(),
			request: None,
			got_mouse_move: false,
			duration_ms: settings.duration_ms.max(60.0),
			gap: settings.gap * dpi / 96.0,
			wallpapers: Vec::new(),
			wallpaper_for: vec![None; desktop_count],
			painted: Painted::default(),
			logged_first_paint: false,
			scene: None,
			scene_rev: 0,
			strip_layer: None,
			strip_band: None,
			taskbar: None,
			taskbar_above: Vec::new(),
			strip_dx: 0.0,
			taskbar_dy: 0.0,
			mini_dx: 0.0,
		};
		app.load_wallpapers(can_load_wallpaper);
		if let Some(taskbar) = capture_taskbar(screen) {
			app.taskbar_above = (
				z_order()
				. iter()
				. take_while(|hwnd| **hwnd != taskbar.source)
				. copied()
				. collect()
			);
			app.taskbar = Some(taskbar);
		}
		app.strip_dx = -(app.strip.w() + STRIP_SLIDE_EXTRA);
		app.mini_dx = app.strip_dx.round();
		app.rebuild_minis();
		app.rebuild_view(false, settings.hold_ms);
		app
	}

	/* -------------------------------------------------------------- */
	/* State														   */
	/* -------------------------------------------------------------- */

	fn win_count(&self, desktop: usize) -> usize {
		self.all
		. iter()
		. filter(|w| w.desktop.is_none_or(|d| d == desktop))
		. count()
	}

	/// Screen space -> overlay client space (DWM thumbnails and captures draw
	/// in client coordinates).
	fn to_client(&self, r: Rect) -> Rect {
		r.translate(-self.screen.left, -self.screen.top)
	}

	fn start_rect_for(&self, window_rect: Rect) -> Rect {
		if window_rect.intersection(&self.screen).area() > 1.0 {
			window_rect
		} else {
			window_rect.clamped_inside(self.screen)
		}
	}

	/* -------------------------------------------------------------- */
	/* Desktop preview cards										   */
	/* -------------------------------------------------------------- */

	fn mini_aspect(&self) -> f64 {
		(self.container.w() / self.container.h().max(1.0)).max(0.2)
	}

	/// Label + card rectangles for every virtual desktop, stacked top to bottom
	/// in the left strip.
	fn mini_entries(&self) -> Vec<(usize, Rect, Rect)> {
		let s = self.dpi / 96.0;
		let n = self.desktops.list.len();
		if n == 0 {
			return Vec::new();
		}
		let left = self.strip.left + 18.0 * s;
		let width = (self.strip.w() - 36.0 * s).max(40.0);
		let top = self.screen.top + 54.0 * s;
		let bottom = self.screen.bottom - 132.0 * s;
		let gap = 14.0 * s;
		let label_h = 21.0 * s;
		let label_gap = 5.0 * s;
		let card_pad = 8.0 * s;

		let avail = (bottom - top - gap * n.saturating_sub(1) as f64).max(40.0);
		let aspect = self.mini_aspect();
		let natural_card_h = width / aspect;
		let natural_entry = label_h + label_gap + natural_card_h + card_pad;
		let per_entry = avail / n as f64;
		let entry_h = per_entry.min(natural_entry);
		let card_h = (entry_h - label_h - label_gap - card_pad).max(12.0 * s);
		let card_w = (card_h * aspect).min(width);
		let card_h = card_w / aspect;

		let mut out = Vec::with_capacity(n);
		let mut y = top;
		for i in 0..n {
			let label = Rect::new(left, y, left + width, y + label_h);
			let card = Rect::from_xywh(
				left + (width - card_w) * 0.5,
				y + label_h + label_gap,
				card_w,
				card_h,
			);
			out.push((i, label, card));
			y += entry_h + gap;
		}
		out
	}

	/// Build one live miniature per desktop: the exact same layout we would use
	/// after navigating there, scaled into the card.
	fn rebuild_minis(&mut self) {
		self.minis.clear();
		self.hover_mini = None;
		self.hover_card = None;
		let prepared = self.prepared_captures.clone();

		let aspect_scale = 1.0;
		let mut budget = 240usize;

		for (desktop, label, card) in self.mini_entries() {
			let mut wins: Vec<&WinInfo> = (
				self
				. all
				. iter()
				. filter(|w| w.desktop.is_none_or(|d| d == desktop))
				. collect()
			);
			wins.reverse();

			let items: Vec<Item> = (
				wins
				. iter()
				. map(|w| Item {
					size: (w.rect.w(), w.rect.h()),
					anchor: w.rect.center(),
				})
				. collect()
			);
			let solution = layout::solve(&items, self.container, self.gap);
			let scale = (card.w() / self.container.w().max(1.0)) * aspect_scale;
			debug_log(&format!(
				"mini desktop={} card=({:.0},{:.0},{:.0},{:.0}) scale={:.4} windows={}",
				desktop,
				card.left,
				card.top,
				card.right,
				card.bottom,
				scale,
				wins.len()
			));

			let mut thumbs = Vec::with_capacity(wins.len());
			for (w, packed) in wins.into_iter().zip(solution.rects) {
				let rect = Rect::from_xywh(
					card.left + (packed.left - self.container.left) * scale,
					card.top + (packed.top - self.container.top) * scale,
					packed.w() * scale,
					packed.h() * scale,
				);
				debug_log(&format!(
					"   mini {} {:.0}x{:.0} at {:.0},{:.0}",
					w.title.chars().take(36).collect::<String>(),
					rect.w(),
					rect.h(),
					rect.left,
					rect.top
				));
				let mut t = MiniThumb {
					win: w.clone(),
					rect,
					dwm: None,
					capture: None,
				};
				if budget > 0 {
					if w.iconic {
						t.capture = prepared_capture(&prepared, w.hwnd);
					} else {
						t.dwm = thumbs::register(self.hwnd, w.hwnd);
						if t.dwm.is_none() {
							t.capture = prepared_capture(&prepared, w.hwnd);
						}
					}
					if t.dwm.is_some() || t.capture.is_some() {
						budget -= 1;
					}
				}
				thumbs.push(t);
			}
			self.minis.push(DesktopMini {
				desktop,
				label,
				card,
				thumbs,
			});
		}

		self.apply_mini_thumbs();
	}

	/// Apply destination rects and opacity to every live miniature. The hovered
	/// window is inset slightly so its accent outline is not covered by the DWM
	/// thumbnail, and its siblings are dimmed a little.
	fn apply_mini_thumbs(&self) {
		let s = self.dpi / 96.0;
		for (di, m) in self.minis.iter().enumerate() {
			for (ti, t) in m.thumbs.iter().enumerate() {
				if let Some(h) = t.dwm {
					let hovered = self.hover_mini == Some((di, ti));
					let dimmed = self.hover_mini.is_some_and(|(hd, _)| hd == di && !hovered);
					let inset = if hovered { 1.5 * s } else { 0.0 };
					let rect = if inset > 0.0 {
						t.rect.inset(inset)
					} else {
						t.rect
					};
					let rect = rect.translate(self.strip_dx, 0.0);
					thumbs::apply(h, self.to_client(rect), if dimmed { 170 } else { 255 });
				}
			}
		}
	}

	/// (desktop index, window index inside that desktop) when the point is over
	/// a window inside a preview card; `None` for the window when only the card
	/// or its label was hit.
	fn hit_mini(&self, x: f64, y: f64) -> Option<(usize, Option<usize>)> {
		// While the strip slides in or out, the cards are drawn at an offset.
		let x = x - self.strip_dx;
		let s = self.dpi / 96.0;
		for (di, m) in self.minis.iter().enumerate() {
			if m.label.contains(x, y) {
				return Some((di, None));
			}
			if !m.card.inflate(2.0).contains(x, y) {
				continue;
			}
			for (ti, t) in m.thumbs.iter().enumerate().rev() {
				if t.rect.inflate(1.0 * s).contains(x, y) {
					return Some((di, Some(ti)));
				}
			}
			return Some((di, None));
		}
		None
	}

	/// Start the dive into another desktop for a window clicked inside one of
	/// this overlay's miniatures. Returns the direction the current windows
	/// leave in (true = towards the top) when the transition applies, or `None`
	/// when it does not (the window is already on the viewed desktop, or the
	/// switch cannot be instant).
	fn begin_dive(
		&mut self,
		mini_index: usize,
		win: &WinInfo,
		start: Instant,
		dur: f64,
	) -> Option<bool> {
		if self.dive.is_some() || self.exit_started() {
			return None;
		}
		self.desktops.refresh_current();
		if !dive_allowed(
			self.view,
			win.desktop,
			self.desktops.current,
			self.desktops.has_instant_switch(),
		) {
			return None;
		}

		let (desktop, clicked, from, to, windows) = {
			let mini = self.minis.get(mini_index)?;
			if mini.thumbs.is_empty() {
				return None;
			}
			// The strip may still be sliding in; start the copies where the
			// miniature is right now.
			let dx = self.strip_dx;
			let from: Vec<Rect> = (
				mini
				. thumbs
				. iter()
				. map(|t| t.rect.translate(dx, 0.0))
				. collect()
			);
			let to: Vec<Rect> = (
				mini
				. thumbs
				. iter()
				. map(|t| self.start_rect_for(t.win.rect))
				. collect()
			);
			let clicked = mini.thumbs.iter().position(|t| t.win.hwnd == win.hwnd);
			let windows: Vec<(HWND, bool)> = (
				mini
				. thumbs
				. iter()
				. map(|t| (t.win.hwnd, t.capture.is_none()))
				. collect()
			);
			(mini.desktop, clicked, from, to, windows)
		};

		self.anim = None;
		self.hover_thumb = None;
		self.hover_mini = None;
		self.hover_card = None;

		// The copies stack like any other window thumbnails: bottom first, the
		// taskbar at its real slot, and the clicked window raised last.
		let hwnds: Vec<HWND> = windows.iter().map(|(hwnd, _)| *hwnd).collect();
		let order = stack_order(&hwnds, clicked, &self.taskbar_above, self.taskbar.is_some());
		let mut flight: Vec<Option<HTHUMBNAIL>> = vec![None; hwnds.len()];
		for slot in order {
			match slot {
				None => self.register_taskbar_thumb(),
				Some(i) => {
					if windows[i].1 {
						flight[i] = thumbs::register(self.hwnd, hwnds[i]);
					}
				}
			}
		}

		// The clicked miniature's own previews are replaced by the copies, so
		// they must not slide away with the strip underneath them. A preview
		// that could not be copied stays where it is and leaves with the strip.
		if let Some(mini) = self.minis.get_mut(mini_index) {
			for (i, t) in mini.thumbs.iter_mut().enumerate() {
				if flight.get(i).is_some_and(Option::is_some) {
					if let Some(h) = t.dwm.take() {
						thumbs::unregister(h);
					}
				}
			}
		}

		for (i, handle) in flight.iter().enumerate() {
			if let (Some(h), Some(rect)) = (handle, from.get(i)) {
				thumbs::apply(*h, self.to_client(*rect), 255);
			}
		}

		// The current desktop leaves towards the top when the target is later in
		// the list and towards the bottom when it is earlier, like a page turn.
		let up = desktop > self.view;
		let travel = if up {
			-1.0
		} else {
			1.0
		} * (self.screen.h() + 80.0 * self.dpi / 96.0);
		let leave_from: Vec<Rect> = self.thumbs.iter().map(|t| t.cur).collect();
		let leave_to: Vec<Rect> = (
			leave_from
			. iter()
			. map(|r| r.translate(0.0, travel))
			. collect()
		);

		self.dive = Some(Dive {
			start_at: start,
			dur,
			desktop,
			leave_from,
			leave_to,
			cur: from.clone(),
			from,
			to,
			flight,
			strip_from: self.strip_dx,
			taskbar_from: self.taskbar_dy,
			progress: 0.0,
		});
		debug_log(&format!(
			"dive into desktop {desktop} for hwnd {:#X}",
			win.hwnd
		));
		self.update_cursor();
		self.invalidate();
		Some(up)
	}
	fn load_wallpapers(&mut self, enabled: bool) {
		if !enabled {
			return;
		}
		let max_w = self.screen.w() as i32;
		let max_h = self.screen.h() as i32;
		for i in 0..self.desktops.list.len() {
			let Some(path) = self.desktops.wallpaper_path(i) else {
				continue;
			};
			if let Some(existing) = self.wallpapers.iter().position(|w| w.path == path) {
				self.wallpaper_for[i] = Some(existing);
				continue;
			}
			if self.wallpapers.len() >= MAX_WALLPAPERS {
				continue;
			}
			if let Some(wallpaper) = crate::wallpaper::cached(&path, max_w, max_h) {
				self.wallpaper_for[i] = Some(self.wallpapers.len());
				self.wallpapers.push(wallpaper);
			} else {
				debug_log(&format!("wallpaper failed to load: {path}"));
			}
		}
		debug_log(&format!(
			"wallpapers: {} image(s) for {} desktop(s)",
			self.wallpapers.len(),
			self.desktops.list.len()
		));
	}

	fn has_wallpaper(&self, desktop: usize) -> bool {
		self.wallpaper_for.get(desktop).copied().flatten().is_some()
	}

	fn draw_wallpaper(&self, c: &Canvas, desktop: usize, rect: Rect) {
		if rect.w() < 2.0 || rect.h() < 2.0 {
			return;
		}
		let Some(index) = self.wallpaper_for.get(desktop).copied().flatten() else {
			return;
		};
		let Some(wallpaper) = self.wallpapers.get(index) else {
			return;
		};
		wallpaper.draw(c.hdc, c.client(rect));
	}

	fn draw_wallpaper_mini(&self, c: &Canvas, desktop: usize, rect: Rect) {
		if rect.w() < 2.0 || rect.h() < 2.0 {
			return;
		}
		let Some(index) = self.wallpaper_for.get(desktop).copied().flatten() else {
			return;
		};
		let Some(wallpaper) = self.wallpapers.get(index) else {
			return;
		};
		wallpaper.draw_mini(c.hdc, c.client(rect));
	}

	/// Build the thumbnail list for the current view. `cur` starts at each
	/// window's real rectangle; callers either animate from there or snap it to
	/// the target.
	fn build_thumbs(&mut self) -> (Vec<Rect>, Vec<Rect>) {
		self.thumbs.clear();
		self.hover_thumb = None;
		let prepared = self.prepared_captures.clone();

		let view = self.view;
		let mut wins: Vec<&WinInfo> = (
			self
			. all
			. iter()
			. filter(|w| w.desktop.is_none_or(|d| d == view))
			. collect()
		);
		// EnumWindows order is top-most first; thumbnails are registered bottom
		// first so the compositor stacks them the same way the windows are.
		wins.reverse();

		let items: Vec<Item> = (
			wins
			. iter()
			. map(|w| Item {
				size: (w.rect.w(), w.rect.h()),
				anchor: w.rect.center(),
			})
			. collect()
		);
		let solution = layout::solve(&items, self.container, self.gap);
		debug_log(&format!(
			"view={} scale={:.4} container=({:.0},{:.0},{:.0},{:.0}) windows={}",
			view,
			solution.scale,
			self.container.left,
			self.container.top,
			self.container.right,
			self.container.bottom,
			wins.len()
		));
		for (w, r) in wins.iter().zip(solution.rects.iter()) {
			debug_log(&format!(
				"   {} {:.0}x{:.0} at {:.0},{:.0}  (was {:.0},{:.0} {:.0}x{:.0})",
				w.title.chars().take(40).collect::<String>(),
				r.w(),
				r.h(),
				r.left,
				r.top,
				w.rect.left,
				w.rect.top,
				w.rect.w(),
				w.rect.h()
			));
		}

		for (w, packed) in wins.into_iter().zip(solution.rects) {
			let start = self.start_rect_for(w.rect);
			let mut t = Thumb {
				win: w.clone(),
				start,
				target: packed,
				cur: start,
				dwm: None,
				capture: None,
			};
			if w.iconic {
				// DWM does not always render a live thumbnail for minimised
				// windows, so keep a snapshot as a fallback.
				t.capture = prepared_capture(&prepared, w.hwnd);
			}
			self.thumbs.push(t);
		}

		let from: Vec<Rect> = self.thumbs.iter().map(|t| t.start).collect();
		let to: Vec<Rect> = self.thumbs.iter().map(|t| t.target).collect();
		(from, to)
	}

	fn rebuild_view(&mut self, fade_in: bool, hold_ms: f64) {
		let (from, to) = self.build_thumbs();
		self.restack_thumbnails(None, if fade_in { 0 } else { 255 }, 0);

		if fade_in {
			// A view switch happens on an overlay that is already open: the
			// strip and taskbar are where they belong, so do not slide them.
			self.strip_dx = 0.0;
			self.taskbar_dy = self.taskbar_height();
			self.sync_mini_offset();
		}
		self.anim = Some(Anim {
			start_at: Instant::now() + Duration::from_millis(hold_ms as u64),
			dur: self.duration_ms / 1000.0,
			from,
			to,
			kind: Kind::Intro,
			chosen: None,
			fade_in,
			slide: !fade_in,
			strip_from: 0.0,
			taskbar_from: self.taskbar_height(),
			progress: 0.0,
		});
		self.scene_rev = self.scene_rev.wrapping_add(1);
		self.invalidate();
	}

	/// Re-pack the current view after a window has left it, easing the
	/// remaining thumbnails into their new positions. Nothing fades, slides or
	/// switches.
	fn relayout_view(&mut self, seed: Option<(HWND, Rect)>) {
		self.hover_mini = None;
		self.hover_card = None;
		let old: Vec<(HWND, Rect)> = self.thumbs.iter().map(|t| (t.win.hwnd, t.cur)).collect();
		let (_, to) = self.build_thumbs();
		let from: Vec<Rect> = (
			self
			. thumbs
			. iter()
			. map(|t| {
				old
				. iter()
				. find(|(h, _)| *h == t.win.hwnd)
				. map(|(_, r)| *r)
				. or_else(|| seed.filter(|(h, _)| *h == t.win.hwnd).map(|(_, r)| r))
				. unwrap_or(t.target)
			})
			. collect()
		);
		for (t, r) in self.thumbs.iter_mut().zip(from.iter().copied()) {
			t.cur = r;
		}
		self.restack_thumbnails(None, 255, 255);
		self.anim = Some(Anim {
			start_at: Instant::now(),
			dur: self.duration_ms / 1000.0,
			from,
			to,
			kind: Kind::Relayout,
			chosen: None,
			fade_in: false,
			slide: false,
			strip_from: 0.0,
			taskbar_from: self.taskbar_height(),
			progress: 0.0,
		});
		self.scene_rev = self.scene_rev.wrapping_add(1);
		self.invalidate();
	}

	/// Switch to another desktop and fade the new layout in, starting at the
	/// session's shared instant so every monitor changes together.
	fn show_view(&mut self, idx: usize, start: Instant) {
		if idx >= self.desktops.list.len() {
			return;
		}
		self.view = idx;
		self.rebuild_view(true, 0.0);
		self.sync_anim_start(start);
	}

	/// Make the running intro/fade start at the session's shared instant.
	fn sync_anim_start(&mut self, at: Instant) {
		if let Some(anim) = &mut self.anim {
			anim.start_at = at;
		}
		if let Some(dive) = &mut self.dive {
			dive.start_at = at;
		}
	}

	fn exit_started(&self) -> bool {
		matches!(self.anim.as_ref().map(|a| a.kind), Some(Kind::Exit))
	}

	/// The reverse animation only makes sense when the desktop that will be
	/// revealed behind the overlay is the one whose layout is on screen. That is
	/// the case when no desktop switch is needed, or when the switch is instant:
	/// the animation then lands exactly on the real windows and the switch
	/// reveals them without a slide, so the hand-off is seamless. If only the
	/// animated desktop switch is available, dismiss immediately instead - two
	/// transitions in a row would be worse than a single direct one.
	fn can_animate_exit(&mut self, target: Option<Activate>) -> bool {
		let Some(t) = target else {
			return true;
		};
		self.desktops.refresh_current();
		let needs_switch = t.desktop.is_some_and(|d| d != self.desktops.current);
		// Animating thumbnails back to their windows is only honest when those
		// windows really are on the desktop that will be revealed behind the
		// overlay. With an instant switch they are: the animation ends exactly on
		// them and the switch reveals them without any slide. Without the instant
		// switch the shell's animated transition would follow the reversed
		// animation, so dismiss immediately instead of showing two in a row.
		!needs_switch || self.desktops.has_instant_switch()
	}

	/// Dismiss immediately, hide first, then switch/focus. Used when a
	/// different desktop has to be revealed.
	/// Start the reverse animation. `chosen` is the index of the thumbnail to
	/// keep on top (if any); `target` is the window to focus when it ends.
	/// Start the reverse animation. `chosen` is the index of the thumbnail to
	/// keep on top (if any); the session focuses the target when it lands.
	fn start_exit(&mut self, chosen: Option<usize>, start: Instant, dur: f64) {
		self.hover_thumb = None;
		self.hover_mini = None;
		self.hover_card = None;

		// Put the chosen thumbnail on top for the reverse animation, while the
		// taskbar keeps its real place in the stack.
		self.restack_thumbnails(chosen, 255, 255);

		let from: Vec<Rect> = self.thumbs.iter().map(|t| t.cur).collect();
		let to: Vec<Rect> = self.thumbs.iter().map(|t| t.start).collect();
		self.anim = Some(Anim {
			start_at: start,
			dur,
			from,
			to,
			kind: Kind::Exit,
			chosen,
			fade_in: false,
			slide: true,
			strip_from: self.strip_dx,
			taskbar_from: self.taskbar_dy,
			progress: 0.0,
		});
		debug_log(&format!("exit towards chosen={chosen:?}"));
		self.update_cursor();
		self.invalidate();
	}

	fn activate_target(&mut self, target: Option<Activate>) {
		let Some(t) = target else {
			return;
		};
		if let Some(d) = t.desktop {
			if d != self.desktops.current {
				self.desktops.switch_to(d);
			}
		}
		// An empty-space close only changes desktop; there is no window to
		// focus.
		if t.hwnd == 0 {
			return;
		}
		unsafe {
			if t.iconic || IsIconic(t.hwnd) != 0 {
				ShowWindowAsync(t.hwnd, SW_RESTORE);
				std::thread::sleep(Duration::from_millis(80));
			}
			if SetForegroundWindow(t.hwnd) == 0 {
				// A synthetic Alt tap clears the foreground lock timeout.
				keybd_event(0x12 /* VK_MENU */, 0, 0, 0);
				keybd_event(0x12, 0, KEYEVENTF_KEYUP, 0);
				if SetForegroundWindow(t.hwnd) == 0 {
					SwitchToThisWindow(t.hwnd, 0);
				}
			}
		}
	}

	/// The window a thumbnail stands for, for the shared close path.
	fn target_of(&self, chosen: Option<usize>) -> Option<Activate> {
		let t = self.thumbs.get(chosen?)?;
		Some(Activate {
			hwnd: t.win.hwnd,
			desktop: t.win.desktop,
			iconic: t.win.iconic,
		})
	}

	/// The other half of a dive on a monitor that was not clicked: the current
	/// windows and the strip leave, the target desktop's windows come in from
	/// the opposite edge, and the taskbar returns to its real place.
	fn start_leave(&mut self, start: Instant, dur: f64, up: bool, desktop: usize) {
		self.anim = None;
		self.hover_thumb = None;
		self.hover_mini = None;
		self.hover_card = None;
		let travel = if up {
			-1.0
		} else {
			1.0
		} * (self.screen.h() + 80.0 * self.dpi / 96.0);
		let leave_from: Vec<Rect> = self.thumbs.iter().map(|t| t.cur).collect();
		let leave_to: Vec<Rect> = (
			leave_from
			. iter()
			. map(|r| r.translate(0.0, travel))
			. collect()
		);

		// The target desktop's windows on this monitor enter from the edge the
		// current ones are leaving towards the other side of, so the two sheets
		// cross like a page turn instead of popping in at the switch.
		let mut from: Vec<Rect> = Vec::new();
		let mut to: Vec<Rect> = Vec::new();
		let mut windows: Vec<(HWND, bool)> = Vec::new();
		if let Some(mini) = self.minis.iter().find(|m| m.desktop == desktop) {
			for thumb in &mini.thumbs {
				let dest = self.start_rect_for(thumb.win.rect);
				from.push(dest.translate(0.0, -travel));
				to.push(dest);
				windows.push((thumb.win.hwnd, thumb.capture.is_none()));
			}
		}

		// Same stacking as the clicked monitor: bottom first, the taskbar at
		// its real slot, every incoming window above the leaving ones.
		let hwnds: Vec<HWND> = windows.iter().map(|(hwnd, _)| *hwnd).collect();
		let order = stack_order(&hwnds, None, &self.taskbar_above, self.taskbar.is_some());
		let mut flight: Vec<Option<HTHUMBNAIL>> = vec![None; hwnds.len()];
		for slot in order {
			match slot {
				None => self.register_taskbar_thumb(),
				Some(i) => {
					if windows[i].1 {
						flight[i] = thumbs::register(self.hwnd, hwnds[i]);
					}
				}
			}
		}
		for (i, handle) in flight.iter().enumerate() {
			if let (Some(h), Some(rect)) = (handle, from.get(i)) {
				thumbs::apply(*h, self.to_client(*rect), 255);
			}
		}
		debug_log(&format!(
			"leave desktop {desktop}: {} incoming window(s)",
			windows.len()
		));

		self.dive = Some(Dive {
			start_at: start,
			dur,
			desktop,
			leave_from,
			leave_to,
			cur: from.clone(),
			from,
			to,
			flight,
			strip_from: self.strip_dx,
			taskbar_from: self.taskbar_dy,
			progress: 0.0,
		});
		self.invalidate();
	}

	/// True while this overlay still has frames to draw.
	fn animating(&self) -> bool {
		self.anim.as_ref().is_some_and(|a| a.progress < 1.0)
			|| self.dive.as_ref().is_some_and(|d| d.progress < 1.0)
	}

	/// Take this overlay off the screen. The session calls it on every monitor
	/// once a close animation has landed.
	fn hide(&mut self) {
		self.taskbar = None;
		if !self.pending_close.is_empty() {
			self.pending_close.clear();
			unsafe {
				KillTimer(self.hwnd, CLOSE_TIMER);
			}
		}
		if let Some(drag) = self.drag.take() {
			if let Some(h) = drag.proxy_handle {
				thumbs::unregister(h);
			}
			unsafe {
				if GetCapture() == self.hwnd {
					ReleaseCapture();
				}
			}
		}
		unsafe {
			ShowWindow(self.hwnd, SW_HIDE);
		}
	}

	fn clear_hover(&mut self) {
		if self.hover_thumb.is_none() && self.hover_mini.is_none() && self.hover_card.is_none()
		{
			return;
		}
		self.hover_thumb = None;
		self.hover_mini = None;
		self.hover_card = None;
		self.apply_mini_thumbs();
		self.invalidate();
	}

	/* -------------------------------------------------------------- */
	/* Loop															*/
	/* -------------------------------------------------------------- */

	fn tick(&mut self, now: Instant) {
		if self.dive.is_some() {
			self.tick_dive(now);
			return;
		}
		let Some(mut anim) = self.anim.take() else {
			return;
		};
		let elapsed = now.saturating_duration_since(anim.start_at).as_secs_f64();
		let t = if anim.dur <= 0.0 {
			1.0
		} else {
			(elapsed / anim.dur).clamp(0.0, 1.0)
		};
		anim.progress = t;
		let e = ease_in_out(t);

		if anim.slide {
			match anim.kind {
				Kind::Intro => {
					let travel = self.strip.w() + STRIP_SLIDE_EXTRA;
					self.strip_dx = -travel * (1.0 - e);
					self.taskbar_dy = self.taskbar_height() * e;
					self.sync_mini_offset();
					self.apply_taskbar();
				}
				Kind::Exit => self.slide_out(anim.strip_from, anim.taskbar_from, e),
				Kind::Relayout => {}
			}
		}

		let (ox, oy) = (self.screen.left, self.screen.top);
		for (i, th) in self.thumbs.iter_mut().enumerate() {
			let from = anim.from.get(i).copied().unwrap_or(th.target);
			let to = anim.to.get(i).copied().unwrap_or(th.target);
			th.cur = Rect::lerp(from, to, e);
			// The reverse animation keeps live thumbnails fully opaque, but
			// minimised ones fade out unless they are the window being
			// restored.
			let selected = anim.chosen == Some(i);
			let opacity = anim_alpha(anim.kind, anim.fade_in, t, th.win.iconic, selected);
			if let Some(h) = th.dwm {
				thumbs::apply(
					h,
					th.cur.translate(-ox, -oy),
					(opacity * 255.0).round().clamp(0.0, 255.0) as u8,
				);
			}
		}

		if t >= 1.0 && anim.kind == Kind::Intro {
			self.strip_dx = 0.0;
			self.taskbar_dy = self.taskbar_height();
			self.sync_mini_offset();
			self.apply_taskbar();
		}
		// Keep the animation object: `exit_started()` must stay true (no header
		// on the last frame) until the session hides the overlay.
		self.anim = Some(anim);
		self.invalidate();
	}

	fn tick_dive(&mut self, now: Instant) {
		let Some(mut dive) = self.dive.take() else {
			return;
		};
		let elapsed = now.saturating_duration_since(dive.start_at).as_secs_f64();
		let t = if dive.dur <= 0.0 {
			1.0
		} else {
			(elapsed / dive.dur).clamp(0.0, 1.0)
		};
		let e = ease_in_out(t);
		dive.progress = t;

		// The same closing choreography as a plain exit: the strip slides away
		// and the taskbar comes back to its real place.
		self.slide_out(dive.strip_from, dive.taskbar_from, e);

		// The current desktop's windows leave as one sheet.
		let (ox, oy) = (self.screen.left, self.screen.top);
		for (i, th) in self.thumbs.iter_mut().enumerate() {
			let (Some(from), Some(to)) = (dive.leave_from.get(i), dive.leave_to.get(i)) else {
				continue;
			};
			th.cur = Rect::lerp(*from, *to, e);
			if let Some(h) = th.dwm {
				thumbs::apply(h, th.cur.translate(-ox, -oy), 255);
			}
		}

		// The clicked desktop's windows fly out of the miniature.
		let mut cur = Vec::with_capacity(dive.from.len());
		for i in 0..dive.from.len() {
			cur.push(Rect::lerp(dive.from[i], dive.to[i], e));
		}
		dive.cur = cur;
		for (i, handle) in dive.flight.iter().enumerate() {
			if let (Some(h), Some(rect)) = (handle, dive.cur.get(i)) {
				thumbs::apply(*h, self.to_client(*rect), 255);
			}
		}

		// The copies stay registered until the session hides the overlay and
		// the switch reveals the real windows.
		self.dive = Some(dive);
		self.invalidate();
	}

	fn scene_key(&self, width: i32, height: i32) -> SceneKey {
		SceneKey {
			width,
			height,
			view: self.view,
			current: self.desktops.current,
			exiting: self.exit_started(),
			diving: self.dive.is_some(),
			rev: self.scene_rev,
		}
	}

	/// Return the cached static layer, painting it first if anything it depends
	/// on changed.
	fn ensure_scene(&mut self, width: i32, height: i32) -> HDC {
		let key = self.scene_key(width, height);
		if let Some(scene) = &self.scene {
			if scene.key == key {
				return scene.dc;
			}
		}
		self.scene = None;

		unsafe {
			let screen = GetDC(0);
			if screen == 0 {
				return 0;
			}
			let dc = CreateCompatibleDC(screen);
			let bitmap = CreateCompatibleBitmap(screen, width.max(1), height.max(1));
			ReleaseDC(0, screen);
			if dc == 0 || bitmap == 0 {
				if dc != 0 {
					DeleteDC(dc);
				}
				if bitmap != 0 {
					DeleteObject(bitmap);
				}
				return 0;
			}
			SelectObject(dc, bitmap);
			self.scene = Some(Scene { dc, bitmap, key });
		}

		let scene_dc = self.scene.as_ref().map(|s| s.dc).unwrap_or(0);
		if scene_dc == 0 {
			return 0;
		}
		let c = Canvas {
			hdc: scene_dc,
			dpi: self.dpi,
			origin: (self.screen.left, self.screen.top),
		};
		self.paint_scene_background(&c);
		scene_dc
	}

	/// Background, wallpaper and header - everything that stays still while
	/// thumbnails move. The strip is cached on its own so it can slide.
	fn paint_scene_background(&self, c: &Canvas) {
		if !self.has_wallpaper(self.view) {
			c.fill(self.screen, THEME.bg);
		}
		self.draw_wallpaper(c, self.view, self.screen);
		if !self.exit_started() && self.dive.is_none() {
			self.paint_header(c);
			if self.thumbs.is_empty() {
				self.paint_empty(c);
			}
		}
	}

	/// Strip content, painted once into a strip sized bitmap.
	fn ensure_band(&mut self, width: i32, height: i32) -> HDC {
		if let Some(band) = &self.strip_band {
			if band.width >= width && band.height >= height {
				return band.dc;
			}
		}
		self.strip_band = None;
		unsafe {
			let screen = GetDC(0);
			if screen == 0 {
				return 0;
			}
			let dc = CreateCompatibleDC(screen);
			let bitmap = CreateCompatibleBitmap(screen, width.max(1), height.max(1));
			ReleaseDC(0, screen);
			if dc == 0 || bitmap == 0 {
				if dc != 0 {
					DeleteDC(dc);
				}
				if bitmap != 0 {
					DeleteObject(bitmap);
				}
				return 0;
			}
			SelectObject(dc, bitmap);
			self.strip_band = Some(Band {
				dc,
				bitmap,
				width: width.max(1),
				height: height.max(1),
			});
		}
		self.strip_band.as_ref().map(|b| b.dc).unwrap_or(0)
	}

	fn strip_key(&self) -> StripKey {
		StripKey {
			width: self.strip.w().round().max(1.0) as i32,
			height: self.screen.h().round().max(1.0) as i32,
			view: self.view,
			current: self.desktops.current,
			hover_mini: self.hover_mini,
			hover_card: self.hover_card,
			drag_target: self.drag.as_ref().and_then(|d| d.target),
			rev: self.scene_rev,
		}
	}

	fn strip_rect_at(&self, dx: f64) -> Rect {
		Rect::new(
			self.strip.left + dx,
			self.strip.top,
			self.strip.right + dx,
			self.strip.bottom,
		)
	}

	fn ensure_strip(&mut self) -> HDC {
		let key = self.strip_key();
		let (width, height) = (key.width, key.height);
		if let Some(layer) = &self.strip_layer {
			if layer.key == key {
				return layer.dc;
			}
		}
		self.strip_layer = None;

		unsafe {
			let screen = GetDC(0);
			if screen == 0 {
				return 0;
			}
			let dc = CreateCompatibleDC(screen);
			let bitmap = CreateCompatibleBitmap(screen, width, height);
			ReleaseDC(0, screen);
			if dc == 0 || bitmap == 0 {
				if dc != 0 {
					DeleteDC(dc);
				}
				if bitmap != 0 {
					DeleteObject(bitmap);
				}
				return 0;
			}
			SelectObject(dc, bitmap);
			self.strip_layer = Some(StripLayer { dc, bitmap, key });
		}

		let dc = self.strip_layer.as_ref().map(|l| l.dc).unwrap_or(0);
		if dc == 0 {
			return 0;
		}
		let c = Canvas {
			hdc: dc,
			dpi: self.dpi,
			// Strip local coordinates: screen x = strip.left + local x.
			origin: (self.strip.left, self.screen.top),
		};
		self.paint_strip(&c);
		dc
	}

	fn taskbar_height(&self) -> f64 {
		self.taskbar.as_ref().map(|t| t.rect.h()).unwrap_or(0.0)
	}

	/// Register the window thumbnails and the taskbar bottom first, in the real
	/// z-order, with the taskbar where the real bar sits. `front` is a thumbnail
	/// raised above the rest (the window picked in the reverse animation);
	/// `opacity` and `iconic_opacity` are the initial DWM thumbnail opacities
	/// for ordinary and minimised windows respectively.
	fn restack_thumbnails(&mut self, front: Option<usize>, opacity: u8, iconic_opacity: u8) {
		let prepared = self.prepared_captures.clone();
		for t in self.thumbs.iter_mut() {
			if let Some(h) = t.dwm.take() {
				thumbs::unregister(h);
			}
		}
		if let Some(tb) = &mut self.taskbar {
			if let Some(h) = tb.thumb.take() {
				thumbs::unregister(h);
			}
		}

		let hwnds: Vec<HWND> = self.thumbs.iter().map(|t| t.win.hwnd).collect();
		let sequence = stack_order(&hwnds, front, &self.taskbar_above, self.taskbar.is_some());
		let taskbar_at = sequence.iter().position(|slot| slot.is_none());

		for item in sequence {
			match item {
				None => self.register_taskbar_thumb(),
				Some(i) => {
					let client = self.to_client(self.thumbs[i].cur);
					let t = &mut self.thumbs[i];
					if t.capture.is_none() {
						t.dwm = thumbs::register(self.hwnd, t.win.hwnd);
						if t.dwm.is_none() {
							t.capture = prepared_capture(&prepared, t.win.hwnd);
						}
					}
					if let Some(h) = t.dwm {
						thumbs::apply(
							h,
							client,
							if t.win.iconic {
								iconic_opacity
							} else {
								opacity
							},
						);
					}
				}
			}
		}

		if self.taskbar.is_some() {
			debug_log(&format!(
				"thumbnails: {} windows, taskbar inserted at {}/{} ({} windows above it)",
				self.thumbs.len(),
				taskbar_at.unwrap_or(usize::MAX).min(self.thumbs.len()),
				self.thumbs.len(),
				self.taskbar_above.len()
			));
		}
	}

	/// (Re)register the taskbar thumbnail at the current slide offset.
	fn register_taskbar_thumb(&mut self) {
		let Some(tb) = &self.taskbar else {
			return;
		};
		let old = tb.thumb;
		let hwnd = tb.hwnd;
		let rect = self.to_client(tb.rect.translate(0.0, self.taskbar_dy));
		if let Some(h) = old {
			thumbs::unregister(h);
		}
		let thumb = thumbs::register(self.hwnd, hwnd);
		if let Some(h) = thumb {
			thumbs::apply(h, rect, 255);
		} else {
			debug_log("could not register the taskbar thumbnail");
		}
		if let Some(tb) = &mut self.taskbar {
			tb.thumb = thumb;
		}
	}

	/// Move the taskbar thumbnail with the animation.
	fn apply_taskbar(&self) {
		let Some(tb) = &self.taskbar else {
			return;
		};
		let Some(h) = tb.thumb else {
			return;
		};
		thumbs::apply(
			h,
			self.to_client(tb.rect.translate(0.0, self.taskbar_dy)),
			255,
		);
	}

	/// The closing choreography: the strip slides away, the taskbar returns to
	/// its real place and the miniature thumbnails follow the strip. Shared by
	/// the plain exit and the dive.
	fn slide_out(&mut self, strip_from: f64, taskbar_from: f64, e: f64) {
		let travel = self.strip.w() + STRIP_SLIDE_EXTRA;
		self.strip_dx = strip_from + (-travel - strip_from) * e;
		self.taskbar_dy = taskbar_from * (1.0 - e);
		self.sync_mini_offset();
		self.apply_taskbar();
	}

	/// Keep the miniature thumbnails glued to the sliding strip.
	fn sync_mini_offset(&mut self) {
		let dx = self.strip_dx.round();
		if dx != self.mini_dx {
			self.mini_dx = dx;
			self.apply_mini_thumbs();
		}
	}

	/// Bounds of the GDI chrome a thumbnail leaves around `rect`: its border
	/// stroke and its label. Captured/placeholder thumbnails paint their whole
	/// rectangle, so those are included too.
	fn chrome_rects(&self, i: usize, rect: Rect) -> Vec<Rect> {
		let s = self.dpi / 96.0;
		let pad = 5.0 * s;
		let mut out = Vec::with_capacity(6);
		out.push(Rect::new(
			rect.left - pad,
			rect.top - pad,
			rect.right + pad,
			rect.top + pad,
		));
		out.push(Rect::new(
			rect.left - pad,
			rect.bottom - pad,
			rect.right + pad,
			rect.bottom + pad,
		));
		out.push(Rect::new(
			rect.left - pad,
			rect.top + pad,
			rect.left + pad,
			rect.bottom - pad,
		));
		out.push(Rect::new(
			rect.right - pad,
			rect.top + pad,
			rect.right + pad,
			rect.bottom - pad,
		));
		if let Some(t) = self.thumbs.get(i) {
			if let Some(label) = self.label_rect_at(t, rect) {
				out.push(label.inflate(2.0 * s));
			}
			if t.capture.is_some() || t.dwm.is_none() {
				out.push(rect);
			}
		}
		out
	}

	/// Rectangles of the dive's snapshot thumbnails, which are painted by GDI
	/// (the live ones are DWM thumbnails and need no repaint when they move).
	fn dive_capture_rects(&self) -> Vec<Rect> {
		let Some(dive) = &self.dive else {
			return Vec::new();
		};
		let Some(mini) = self.minis.get(dive.desktop) else {
			return Vec::new();
		};
		mini
			. thumbs
			. iter()
			. enumerate()
			. filter_map(|(i, t)| {
				t.capture.as_ref()?;
				dive.cur.get(i).copied()
			})
			. collect()
	}

	fn painted_state(&self) -> Painted {
		Painted {
			scene: Some(self.scene_key(
				self.screen.w().round() as i32,
				self.screen.h().round() as i32,
			)),
			strip: Some(self.strip_key()),
			strip_dx: self.strip_dx,
			thumbs: self.thumbs.iter().map(|t| t.cur).collect(),
			dive: self.dive_capture_rects(),
			hover_thumb: self.hover_thumb,
			alpha: self.thumb_alpha(true, false),
			drag: self.mini_drag_proxy_rect(),
		}
	}

	/// Rect that must be repainted when a miniature's drag proxy moves. Main
	/// view proxies are covered by the thumbnail rectangles already.
	fn mini_drag_proxy_rect(&self) -> Option<Rect> {
		let drag = self.drag.as_ref()?;
		if !drag.active {
			return None;
		}
		match drag.source {
			DragSource::Mini { .. } => Some(drag.proxy.inflate(4.0 * self.dpi / 96.0)),
			DragSource::Thumb(_) => None,
		}
	}

	/// Invalidate only what changed since the last paint. The scene and strip
	/// layers are static; during an animation the only moving pixels are the
	/// thumbnail borders/labels, the sliding strip and snapshot thumbnails.
	fn sync_dirty(&self) {
		let width = self.screen.w().round() as i32;
		let height = self.screen.h().round() as i32;
		if self.painted.scene != Some(self.scene_key(width, height)) {
			unsafe {
				InvalidateRect(self.hwnd, core::ptr::null(), 0);
			}
			return;
		}

		let mut rects: Vec<Rect> = Vec::with_capacity(24);
		if self.painted.strip != Some(self.strip_key()) {
			rects.push(self.strip_rect_at(self.strip_dx));
		}
		if (self.painted.strip_dx - self.strip_dx).abs() > 0.01 {
			rects.push(self.strip_rect_at(self.painted.strip_dx));
			rects.push(self.strip_rect_at(self.strip_dx));
		}
		for (i, thumb) in self.thumbs.iter().enumerate() {
			let old = self.painted.thumbs.get(i).copied();
			if old != Some(thumb.cur) {
				if let Some(old) = old {
					rects.extend(self.chrome_rects(i, old));
				}
				rects.extend(self.chrome_rects(i, thumb.cur));
			}
		}
		if self.painted.hover_thumb != self.hover_thumb {
			for i in (
				[self.painted.hover_thumb, self.hover_thumb]
				. into_iter()
				. flatten()
			) {
				if let Some(t) = self.thumbs.get(i) {
					rects.extend(self.chrome_rects(i, t.cur));
				}
			}
		}
		// Snapshot thumbnails are painted with their own opacity. While that
		// fades in they have to be redrawn even when their rectangle is
		// stationary, otherwise the first (nearly transparent) frame would stay
		// on screen until something else moves.
		let alpha = self.thumb_alpha(true, false);
		if (alpha - self.painted.alpha).abs() > 0.001 {
			for t in &self.thumbs {
				if t.capture.is_some() {
					rects.push(t.cur);
				}
			}
		}
		let drag = self.mini_drag_proxy_rect();
		if drag != self.painted.drag {
			if let Some(r) = self.painted.drag {
				rects.push(r);
			}
			if let Some(r) = drag {
				rects.push(r);
			}
		}
		let dive = self.dive_capture_rects();
		if dive != self.painted.dive {
			rects.extend(self.painted.dive.iter().copied());
			rects.extend(dive);
		}

		let (ox, oy) = (self.screen.left, self.screen.top);
		for r in rects {
			let visible = r.intersection(&self.screen);
			if visible.area() < 1.0 {
				continue;
			}
			let (l, t, right, bottom) = visible.translate(-ox, -oy).to_i32();
			let rc = RECT {
				left: l,
				top: t,
				right,
				bottom,
			};
			unsafe {
				InvalidateRect(self.hwnd, &rc, 0);
			}
		}
	}

	fn invalidate(&self) {
		self.sync_dirty();
	}

	/* -------------------------------------------------------------- */
	/* Input														   */
	/* -------------------------------------------------------------- */

	fn mouse_pos(&self, lparam: LPARAM) -> (f64, f64) {
		let x = (lparam & 0xffff) as u16 as i16 as f64;
		let y = ((lparam >> 16) & 0xffff) as u16 as i16 as f64;
		(x + self.screen.left, y + self.screen.top)
	}

	/// Opacity of a thumbnail. Minimised windows fade in during the opening
	/// slide and fade out during the close unless they are the chosen window.
	fn thumb_alpha(&self, iconic: bool, selected: bool) -> f64 {
		match &self.anim {
			Some(anim) => anim_alpha(anim.kind, anim.fade_in, anim.progress, iconic, selected),
			None => 1.0,
		}
	}

	fn label_rect(&self, t: &Thumb) -> Option<Rect> {
		self.label_rect_at(t, t.cur)
	}

	fn label_rect_at(&self, _t: &Thumb, cur: Rect) -> Option<Rect> {
		let s = self.dpi / 96.0;
		if cur.w() < 70.0 * s {
			return None;
		}
		let h = 22.0 * s;
		let top = cur.top - h;
		// Keep the title row clear of the overlay header.
		if top < self.screen.top + 54.0 * s {
			return None;
		}
		Some(Rect::new(cur.left, top, cur.right, cur.top))
	}

	/// Close button in the title row, at the thumbnail's top-right.
	fn close_button_rect(&self, i: usize) -> Option<Rect> {
		let t = self.thumbs.get(i)?;
		let lr = self.label_rect_at(t, t.cur)?;
		let s = self.dpi / 96.0;
		let d = 18.0 * s;
		Some(Rect::from_xywh(
			lr.right - d,
			lr.top + (lr.h() - d) * 0.5,
			d,
			d,
		))
	}

	fn close_button_visible(&self, i: usize) -> bool {
		self.hover_thumb == Some(i)
		&& !self.exit_started()
		&& self.dive.is_none()
		&& self.drag.is_none()
		&& !self.animating()
	}

	fn hit_thumb(&self, x: f64, y: f64) -> Option<usize> {
		for (i, t) in self.thumbs.iter().enumerate().rev() {
			if t.cur.inflate(2.0).contains(x, y) {
				return Some(i);
			}
			if let Some(lr) = self.label_rect(t) {
				if lr.inflate(2.0).contains(x, y) {
					return Some(i);
				}
			}
		}
		None
	}

	fn update_cursor(&self) {
		let hand =
			self.hover_thumb.is_some() || self.hover_mini.is_some() || self.hover_card.is_some();
		let id = if self.drag.as_ref().is_some_and(|d| d.active) {
			IDC_SIZEALL
		} else if hand {
			IDC_HAND
		} else {
			IDC_ARROW
		};
		unsafe {
			SetCursor(LoadCursorW(0, make_int_resource(id)));
		}
	}

	fn on_mouse_move(&mut self, lparam: LPARAM) {
		self.got_mouse_move = true;
		if self.dive.is_some() {
			return;
		}
		let (x, y) = self.mouse_pos(lparam);

		if self.drag.is_some() {
			self.update_drag(x, y);
			return;
		}

		let mini = self.hit_mini(x, y);
		let (hover_mini, hover_card) = match mini {
			Some((d, Some(t))) => (Some((d, t)), None),
			Some((d, None)) => (None, Some(d)),
			None => (None, None),
		};
		let hover_thumb = if mini.is_none() {
			self.hit_thumb(x, y)
		} else {
			None
		};

		if (
			hover_thumb != self.hover_thumb
			|| hover_mini != self.hover_mini
			|| hover_card != self.hover_card
		) {
			self.hover_thumb = hover_thumb;
			self.hover_mini = hover_mini;
			self.hover_card = hover_card;
			self.apply_mini_thumbs();
			self.update_cursor();
			self.invalidate();
		}
	}

	fn on_lbutton_down(&mut self, lparam: LPARAM) {
		if self.exit_started() || self.dive.is_some() {
			return;
		}
		let (x, y) = self.mouse_pos(lparam);
		debug_log(&format!(
			"click at {x:.0},{y:.0} mini={:?} view={}",
			self.hit_mini(x, y),
			self.view
		));

		// The close button lives in the hovered window's title row. Check it
		// before the normal thumbnail press/drag handling.
		if let Some(i) = self.hover_thumb {
			if self.close_button_visible(i) {
				if let Some(btn) = self.close_button_rect(i) {
					if btn.inflate(2.0 * self.dpi / 96.0).contains(x, y) {
						self.close_thumb(i);
						return;
					}
				}
			}
		}

		// A window inside a desktop miniature: either pick it up for a move, or
		// (on a plain click) dive into that desktop and jump to the window.
		if let Some((d, Some(t))) = self.hit_mini(x, y) {
			let draggable = !self.animating() && (
				self
				. minis
				. get(d)
				. and_then(|m| m.thumbs.get(t))
				. is_some_and(|mt| mt.win.desktop.is_some())
			);
			if draggable {
				let origin = self.minis[d].thumbs[t].rect.translate(self.strip_dx, 0.0);
				self.drag = Some(Drag {
					source: DragSource::Mini {
						desktop: d,
						thumb: t,
					},
					origin,
					start: (x, y),
					active: false,
					target: None,
					proxy: origin,
					proxy_handle: None,
				});
				unsafe {
					SetCapture(self.hwnd);
				}
				self.update_cursor();
			} else if let Some(win) = self.minis.get(d).and_then(|m| m.thumbs.get(t)) {
				self.request = Some(Request::Dive {
					mini: d,
					win: win.win.clone(),
				});
			}
			return;
		}
		// The card or its label: preview that desktop on every monitor.
		if let Some((d, None)) = self.hit_mini(x, y) {
			self.request = Some(Request::View(d));
			return;
		}
		if let Some(i) = self.hit_thumb(x, y) {
			// A normal window can be picked up and dropped on a desktop
			// miniature. Defer the click action until the button is released,
			// so a press and drag do not close the overlay.
			let draggable = !self.animating() && (
				self
				. thumbs
				. get(i)
				. is_some_and(|t| t.win.desktop.is_some())
			);
			if draggable {
				let origin = self.thumbs[i].cur;
				self.drag = Some(Drag {
					source: DragSource::Thumb(i),
					origin,
					start: (x, y),
					active: false,
					target: None,
					proxy: origin,
					proxy_handle: None,
				});
				unsafe {
					SetCapture(self.hwnd);
				}
				self.update_cursor();
			} else {
				self.request = Some(Request::Exit {
					chosen: Some(i),
					switch_to_view: false,
				});
			}
		} else if !self.strip.contains(x, y) {
			// Clicking the wallpaper of the desktop being viewed means "go
			// there and close", not "go back to where the overlay opened".
			self.request = Some(Request::Exit {
				chosen: None,
				switch_to_view: true,
			});
		}
	}

	/// Distance in screen pixels before a press becomes a drag.
	fn drag_threshold(&self) -> f64 {
		4.0 * self.dpi / 96.0
	}

	/// The desktop of the window behind a drag source.
	fn drag_source_desktop(&self, source: DragSource) -> Option<usize> {
		match source {
			DragSource::Thumb(i) => self.thumbs.get(i)?.win.desktop,
			DragSource::Mini { desktop, thumb } => {
				self.minis.get(desktop)?.thumbs.get(thumb)?.win.desktop
			}
		}
	}

	fn drag_source_window(&self, source: DragSource) -> Option<&WinInfo> {
		match source {
			DragSource::Thumb(i) => self.thumbs.get(i).map(|t| &t.win),
			DragSource::Mini { desktop, thumb } => {
				self.minis.get(desktop)?.thumbs.get(thumb).map(|t| &t.win)
			}
		}
	}

	/// The desktop under the pointer if dropping the dragged window there
	/// would actually move it.
	fn drop_target(&self, source: DragSource, x: f64, y: f64) -> Option<usize> {
		let from = self.drag_source_desktop(source)?;
		let (desktop, _) = self.hit_mini(x, y)?;
		(desktop != from).then_some(desktop)
	}

	/// A small proxy that follows the pointer, offset so the miniature under
	/// the cursor is not covered.
	fn drag_proxy(&self, origin: Rect, x: f64, y: f64, upscale: bool) -> Rect {
		let s = self.dpi / 96.0;
		let max_w = if upscale { 220.0 * s } else { 260.0 * s };
		let max_h = 280.0 * s;
		let k = (max_w / origin.w().max(1.0)).min(max_h / origin.h().max(1.0));
		let k = if upscale { k } else { k.min(1.0) };
		let r = Rect::from_xywh(
			x + 18.0 * s,
			y + 14.0 * s,
			origin.w() * k,
			origin.h() * k,
		);
		r.clamped_inside(self.screen)
	}

	fn update_drag(&mut self, x: f64, y: f64) {
		let Some(mut drag) = self.drag.take() else {
			return;
		};
		if !drag.active {
			let (sx, sy) = drag.start;
			let t = self.drag_threshold();
			if (x - sx) * (x - sx) + (y - sy) * (y - sy) < t * t {
				self.drag = Some(drag);
				return;
			}
			drag.active = true;
			self.hover_thumb = None;
			self.hover_mini = None;
			self.hover_card = None;
			if let DragSource::Thumb(i) = drag.source {
				// Put the dragged thumbnail above all the others.
				self.restack_thumbnails(Some(i), 255, 255);
			}
		}
		drag.target = self.drop_target(drag.source, x, y);
		let upscale = matches!(drag.source, DragSource::Mini { .. });
		let proxy = self.drag_proxy(drag.origin, x, y, upscale);
		drag.proxy = proxy;
		match drag.source {
			DragSource::Thumb(i) => {
				if let Some(t) = self.thumbs.get_mut(i) {
					t.cur = proxy;
					if let Some(h) = t.dwm {
						thumbs::apply(h, self.to_client(proxy), 224);
					}
				}
			}
			DragSource::Mini { desktop, thumb } => {
				let Some(mini) = (
					self
					. minis
					. get(desktop)
					. and_then(|m| m.thumbs.get(thumb))
				) else {
					self.drag = Some(drag);
					return;
				};
				if mini.capture.is_none() && drag.proxy_handle.is_none() {
					drag.proxy_handle = thumbs::register(self.hwnd, mini.win.hwnd);
				}
				if let Some(h) = drag.proxy_handle {
					thumbs::apply(h, self.to_client(proxy), 224);
				}
			}
		}
		self.drag = Some(drag);
		self.update_cursor();
		self.invalidate();
	}

	/// Put a cancelled drag back the way it was.
	fn cancel_drag_visual(&mut self, drag: Drag) {
		if let Some(h) = drag.proxy_handle {
			thumbs::unregister(h);
		}
		if let DragSource::Thumb(i) = drag.source {
			if let Some(t) = self.thumbs.get_mut(i) {
				t.cur = drag.origin;
				if let Some(h) = t.dwm {
					thumbs::apply(h, self.to_client(drag.origin), 255);
				}
			}
			self.restack_thumbnails(None, 255, 255);
			self.hover_thumb = None;
		}
		self.update_cursor();
		self.invalidate();
	}

	fn abort_drag(&mut self) {
		let Some(drag) = self.drag.take() else {
			return;
		};
		unsafe {
			ReleaseCapture();
		}
		if drag.active {
			self.cancel_drag_visual(drag);
		} else {
			self.invalidate();
		}
	}

	fn on_capture_changed(&mut self) {
		let Some(drag) = self.drag.take() else {
			return;
		};
		if drag.active {
			self.cancel_drag_visual(drag);
		}
	}

	/// A close button was clicked: ask the window to close and poll until it
	/// actually disappears. Some apps show a confirmation dialog; if the window
	/// is still there after a second, the overlay gets out of the way so the
	/// dialog is visible.
	fn close_thumb(&mut self, i: usize) {
		let Some(t) = self.thumbs.get(i) else {
			return;
		};
		let hwnd = t.win.hwnd;
		let desktop = t.win.desktop;
		if self.pending_close.iter().any(|p| p.hwnd == hwnd) {
			return;
		}
		unsafe {
			PostMessageW(hwnd, WM_CLOSE, 0, 0);
			SetTimer(self.hwnd, CLOSE_TIMER, 50, 0);
		}
		self.pending_close.push(PendingClose {
			hwnd,
			desktop,
			started: Instant::now(),
		});
		debug_log(&format!("close requested for window {hwnd}"));
		self.invalidate();
	}

	fn on_timer(&mut self, id: usize) {
		if id != CLOSE_TIMER {
			return;
		}
		if self.exit_started() || self.dive.is_some() {
			self.pending_close.clear();
			unsafe {
				KillTimer(self.hwnd, CLOSE_TIMER);
			}
			return;
		}
		if self.animating() || self.drag.is_some() {
			return;
		}
		if self.pending_close.is_empty() {
			unsafe {
				KillTimer(self.hwnd, CLOSE_TIMER);
			}
			return;
		}

		let now = Instant::now();
		let pending = core::mem::take(&mut self.pending_close);
		let mut keep = Vec::new();
		let mut gone = Vec::new();
		let mut timed_out = false;
		for p in pending {
			let alive = unsafe { IsWindow(p.hwnd) != 0 && IsWindowVisible(p.hwnd) != 0 };
			if !alive {
				gone.push(p);
			} else if now.saturating_duration_since(p.started) >= Duration::from_secs(1) {
				timed_out = true;
			} else {
				keep.push(p);
			}
		}
		self.pending_close = keep;

		if !gone.is_empty() {
			for p in &gone {
				self.all.retain(|w| w.hwnd != p.hwnd);
			}
			self.rebuild_minis();
			let affects_view = (
				gone
				. iter()
				. any(|p| p.desktop.is_none() || p.desktop == Some(self.view))
			);
			if affects_view {
				self.relayout_view(None);
			} else {
				self.scene_rev = self.scene_rev.wrapping_add(1);
				self.invalidate();
			}
		}
		if timed_out {
			self.pending_close.clear();
			if !self.exit_started() && self.dive.is_none() {
				self.request = Some(Request::Exit {
					chosen: None,
					switch_to_view: false,
				});
			}
		}
		if self.pending_close.is_empty() {
			unsafe {
				KillTimer(self.hwnd, CLOSE_TIMER);
			}
		}
	}

	fn on_lbutton_up(&mut self, lparam: LPARAM) {
		let Some(mut drag) = self.drag.take() else {
			return;
		};
		unsafe {
			ReleaseCapture();
		}
		// The proxy is only visual; the real move starts from the drop point.
		if let Some(h) = drag.proxy_handle.take() {
			thumbs::unregister(h);
		}
		if !drag.active {
			match drag.source {
				DragSource::Thumb(i) => {
					// A press without movement is still a click: close towards
					// the window exactly as before.
					if !self.exit_started() && self.dive.is_none() {
						self.request = Some(Request::Exit {
							chosen: Some(i),
							switch_to_view: false,
						});
					}
				}
				DragSource::Mini { desktop, thumb } => {
					if let Some(win) = (
						self
						. minis
						. get(desktop)
						. and_then(|m| m.thumbs.get(thumb))
					)
					{
						self.request = Some(Request::Dive {
							mini: desktop,
							win: win.win.clone(),
						});
					}
				}
			}
			return;
		}
		let (x, y) = self.mouse_pos(lparam);
		if let Some(target) = self.drop_target(drag.source, x, y) {
			if self.move_drag_to_desktop(&drag, target) {
				self.update_cursor();
				return;
			}
		}
		self.cancel_drag_visual(drag);
	}

	/// Move the dragged window to `target` and update every view that shows it.
	/// Returns false when the move was a no-op or failed.
	fn move_drag_to_desktop(&mut self, drag: &Drag, target: usize) -> bool {
		let Some(win) = self.drag_source_window(drag.source).cloned() else {
			return false;
		};
		let Some(from) = win.desktop else {
			return false;
		};
		if from == target || target >= self.desktops.list.len() {
			return false;
		}
		if !self.desktops.move_window(win.hwnd, target) {
			debug_log(&format!(
				"drag: could not move window {:#X} to desktop {target}",
				win.hwnd
			));
			return false;
		}
		for w in &mut self.all {
			if w.hwnd == win.hwnd {
				w.desktop = Some(target);
			}
		}
		debug_log(&format!(
			"drag: moved window {:#X} from desktop {from} to {target}",
			win.hwnd
		));
		let was_in_view = from == self.view;
		let now_in_view = target == self.view;
		// Register the minis first so the main thumbnails stay above them in
		// the DWM stacking order.
		self.rebuild_minis();
		if was_in_view != now_in_view {
			// The window entered or left the main view: animate the re-pack.
			let seed = now_in_view.then_some((win.hwnd, drag.proxy));
			self.relayout_view(seed);
		} else {
			// Only the miniature previews changed.
			self.scene_rev = self.scene_rev.wrapping_add(1);
			self.invalidate();
		}
		true
	}

	fn on_wheel(&mut self, wparam: WPARAM) {
		if self.exit_started() || self.dive.is_some() || self.desktops.list.len() < 2 {
			return;
		}
		let delta = ((wparam >> 16) & 0xffff) as u16 as i16 as i32;
		let step: isize = if delta > 0 { -1 } else { 1 };
		let target = self.view as isize + step;
		if target >= 0 && (target as usize) < self.desktops.list.len() {
			self.request = Some(Request::View(target as usize));
		}
	}

	fn on_key(&mut self, vk: WPARAM) {
		if self.exit_started() || self.dive.is_some() {
			return;
		}
		if self.drag.is_some() {
			if vk == VK_ESCAPE {
				self.abort_drag();
			}
			return;
		}
		match vk {
			VK_ESCAPE => {
				self.request = Some(Request::Exit {
					chosen: None,
					switch_to_view: false,
				})
			}
			VK_LEFT => {
				let target = self.view.saturating_sub(1);
				if target != self.view {
					self.request = Some(Request::View(target));
				}
			}
			VK_RIGHT => {
				let target = (self.view + 1).min(self.desktops.list.len().saturating_sub(1));
				if target != self.view {
					self.request = Some(Request::View(target));
				}
			}
			_ => {}
		}
	}

	/* -------------------------------------------------------------- */
	/* Painting														*/
	/* -------------------------------------------------------------- */

	fn on_paint(&mut self) {
		if !self.logged_first_paint {
			self.logged_first_paint = true;
			debug_log(&format!(
				"first paint (wallpaper={})",
				self.wallpaper_for
				. get(self.view)
				. copied()
				. flatten()
				. is_some()
			));
		}
		let mut ps = PAINTSTRUCT::default();
		let hdc = unsafe { BeginPaint(self.hwnd, &mut ps) };
		if hdc == 0 {
			return;
		}

		let mut client = RECT::default();
		unsafe {
			GetClientRect(self.hwnd, &mut client);
		}
		let width = client.width();
		let height = client.height();

		let c = Canvas {
			hdc,
			dpi: self.dpi,
			origin: (self.screen.left, self.screen.top),
		};

		let scene = self.ensure_scene(width, height);
		let strip_dc = self.ensure_strip();
		let (ox, oy) = (self.screen.left, self.screen.top);

		// The strip is the one large GDI element that moves every frame.
		// Erasing its old place and then drawing the new one lets DWM sample
		// the surface in between, which reads as a flicker. Compose the swept
		// band (wallpaper + strip at its new place) offscreen instead and put
		// it up with a single blit.
		let strip_dirty = (
			self.painted.strip != Some(self.strip_key())
			|| (self.painted.strip_dx - self.strip_dx).abs() > 0.01
		);
		let old_strip = self.strip_rect_at(self.painted.strip_dx);
		let new_strip = self.strip_rect_at(self.strip_dx);
		let band = Rect::new(
			old_strip.left.min(new_strip.left),
			old_strip.top.min(new_strip.top),
			old_strip.right.max(new_strip.right),
			old_strip.bottom.max(new_strip.bottom),
		)
		. intersection(&self.screen);
		let mut band_blit: Option<(HDC, i32, i32, i32, i32)> = None;
		if strip_dirty && scene != 0 && strip_dc != 0 && band.area() >= 1.0 {
			let (bl, bt, br, bb) = band.translate(-ox, -oy).to_i32();
			let bw = (br - bl).max(1);
			let bh = (bb - bt).max(1);
			let band_dc = self.ensure_band(bw, bh);
			if band_dc != 0 {
				unsafe {
					BitBlt(band_dc, 0, 0, bw, bh, scene, bl, bt, SRCCOPY);
				}
				let visible = new_strip.intersection(&self.screen);
				if visible.area() >= 1.0 {
					let (vl, vt, vr, vb) = visible.translate(-ox, -oy).to_i32();
					let sx = (visible.left - new_strip.left).round() as i32;
					let sy = (visible.top - new_strip.top).round() as i32;
					unsafe {
						BitBlt(
							band_dc,
							vl - bl,
							vt - bt,
							(vr - vl).max(1),
							(vb - vt).max(1),
							strip_dc,
							sx.max(0),
							sy.max(0),
							SRCCOPY,
						);
					}
				}
				band_blit = Some((band_dc, bl, bt, bw, bh));
			}
		}

		if let Some((_, bl, bt, bw, bh)) = band_blit {
			unsafe {
				ExcludeClipRect(hdc, bl, bt, bl + bw, bt + bh);
			}
		}
		if scene != 0 {
			unsafe {
				BitBlt(hdc, 0, 0, width, height, scene, 0, 0, SRCCOPY);
			}
		} else {
			self.paint_scene_background(&c);
		}
		if band_blit.is_some() {
			unsafe {
				SelectClipRgn(hdc, 0);
			}
		}

		match band_blit {
			Some((band_dc, bl, bt, bw, bh)) => unsafe {
				BitBlt(hdc, bl, bt, bw, bh, band_dc, 0, 0, SRCCOPY);
			},
			None => {
				if strip_dc != 0 {
					let dx = self.strip_dx.round() as i32;
					let w = self.strip.w().round() as i32;
					let h = self.strip.h().round() as i32;
					unsafe {
						BitBlt(
							hdc,
							(self.strip.left - ox).round() as i32 + dx,
							(self.strip.top - oy).round() as i32,
							w,
							h,
							strip_dc,
							0,
							0,
							SRCCOPY,
						);
					}
				}
			}
		}

		let front = self.anim.as_ref().and_then(|a| a.chosen);
		let drag = self.drag.as_ref().filter(|d| d.active).and_then(|d| {
			match d.source {
				DragSource::Thumb(i) => Some(i),
				DragSource::Mini { .. } => None,
			}
		});
		for i in 0..self.thumbs.len() {
			if Some(i) != front && Some(i) != drag {
				self.paint_thumb(&c, i);
			}
		}
		if let Some(i) = front {
			if i < self.thumbs.len() {
				self.paint_thumb(&c, i);
			}
		}
		if let Some(i) = drag {
			if i < self.thumbs.len() && Some(i) != front {
				self.paint_thumb(&c, i);
			}
		}
		self.paint_drag_proxy(&c);

		// Snapshot (minimised) windows have no live thumbnail, so their dive
		// copies are drawn here at the interpolated rectangles.
		if let Some(dive) = &self.dive {
			if let Some(mini) = self.minis.get(dive.desktop) {
				for (i, thumb) in mini.thumbs.iter().enumerate() {
					let Some(rect) = dive.cur.get(i).copied() else {
						continue;
					};
					if let Some(capture) = &thumb.capture {
						capture.draw(hdc, c.client(rect));
					}
				}
			}
		}

		self.painted = self.painted_state();

		unsafe {
			EndPaint(self.hwnd, &ps);
		}
	}

	fn paint_strip(&self, c: &Canvas) {
		let s = self.dpi / 96.0;
		c.fill(self.strip, THEME.strip);
		c.fill(
			Rect::new(
				self.strip.right - 1.0,
				self.strip.top,
				self.strip.right,
				self.strip.bottom,
			),
			THEME.line,
		);
		c.text(
			self.fonts.header,
			Rect::new(
				self.strip.left + 20.0 * s,
				self.screen.top + 22.0 * s,
				self.strip.right - 20.0 * s,
				self.screen.top + 42.0 * s,
			),
			"DESKTOPS",
			THEME.faint,
			DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
		);

		for (di, m) in self.minis.iter().enumerate() {
			let selected = m.desktop == self.view;
			let hovered = self.hover_card == Some(di);
			let drop = self.drag.as_ref().and_then(|d| d.target) == Some(di);
			let count = self.win_count(m.desktop);

			// Label: number badge, name, window count / current marker.
			let badge = Rect::from_xywh(
				m.label.left,
				m.label.top + (m.label.h() - 16.0 * s) * 0.5,
				16.0 * s,
				16.0 * s,
			);
			c.fill_round(
				badge,
				4.0 * s,
				if selected || drop {
					THEME.accent
				} else if hovered {
					THEME.badge
				} else {
					THEME.row_hover
				},
			);
			c.text(
				self.fonts.small,
				badge,
				&format!("{}", di + 1),
				if selected { THEME.bg } else { THEME.dim },
				DT_CENTER | DT_VCENTER | DT_SINGLELINE,
			);

			let name_x = badge.right + 7.0 * s;
			let right = m.label.right;
			let tag = if m.desktop == self.desktops.current {
				format!("{} · current", plural(count))
			} else {
				plural(count)
			};
			c.text(
				self.fonts.small,
				Rect::new(name_x, m.label.top, right - 86.0 * s, m.label.bottom),
				&self.desktops.list[m.desktop].name,
				if selected || hovered || drop {
					THEME.text
				} else {
					THEME.dim
				},
				DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
			);
			c.text(
				self.fonts.small,
				Rect::new(right - 100.0 * s, m.label.top, right, m.label.bottom),
				&tag,
				THEME.faint,
				DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
			);

			// The miniature itself: a scaled copy of the desktop's layout.
			c.fill_round(m.card, 5.0 * s, THEME.bg);
			self.draw_wallpaper_mini(c, m.desktop, m.card.inset(1.0 * s));
			for (ti, t) in m.thumbs.iter().enumerate() {
				if let Some(cap) = &t.capture {
					cap.draw(c.hdc, c.client(t.rect));
				} else if t.dwm.is_none() {
					c.fill(t.rect, THEME.card);
					let side = (t.rect.w().min(t.rect.h()) * 0.6).min(18.0 * s);
					if t.win.icon != 0 && side >= 10.0 * s {
						c.icon(
							t.win.icon,
							Rect::from_xywh(
								t.rect.center().0 - side * 0.5,
								t.rect.center().1 - side * 0.5,
								side,
								side,
							),
						);
					}
				}
				if self.hover_mini == Some((di, ti)) {
					c.stroke_round(t.rect.inflate(1.5 * s), 2.0 * s, 1.5, THEME.accent);
				}
			}
			if m.thumbs.is_empty() {
				c.text_shadow(
					self.fonts.small,
					Rect::new(
						m.card.left,
						m.card.center().1 - 8.0 * s,
						m.card.right,
						m.card.center().1 + 10.0 * s,
					),
					"No windows",
					THEME.faint,
					DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
				);
			}
			let border = if drop || selected {
				THEME.accent
			} else if hovered {
				THEME.dim
			} else {
				THEME.border
			};
			if drop {
				c.stroke_round(m.card.inflate(3.5 * s), 7.0 * s, 3.0, THEME.accent);
			}
			c.stroke_round(
				m.card.inflate(1.5 * s),
				5.0 * s,
				if drop {
					2.5
				} else if selected {
					2.0
				} else {
					1.0
				},
				border,
			);
		}

		let mut y = self.screen.bottom - 98.0 * s;
		c.hline(
			self.strip.left + 20.0 * s,
			self.strip.right - 20.0 * s,
			y - 14.0 * s,
			THEME.line,
		);
		for line in [
			"Scroll or \u{2190} \u{2192}  switch desktop",
			"Click a window to jump to it",
			"Drag a window onto a desktop",
			"Esc  close",
		] {
			c.text(
				self.fonts.small,
				Rect::new(
					self.strip.left + 20.0 * s,
					y,
					self.strip.right - 20.0 * s,
					y + 18.0 * s,
				),
				line,
				THEME.faint,
				DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
			);
			y += 18.0 * s;
		}
	}
	fn paint_header(&self, c: &Canvas) {
		let s = self.dpi / 96.0;
		let top = self.screen.top + 20.0 * s;
		let h = 28.0 * s;
		let left = self.container.left;
		let right = self.container.right;

		c.fill_round(
			Rect::from_xywh(left, top + h * 0.5 - 3.5 * s, 7.0 * s, 7.0 * s),
			4.0 * s,
			THEME.accent,
		);
		c.text_shadow(
			self.fonts.name,
			Rect::new(left + 16.0 * s, top, right, top + h),
			&self.desktops.list[self.view].name,
			THEME.text,
			DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
		);
		let count = self.win_count(self.view);
		c.text_shadow(
			self.fonts.small,
			Rect::new(left, top, right, top + h),
			&plural(count),
			THEME.faint,
			DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
		);
	}

	fn paint_empty(&self, c: &Canvas) {
		let s = self.dpi / 96.0;
		let cy = self.container.center().1;
		c.text_shadow(
			self.fonts.name,
			Rect::new(self.container.left, cy - 30.0 * s, self.container.right, cy),
			"No windows on this desktop",
			THEME.dim,
			DT_CENTER | DT_VCENTER | DT_SINGLELINE,
		);
		c.text_shadow(
			self.fonts.small,
			Rect::new(self.container.left, cy, self.container.right, cy + 24.0 * s),
			"Scroll to another desktop, or press Esc to close",
			THEME.faint,
			DT_CENTER | DT_VCENTER | DT_SINGLELINE,
		);
	}

	/// Draw the proxy for a drag that started inside a desktop miniature. Live
	/// windows use a DWM thumbnail registered for the proxy; snapshots are
	/// painted here at the proxy rectangle.
	fn paint_drag_proxy(&self, c: &Canvas) {
		let Some(drag) = self.drag.as_ref().filter(|d| d.active) else {
			return;
		};
		let DragSource::Mini { desktop, thumb } = drag.source else {
			return;
		};
		let Some(mini) = (
			self
			. minis
			. get(desktop)
			. and_then(|m| m.thumbs.get(thumb))
		) else {
			return;
		};
		let r = c.client(drag.proxy);
		if let Some(cap) = &mini.capture {
			cap.draw_faded(c.hdc, r, 0.88);
		}
		let s = self.dpi / 96.0;
		c.stroke_round(r.inflate(2.5 * s), 9.0 * s, 2.0, THEME.accent);
	}

	/// Draw the hovered thumbnail's close button. GDI+ gives a clean,
	/// antialiased circle and cross; the GDI path is only a fallback.
	fn paint_close_button(&self, c: &Canvas, btn: Rect) {
		let s = self.dpi / 96.0;
		let r = c.client(btn);
		if self.gdiplus {
			unsafe {
				let mut graphics: *mut core::ffi::c_void = core::ptr::null_mut();
				if GdipCreateFromHDC(c.hdc, &mut graphics) == 0 && !graphics.is_null() {
					GdipSetSmoothingMode(graphics, 4);
					GdipSetPixelOffsetMode(graphics, 4);

					let mut brush: *mut core::ffi::c_void = core::ptr::null_mut();
					let mut pen: *mut core::ffi::c_void = core::ptr::null_mut();
					let fill_ok = GdipCreateSolidFill(argb(THEME.close_bg), &mut brush) == 0
						&& !brush.is_null();
					let pen_ok = GdipCreatePen1(
						argb(THEME.close_fg),
						(1.5 * s) as f32,
						2, // UnitPixel
						&mut pen,
					) == 0 && !pen.is_null();
					if fill_ok && pen_ok {
						GdipFillEllipse(
							graphics,
							brush,
							r.left as f32,
							r.top as f32,
							r.w() as f32,
							r.h() as f32,
						);
						GdipSetPenStartCap(pen, 2); // LineCapRound
						GdipSetPenEndCap(pen, 2);
						let cx = ((r.left + r.right) * 0.5) as f32;
						let cy = ((r.top + r.bottom) * 0.5) as f32;
						let half = (r.w() * 0.5 - 4.0 * s) as f32;
						GdipDrawLine(graphics, pen, cx - half, cy - half, cx + half, cy + half);
						GdipDrawLine(graphics, pen, cx + half, cy - half, cx - half, cy + half);
					}
					if !brush.is_null() {
						GdipDeleteBrush(brush);
					}
					if !pen.is_null() {
						GdipDeletePen(pen);
					}
					GdipDeleteGraphics(graphics);
					if fill_ok && pen_ok {
						return;
					}
				}
			}
		}

		c.fill_round(btn, btn.w() * 0.5, THEME.close_bg);
		let cx = btn.center().0;
		let cy = btn.center().1;
		let half = btn.w() * 0.5 - 4.0 * s;
		c.line(cx - half, cy - half, cx + half, cy + half, 1.6 * s, THEME.close_fg);
		c.line(cx + half, cy - half, cx - half, cy + half, 1.6 * s, THEME.close_fg);
	}

	fn paint_thumb(&self, c: &Canvas, i: usize) {
		let t = &self.thumbs[i];
		let dragging = (
			self
			. drag
			. as_ref()
			. is_some_and(|d| d.active && matches!(d.source, DragSource::Thumb(n) if n == i))
		);
		if let Some(cap) = &t.capture {
			// A snapshot cannot use DWM's opacity, so blend it by hand with
			// the same alpha its live-window counterpart would use.
			let selected = self.anim.as_ref().and_then(|a| a.chosen) == Some(i);
			let alpha = if dragging {
				0.88
			} else {
				self.thumb_alpha(t.win.iconic, selected)
			};
			cap.draw_faded(c.hdc, c.client(t.cur), alpha);
		} else if t.dwm.is_none() {
			self.paint_placeholder(c, t);
		}

		let s = self.dpi / 96.0;
		let chosen = self.anim.as_ref().and_then(|a| a.chosen);
		let hot = self.hover_thumb == Some(i) || chosen == Some(i) || dragging;
		if hot {
			c.stroke_round(t.cur.inflate(2.5 * s), 9.0 * s, 2.0, THEME.accent);
		} else if t.cur.w() > 8.0 * s {
			c.stroke_round(t.cur.inflate(1.5 * s), 9.0 * s, 1.0, THEME.border);
		}

		if !self.exit_started() && !dragging {
			if let Some(lr) = self.label_rect(t) {
				let mut x = lr.left + 1.0 * s;
				let icon_size = 15.0 * s;
				let close_zone = 24.0 * s;
				let text_right = (lr.right - close_zone).max(x);
				if t.win.icon != 0 && text_right - x > 60.0 * s {
					c.icon(
						t.win.icon,
						Rect::from_xywh(
							x,
							lr.top + (lr.h() - icon_size) * 0.5,
							icon_size,
							icon_size,
						),
					);
					x += icon_size + 6.0 * s;
				}
				c.text_shadow(
					self.fonts.small,
					Rect::new(x, lr.top, text_right, lr.bottom),
					&t.win.title,
					if hot { THEME.text } else { THEME.dim },
					DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
				);
				if self.close_button_visible(i) {
					if let Some(btn) = self.close_button_rect(i) {
						self.paint_close_button(c, btn);
					}
				}
			}
		}
	}

	fn paint_placeholder(&self, c: &Canvas, t: &Thumb) {
		let s = self.dpi / 96.0;
		c.fill_round(t.cur, 8.0 * s, THEME.card);
		let size = (t.cur.w().min(t.cur.h()) * 0.35).clamp(16.0, 64.0 * s);
		if t.win.icon != 0 {
			c.icon(
				t.win.icon,
				Rect::from_xywh(
					t.cur.center().0 - size * 0.5,
					t.cur.center().1 - size * 0.5,
					size,
					size,
				),
			);
		}
		if t.cur.w() > 120.0 * s && t.cur.h() > 70.0 * s {
			c.text(
				self.fonts.small,
				Rect::new(
					t.cur.left + 8.0 * s,
					t.cur.center().1 + size * 0.6,
					t.cur.right - 8.0 * s,
					t.cur.center().1 + size * 0.6 + 18.0 * s,
				),
				if t.win.iconic {
					"Minimised window"
				} else {
					"Preview unavailable"
				},
				THEME.faint,
				DT_CENTER | DT_VCENTER | DT_SINGLELINE,
			);
		}
	}
}

/// Capture the taskbar of `screen` into a helper window that the overlay can
/// thumbnail, so the bar keeps its real place in the stacking order.
fn capture_taskbar(screen: Rect) -> Option<Taskbar> {
	struct Search {
		screen: Rect,
		best: Option<(HWND, Rect)>,
		area: f64,
	}

	unsafe extern "system" fn visit(hwnd: HWND, lp: LPARAM) -> BOOL {
		let search = &mut *(lp as *mut Search);
		let mut class = [0u16; 64];
		let len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
		if len <= 0 {
			return 1;
		}
		let name = String::from_utf16_lossy(&class[..len as usize]);
		if name != "Shell_TrayWnd" && name != "Shell_SecondaryTrayWnd" {
			return 1;
		}
		if IsWindowVisible(hwnd) == 0 {
			return 1;
		}
		let mut r = RECT::default();
		if GetWindowRect(hwnd, &mut r) == 0 {
			return 1;
		}
		let rect = Rect::new(
			r.left as f64,
			r.top as f64,
			r.right as f64,
			r.bottom as f64,
		);
		let visible = rect.intersection(&search.screen);
		let area = visible.area();
		if area > search.area {
			search.area = area;
			search.best = Some((hwnd, visible));
		}
		1
	}

	let mut search = Search {
		screen,
		best: None,
		area: 0.0,
	};
	unsafe {
		EnumWindows(visit, &mut search as *mut Search as LPARAM);
	}
	let (source, rect) = search.best?;
	// An auto-hidden taskbar is only a sliver on screen; there is nothing to show.
	if rect.w() < 8.0 || rect.h() < 8.0 {
		return None;
	}
	let (width, height) = (rect.w().round() as i32, rect.h().round() as i32);

	unsafe {
		let screen_dc = GetDC(0);
		if screen_dc == 0 {
			return None;
		}
		let dc = CreateCompatibleDC(screen_dc);
		let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
		if dc == 0 || bitmap == 0 {
			if dc != 0 {
				DeleteDC(dc);
			}
			if bitmap != 0 {
				DeleteObject(bitmap);
			}
			ReleaseDC(0, screen_dc);
			return None;
		}
		SelectObject(dc, bitmap);
		BitBlt(
			dc,
			0,
			0,
			width,
			height,
			screen_dc,
			rect.left.round() as i32,
			rect.top.round() as i32,
			SRCCOPY,
		);
		ReleaseDC(0, screen_dc);

		let instance = GetModuleHandleW(core::ptr::null());
		let class = wide("ImmersiveExposeTaskbar");
		let wc = WNDCLASSEXW {
			lpfnWndProc: Some(taskbar_proc),
			hInstance: instance,
			lpszClassName: class.as_ptr(),
			..Default::default()
		};
		if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
			DeleteDC(dc);
			DeleteObject(bitmap);
			return None;
		}
		let mut gfx = Box::new(TaskbarGfx { dc, bitmap });
		let hwnd = CreateWindowExW(
			WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
			class.as_ptr(),
			core::ptr::null(),
			WS_POPUP,
			rect.left.round() as i32,
			rect.top.round() as i32,
			width,
			height,
			0,
			0,
			instance,
			core::ptr::null_mut(),
		);
		if hwnd == 0 {
			return None;
		}
		SetWindowLongPtrW(hwnd, GWLP_USERDATA, &mut *gfx as *mut TaskbarGfx as isize);
		// Showing it is invisible: it paints exactly the pixels of the bar it
		// covers, and the overlay hides it immediately afterwards.
		ShowWindow(hwnd, SW_SHOWNOACTIVATE);
		UpdateWindow(hwnd);
		Some(Taskbar {
			source,
			hwnd,
			rect,
			thumb: None,
			_gfx: gfx,
		})
	}
}

/// Paints the captured taskbar still; used as a DWM thumbnail source.
unsafe extern "system" fn taskbar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
	match msg {
		WM_ERASEBKGND => 1,
		WM_PAINT => {
			let mut ps = PAINTSTRUCT::default();
			let hdc = BeginPaint(hwnd, &mut ps);
			let gfx = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TaskbarGfx;
			if hdc != 0 && !gfx.is_null() {
				let mut client = RECT::default();
				GetClientRect(hwnd, &mut client);
				BitBlt(
					hdc,
					0,
					0,
					client.width(),
					client.height(),
					(*gfx).dc,
					0,
					0,
					SRCCOPY,
				);
			}
			EndPaint(hwnd, &ps);
			0
		}
		_ => DefWindowProcW(hwnd, msg, wp, lp),
	}
}


/// Registration order for a group of window thumbnails: bottom-most first, so
/// the compositor stacks them the way the windows really are. The taskbar is
/// inserted after the windows that sit below it, and `front` (the thumbnail
/// that is being raised above the rest) is registered last.
fn stack_order(
	hwnds: &[HWND],
	front: Option<usize>,
	above_taskbar: &[HWND],
	with_taskbar: bool,
) -> Vec<Option<usize>> {
	let taskbar_at = with_taskbar.then(|| {
		hwnds
		. iter()
		. enumerate()
		. filter(|(i, hwnd)| Some(*i) != front && !above_taskbar.contains(hwnd))
		. count()
	});

	let mut sequence: Vec<Option<usize>> = Vec::with_capacity(hwnds.len() + 1);
	for i in 0..hwnds.len() {
		if Some(i) == front {
			continue;
		}
		if Some(sequence.len()) == taskbar_at {
			sequence.push(None);
		}
		sequence.push(Some(i));
	}
	if taskbar_at.is_some() && !sequence.iter().any(|slot| slot.is_none()) {
		sequence.push(None);
	}
	if let Some(i) = front {
		sequence.push(Some(i));
	}
	sequence
}

/// Top-level windows in z-order, top-most first.
fn z_order() -> Vec<HWND> {
	unsafe extern "system" fn collect(hwnd: HWND, lp: LPARAM) -> BOOL {
		let list = &mut *(lp as *mut Vec<HWND>);
		list.push(hwnd);
		1
	}
	let mut list: Vec<HWND> = Vec::new();
	unsafe {
		EnumWindows(collect, &mut list as *mut Vec<HWND> as LPARAM);
	}
	list
}

fn plural(n: usize) -> String {
	if n == 1 {
		"1 window".to_string()
	} else {
		format!("{n} windows")
	}
}

/// Best effort foreground activation. Windows refuses `SetForegroundWindow`
/// from a background process, so attach to the current foreground thread and
/// (if still needed) tap Alt, which is the documented reset for the foreground
/// lock timeout.
unsafe fn force_foreground(hwnd: HWND) {
	if SetForegroundWindow(hwnd) != 0 && GetForegroundWindow() == hwnd {
		SetFocus(hwnd);
		return;
	}
	let fg = GetForegroundWindow();
	let mut fg_pid = 0u32;
	let fg_thread = if fg != 0 {
		GetWindowThreadProcessId(fg, &mut fg_pid)
	} else {
		0
	};
	let me = GetCurrentThreadId();
	let attached = fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, 1) != 0;
	BringWindowToTop(hwnd);
	SetForegroundWindow(hwnd);
	SetFocus(hwnd);
	if attached {
		AttachThreadInput(me, fg_thread, 0);
	}
	if GetForegroundWindow() != hwnd {
		keybd_event(0x12 /* VK_MENU */, 0, 0, 0);
		keybd_event(0x12, 0, KEYEVENTF_KEYUP, 0);
		SetForegroundWindow(hwnd);
		SetFocus(hwnd);
	}
	if GetForegroundWindow() != hwnd {
		SwitchToThisWindow(hwnd, 0);
		SetFocus(hwnd);
	}
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
	if IN_WNDPROC.swap(true, Ordering::Relaxed) {
		return DefWindowProcW(hwnd, msg, wp, lp);
	}
	let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
	let result = if ptr.is_null() {
		DefWindowProcW(hwnd, msg, wp, lp)
	} else {
		let app = &mut *ptr;
		match msg {
			WM_PAINT => {
				app.on_paint();
				0
			}
			WM_ERASEBKGND => 1,
			WM_MOUSEMOVE => {
				app.on_mouse_move(lp);
				0
			}
			WM_LBUTTONDOWN => {
				app.on_lbutton_down(lp);
				0
			}
			WM_LBUTTONUP => {
				app.on_lbutton_up(lp);
				0
			}
			WM_CAPTURECHANGED => {
				app.on_capture_changed();
				0
			}
			WM_TIMER => {
				app.on_timer(wp);
				0
			}
			WM_RBUTTONDOWN => {
				if app.drag.is_some() {
					app.abort_drag();
				} else if !app.exit_started() && app.dive.is_none() {
					app.request = Some(Request::Exit {
					chosen: None,
					switch_to_view: false,
				});
				}
				0
			}
			WM_MOUSEWHEEL => {
				app.on_wheel(wp);
				0
			}
			WM_KEYDOWN | WM_SYSKEYDOWN => {
				app.on_key(wp);
				0
			}
			WM_SETCURSOR => {
				app.update_cursor();
				1
			}
			WM_CLOSE => {
				if !app.exit_started() && app.dive.is_none() {
					app.request = Some(Request::Exit {
					chosen: None,
					switch_to_view: false,
				});
				}
				0
			}
			WM_DESTROY => {
				PostQuitMessage(0);
				0
			}
			WM_NCDESTROY => {
				SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
				DefWindowProcW(hwnd, msg, wp, lp)
			}
			_ => DefWindowProcW(hwnd, msg, wp, lp),
		}
	};
	IN_WNDPROC.store(false, Ordering::Relaxed);
	result
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn windows_go_to_the_monitor_they_cover_most() {
		let monitors = [
			Rect::new(0.0, 0.0, 1920.0, 1080.0),
			Rect::new(1920.0, 0.0, 3840.0, 1080.0),
		];
		assert_eq!(
			monitor_of(&monitors, Rect::new(100.0, 100.0, 800.0, 700.0)),
			0
		);
		assert_eq!(
			monitor_of(&monitors, Rect::new(2000.0, 100.0, 2800.0, 700.0)),
			1
		);
		// Straddling the seam: the larger half wins.
		assert_eq!(
			monitor_of(&monitors, Rect::new(1500.0, 100.0, 2500.0, 700.0)),
			1
		);
		assert_eq!(
			monitor_of(&monitors, Rect::new(1400.0, 100.0, 2200.0, 700.0)),
			0
		);
		// Entirely off screen: the nearest monitor by centre.
		assert_eq!(
			monitor_of(&monitors, Rect::new(5000.0, 0.0, 5400.0, 300.0)),
			1
		);
	}

	#[test]
	fn minimised_windows_fade_with_the_animation() {
		// The opening slide fades minimised windows in over the whole
		// animation, while ordinary windows stay opaque.
		assert!((anim_alpha(Kind::Intro, false, 0.0, true, false) - 0.0).abs() < 1e-9);
		assert!((anim_alpha(Kind::Intro, false, 0.5, true, false) - 0.5).abs() < 1e-9);
		assert!((anim_alpha(Kind::Intro, false, 1.0, true, false) - 1.0).abs() < 1e-9);
		assert!((anim_alpha(Kind::Intro, false, 0.0, false, false) - 1.0).abs() < 1e-9);
		assert!((anim_alpha(Kind::Intro, false, 0.5, false, false) - 1.0).abs() < 1e-9);
		// A view switch fades every thumbnail over the first 30% of the
		// animation, matching the DWM opacity.
		assert!((minimized_alpha(false, true, 0.0) - 0.0).abs() < 1e-9);
		assert!((minimized_alpha(false, true, 0.15) - 0.5).abs() < 1e-9);
		assert!((minimized_alpha(false, true, 0.3) - 1.0).abs() < 1e-9);
		assert!((minimized_alpha(false, true, 1.0) - 1.0).abs() < 1e-9);
		assert!((anim_alpha(Kind::Intro, true, 0.15, false, false) - 0.5).abs() < 1e-9);
		// Closing fades minimised windows out, except the one being restored.
		assert!((anim_alpha(Kind::Exit, false, 0.0, true, false) - 1.0).abs() < 1e-9);
		assert!((anim_alpha(Kind::Exit, false, 0.5, true, false) - 0.5).abs() < 1e-9);
		assert!((anim_alpha(Kind::Exit, false, 1.0, true, false) - 0.0).abs() < 1e-9);
		assert!((anim_alpha(Kind::Exit, false, 0.5, true, true) - 1.0).abs() < 1e-9);
		assert!((anim_alpha(Kind::Exit, false, 0.5, false, false) - 1.0).abs() < 1e-9);
		// A re-pack only moves thumbnails; nothing fades.
		assert!((anim_alpha(Kind::Relayout, false, 0.0, true, false) - 1.0).abs() < 1e-9);
		assert!((anim_alpha(Kind::Relayout, false, 0.5, false, false) - 1.0).abs() < 1e-9);
	}

	#[test]
	fn dives_from_a_miniature_of_another_viewed_desktop() {
		// The exact reported case: viewing desktop 2, OS still on desktop 1,
		// clicking a window in desktop 1's miniature. No OS switch is needed,
		// so even without the instant switcher the dive must play.
		assert!(dive_allowed(1, Some(0), 0, false));
		// A real switch still requires the instant switcher.
		assert!(dive_allowed(0, Some(1), 0, true));
		assert!(!dive_allowed(0, Some(1), 0, false));
		// The miniature for the desktop already being viewed is an ordinary
		// close, not a dive.
		assert!(!dive_allowed(1, Some(1), 0, true));
		// Pinned windows keep their old no-dive behaviour.
		assert!(!dive_allowed(1, None, 0, true));
	}
}
