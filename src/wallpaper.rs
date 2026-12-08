//! Desktop wallpaper loading and drawing.
//!
//! GDI+ decodes the image once and draws it, pre-cropped to one monitor and
//! pre-dimmed against the overlay background, into a memory DC. Painting then
//! only needs a plain `BitBlt` (main view) or `StretchBlt` (miniatures, dive),
//! which is an order of magnitude cheaper than a full-screen `AlphaBlend` on
//! every frame.

use core::ffi::c_void;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;

use crate::draw::THEME;
use crate::ffi::*;
use crate::util::{wide, Rect};

/// Brightness of the wallpaper while the overlay is open. Baked in at load.
const DIMMED: f32 = 0.8;

/// How Windows fits the picture to the desktop (`WallpaperStyle`).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Fit {
	/// Style 10: scale to cover, centred horizontally and one third down.
	Fill,
	/// Style 22: like fill on a single monitor.
	Span,
	/// Style 6: scale to fit, letterboxed.
	Contain,
	/// Style 2: stretched to the screen, aspect ignored.
	Stretch,
	/// Style 0: native size, centred.
	Center,
	/// Style 0 with `TileWallpaper` = 1.
	Tile,
}

fn desktop_int(name: &str) -> Option<u32> {
	unsafe {
		let sub = wide("Control Panel\\Desktop");
		let mut key: HKEY = 0;
		if RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_READ, &mut key) != ERROR_SUCCESS {
			return None;
		}
		let nm = wide(name);
		let mut ty: u32 = 0;
		let mut size: u32 = 0;
		let mut rc = RegQueryValueExW(
			key,
			nm.as_ptr(),
			core::ptr::null_mut(),
			&mut ty,
			core::ptr::null_mut(),
			&mut size,
		);
		if rc != ERROR_SUCCESS || size == 0 || size > 64 {
			RegCloseKey(key);
			return None;
		}
		let mut buf = [0u8; 64];
		rc = RegQueryValueExW(
			key,
			nm.as_ptr(),
			core::ptr::null_mut(),
			&mut ty,
			buf.as_mut_ptr(),
			&mut size,
		);
		RegCloseKey(key);
		if rc != ERROR_SUCCESS {
			return None;
		}
		match ty {
			4 => Some(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])),
			_ => {
				let units: Vec<u16> = (
					buf[..size as usize]
					. chunks_exact(2)
					. map(|c| u16::from_le_bytes([c[0], c[1]]))
					. take_while(|u| *u != 0)
					.collect()
				);
				String::from_utf16_lossy(&units).trim().parse::<u32>().ok()
			}
		}
	}
}

/// The picture layout Windows is using right now.
fn desktop_fit() -> Fit {
	let style = desktop_int("WallpaperStyle").unwrap_or(10);
	let tiled = desktop_int("TileWallpaper").unwrap_or(0) != 0;
	match style {
		0 if tiled => Fit::Tile,
		0 => Fit::Center,
		2 => Fit::Stretch,
		6 => Fit::Contain,
		22 => Fit::Span,
		_ => Fit::Fill,
	}
}

/// Source rectangle that Windows uses to fill an `width` x `height` screen.
/// Its fill crops horizontally centred but vertically one third of the way
/// down (measured against the real desktop), which is why a centred crop made
/// the wallpaper jump when the overlay opened.
fn cover_crop(iw: i32, ih: i32, width: i32, height: i32) -> (i32, i32, i32, i32) {
	let src_aspect = iw as f64 / ih as f64;
	let dst_aspect = width as f64 / height as f64;
	if src_aspect > dst_aspect {
		let sw = (ih as f64 * dst_aspect).round().max(1.0) as i32;
		let sx = ((iw - sw) as f64 * 0.5).round() as i32;
		(sx.max(0), 0, sw.min(iw), ih)
	} else {
		let sh = (iw as f64 / dst_aspect).round().max(1.0) as i32;
		let sy = ((ih - sh) as f64 / 3.0).round() as i32;
		(0, sy.max(0), iw, sh.min(ih))
	}
}

#[repr(C)]
struct GdiplusStartupInput {
	gdiplus_version: u32,
	debug_event_callback: usize,
	suppress_background_thread: i32,
	suppress_external_codecs: i32,
}

#[repr(C)]
struct ColorMatrix {
	m: [[f32; 5]; 5],
}

impl ColorMatrix {
	fn alpha_scale(alpha: f32) -> ColorMatrix {
		let mut m = [[0.0f32; 5]; 5];
		for (i, row) in m.iter_mut().enumerate() {
			row[i] = 1.0;
		}
		m[3][3] = alpha;
		ColorMatrix { m }
	}
}

#[link(name = "gdiplus")]
extern "system" {
	fn GdiplusStartup(
		token: *mut usize,
		input: *const GdiplusStartupInput,
		output: *mut c_void,
	) -> i32;
	fn GdiplusShutdown(token: usize);
	fn GdipCreateBitmapFromFile(filename: *const u16, bitmap: *mut *mut c_void) -> i32;
	fn GdipDisposeImage(image: *mut c_void) -> i32;
	fn GdipGetImageWidth(image: *mut c_void, width: *mut u32) -> i32;
	fn GdipGetImageHeight(image: *mut c_void, height: *mut u32) -> i32;
	fn GdipCreateFromHDC(hdc: HDC, graphics: *mut *mut c_void) -> i32;
	fn GdipDeleteGraphics(graphics: *mut c_void) -> i32;
	fn GdipSetInterpolationMode(graphics: *mut c_void, mode: i32) -> i32;
	fn GdipSetPixelOffsetMode(graphics: *mut c_void, mode: i32) -> i32;
	fn GdipCreateImageAttributes(attrs: *mut *mut c_void) -> i32;
	fn GdipDisposeImageAttributes(attrs: *mut c_void) -> i32;
	fn GdipSetImageAttributesColorMatrix(
		attrs: *mut c_void,
		adjust_type: i32,
		enable: i32,
		matrix: *const ColorMatrix,
		gray_matrix: *const ColorMatrix,
		flags: i32,
	) -> i32;
	fn GdipDrawImageRectRectI(
		graphics: *mut c_void,
		image: *mut c_void,
		dx: i32,
		dy: i32,
		dw: i32,
		dh: i32,
		sx: i32,
		sy: i32,
		sw: i32,
		sh: i32,
		unit: i32,
		attrs: *const c_void,
		callback: *const c_void,
		callback_data: *const c_void,
	) -> i32;
}

/// Keeps GDI+ alive for as long as wallpaper images exist.
pub struct Gdiplus {
	token: usize,
}

impl Gdiplus {
	pub fn start() -> Option<Gdiplus> {
		let input = GdiplusStartupInput {
			gdiplus_version: 1,
			debug_event_callback: 0,
			suppress_background_thread: 0,
			suppress_external_codecs: 0,
		};
		let mut token = 0usize;
		let status = unsafe { GdiplusStartup(&mut token, &input, core::ptr::null_mut()) };
		if status == 0 && token != 0 {
			Some(Gdiplus { token })
		} else {
			None
		}
	}
}

impl Drop for Gdiplus {
	fn drop(&mut self) {
		unsafe {
			GdiplusShutdown(self.token);
		}
	}
}

pub struct Wallpaper {
	dc: HDC,
	bitmap: HBITMAP,
	/// Pre-scaled copy for the small desktop miniatures, so they never have to
	/// filter the full-screen image down to a few hundred pixels.
	mini_dc: HDC,
	mini_bitmap: HBITMAP,
	pub path: String,
	width: i32,
	height: i32,
}

// GDI handles are process-wide and this object is only ever used by one thread
// at a time: a worker prepares it, then hands ownership to the UI thread.
unsafe impl Send for Wallpaper {}

impl Wallpaper {
	/// Load, lay out like the desktop does, dim once, and keep the pixels in a
	/// memory DC ready for `BitBlt` / `StretchBlt`.
	fn load(path: &str, target_width: i32, target_height: i32, fit: Fit) -> Option<Wallpaper> {
		unsafe {
			let file = wide(path);
			let mut image: *mut c_void = core::ptr::null_mut();
			if GdipCreateBitmapFromFile(file.as_ptr(), &mut image) != 0 || image.is_null() {
				return None;
			}

			let mut iw = 0u32;
			let mut ih = 0u32;
			GdipGetImageWidth(image, &mut iw);
			GdipGetImageHeight(image, &mut ih);
			if iw == 0 || ih == 0 {
				GdipDisposeImage(image);
				return None;
			}

			let width = target_width.max(1);
			let height = target_height.max(1);

			let screen = GetDC(0);
			if screen == 0 {
				GdipDisposeImage(image);
				return None;
			}
			let dc = CreateCompatibleDC(screen);
			let bitmap = CreateCompatibleBitmap(screen, width, height);
			ReleaseDC(0, screen);
			if dc == 0 || bitmap == 0 {
				if bitmap != 0 {
					DeleteObject(bitmap);
				}
				if dc != 0 {
					DeleteDC(dc);
				}
				GdipDisposeImage(image);
				return None;
			}

			// Keep the bitmap selected in the memory DC for the lifetime of this
			// Wallpaper: BitBlt/StretchBlt read from that DC.
			SelectObject(dc, bitmap);

			// Fill with the overlay background, then draw the wallpaper at DIMMED
			// opacity over it. The result is opaque and needs no blending later.
			let brush = CreateSolidBrush(THEME.bg);
			let full = RECT {
				left: 0,
				top: 0,
				right: width,
				bottom: height,
			};
			FillRect(dc, &full, brush);
			DeleteObject(brush);

			let mut graphics: *mut c_void = core::ptr::null_mut();
			if GdipCreateFromHDC(dc, &mut graphics) == 0 && !graphics.is_null() {
				GdipSetInterpolationMode(graphics, 7); // HighQualityBicubic
				GdipSetPixelOffsetMode(graphics, 2); // Half

				let mut attrs: *mut c_void = core::ptr::null_mut();
				if GdipCreateImageAttributes(&mut attrs) == 0 && !attrs.is_null() {
					let matrix = ColorMatrix::alpha_scale(DIMMED);
					GdipSetImageAttributesColorMatrix(
						attrs,
						1, // ColorAdjustTypeBitmap
						1, // enable
						&matrix,
						core::ptr::null(),
						0, // ColorMatrixFlagsDefault
					);
				}
				let draw = |dx: i32, dy: i32, dw: i32, dh: i32, sx: i32, sy: i32, sw: i32, sh: i32| {
						GdipDrawImageRectRectI(
							graphics,
							image,
							dx,
							dy,
							dw,
							dh,
							sx,
							sy,
							sw,
							sh,
							2, // UnitPixel
							attrs,
							core::ptr::null(),
							core::ptr::null(),
						);
					};
				let (iw, ih) = (iw as i32, ih as i32);
				match fit {
					Fit::Fill | Fit::Span => {
						let (sx, sy, sw, sh) = cover_crop(iw, ih, width, height);
						draw(0, 0, width, height, sx, sy, sw, sh);
					}
					Fit::Contain => {
						let scale = (width as f64 / iw as f64).min(height as f64 / ih as f64);
						let dw = (iw as f64 * scale).round().max(1.0) as i32;
						let dh = (ih as f64 * scale).round().max(1.0) as i32;
						draw((width - dw) / 2, (height - dh) / 2, dw, dh, 0, 0, iw, ih);
					}
					Fit::Stretch => draw(0, 0, width, height, 0, 0, iw, ih),
					Fit::Center => {
						draw((width - iw) / 2, (height - ih) / 2, iw, ih, 0, 0, iw, ih)
					}
					Fit::Tile => {
						let mut y = 0;
						while y < height {
							let mut x = 0;
							while x < width {
								draw(x, y, iw, ih, 0, 0, iw, ih);
								x += iw.max(1);
							}
							y += ih.max(1);
						}
					}
				}
				if !attrs.is_null() {
					GdipDisposeImageAttributes(attrs);
				}
				GdipDeleteGraphics(graphics);
			}
			GdipDisposeImage(image);

			// Small copy for the miniatures (same aspect, quarter resolution).
			let mini_width = (width / 4).max(1);
			let mini_height = (height / 4).max(1);
			let mini_screen = GetDC(0);
			let mini_dc = CreateCompatibleDC(mini_screen);
			let mini_bitmap = CreateCompatibleBitmap(mini_screen, mini_width, mini_height);
			ReleaseDC(0, mini_screen);
			if mini_dc != 0 && mini_bitmap != 0 {
				SelectObject(mini_dc, mini_bitmap);
				SetStretchBltMode(mini_dc, HALFTONE);
				StretchBlt(
					mini_dc, 0, 0, mini_width, mini_height, dc, 0, 0, width, height, SRCCOPY,
				);
			}

			Some(Wallpaper {
				dc,
				bitmap,
				mini_dc,
				mini_bitmap,
				path: path.to_string(),
				width,
				height,
			})
		}
	}

	/// Small-copy variant used by the desktop miniatures and their hover state.
	pub fn draw_mini(&self, dest: HDC, rect: Rect) {
		if self.mini_dc == 0 || self.mini_bitmap == 0 {
			self.draw(dest, rect);
			return;
		}
		let (dx, dy, right, bottom) = rect.to_i32();
		let dw = (right - dx).max(1);
		let dh = (bottom - dy).max(1);
		let mw = (self.width / 4).max(1);
		let mh = (self.height / 4).max(1);

		let src_aspect = mw as f64 / mh.max(1) as f64;
		let dst_aspect = dw as f64 / dh as f64;
		let (sx, sy, sw, sh) = if src_aspect > dst_aspect {
			let sw = (mh as f64 * dst_aspect).round().max(1.0) as i32;
			((mw - sw) / 2, 0, sw.min(mw), mh)
		} else {
			let sh = (mw as f64 / dst_aspect).round().max(1.0) as i32;
			(0, (mh - sh) / 2, mw, sh.min(mh))
		};

		unsafe {
			SetStretchBltMode(dest, HALFTONE);
			let mut previous = POINT::default();
			SetBrushOrgEx(dest, 0, 0, &mut previous);
			StretchBlt(dest, dx, dy, dw, dh, self.mini_dc, sx, sy, sw, sh, SRCCOPY);
		}
	}

	/// Draw the wallpaper into `rect` using "fill" semantics (cover, centred).
	pub fn draw(&self, dest: HDC, rect: Rect) {
		let (dx, dy, right, bottom) = rect.to_i32();
		let dw = (right - dx).max(1);
		let dh = (bottom - dy).max(1);

		let src_aspect = self.width as f64 / self.height.max(1) as f64;
		let dst_aspect = dw as f64 / dh as f64;
		let (sx, sy, sw, sh) = if src_aspect > dst_aspect {
			let sw = (self.height as f64 * dst_aspect).round().max(1.0) as i32;
			((self.width - sw) / 2, 0, sw.min(self.width), self.height)
		} else {
			let sh = (self.width as f64 / dst_aspect).round().max(1.0) as i32;
			(0, (self.height - sh) / 2, self.width, sh.min(self.height))
		};

		unsafe {
			if sw == self.width && sh == self.height && dw == self.width && dh == self.height {
				BitBlt(dest, dx, dy, dw, dh, self.dc, 0, 0, SRCCOPY);
			} else {
				SetStretchBltMode(dest, HALFTONE);
				let mut previous = POINT::default();
				SetBrushOrgEx(dest, 0, 0, &mut previous);
				StretchBlt(dest, dx, dy, dw, dh, self.dc, sx, sy, sw, sh, SRCCOPY);
			}
		}
	}
}

/// Prepared wallpapers keyed by path, file stamp and target size. The resident
/// shell opens the overlay over and over, and decoding a 4K wallpaper takes a
/// couple of hundred milliseconds; keeping the memory bitmaps around makes the
/// hot corner feel instant.
struct CachedWallpaper {
	path: String,
	stamp: (u64, u64),
	width: i32,
	height: i32,
	fit: Fit,
	image: Rc<Wallpaper>,
}

const MAX_CACHED: usize = 4;

thread_local! {
	static CACHE: RefCell<Vec<CachedWallpaper>> = const { RefCell::new(Vec::new()) };
}

fn file_stamp(path: &str) -> (u64, u64) {
	let Ok(meta) = std::fs::metadata(path) else {
		return (0, 0);
	};
	let modified = (
		meta
		. modified()
		. ok()
		. and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
		. map(|d| d.as_millis() as u64)
		. unwrap_or(0)
	);
	(modified, meta.len())
}

/// Load a cover-cropped, pre-dimmed wallpaper, reusing the prepared bitmap when
/// the same file and monitor size are requested again.
pub fn cached(path: &str, width: i32, height: i32) -> Option<Rc<Wallpaper>> {
	let stamp = file_stamp(path);
	let fit = desktop_fit();
	let hit = CACHE.with(|cache| {
		cache
		. borrow()
		. iter()
		. find(|e| {
			e.path == path
			&& e.stamp == stamp
			&& e.width == width
			&& e.height == height
			&& e.fit == fit
		})
		. map(|e| e.image.clone())
	});
	if hit.is_some() {
		return hit;
	}
	let image = Rc::new(Wallpaper::load(path, width, height, fit)?);
	CACHE.with(|cache| {
		let mut cache = cache.borrow_mut();
		if cache.len() >= MAX_CACHED {
			cache.remove(0);
		}
		cache.push(CachedWallpaper {
			path: path.to_string(),
			stamp,
			width,
			height,
			fit,
			image: image.clone(),
		});
	});
	Some(image)
}

#[derive(Clone)]
struct LoadKey {
	path: String,
	stamp: (u64, u64),
	width: i32,
	height: i32,
	fit: Fit,
}

impl LoadKey {
	fn matches(&self, entry: &CachedWallpaper) -> bool {
		entry.path == self.path
		&& entry.stamp == self.stamp
		&& entry.width == self.width
		&& entry.height == self.height
		&& entry.fit == self.fit
	}
}

/// One wallpaper decode request, usually one per desktop per monitor.
pub struct Request {
	pub path: String,
	pub width: i32,
	pub height: i32,
}

/// A wallpaper decode running on worker threads. `finish` collects the results
/// into the main thread's cache; dropping it early still waits for the workers
/// so GDI+ is never shut down underneath them.
pub struct Preload {
	rx: Option<mpsc::Receiver<(usize, Option<Wallpaper>)>>,
	handles: Vec<thread::JoinHandle<()>>,
	keys: Vec<LoadKey>,
	finished: bool,
}

impl Preload {
	/// Wait for every decode and insert the results into this thread's cache,
	/// so the normal `cached` lookups immediately hit.
	pub fn finish(mut self) {
		if let Some(rx) = self.rx.take() {
			for (i, loaded) in rx {
				let Some(image) = loaded else {
					continue;
				};
				let Some(key) = self.keys.get(i) else {
					continue;
				};
				let image = Rc::new(image);
				CACHE.with(|cache| {
					let mut cache = cache.borrow_mut();
					if cache.iter().any(|entry| key.matches(entry)) {
						return;
					}
					if cache.len() >= MAX_CACHED {
						cache.remove(0);
					}
					cache.push(CachedWallpaper {
						path: key.path.clone(),
						stamp: key.stamp,
						width: key.width,
						height: key.height,
						fit: key.fit,
						image,
					});
				});
			}
		}
		for handle in self.handles.drain(..) {
			let _ = handle.join();
		}
		self.finished = true;
	}
}

impl Drop for Preload {
	fn drop(&mut self) {
		if self.finished {
			return;
		}
		// The overhead of this path only matters when an open is cancelled.
		// Still collect the messages so workers cannot block on send, then join
		// before GDI+ is shut down.
		if let Some(rx) = self.rx.take() {
			while rx.recv().is_ok() {}
		}
		for handle in self.handles.drain(..) {
			let _ = handle.join();
		}
	}
}

/// Start decoding unique (path, monitor size) wallpapers that are not already
/// in the cache. The main thread keeps scanning/building while the workers
/// decode; call `finish` before the Apps ask `cached` for them.
pub fn start_preload(requests: Vec<Request>) -> Preload {
	let fit = desktop_fit();
	let mut keys: Vec<LoadKey> = Vec::new();
	for request in requests {
		let stamp = file_stamp(&request.path);
		let key = LoadKey {
			path: request.path,
			stamp,
			width: request.width,
			height: request.height,
			fit,
		};
		if keys.iter().any(|existing| {
			existing.path == key.path
			&& existing.stamp == key.stamp
			&& existing.width == key.width
			&& existing.height == key.height
			&& existing.fit == key.fit
		}) {
			continue;
		}
		let cached = CACHE.with(|cache| cache.borrow().iter().any(|entry| key.matches(entry)));
		if !cached {
			keys.push(key);
		}
	}

	let (tx, rx) = mpsc::channel();
	let mut handles = Vec::with_capacity(keys.len());
	crate::ui::debug_log(&format!(
		"wallpaper preload: {} unique image(s)",
		keys.len()
	));
	for (i, key) in keys.iter().enumerate() {
		let path = key.path.clone();
		let (width, height) = (key.width, key.height);
		let tx = tx.clone();
		handles.push(thread::spawn(move || {
			let loaded = Wallpaper::load(&path, width, height, fit);
			let _ = tx.send((i, loaded));
		}));
	}
	drop(tx);

	Preload {
		rx: Some(rx),
		handles,
		keys,
		finished: false,
	}
}

impl Drop for Wallpaper {
	fn drop(&mut self) {
		unsafe {
			// Deleting the DC releases the selected bitmap, then the bitmap
			// object itself can be freed.
			DeleteDC(self.dc);
			DeleteObject(self.bitmap);
			if self.mini_dc != 0 {
				DeleteDC(self.mini_dc);
			}
			if self.mini_bitmap != 0 {
				DeleteObject(self.mini_bitmap);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn fill_crop_is_one_third_down() {
		// 3840x2401 wallpaper on a 3440x1440 screen: Windows anchors the
		// vertical crop one third of the overflow from the top.
		let (sx, sy, sw, sh) = cover_crop(3840, 2401, 3440, 1440);
		assert_eq!((sx, sw), (0, 3840));
		assert_eq!(sh, 1607);
		assert_eq!(sy, 265);
	}

	#[test]
	fn fill_crop_centres_a_wide_picture() {
		let (sx, sy, sw, sh) = cover_crop(4000, 1000, 3440, 1440);
		assert_eq!((sy, sh), (0, 1000));
		assert_eq!(sw, 2389);
		assert_eq!(sx, 806);
	}

	#[test]
	fn fill_crop_of_an_exact_fit_is_the_whole_picture() {
		let (sx, sy, sw, sh) = cover_crop(3440, 1440, 3440, 1440);
		assert_eq!((sx, sy, sw, sh), (0, 0, 3440, 1440));
	}
}
