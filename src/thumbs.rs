//! DWM live thumbnails plus a static GDI capture fallback (used for minimised
//! windows and for sources that refuse a DWM thumbnail).

use crate::ffi::*;
use crate::util::Rect;

pub fn register(dest: HWND, src: HWND) -> Option<HTHUMBNAIL> {
	let mut h: HTHUMBNAIL = 0;
	let hr = unsafe { DwmRegisterThumbnail(dest, src, &mut h) };
	if hr >= 0 && h != 0 {
		Some(h)
	} else {
		None
	}
}

pub fn apply(handle: HTHUMBNAIL, rect: Rect, opacity: u8) {
	let (l, t, r, b) = rect.to_i32();
	let props = DWM_THUMBNAIL_PROPERTIES {
		dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_OPACITY | DWM_TNP_VISIBLE,
		rcDestination: RECT {
			left: l,
			top: t,
			right: r,
			bottom: b,
		},
		rcSource: RECT::default(),
		opacity,
		fVisible: 1,
		fSourceClientAreaOnly: 0,
	};
	unsafe {
		DwmUpdateThumbnailProperties(handle, &props);
	}
}

pub fn unregister(handle: HTHUMBNAIL) {
	unsafe {
		DwmUnregisterThumbnail(handle);
	}
}

/// A snapshot of a window, drawn into its own memory DC and blitted into the
/// overlay each frame.
pub struct Capture {
	dc: HDC,
	bmp: HBITMAP,
	w: i32,
	h: i32,
}

// GDI objects are process-wide and this object is moved to the UI thread only
// after the worker has finished with it.
unsafe impl Send for Capture {}

impl Capture {
	pub fn grab(hwnd: HWND) -> Option<Capture> {
		unsafe {
			// Do not call PrintWindow on a hung window: it has no timeout and
			// would stall the whole (parallel) capture batch.
			let mut ignored = 0usize;
			if SendMessageTimeoutW(
				hwnd,
				WM_NULL,
				0,
				0,
				SMTO_ABORTIFHUNG,
				50,
				&mut ignored,
			) == 0 {
				return None;
			}
			let mut r = RECT::default();
			if GetWindowRect(hwnd, &mut r) == 0 {
				return None;
			}
			let w = r.width().clamp(1, 4096);
			let h = r.height().clamp(1, 2304);

			let screen = GetDC(0);
			if screen == 0 {
				return None;
			}
			let dc = CreateCompatibleDC(screen);
			let bmp = CreateCompatibleBitmap(screen, w, h);
			ReleaseDC(0, screen);
			if dc == 0 || bmp == 0 {
				if bmp != 0 {
					DeleteObject(bmp);
				}
				if dc != 0 {
					DeleteDC(dc);
				}
				return None;
			}
			let old = SelectObject(dc, bmp);
			let ok = PrintWindow(hwnd, dc, PW_RENDERFULLCONTENT) != 0;
			SelectObject(dc, old);
			if !ok {
				DeleteObject(bmp);
				DeleteDC(dc);
				return None;
			}

			// PrintWindow happily "succeeds" with an all-black frame for some
			// protected / suspended windows. Treat that as failure.
			let mut all_black = true;
			'outer: for i in 1..=4 {
				for j in 1..=4 {
					let x = w * i / 5;
					let y = h * j / 5;
					let px = GetPixel(dc, x, y);
					if px != 0 && px != 0xFFFF_FFFF {
						all_black = false;
						break 'outer;
					}
				}
			}
			if all_black {
				DeleteObject(bmp);
				DeleteDC(dc);
				return None;
			}

			Some(Capture { dc, bmp, w, h })
		}
	}

	pub fn draw(&self, hdc: HDC, r: Rect) {
		let (l, t, rr, b) = r.to_i32();
		unsafe {
			SetStretchBltMode(hdc, HALFTONE);
			let mut prev = POINT::default();
			SetBrushOrgEx(hdc, 0, 0, &mut prev);
			StretchBlt(
				hdc,
				l,
				t,
				(rr - l).max(1),
				(b - t).max(1),
				self.dc,
				0,
				0,
				self.w,
				self.h,
				SRCCOPY,
			);
		}
	}

	/// Draw the snapshot at a constant opacity, so a minimised window can fade
	/// in over the wallpaper instead of appearing at full strength at once.
	pub fn draw_faded(&self, hdc: HDC, r: Rect, alpha: f64) {
		let alpha = alpha.clamp(0.0, 1.0);
		if alpha <= 0.001 {
			return;
		}
		if alpha >= 0.999 {
			self.draw(hdc, r);
			return;
		}
		let (l, t, rr, b) = r.to_i32();
		let blend = BLENDFUNCTION {
			blend_op: 0, // AC_SRC_OVER
			blend_flags: 0,
			source_constant_alpha: (alpha * 255.0).round() as u8,
			alpha_format: 0,
		};
		unsafe {
			SetStretchBltMode(hdc, HALFTONE);
			let mut prev = POINT::default();
			SetBrushOrgEx(hdc, 0, 0, &mut prev);
			AlphaBlend(
				hdc,
				l,
				t,
				(rr - l).max(1),
				(b - t).max(1),
				self.dc,
				0,
				0,
				self.w,
				self.h,
				blend,
			);
		}
	}
}

impl Drop for Capture {
	fn drop(&mut self) {
		unsafe {
			DeleteObject(self.bmp);
			DeleteDC(self.dc);
		}
	}
}
