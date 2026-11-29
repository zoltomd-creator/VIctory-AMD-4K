//! Native-feeling keyboard and mouse on the stand-in pad (`VICTORY_KBM=1`).
//!
//! The title only understands pads, so this is a KB+M to virtual pad layer
//! that plays like a PC game: the mouse moves the camera through Raw Input
//! (relative counts, not limited by the cursor or screen edges), the cursor
//! is hidden and clipped to the window while it is focused, WASD is the left
//! stick with diagonals kept at unit length, and mouse buttons and the wheel
//! press pad buttons. The bindings of the keyboard stay in the keymap's
//! `[foot]`/`[drive]` sections; the mouse has the `[mouse]` section. The
//! pure parts (response curve, stick shaping, wheel pulses, config, raw
//! parsing) are here and tested; the host parts are in `gameinput::host`.

// The host half is Windows-only; elsewhere only the tests use the rest.
#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::LazyLock;

use super::{Target, key_by_name, target_by_name};

/// The mouse inputs that can be bound: left, right, middle, X1, X2, wheel up,
/// wheel down. The names are the keys of the `[mouse]` section.
pub(super) const INPUTS: usize = 7;
const INPUT_NAMES: [&str; INPUTS] = ["lmb", "rmb", "mmb", "x1", "x2", "wheelup", "wheeldown"];

/// Which input a `[mouse]` key names, when it binds one.
pub(super) fn input_by_name(name: &str) -> Option<usize> {
    let n = name.trim().to_ascii_lowercase();
    INPUT_NAMES.iter().position(|&known| known == n)
}

/// The settings of the `[mouse]` section of the keymap file.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Config {
    /// `enabled = 1`; `VICTORY_KBM` overrides it either way.
    pub(super) enabled: bool,
    /// Camera speed per axis (1.0: a flick of 2000 counts/s is full stick).
    pub(super) sens_x: f32,
    pub(super) sens_y: f32,
    /// Mouse up looks down.
    pub(super) invert_y: bool,
    /// Share of the last stick value kept each poll (0: raw, 0.9: heavy).
    pub(super) smoothing: f32,
    /// Response exponent: 1 is linear, above 1 gives fine aim at slow speeds.
    pub(super) curve: f32,
    /// Stick value a slightest motion starts at (the title's dead zone).
    pub(super) lift: f32,
    /// Key that releases and takes back the mouse (default F9).
    pub(super) toggle_vk: u8,
    /// Hide and clip the cursor while the window is focused.
    pub(super) capture_cursor: bool,
    /// How long one wheel notch holds its button, in milliseconds.
    pub(super) wheel_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            enabled: false,
            sens_x: 1.0,
            sens_y: 1.0,
            invert_y: false,
            smoothing: 0.35,
            curve: 1.3,
            lift: 0.12,
            toggle_vk: 0x78, // F9
            capture_cursor: true,
            wheel_ms: 90,
        }
    }
}

impl Config {
    /// Applies one `key = value` setting; the error names what is wrong.
    pub(super) fn set(&mut self, key: &str, value: &str) -> Result<(), &'static str> {
        let value = value.trim();
        let number = |min: f32, max: f32| {
            value
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && (min..=max).contains(v))
                .ok_or("number out of range")
        };
        let flag = || match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => Ok(true),
            "0" | "false" | "off" | "no" => Ok(false),
            _ => Err("expected 0 or 1"),
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "enabled" => self.enabled = flag()?,
            "sens_x" | "mouse_sens_x" => self.sens_x = number(0.01, 100.0)?,
            "sens_y" | "mouse_sens_y" => self.sens_y = number(0.01, 100.0)?,
            "sens" | "mouse_sens" => {
                let v = number(0.01, 100.0)?;
                (self.sens_x, self.sens_y) = (v, v);
            }
            "invert_y" => self.invert_y = flag()?,
            "smoothing" => self.smoothing = number(0.0, 0.95)?,
            "curve" => self.curve = number(0.5, 4.0)?,
            "lift" => self.lift = number(0.0, 0.9)?,
            "capture_cursor" => self.capture_cursor = flag()?,
            "wheel_ms" => self.wheel_ms = number(10.0, 1000.0)? as u64,
            "toggle_key" => self.toggle_vk = key_by_name(value).ok_or("unknown key")?,
            _ => return Err("unknown setting"),
        }
        Ok(())
    }
}

/// Whether the layer is on: `VICTORY_KBM` (`0` forces it off), else the
/// keymap file's `[mouse] enabled`. Read once, like the keymap.
pub(super) fn enabled() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| match std::env::var_os("VICTORY_KBM") {
        Some(v) => v != "0" && !v.is_empty(),
        None => super::KEYMAP.kbm.enabled,
    });
    *ON
}

/// Counts per second that make a full stick at sensitivity 1.
const FULL_RATE: f32 = 2000.0;
/// Below this a smoothed stick value is rest: it must not drift.
const REST: f32 = 0.005;

/// Mouse camera state: the smoothed stick between polls.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Look {
    smooth: (f32, f32),
}

impl Look {
    pub(super) fn reset(&mut self) {
        self.smooth = (0.0, 0.0);
    }

    /// The right stick for `dx`, `dy` counts moved in `dt` seconds (screen
    /// y grows downward; the stick's grows up).
    pub(super) fn step(&mut self, cfg: &Config, dx: i32, dy: i32, dt: f32) -> (f32, f32) {
        // Counts are per poll, polls are not exactly on time: use a rate.
        let dt = dt.clamp(0.002, 0.05);
        let y_sign = if cfg.invert_y { 1.0 } else { -1.0 };
        let raw = |counts: f32, sens: f32| (counts / dt / FULL_RATE * sens).clamp(-1.0, 1.0);
        let (rx, ry) = (raw(dx as f32, cfg.sens_x), raw(dy as f32, cfg.sens_y) * y_sign);
        let blend = |old: f32, new: f32| {
            let v = old * cfg.smoothing + new * (1.0 - cfg.smoothing);
            if v.abs() < REST { 0.0 } else { v }
        };
        self.smooth = (blend(self.smooth.0, rx), blend(self.smooth.1, ry));
        (shape(self.smooth.0, cfg), shape(self.smooth.1, cfg))
    }
}

/// Response curve of one axis: `0` stays `0` (no drift), anything else
/// starts at `lift` and rises to 1 along `|v|^curve`.
pub(super) fn shape(v: f32, cfg: &Config) -> f32 {
    if v == 0.0 {
        return 0.0;
    }
    let mag = v.abs().min(1.0).powf(cfg.curve);
    v.signum() * (cfg.lift + (1.0 - cfg.lift) * mag).min(1.0)
}

/// A stick no longer than the unit circle: the keyboard's diagonals (1, 1)
/// are as fast as straight lines.
pub(super) fn unit_circle((x, y): (f32, f32)) -> (f32, f32) {
    let len = x.hypot(y);
    if len > 1.0 { (x / len, y / len) } else { (x, y) }
}

/// Wheel notches as short button presses: each notch holds its direction's
/// button for `wheel_ms`, so the title sees an edge per notch.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Wheel {
    up_until: u64,
    down_until: u64,
}

impl Wheel {
    pub(super) fn reset(&mut self) {
        *self = Wheel::default();
    }

    /// Takes `notches` (positive is away from the user) at `now` ms; returns
    /// whether (up, down) are held.
    pub(super) fn step(&mut self, notches: i32, now: u64, hold: u64) -> (bool, bool) {
        if notches > 0 {
            self.up_until = now + hold;
        } else if notches < 0 {
            self.down_until = now + hold;
        }
        (now < self.up_until, now < self.down_until)
    }
}

/// Bindings for the mouse inputs; defaults like a shooter on a pad.
pub(super) fn default_bindings() -> [Vec<Target>; INPUTS] {
    let one = |name: &str| target_by_name(name).flatten().into_iter().collect::<Vec<_>>();
    [
        one("RT"),    // left button: shoot
        one("LT"),    // right button: aim
        one("RS"),    // middle button: R3
        one("LB"),    // X1: weapon wheel
        one("RB"),    // X2
        one("DUP"),   // wheel up
        one("DDOWN"), // wheel down
    ]
}

/// Mouse motion since the last take: relative raw counts and wheel notches.
static RAW_DX: AtomicI32 = AtomicI32::new(0);
static RAW_DY: AtomicI32 = AtomicI32::new(0);
static RAW_WHEEL: AtomicI32 = AtomicI32::new(0);

/// Motion and wheel notches since the last call.
pub(super) fn take_raw() -> (i32, i32, i32) {
    (
        RAW_DX.swap(0, Ordering::Relaxed),
        RAW_DY.swap(0, Ordering::Relaxed),
        RAW_WHEEL.swap(0, Ordering::Relaxed),
    )
}

const RIM_TYPEMOUSE: u32 = 0;
const MOUSE_MOVE_ABSOLUTE: u16 = 0x1;
const RI_MOUSE_WHEEL: u16 = 0x400;

/// The relative motion and wheel notches of one raw mouse packet: `buf` is a
/// RAWINPUT whose header is `header` bytes (24 on 64-bit). Absolute devices
/// (remote desktop, tablets) give no relative motion and are left out.
pub(super) fn parse_raw_mouse(buf: &[u8], header: usize) -> Option<(i32, i32, i32)> {
    // RAWMOUSE: usFlags u16, pad, usButtonFlags u16 @4, usButtonData i16 @6,
    // ulRawButtons u32 @8, lLastX i32 @12, lLastY i32 @16.
    let body = buf.get(header..header + 20)?;
    if u32::from_ne_bytes(buf.get(0..4)?.try_into().ok()?) != RIM_TYPEMOUSE {
        return None;
    }
    let u16_at = |at: usize| u16::from_ne_bytes([body[at], body[at + 1]]);
    let i32_at = |at: usize| i32::from_ne_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
    let absolute = u16_at(0) & MOUSE_MOVE_ABSOLUTE != 0;
    let (dx, dy) = if absolute { (0, 0) } else { (i32_at(12), i32_at(16)) };
    let wheel = if u16_at(4) & RI_MOUSE_WHEEL != 0 {
        // One notch is 120; high-resolution wheels send fractions.
        i32::from(u16_at(6) as i16).signum()
    } else {
        0
    };
    Some((dx, dy, wheel))
}

/// Starts the Raw Input thread once. The mouse is registered for a hidden
/// message-only window with `RIDEV_INPUTSINK`: raw packets reach it whichever
/// window has focus, and the host side ignores them while ours is not
/// focused. (The title's own window procedure is left alone.)
#[cfg(windows)]
pub(super) fn start_raw_input() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("victory-rawinput".into())
            .spawn(raw_input_thread);
        if let Err(error) = spawned {
            tracing::warn!(%error, "kbm: raw input thread did not start; no mouse camera");
        }
    });
}

#[cfg(windows)]
fn raw_input_thread() {
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RegisterRawInputDevices};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG, RegisterClassW,
        TranslateMessage, WNDCLASSW,
    };

    const RIDEV_INPUTSINK: u32 = 0x100;
    let class: Vec<u16> = "VictoryRawInput\0".encode_utf16().collect();
    // SAFETY: registers a class and a message-only window of it on this
    // thread, then pumps its messages; `class` outlives the calls.
    unsafe {
        let instance = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(raw_window_proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let window: HWND = CreateWindowExW(
            0,
            class.as_ptr(),
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            tracing::warn!("kbm: raw input window not created; no mouse camera");
            return;
        }
        let device = RAWINPUTDEVICE {
            usUsagePage: 0x01, // generic desktop
            usUsage: 0x02,     // mouse
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: window,
        };
        if RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) == 0 {
            tracing::warn!("kbm: RegisterRawInputDevices failed; no mouse camera");
            return;
        }
        tracing::info!("kbm: raw input mouse registered");
        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn raw_window_proc(
    window: windows_sys::Win32::Foundation::HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::UI::Input::{GetRawInputData, RAWINPUTHEADER};
    use windows_sys::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_INPUT};

    const RID_INPUT: u32 = 0x1000_0003;
    if message == WM_INPUT {
        // A mouse packet is 40 to 48 bytes; 64 is room. u64s for alignment.
        let mut buf = [0u64; 8];
        let mut size = size_of_val(&buf) as u32;
        // SAFETY: `lparam` is the packet handle of this message; the buffer
        // and size are local.
        let got = unsafe {
            GetRawInputData(
                lparam as _,
                RID_INPUT,
                buf.as_mut_ptr().cast(),
                &mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if got != u32::MAX {
            // SAFETY: the buffer is plain bytes.
            let bytes = unsafe {
                std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), size_of_val(&buf))
            };
            if let Some((dx, dy, wheel)) = parse_raw_mouse(bytes, size_of::<RAWINPUTHEADER>()) {
                RAW_DX.fetch_add(dx, Ordering::Relaxed);
                RAW_DY.fetch_add(dy, Ordering::Relaxed);
                RAW_WHEEL.fetch_add(wheel, Ordering::Relaxed);
            }
        }
    }
    // SAFETY: the default handling of the message.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_parse_and_reject() {
        let mut c = Config::default();
        assert!(!c.enabled);
        assert_eq!(c.set("enabled", "1"), Ok(()));
        assert_eq!(c.set("mouse_sens_x", "2.5"), Ok(()));
        assert_eq!(c.set("sens_y", " 0.5 "), Ok(()));
        assert_eq!(c.set("invert_y", "on"), Ok(()));
        assert_eq!(c.set("toggle_key", "F10"), Ok(()));
        assert!(c.enabled && c.invert_y);
        assert_eq!((c.sens_x, c.sens_y, c.toggle_vk), (2.5, 0.5, 0x79));
        assert_eq!(c.set("sens", "3"), Ok(()));
        assert_eq!((c.sens_x, c.sens_y), (3.0, 3.0));
        assert!(c.set("sens_x", "-1").is_err());
        assert!(c.set("sens_x", "nan").is_err());
        assert!(c.set("smoothing", "1.5").is_err());
        assert!(c.set("invert_y", "maybe").is_err());
        assert!(c.set("toggle_key", "nope").is_err());
        assert!(c.set("bogus", "1").is_err());
    }

    #[test]
    fn mouse_inputs_have_names_and_default_bindings() {
        assert_eq!(input_by_name("LMB"), Some(0));
        assert_eq!(input_by_name("wheeldown"), Some(6));
        assert_eq!(input_by_name("sens"), None);
        let bindings = default_bindings();
        assert_eq!(bindings[0], vec![Target::RightTrigger]);
        assert_eq!(bindings[1], vec![Target::LeftTrigger]);
        assert!(bindings.iter().all(|b| b.len() == 1));
    }

    #[test]
    fn shape_is_zero_at_rest_lifted_monotonic_and_bounded() {
        let c = Config::default();
        assert_eq!(shape(0.0, &c), 0.0);
        assert!(shape(0.01, &c) >= c.lift);
        assert_eq!(shape(1.0, &c), 1.0);
        assert_eq!(shape(-1.0, &c), -1.0);
        assert_eq!(shape(5.0, &c), 1.0);
        let mut last = 0.0;
        for i in 1..=100 {
            let v = shape(i as f32 / 100.0, &c);
            assert!(v >= last && v <= 1.0);
            last = v;
        }
    }

    #[test]
    fn look_follows_motion_with_sign_invert_and_sensitivity() {
        let c = Config { smoothing: 0.0, curve: 1.0, lift: 0.0, ..Config::default() };
        let mut look = Look::default();
        // 8 ms, 8 counts = 1000 counts/s: half a stick at sensitivity 1.
        let (x, y) = look.step(&c, 8, 8, 0.008);
        assert!((x - 0.5).abs() < 1e-4, "{x}");
        assert!((y + 0.5).abs() < 1e-4, "mouse down looks down: {y}");
        let inv = Config { invert_y: true, ..c.clone() };
        assert!(Look::default().step(&inv, 0, 8, 0.008).1 > 0.0);
        let fast = Config { sens_x: 2.0, ..c.clone() };
        assert_eq!(Look::default().step(&fast, 100, 0, 0.008).0, 1.0);
        assert_eq!(Look::default().step(&fast, -100, 0, 0.008).0, -1.0);
        assert_eq!(Look::default().step(&c, 0, 0, 0.008), (0.0, 0.0));
    }

    #[test]
    fn look_smooths_and_decays_to_exact_zero() {
        let c = Config::default();
        let mut look = Look::default();
        let first = look.step(&c, 20, 0, 0.008).0;
        let second = look.step(&c, 20, 0, 0.008).0;
        assert!(first > 0.0 && second >= first && second <= 1.0);
        let mut out = (second, 0.0);
        for _ in 0..40 {
            out = look.step(&c, 0, 0, 0.008);
        }
        assert_eq!(out, (0.0, 0.0), "no drift once the mouse stops");
        // A late poll does not turn counts into a bigger stick.
        let late = Look::default().step(&c, 4, 0, 1.0).0;
        let on_time = Look::default().step(&c, 4, 0, 0.05).0;
        assert_eq!(late, on_time);
    }

    #[test]
    fn diagonals_stay_on_the_unit_circle() {
        assert_eq!(unit_circle((0.0, 0.0)), (0.0, 0.0));
        assert_eq!(unit_circle((1.0, 0.0)), (1.0, 0.0));
        assert_eq!(unit_circle((0.3, -0.4)), (0.3, -0.4));
        let (x, y) = unit_circle((1.0, 1.0));
        assert!((x.hypot(y) - 1.0).abs() < 1e-6);
        assert!((x - y).abs() < 1e-6 && x > 0.7 && x < 0.71);
        let (x, y) = unit_circle((-1.0, 1.0));
        assert!(x < 0.0 && y > 0.0);
    }

    #[test]
    fn wheel_notches_are_short_presses() {
        let mut w = Wheel::default();
        assert_eq!(w.step(0, 1000, 90), (false, false));
        assert_eq!(w.step(1, 1000, 90), (true, false));
        assert_eq!(w.step(0, 1089, 90), (true, false));
        assert_eq!(w.step(0, 1090, 90), (false, false));
        assert_eq!(w.step(-2, 2000, 90), (false, true));
        assert_eq!(w.step(0, 2090, 90), (false, false));
        w.step(1, 3000, 90);
        w.reset();
        assert_eq!(w.step(0, 3001, 90), (false, false));
    }

    #[test]
    fn raw_packets_give_relative_motion_and_wheel() {
        let header = 24;
        let mut packet = vec![0u8; header + 24];
        // RIM_TYPEMOUSE (0), flags 0 (relative), no buttons, dx 5, dy -7.
        packet[header + 12..header + 16].copy_from_slice(&5i32.to_ne_bytes());
        packet[header + 16..header + 20].copy_from_slice(&(-7i32).to_ne_bytes());
        assert_eq!(parse_raw_mouse(&packet, header), Some((5, -7, 0)));
        // A wheel notch back (-120) and one forward.
        packet[header + 4..header + 6].copy_from_slice(&RI_MOUSE_WHEEL.to_ne_bytes());
        packet[header + 6..header + 8].copy_from_slice(&(-120i16).to_ne_bytes());
        assert_eq!(parse_raw_mouse(&packet, header).unwrap().2, -1);
        packet[header + 6..header + 8].copy_from_slice(&120i16.to_ne_bytes());
        assert_eq!(parse_raw_mouse(&packet, header).unwrap().2, 1);
        // Absolute motion is not a delta.
        packet[header..header + 2].copy_from_slice(&MOUSE_MOVE_ABSOLUTE.to_ne_bytes());
        assert_eq!(parse_raw_mouse(&packet, header).unwrap().0, 0);
        // Keyboards (type 1) and short buffers are not mouse packets.
        packet[0] = 1;
        assert_eq!(parse_raw_mouse(&packet, header), None);
        assert_eq!(parse_raw_mouse(&packet[..10], header), None);
    }
}
