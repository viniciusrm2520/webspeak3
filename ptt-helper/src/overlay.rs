//! Stream pointers on the streamer's real screen (Windows only).
//!
//! When a viewer points at a spot of a stream, the streamer's page forwards
//! it here and a marker (pulsing ring + the viewer's name) is drawn over
//! whatever is on that monitor for three seconds.
//!
//! Each marker is its own small layered window: topmost, click-through
//! (WS_EX_TRANSPARENT), never activated, not in the taskbar. Small windows
//! keep each frame cheap compared with redrawing a monitor-sized surface.
//! Everything runs on one dedicated thread with its own message loop; other
//! threads hand markers over a channel and wake it with a thread message.

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::Instant;

use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
	CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
	GetDIBits, GetMonitorInfoW, SetStretchBltMode, StretchBlt, HALFTONE, SRCCOPY,
	ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
	DIB_RGB_COLORS, HDC, HMONITOR, MONITORINFO,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::{
	CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer, PeekMessageW,
	PostThreadMessageW, RegisterClassW, SetTimer, SetWindowDisplayAffinity, ShowWindow, TranslateMessage,
	UpdateLayeredWindow, MSG, WDA_EXCLUDEFROMCAPTURE,
	PM_NOREMOVE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_APP, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
	WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

/// A marker to show: position as a fraction of the shared picture.
pub struct OverlayPing {
	pub x: f32,
	pub y: f32,
	pub name: String,
	pub color: [u8; 3],
	/// Width / height of the shared picture, to pick the monitor it came from.
	pub aspect: f32,
	/// THUMB_W x THUMB_H grayscale picture of the stream, to pick between
	/// monitors of the same shape.
	pub thumb: Option<Vec<u8>>,
}

/// Lifetime of a marker, and the redraw interval while any is on screen.
const LIFETIME_SECS: f32 = 3.0;
const FRAME_MS: u32 = 33;
/// Most markers on screen at once; older ones make way.
const MAX_MARKERS: usize = 12;
const WM_OVERLAY_WAKE: u32 = WM_APP + 1;

/// Starts the overlay thread; markers sent on the returned channel appear on
/// screen. None if the thread or its window class could not be set up.
pub fn start() -> Option<Overlay> {
	let (tx, rx) = channel::<Cmd>();
	let (ready_tx, ready_rx) = channel::<Option<u32>>();
	thread::Builder::new()
		.name("overlay".into())
		.spawn(move || run(rx, ready_tx))
		.ok()?;
	let thread_id = ready_rx.recv().ok().flatten()?;
	Some(Overlay { tx, thread_id })
}

#[derive(Clone)]
pub struct Overlay {
	tx: Sender<Cmd>,
	thread_id: u32,
}

/// The persistent strip shown at the top of a monitor while someone controls
/// this computer.
pub struct Banner {
	pub monitor: RECT,
	pub scale: f32,
	pub text: String,
}

enum Cmd {
	Ping(OverlayPing),
	Banner(Option<Banner>),
}

impl Overlay {
	pub fn show(&self, ping: OverlayPing) {
		self.send(Cmd::Ping(ping));
	}

	/// Shows (Some) or removes (None) the remote-control banner.
	pub fn banner(&self, banner: Option<Banner>) {
		self.send(Cmd::Banner(banner));
	}

	fn send(&self, cmd: Cmd) {
		if self.tx.send(cmd).is_ok() {
			unsafe { PostThreadMessageW(self.thread_id, WM_OVERLAY_WAKE, 0, 0) };
		}
	}
}

struct Marker {
	hwnd: HWND,
	born: Instant,
	name: String,
	color: [u8; 3],
	scale: f32,
	/// Screen position of the window's top-left corner.
	origin: POINT,
	width: i32,
	height: i32,
}

fn wide(s: &str) -> Vec<u16> {
	s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
	DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn run(rx: Receiver<Cmd>, ready: Sender<Option<u32>>) {
	unsafe {
		// Forces the thread's message queue into existence before anyone
		// posts to it.
		let mut msg: MSG = zeroed();
		PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);

		let class = wide("WebSpeak3PttHelperOverlay");
		let instance = GetModuleHandleW(null());
		let wc = WNDCLASSW {
			style: 0,
			lpfnWndProc: Some(wnd_proc),
			cbClsExtra: 0,
			cbWndExtra: 0,
			hInstance: instance,
			hIcon: null_mut(),
			hCursor: null_mut(),
			hbrBackground: null_mut(),
			lpszMenuName: null(),
			lpszClassName: class.as_ptr(),
		};
		if RegisterClassW(&wc) == 0 {
			let _ = ready.send(None);
			return;
		}
		let _ = ready.send(Some(GetCurrentThreadId()));

		let font = load_font();
		let mut markers: Vec<Marker> = Vec::new();
		let mut timer: usize = 0;
		let mut banner: HWND = null_mut();

		while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
			if msg.message == WM_OVERLAY_WAKE {
				while let Ok(cmd) = rx.try_recv() {
					let ping = match cmd {
						Cmd::Ping(p) => p,
						Cmd::Banner(b) => {
							if !banner.is_null() {
								DestroyWindow(banner);
								banner = null_mut();
							}
							if let Some(b) = b {
								banner = create_banner(&class, instance, &b, font.as_ref()).unwrap_or(null_mut());
							}
							continue;
						}
					};
					if markers.len() >= MAX_MARKERS {
						let old = markers.remove(0);
						DestroyWindow(old.hwnd);
					}
					if let Some(m) = create_marker(&class, instance, ping, font.as_ref()) {
						markers.push(m);
					}
				}
				if !markers.is_empty() && timer == 0 {
					timer = SetTimer(null_mut(), 0, FRAME_MS, None);
				}
			} else if msg.message == WM_TIMER && msg.hwnd.is_null() {
				markers.retain(|m| {
					if m.born.elapsed().as_secs_f32() >= LIFETIME_SECS {
						DestroyWindow(m.hwnd);
						false
					} else {
						true
					}
				});
				for m in &markers {
					draw(m, font.as_ref());
				}
				if markers.is_empty() && timer != 0 {
					KillTimer(null_mut(), timer);
					timer = 0;
				}
			} else {
				TranslateMessage(&msg);
				DispatchMessageW(&msg);
			}
		}
	}
}

/// Size of the picture thumbnail a page may send with a pointer (grayscale,
/// one byte per pixel), used to tell apart monitors of the same shape.
pub const THUMB_W: i32 = 32;
pub const THUMB_H: i32 = 18;

/// A monitor's current content, shrunk to THUMB_W x THUMB_H grayscale.
unsafe fn monitor_thumb(r: &RECT) -> Option<Vec<u8>> {
	let screen = GetDC(null_mut());
	if screen.is_null() {
		return None;
	}
	let mem = CreateCompatibleDC(screen);
	let bmp = CreateCompatibleBitmap(screen, THUMB_W, THUMB_H);
	let mut out = None;
	if !mem.is_null() && !bmp.is_null() {
		let old = SelectObject(mem, bmp);
		SetStretchBltMode(mem, HALFTONE);
		let ok = StretchBlt(mem, 0, 0, THUMB_W, THUMB_H, screen, r.left, r.top, r.right - r.left, r.bottom - r.top, SRCCOPY);
		// GetDIBits needs the bitmap out of the DC.
		SelectObject(mem, old);
		if ok != 0 {
			let mut info: BITMAPINFO = zeroed();
			info.bmiHeader = BITMAPINFOHEADER {
				biSize: size_of::<BITMAPINFOHEADER>() as u32,
				biWidth: THUMB_W,
				biHeight: -THUMB_H,
				biPlanes: 1,
				biBitCount: 32,
				biCompression: BI_RGB,
				..zeroed()
			};
			let mut buf = vec![0u8; (THUMB_W * THUMB_H * 4) as usize];
			if GetDIBits(mem, bmp, 0, THUMB_H as u32, buf.as_mut_ptr() as *mut c_void, &mut info, DIB_RGB_COLORS) > 0 {
				out = Some(
					buf.chunks_exact(4)
						.map(|p| ((p[2] as u32 * 299 + p[1] as u32 * 587 + p[0] as u32 * 114) / 1000) as u8)
						.collect(),
				);
			}
		}
	}
	if !bmp.is_null() {
		DeleteObject(bmp);
	}
	if !mem.is_null() {
		DeleteDC(mem);
	}
	ReleaseDC(null_mut(), screen);
	out
}

/// How different two thumbnails are, ignoring an overall brightness shift
/// (capture vs screen colour handling): mean-centred sum of differences.
fn thumb_distance(a: &[u8], b: &[u8]) -> u64 {
	let mean = |v: &[u8]| v.iter().map(|&x| x as i64).sum::<i64>() / v.len().max(1) as i64;
	let (ma, mb) = (mean(a), mean(b));
	a.iter().zip(b).map(|(&x, &y)| ((x as i64 - ma) - (y as i64 - mb)).unsigned_abs()).sum()
}

/// The monitor the stream shows. Monitors of the shared picture's shape are
/// the candidates; when several qualify (e.g. two 16:9 screens) the page's
/// thumbnail of the picture picks the one whose current content matches.
/// Without a thumbnail: the primary candidate; failing all, the primary monitor.
pub fn pick_monitor(aspect: f32, thumb: Option<&[u8]>) -> Option<(RECT, f32)> {
	unsafe extern "system" fn collect(mon: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
		let list = &mut *(data as *mut Vec<(RECT, bool, f32)>);
		let mut info: MONITORINFO = zeroed();
		info.cbSize = size_of::<MONITORINFO>() as u32;
		if GetMonitorInfoW(mon, &mut info) != 0 {
			let (mut dx, mut dy) = (96u32, 96u32);
			GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
			// MONITORINFOF_PRIMARY = 1
			list.push((info.rcMonitor, info.dwFlags & 1 != 0, dx as f32 / 96.0));
		}
		1
	}
	let mut list: Vec<(RECT, bool, f32)> = Vec::new();
	unsafe { EnumDisplayMonitors(null_mut(), null(), Some(collect), &mut list as *mut _ as LPARAM) };
	let shape = |r: &RECT| (r.right - r.left) as f32 / ((r.bottom - r.top).max(1)) as f32;
	let fits = |r: &RECT| aspect > 0.0 && (shape(r) - aspect).abs() < 0.03;
	let mut candidates: Vec<&(RECT, bool, f32)> = list.iter().filter(|(r, _, _)| fits(r)).collect();
	if candidates.is_empty() && thumb.is_some() {
		candidates = list.iter().collect();
	}
	if candidates.len() > 1 {
		if let Some(t) = thumb {
			let best = candidates
				.iter()
				.filter_map(|m| unsafe { monitor_thumb(&m.0) }.map(|mt| (thumb_distance(t, &mt), *m)))
				.min_by_key(|(d, _)| *d);
			if let Some((_, (r, _, scale))) = best {
				return Some((*r, *scale));
			}
		}
	}
	candidates
		.into_iter()
		.max_by_key(|(_, primary, _)| *primary)
		.or_else(|| list.iter().find(|(_, primary, _)| *primary))
		.or_else(|| list.first())
		.map(|(r, _, scale)| (*r, *scale))
}

unsafe fn create_marker(class: &[u16], instance: *mut c_void, ping: OverlayPing, font: Option<&fontdue::Font>) -> Option<Marker> {
	let (mon, scale) = pick_monitor(ping.aspect, ping.thumb.as_deref())?;
	let mut name: String = ping.name.chars().filter(|c| !c.is_control()).take(32).collect();
	if name.is_empty() {
		name = "?".into();
	}
	// Wide enough for the name label, tall enough for the pulse and label.
	let label_w = font.map(|f| text_width(f, &name, 15.0 * scale)).unwrap_or(0.0);
	let width = (label_w + 24.0 * scale).max(110.0 * scale).ceil() as i32;
	let height = (110.0 * scale).ceil() as i32;
	let px = mon.left as f32 + ping.x.clamp(0.0, 1.0) * (mon.right - mon.left) as f32;
	let py = mon.top as f32 + ping.y.clamp(0.0, 1.0) * (mon.bottom - mon.top) as f32;
	// The ring's centre sits at (width/2, ring_y) inside the window.
	let origin = POINT { x: (px - width as f32 / 2.0) as i32, y: (py - ring_y(scale)) as i32 };
	let title = wide("");
	let hwnd = CreateWindowExW(
		WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
		class.as_ptr(),
		title.as_ptr(),
		WS_POPUP,
		origin.x,
		origin.y,
		width,
		height,
		null_mut(),
		null_mut(),
		instance,
		null(),
	);
	if hwnd.is_null() {
		return None;
	}
	let marker = Marker { hwnd, born: Instant::now(), name, color: ping.color, scale, origin, width, height };
	draw(&marker, font);
	// Visible to the streamer but left out of the screen capture (Windows 10
	// 2004+), so viewers don't get a second, filmed copy of the marker on top
	// of the one their page draws. Harmless if unsupported.
	SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
	ShowWindow(hwnd, SW_SHOWNOACTIVATE);
	Some(marker)
}

/// A red strip centred at the top of the monitor naming who is in control.
/// Drawn once; it stays until replaced or removed.
unsafe fn create_banner(class: &[u16], instance: *mut c_void, b: &Banner, font: Option<&fontdue::Font>) -> Option<HWND> {
	let font = font?;
	let s = b.scale;
	let px = 15.0 * s;
	let text: String = b.text.chars().filter(|c| !c.is_control()).take(120).collect();
	let monitor_w = (b.monitor.right - b.monitor.left) as f32;
	let width = (text_width(font, &text, px) + 32.0 * s).min(monitor_w).ceil() as i32;
	let height = (32.0 * s).ceil() as i32;
	let origin = POINT { x: b.monitor.left + (monitor_w as i32 - width) / 2, y: b.monitor.top + (6.0 * s) as i32 };
	let title = wide("");
	let hwnd = CreateWindowExW(
		WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
		class.as_ptr(),
		title.as_ptr(),
		WS_POPUP,
		origin.x,
		origin.y,
		width,
		height,
		null_mut(),
		null_mut(),
		instance,
		null(),
	);
	if hwnd.is_null() {
		return None;
	}
	let mut pixmap = Pixmap::new(width as u32, height as u32)?;
	if let Some(path) = rounded_rect(0.0, 0.0, width as f32, height as f32, 8.0 * s) {
		let mut paint = Paint::default();
		paint.set_color(Color::from_rgba8(200, 40, 40, 235));
		paint.anti_alias = true;
		pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
	}
	let ascent = font.horizontal_line_metrics(px).map(|l| l.ascent).unwrap_or(px * 0.8);
	let baseline = (height as f32 - px) / 2.0 + ascent - 1.0 * s;
	blend_text(&mut pixmap, font, &text, 16.0 * s, baseline, px, [255, 255, 255], 1.0);
	let m = Marker { hwnd, born: Instant::now(), name: String::new(), color: [0, 0, 0], scale: s, origin, width, height };
	present(&m, &pixmap);
	SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
	ShowWindow(hwnd, SW_SHOWNOACTIVATE);
	Some(hwnd)
}

fn ring_y(scale: f32) -> f32 {
	38.0 * scale
}

fn text_width(font: &fontdue::Font, text: &str, px: f32) -> f32 {
	text.chars().map(|c| font.metrics(c, px).advance_width).sum()
}

fn load_font() -> Option<fontdue::Font> {
	let dir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
	["segoeuib.ttf", "segoeui.ttf", "arialbd.ttf", "arial.ttf"]
		.iter()
		.find_map(|f| std::fs::read(format!("{dir}\\Fonts\\{f}")).ok())
		.and_then(|bytes| fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).ok())
}

/// Renders one frame of a marker and pushes it to its layered window.
unsafe fn draw(m: &Marker, font: Option<&fontdue::Font>) {
	let Some(mut pixmap) = Pixmap::new(m.width as u32, m.height as u32) else { return };
	let t = m.born.elapsed().as_secs_f32();
	let fade = if t < LIFETIME_SECS - 0.6 { 1.0 } else { ((LIFETIME_SECS - t) / 0.6).clamp(0.0, 1.0) };
	let s = m.scale;
	let (cx, cy) = (m.width as f32 / 2.0, ring_y(s));
	let [r, g, b] = m.color;
	let color = |a: f32| Color::from_rgba8(r, g, b, (255.0 * a * fade) as u8);

	let ring = |pixmap: &mut Pixmap, radius: f32, width: f32, c: Color| {
		if let Some(path) = PathBuilder::from_circle(cx, cy, radius) {
			let mut paint = Paint::default();
			paint.set_color(c);
			paint.anti_alias = true;
			let stroke = Stroke { width, ..Stroke::default() };
			pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
		}
	};
	// Pulse: three expanding rings, one per second.
	let k = t.fract();
	if t < 3.0 {
		ring(&mut pixmap, 13.0 * s * (1.0 + 1.3 * k), 3.0 * s, color(0.9 * (1.0 - k)));
	}
	// Dark halo, then the coloured ring, so it shows on any background.
	ring(&mut pixmap, 13.0 * s, 7.0 * s, Color::from_rgba8(0, 0, 0, (140.0 * fade) as u8));
	ring(&mut pixmap, 13.0 * s, 4.0 * s, color(1.0));

	if let Some(font) = font {
		let px = 15.0 * s;
		let text_w = text_width(font, &m.name, px);
		let pad_x = 8.0 * s;
		let label_h = 22.0 * s;
		let lx = cx - text_w / 2.0 - pad_x;
		let ly = cy + 22.0 * s;
		if let Some(path) = rounded_rect(lx, ly, text_w + pad_x * 2.0, label_h, 6.0 * s) {
			let mut paint = Paint::default();
			paint.set_color(color(1.0));
			paint.anti_alias = true;
			pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
		}
		let ascent = font.horizontal_line_metrics(px).map(|l| l.ascent).unwrap_or(px * 0.8);
		let baseline = ly + (label_h - px) / 2.0 + ascent - 1.0 * s;
		blend_text(&mut pixmap, font, &m.name, cx - text_w / 2.0, baseline, px, [10, 11, 14], fade);
	}
	present(m, &pixmap);
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
	let r = r.min(w / 2.0).min(h / 2.0);
	let k = 0.552_284_8 * r;
	let mut pb = PathBuilder::new();
	pb.move_to(x + r, y);
	pb.line_to(x + w - r, y);
	pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
	pb.line_to(x + w, y + h - r);
	pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
	pb.line_to(x + r, y + h);
	pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
	pb.line_to(x, y + r);
	pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
	pb.close();
	pb.finish()
}

/// Draws text with fontdue's coverage masks, blended "over" into the
/// premultiplied pixmap.
fn blend_text(pixmap: &mut Pixmap, font: &fontdue::Font, text: &str, x: f32, baseline: f32, px: f32, rgb: [u8; 3], alpha: f32) {
	let (w, h) = (pixmap.width() as i32, pixmap.height() as i32);
	let data = pixmap.data_mut();
	let mut pen = x;
	for ch in text.chars() {
		let (metrics, bitmap) = font.rasterize(ch, px);
		let gx = (pen + metrics.xmin as f32).round() as i32;
		let gy = (baseline - metrics.height as f32 - metrics.ymin as f32).round() as i32;
		for row in 0..metrics.height as i32 {
			for col in 0..metrics.width as i32 {
				let (dx, dy) = (gx + col, gy + row);
				if dx < 0 || dy < 0 || dx >= w || dy >= h {
					continue;
				}
				let cov = bitmap[(row * metrics.width as i32 + col) as usize] as f32 / 255.0 * alpha;
				if cov <= 0.0 {
					continue;
				}
				let i = ((dy * w + dx) * 4) as usize;
				for c in 0..3 {
					data[i + c] = (rgb[c] as f32 * cov + data[i + c] as f32 * (1.0 - cov)).round() as u8;
				}
				data[i + 3] = (255.0 * cov + data[i + 3] as f32 * (1.0 - cov)).round() as u8;
			}
		}
		pen += metrics.advance_width;
	}
}

/// Copies the pixmap into a 32-bit DIB (premultiplied BGRA) and hands it to
/// the layered window with per-pixel alpha.
unsafe fn present(m: &Marker, pixmap: &Pixmap) {
	let screen = GetDC(null_mut());
	let mem = CreateCompatibleDC(screen);
	let mut info: BITMAPINFO = zeroed();
	info.bmiHeader = BITMAPINFOHEADER {
		biSize: size_of::<BITMAPINFOHEADER>() as u32,
		biWidth: m.width,
		biHeight: -m.height, // top-down rows
		biPlanes: 1,
		biBitCount: 32,
		biCompression: BI_RGB,
		..zeroed()
	};
	let mut bits: *mut c_void = null_mut();
	let bitmap = CreateDIBSection(screen, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
	if !bitmap.is_null() && !bits.is_null() {
		let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (m.width * m.height * 4) as usize);
		for (d, s) in dst.chunks_exact_mut(4).zip(pixmap.data().chunks_exact(4)) {
			d[0] = s[2];
			d[1] = s[1];
			d[2] = s[0];
			d[3] = s[3];
		}
		let old = SelectObject(mem, bitmap);
		let size = SIZE { cx: m.width, cy: m.height };
		let src = POINT { x: 0, y: 0 };
		let blend = BLENDFUNCTION {
			BlendOp: AC_SRC_OVER as u8,
			BlendFlags: 0,
			SourceConstantAlpha: 255,
			AlphaFormat: AC_SRC_ALPHA as u8,
		};
		UpdateLayeredWindow(m.hwnd, screen, &m.origin, &size, mem, &src, 0, &blend, ULW_ALPHA);
		SelectObject(mem, old);
		DeleteObject(bitmap);
	}
	DeleteDC(mem);
	ReleaseDC(null_mut(), screen);
}
