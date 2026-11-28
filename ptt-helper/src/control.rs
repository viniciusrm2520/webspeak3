//! Remote control of this computer by a stream viewer (Windows only).
//!
//! The streamer's page, after the streamer accepted a viewer's request, opens a
//! control session here and then relays that viewer's mouse and keyboard as
//! `input` messages. This module turns them into real input with SendInput.
//!
//! Safety rails, all enforced here rather than trusted to the page:
//! - nothing is injected unless a session is open, and only the page that
//!   opened it may feed it;
//! - pointer positions are fractions of the shared monitor and are clamped to
//!   it, so the viewer can't reach other monitors;
//! - the streamer pressing the physical Esc key ends the session at once
//!   (a low-level keyboard hook that ignores injected keys, so the viewer's
//!   own Esc passes through normally);
//! - a red banner on the controlled monitor says who is in control;
//! - every key and button the viewer still holds is released when the session
//!   ends, however it ends.

use std::mem::{size_of, zeroed};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Instant;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
	SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
	KEYEVENTF_SCANCODE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
	MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
	MOUSEEVENTF_WHEEL, MOUSEINPUT, VK_ESCAPE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
	CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW, SetCursorPos,
	SetWindowsHookExW, TranslateMessage, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_NOREMOVE,
	WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_SYSKEYDOWN,
};

use crate::overlay::{self, Banner, Overlay};

/// Most input messages per second one session accepts; mouse moves beyond
/// that are dropped (the next one carries the position anyway).
const INPUT_MAX_PER_SEC: u32 = 400;
const WM_PANIC: u32 = WM_APP + 7;

struct Session {
	/// The page (connection id) that opened it.
	owner: u64,
	/// That page's outgoing queue, to tell it when the streamer ends control.
	tx: Sender<String>,
	monitor: RECT,
	keys: Vec<(u16, bool)>,
	buttons: [bool; 3],
	window: Instant,
	count: u32,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
static OVERLAY: OnceLock<Option<Overlay>> = OnceLock::new();
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
/// --control-dry-run: input is printed instead of performed (for testing).
static DRY_RUN: AtomicBool = AtomicBool::new(false);

pub fn set_dry_run() {
	DRY_RUN.store(true, Ordering::SeqCst);
	println!("remote control: dry run (input is printed, not performed)");
}

/// Starts the Esc watcher. False if the hook could not be installed, in which
/// case remote control is not offered at all.
pub fn init(overlay: Option<Overlay>) -> bool {
	let _ = OVERLAY.set(overlay);
	let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
	let spawned = thread::Builder::new().name("control-hook".into()).spawn(move || unsafe {
		let mut msg: MSG = zeroed();
		PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
		let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), GetModuleHandleW(std::ptr::null()), 0);
		if hook.is_null() {
			let _ = ready_tx.send(false);
			return;
		}
		HOOK_THREAD.store(GetCurrentThreadId(), Ordering::SeqCst);
		let _ = ready_tx.send(true);
		while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
			if msg.message == WM_PANIC && msg.hwnd.is_null() {
				end_any("esc");
				continue;
			}
			TranslateMessage(&msg);
			DispatchMessageW(&msg);
		}
	});
	spawned.is_ok() && ready_rx.recv().unwrap_or(false)
}

/// Sees every key system-wide but only reacts to one thing: a real (not
/// injected) Esc press while a session is open. It never blocks the key.
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
	if code >= 0 && (wparam as u32 == WM_KEYDOWN || wparam as u32 == WM_SYSKEYDOWN) {
		let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
		if kb.vkCode == VK_ESCAPE as u32 && kb.flags & LLKHF_INJECTED == 0 {
			// Ending the session injects key-ups, which must not happen inside
			// the hook itself: hand it to the hook thread's loop instead.
			PostThreadMessageW(HOOK_THREAD.load(Ordering::SeqCst), WM_PANIC, 0, 0);
		}
	}
	CallNextHookEx(null_mut(), code, wparam, lparam)
}

/// Opens a session for page `owner` on the monitor matching the shared
/// picture. Any session another page held is ended first.
pub fn start(owner: u64, tx: Sender<String>, aspect: f32, thumb: Option<&[u8]>, label: &str) -> Result<(), &'static str> {
	let (monitor, scale) = overlay::pick_monitor(aspect, thumb).ok_or("no-monitor")?;
	end_any("replaced");
	*SESSION.lock().unwrap() = Some(Session {
		owner,
		tx,
		monitor,
		keys: Vec::new(),
		buttons: [false; 3],
		window: Instant::now(),
		count: 0,
	});
	if let Some(Some(o)) = OVERLAY.get() {
		o.banner(Some(Banner { monitor, scale, text: label.to_string() }));
	}
	println!("remote control started on monitor {},{} {}x{}", monitor.left, monitor.top, monitor.right - monitor.left, monitor.bottom - monitor.top);
	Ok(())
}

/// Ends `owner`'s session, if it has one (the page asked, or went away).
pub fn stop(owner: u64) {
	let mut guard = SESSION.lock().unwrap();
	if guard.as_ref().map(|s| s.owner) == Some(owner) {
		if let Some(s) = guard.take() {
			drop(guard);
			finish(s);
		}
	}
}

/// Ends whatever session is open and tells its page why.
fn end_any(reason: &str) {
	let taken = SESSION.lock().unwrap().take();
	if let Some(s) = taken {
		let _ = s.tx.send(format!(r#"{{"type":"controlEnded","reason":"{reason}"}}"#));
		finish(s);
	}
}

fn finish(s: Session) {
	for &(scan, ext) in s.keys.iter().rev() {
		send_key(scan, ext, false);
	}
	for (i, &held) in s.buttons.iter().enumerate() {
		if held {
			send_button(i, false);
		}
	}
	if let Some(Some(o)) = OVERLAY.get() {
		o.banner(None);
	}
	println!("remote control ended");
}

/// One `input` message from page `owner`. Ignored unless it owns the session.
pub fn input(owner: u64, v: &serde_json::Value) {
	let mut guard = SESSION.lock().unwrap();
	let Some(s) = guard.as_mut().filter(|s| s.owner == owner) else { return };
	if s.window.elapsed().as_secs() >= 1 {
		s.window = Instant::now();
		s.count = 0;
	}
	s.count += 1;
	let kind = v.get("t").and_then(|t| t.as_str()).unwrap_or("");
	if s.count > INPUT_MAX_PER_SEC && kind == "m" {
		return;
	}
	if DRY_RUN.load(Ordering::Relaxed) {
		println!("input {v}");
		return;
	}
	let pos = || -> Option<(f64, f64)> {
		let x = v.get("x")?.as_f64()?.clamp(0.0, 1.0);
		let y = v.get("y")?.as_f64()?.clamp(0.0, 1.0);
		Some((x, y))
	};
	match kind {
		"m" => {
			if let Some((x, y)) = pos() {
				move_to(&s.monitor, x, y);
			}
		}
		"b" => {
			let Some(b) = v.get("b").and_then(|b| b.as_u64()).filter(|&b| b < 3) else { return };
			let down = v.get("d").and_then(|d| d.as_bool()).unwrap_or(false);
			if let Some((x, y)) = pos() {
				move_to(&s.monitor, x, y);
			}
			if s.buttons[b as usize] != down {
				s.buttons[b as usize] = down;
				send_button(b as usize, down);
			}
		}
		"w" => {
			let dy = v.get("dy").and_then(|d| d.as_f64()).unwrap_or(0.0).clamp(-1200.0, 1200.0) as i32;
			let dx = v.get("dx").and_then(|d| d.as_f64()).unwrap_or(0.0).clamp(-1200.0, 1200.0) as i32;
			if dy != 0 {
				send_mouse(0, 0, (-dy) as u32, MOUSEEVENTF_WHEEL);
			}
			if dx != 0 {
				send_mouse(0, 0, dx as u32, MOUSEEVENTF_HWHEEL);
			}
		}
		"k" => {
			let Some((scan, ext)) = v.get("c").and_then(|c| c.as_str()).and_then(scancode) else { return };
			let down = v.get("d").and_then(|d| d.as_bool()).unwrap_or(false);
			let held = s.keys.iter().position(|&k| k == (scan, ext));
			match (down, held) {
				(true, None) => s.keys.push((scan, ext)),
				(false, Some(i)) => {
					s.keys.remove(i);
				}
				// A key-up for a key we never pressed is ignored; repeats of a
				// held key go through (auto-repeat).
				(false, None) => return,
				(true, Some(_)) => {}
			}
			send_key(scan, ext, down);
		}
		_ => {}
	}
}

/// Puts the cursor on the exact pixel. SendInput's normalized absolute
/// coordinates drift by tens of pixels on desktops mixing monitor scales, so
/// the position is set directly (real pixels: the process is per-monitor DPI
/// aware) and a zero-length relative move follows, so programs that only
/// watch input events still see the mouse move.
fn move_to(m: &RECT, x: f64, y: f64) {
	let px = m.left + (x * ((m.right - m.left - 1).max(0)) as f64).round() as i32;
	let py = m.top + (y * ((m.bottom - m.top - 1).max(0)) as f64).round() as i32;
	unsafe { SetCursorPos(px, py) };
	send_mouse(0, 0, 0, MOUSEEVENTF_MOVE);
}

fn send_button(b: usize, down: bool) {
	let flag = match (b, down) {
		(0, true) => MOUSEEVENTF_LEFTDOWN,
		(0, false) => MOUSEEVENTF_LEFTUP,
		(1, true) => MOUSEEVENTF_MIDDLEDOWN,
		(1, false) => MOUSEEVENTF_MIDDLEUP,
		(_, true) => MOUSEEVENTF_RIGHTDOWN,
		(_, false) => MOUSEEVENTF_RIGHTUP,
	};
	send_mouse(0, 0, 0, flag);
}

fn send_mouse(dx: i32, dy: i32, data: u32, flags: u32) {
	let input = INPUT {
		r#type: INPUT_MOUSE,
		Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
	};
	unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
}

fn send_key(scan: u16, ext: bool, down: bool) {
	let mut flags = KEYEVENTF_SCANCODE;
	if ext {
		flags |= KEYEVENTF_EXTENDEDKEY;
	}
	if !down {
		flags |= KEYEVENTF_KEYUP;
	}
	let input = INPUT {
		r#type: INPUT_KEYBOARD,
		Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: 0, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
	};
	unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
}

/// KeyboardEvent.code -> (set-1 scan code, extended). Physical keys, so the
/// streamer's own keyboard layout decides which character comes out.
pub fn scancode(code: &str) -> Option<(u16, bool)> {
	if let Some(l) = code.strip_prefix("Key") {
		let c = l.as_bytes();
		if c.len() == 1 && c[0].is_ascii_uppercase() {
			const LETTERS: [u16; 26] = [
				0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18, 0x19, 0x10,
				0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
			];
			return Some((LETTERS[(c[0] - b'A') as usize], false));
		}
		return None;
	}
	if let Some(d) = code.strip_prefix("Digit") {
		let n: u16 = d.parse().ok().filter(|n| *n <= 9)?;
		return Some((if n == 0 { 0x0B } else { 0x01 + n }, false));
	}
	if let Some(f) = code.strip_prefix('F') {
		if let Ok(n) = f.parse::<u16>() {
			return match n {
				1..=10 => Some((0x3A + n, false)),
				11 => Some((0x57, false)),
				12 => Some((0x58, false)),
				_ => None,
			};
		}
	}
	Some(match code {
		"Escape" => (0x01, false),
		"Minus" => (0x0C, false),
		"Equal" => (0x0D, false),
		"Backspace" => (0x0E, false),
		"Tab" => (0x0F, false),
		"BracketLeft" => (0x1A, false),
		"BracketRight" => (0x1B, false),
		"Enter" => (0x1C, false),
		"ControlLeft" => (0x1D, false),
		"Semicolon" => (0x27, false),
		"Quote" => (0x28, false),
		"Backquote" => (0x29, false),
		"ShiftLeft" => (0x2A, false),
		"Backslash" => (0x2B, false),
		"Comma" => (0x33, false),
		"Period" => (0x34, false),
		"Slash" => (0x35, false),
		"ShiftRight" => (0x36, false),
		"NumpadMultiply" => (0x37, false),
		"AltLeft" => (0x38, false),
		"Space" => (0x39, false),
		"CapsLock" => (0x3A, false),
		"NumLock" => (0x45, true),
		"ScrollLock" => (0x46, false),
		"Numpad7" => (0x47, false),
		"Numpad8" => (0x48, false),
		"Numpad9" => (0x49, false),
		"NumpadSubtract" => (0x4A, false),
		"Numpad4" => (0x4B, false),
		"Numpad5" => (0x4C, false),
		"Numpad6" => (0x4D, false),
		"NumpadAdd" => (0x4E, false),
		"Numpad1" => (0x4F, false),
		"Numpad2" => (0x50, false),
		"Numpad3" => (0x51, false),
		"Numpad0" => (0x52, false),
		"NumpadDecimal" => (0x53, false),
		"IntlBackslash" => (0x56, false),
		// ABNT2 (Brazilian) keyboards: the "/?" key and the numpad dot.
		"IntlRo" => (0x73, false),
		"NumpadComma" => (0x7E, false),
		"NumpadEnter" => (0x1C, true),
		"ControlRight" => (0x1D, true),
		"NumpadDivide" => (0x35, true),
		"PrintScreen" => (0x37, true),
		"AltRight" => (0x38, true),
		"Home" => (0x47, true),
		"ArrowUp" => (0x48, true),
		"PageUp" => (0x49, true),
		"ArrowLeft" => (0x4B, true),
		"ArrowRight" => (0x4D, true),
		"End" => (0x4F, true),
		"ArrowDown" => (0x50, true),
		"PageDown" => (0x51, true),
		"Insert" => (0x52, true),
		"Delete" => (0x53, true),
		"MetaLeft" => (0x5B, true),
		"MetaRight" => (0x5C, true),
		"ContextMenu" => (0x5D, true),
		_ => return None,
	})
}
