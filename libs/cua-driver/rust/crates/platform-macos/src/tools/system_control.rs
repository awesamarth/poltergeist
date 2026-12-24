// SPDX-License-Identifier: MIT

//! The Mac's own sound, media playback and brightness: what the keyboard's
//! top row does, without touching any app or window.
//!
//! Volume, mute and brightness are set directly and read back. Play, pause,
//! next and previous are the media keys, which macOS hands to whichever app
//! played last. The play/pause key is a toggle, so it is pressed only when
//! the sound now playing (CoreAudio's list of apps with running output) says
//! it would do what was asked.

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use core_foundation::base::TCFType;
use core_foundation::string::{CFString, CFStringRef};
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::{json, Value};

const fn code(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}
const SYSTEM_OBJECT: u32 = 1;
const GLOBAL: u32 = code(b"glob");
const OUTPUT: u32 = code(b"outp");
const DEFAULT_OUTPUT: u32 = code(b"dOut");
/// The volume the Sound menu shows, also for devices with one per channel.
const VIRTUAL_MAIN_VOLUME: u32 = code(b"vmvc");
const MUTE: u32 = code(b"mute");
const PROCESS_LIST: u32 = code(b"prs#");
const PROCESS_BUNDLE_ID: u32 = code(b"pbid");
const PROCESS_OUTPUT_RUNNING: u32 = code(b"piro");
const PROCESS_INPUT_RUNNING: u32 = code(b"piri");

const KEY_PLAY: isize = 16;
const KEY_NEXT: isize = 17;
const KEY_PREVIOUS: isize = 18;

const DEFAULT_STEP: f64 = 10.0;

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyDataSize(
        id: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        id: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        id: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
}

// Serves the virtual main volume property to CoreAudio.
#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventPost(tap: u32, event: *mut c_void);
    fn CGDisplayIsBuiltin(display: u32) -> u32;
}

/// Read one plain value (`u32` or `f32`). `None` when the object lacks it.
fn get<T: Copy + Default>(id: u32, selector: u32, scope: u32) -> Option<T> {
    let address = Address {
        selector,
        scope,
        element: 0,
    };
    let mut value = T::default();
    let mut size = std::mem::size_of::<T>() as u32;
    // SAFETY: `value` is writable for `size` bytes and CoreAudio writes no more.
    let status = unsafe {
        AudioObjectGetPropertyData(
            id,
            &address,
            0,
            std::ptr::null(),
            &mut size,
            (&mut value as *mut T).cast(),
        )
    };
    (status == 0).then_some(value)
}

fn set<T: Copy>(id: u32, selector: u32, value: T) -> Result<(), String> {
    let address = Address {
        selector,
        scope: OUTPUT,
        element: 0,
    };
    // SAFETY: `value` is readable for its own size.
    let status = unsafe {
        AudioObjectSetPropertyData(
            id,
            &address,
            0,
            std::ptr::null(),
            std::mem::size_of::<T>() as u32,
            (&value as *const T).cast(),
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(format!("macOS refused the change (CoreAudio {status})"))
    }
}

fn output_device() -> Result<u32, String> {
    get::<u32>(SYSTEM_OBJECT, DEFAULT_OUTPUT, GLOBAL)
        .filter(|id| *id != 0)
        .ok_or_else(|| "this Mac has no sound output".to_owned())
}

fn percent(v: f32) -> u32 {
    (f64::from(v) * 100.0).round().clamp(0.0, 100.0) as u32
}

fn volume() -> Option<u32> {
    get::<f32>(output_device().ok()?, VIRTUAL_MAIN_VOLUME, OUTPUT).map(percent)
}

fn muted() -> Option<bool> {
    get::<u32>(output_device().ok()?, MUTE, OUTPUT).map(|v| v != 0)
}

fn bundle_id(process: u32) -> Option<String> {
    let raw = get::<usize>(process, PROCESS_BUNDLE_ID, GLOBAL)? as CFStringRef;
    if raw.is_null() {
        return None;
    }
    // SAFETY: CoreAudio returns this string retained for the caller.
    Some(unsafe { CFString::wrap_under_create_rule(raw) }.to_string())
}

/// Apps sending sound out now. An app that also records is in a call, not
/// playing media; the alert-sound server is not media either. `None` when
/// macOS cannot tell (before 14.2).
fn playing() -> Option<Vec<String>> {
    let address = Address {
        selector: PROCESS_LIST,
        scope: GLOBAL,
        element: 0,
    };
    let mut size = 0u32;
    // SAFETY: only writes `size`.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(SYSTEM_OBJECT, &address, 0, std::ptr::null(), &mut size)
    };
    if status != 0 {
        return None;
    }
    let mut ids = vec![0u32; size as usize / 4];
    // SAFETY: `ids` is writable for `size` bytes.
    let status = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            &address,
            0,
            std::ptr::null(),
            &mut size,
            ids.as_mut_ptr().cast(),
        )
    };
    if status != 0 {
        return None;
    }
    ids.truncate(size as usize / 4);
    let on = |id: u32, selector: u32| get::<u32>(id, selector, GLOBAL).unwrap_or(0) != 0;
    let mut apps: Vec<String> = ids
        .into_iter()
        .filter(|id| on(*id, PROCESS_OUTPUT_RUNNING) && !on(*id, PROCESS_INPUT_RUNNING))
        .map(|id| bundle_id(id).unwrap_or_else(|| "unknown".into()))
        .filter(|app| app != "systemsoundserverd" && app != "com.apple.systemsoundserverd")
        .collect();
    apps.sort();
    apps.dedup();
    Some(apps)
}

/// Press and release a media key, as the keyboard does.
fn press_media_key(key: isize) -> Result<(), String> {
    use objc2::{class, msg_send, runtime::AnyObject};
    use objc2_foundation::NSPoint;
    const SYSTEM_DEFINED: u64 = 14;
    const MEDIA_KEY_SUBTYPE: i16 = 8;
    for state in [0xa_isize, 0xb] {
        // SAFETY: a plain NSEvent constructor and a post of the event it owns.
        let posted = unsafe {
            objc2::rc::autoreleasepool(|_| {
                let event: *mut AnyObject = msg_send![class!(NSEvent),
                    otherEventWithType: SYSTEM_DEFINED
                    location: NSPoint { x: 0.0, y: 0.0 }
                    modifierFlags: (state as u64) << 8
                    timestamp: 0.0_f64
                    windowNumber: 0isize
                    context: std::ptr::null::<AnyObject>()
                    subtype: MEDIA_KEY_SUBTYPE
                    data1: (key << 16) | (state << 8)
                    data2: -1isize
                ];
                if event.is_null() {
                    return false;
                }
                let cg: *mut c_void = msg_send![event, CGEvent];
                if cg.is_null() {
                    return false;
                }
                CGEventPost(0, cg);
                true
            })
        };
        if !posted {
            return Err("macOS did not make the media key event".into());
        }
    }
    Ok(())
}

type GetBrightness = unsafe extern "C" fn(u32, *mut f32) -> i32;
type SetBrightness = unsafe extern "C" fn(u32, f32) -> i32;

/// What the brightness slider in System Settings uses.
fn brightness_functions() -> Option<(GetBrightness, SetBrightness)> {
    static F: std::sync::OnceLock<Option<(GetBrightness, SetBrightness)>> =
        std::sync::OnceLock::new();
    *F.get_or_init(|| {
        let path = c"/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices";
        // SAFETY: a system framework, kept open; both symbols have these C signatures.
        unsafe {
            let lib = libc::dlopen(path.as_ptr(), libc::RTLD_LAZY);
            if lib.is_null() {
                return None;
            }
            let get = libc::dlsym(lib, c"DisplayServicesGetBrightness".as_ptr());
            let set = libc::dlsym(lib, c"DisplayServicesSetBrightness".as_ptr());
            if get.is_null() || set.is_null() {
                return None;
            }
            Some((
                std::mem::transmute::<*mut c_void, GetBrightness>(get),
                std::mem::transmute::<*mut c_void, SetBrightness>(set),
            ))
        }
    })
}

/// The Mac's own screen. Other displays keep their brightness to themselves.
fn builtin_display() -> Option<u32> {
    core_graphics::display::CGDisplay::active_displays()
        .ok()?
        .into_iter()
        // SAFETY: a thread-safe CoreGraphics query.
        .find(|id| unsafe { CGDisplayIsBuiltin(*id) } != 0)
}

fn brightness() -> Option<u32> {
    let (get, _) = brightness_functions()?;
    let mut v = 0f32;
    // SAFETY: writes one f32.
    (unsafe { get(builtin_display()?, &mut v) } == 0).then(|| percent(v))
}

fn set_brightness(level: u32) -> Result<(), String> {
    let display = builtin_display()
        .ok_or("only the Mac's built-in screen can be changed, and it is not on")?;
    let (_, set) = brightness_functions().ok_or("this macOS has no brightness control")?;
    // SAFETY: plain values.
    if unsafe { set(display, level as f32 / 100.0) } == 0 {
        Ok(())
    } else {
        Err("macOS refused the brightness change".into())
    }
}

/// The level an action asks for, given the one now.
fn target_level(action: &str, value: Option<f64>, now: u32) -> Result<u32, String> {
    let level = if action.ends_with("_up") {
        f64::from(now) + value.unwrap_or(DEFAULT_STEP)
    } else if action.ends_with("_down") {
        f64::from(now) - value.unwrap_or(DEFAULT_STEP)
    } else {
        value.ok_or_else(|| format!("{action} needs a value, 0 to 100"))?
    };
    Ok(level.round().clamp(0.0, 100.0) as u32)
}

/// Whether the play/pause toggle has to be pressed. Unknown (an older macOS): press.
fn needs_toggle(action: &str, playing: Option<bool>) -> bool {
    playing.map_or(true, |on| on == (action == "pause"))
}

/// What the last play/pause press here asked for, and when.
static LAST_TOGGLE: Mutex<Option<(bool, Instant)>> = Mutex::new(None);

/// An app can keep its sound output open for a while after it is paused, and
/// take a moment to start one: right after a press here, what it asked for
/// counts, not what CoreAudio still says.
const TOGGLE_SETTLES: Duration = Duration::from_secs(10);

fn just_toggled(last: Option<(bool, Instant)>, now: Instant) -> Option<bool> {
    last.filter(|(_, at)| now.duration_since(*at) < TOGGLE_SETTLES)
        .map(|(playing, _)| playing)
}

fn state() -> Value {
    json!({ "volume": volume(), "muted": muted(), "brightness": brightness(), "playing": playing() })
}

/// Do it. `true` when the result was read back, `false` when only sent.
fn run(action: &str, value: Option<f64>) -> Result<(bool, bool), String> {
    match action {
        "status" => Ok((true, false)),
        "volume_up" | "volume_down" | "set_volume" => {
            let device = output_device()?;
            let now = volume().ok_or("the current sound output has no volume control")?;
            let level = target_level(action, value, now)?;
            set(device, VIRTUAL_MAIN_VOLUME, level as f32 / 100.0)?;
            // Turning it up is asking to hear it.
            if muted() == Some(true) && level > 0 && action != "volume_down" {
                set(device, MUTE, 0u32)?;
            }
            Ok((volume().is_some_and(|v| v.abs_diff(level) <= 3), level != now))
        }
        "mute" | "unmute" => {
            let want = action == "mute";
            let before = muted().ok_or("the current sound output cannot be muted")?;
            set(output_device()?, MUTE, u32::from(want))?;
            Ok((muted() == Some(want), before != want))
        }
        "brightness_up" | "brightness_down" | "set_brightness" => {
            let now = brightness()
                .ok_or("only the Mac's built-in screen can be changed, and it is not on")?;
            let level = target_level(action, value, now)?;
            set_brightness(level)?;
            Ok((brightness().is_some_and(|v| v.abs_diff(level) <= 3), level != now))
        }
        "play" | "pause" => {
            let mut last = LAST_TOGGLE.lock().unwrap_or_else(|e| e.into_inner());
            let on = just_toggled(*last, Instant::now())
                .or_else(|| playing().map(|apps| !apps.is_empty()));
            if !needs_toggle(action, on) {
                return Ok((true, false));
            }
            press_media_key(KEY_PLAY)?;
            *last = Some((action == "play", Instant::now()));
            // Not waited for: the sound can run on for seconds after a pause.
            Ok((false, true))
        }
        "next" | "previous" => {
            press_media_key(if action == "next" { KEY_NEXT } else { KEY_PREVIOUS })?;
            Ok((false, true))
        }
        _ => Err(format!("unknown action {action:?}")),
    }
}

pub struct SystemControlTool;

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for SystemControlTool {
    fn def(&self) -> &ToolDef {
        DEF.get_or_init(|| ToolDef {
            name: "system_control".into(),
            description: "The Mac's own sound, media playback and screen brightness, without \
                 opening or activating any app. play, pause, next and previous go to whichever \
                 app played last, as the keyboard's media keys do: to control one named app, use \
                 that app instead. pause does nothing when nothing is playing, and play does \
                 nothing when something is. Brightness is the built-in screen's. status only \
                 reads. Returns volume, muted, brightness and the apps now playing sound; \
                 effect is `confirmed` when read back, `unverifiable` when only sent."
                .into(),
            input_schema: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": [
                        "status", "play", "pause", "next", "previous",
                        "volume_up", "volume_down", "set_volume", "mute", "unmute",
                        "brightness_up", "brightness_down", "set_brightness"
                    ] },
                    "value": { "type": "number", "minimum": 0, "maximum": 100, "description": "Percent: the level for set_volume and set_brightness, the step for _up and _down (default 10)." }
                },
                "additionalProperties": false,
            }),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let Some(action) = args.get("action").and_then(Value::as_str).map(str::to_owned) else {
            return ToolResult::error("system_control needs an action.");
        };
        let value = args.get("value").and_then(Value::as_f64);
        let done = tokio::task::spawn_blocking(move || {
            run(&action, value).map(|(confirmed, changed)| (action, confirmed, changed, state()))
        })
        .await;
        match done {
            Ok(Ok((action, confirmed, changed, mut body))) => {
                body["action"] = json!(action);
                body["effect"] = json!(if confirmed { "confirmed" } else { "unverifiable" });
                body["changed"] = json!(changed);
                ToolResult::text(format!("{action}: {body}")).with_structured(body)
            }
            Ok(Err(message)) => ToolResult::error(format!("system_control: {message}.")),
            Err(e) => ToolResult::error(format!("system_control: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_step_and_stay_in_range() {
        assert_eq!(target_level("volume_up", None, 44), Ok(54));
        assert_eq!(target_level("volume_up", Some(20.0), 95), Ok(100));
        assert_eq!(target_level("brightness_down", None, 5), Ok(0));
        assert_eq!(target_level("set_volume", Some(30.0), 80), Ok(30));
        assert!(target_level("set_volume", None, 80).is_err());
    }

    #[test]
    fn play_and_pause_never_toggle_the_wrong_way() {
        assert!(needs_toggle("pause", Some(true)));
        assert!(!needs_toggle("pause", Some(false)));
        assert!(needs_toggle("play", Some(false)));
        assert!(!needs_toggle("play", Some(true)));
        assert!(needs_toggle("pause", None));
        let now = Instant::now();
        // Paused a second ago, the sound still running: play has to press.
        assert_eq!(just_toggled(Some((false, now)), now + Duration::from_secs(1)), Some(false));
        assert_eq!(just_toggled(Some((false, now)), now + TOGGLE_SETTLES), None);
    }
}
