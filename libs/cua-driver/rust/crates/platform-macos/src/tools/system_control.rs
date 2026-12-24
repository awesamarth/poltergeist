// SPDX-License-Identifier: MIT

//! The Mac's own sound, media playback and brightness: what the keyboard's
//! top row does, without touching any app or window.
//!
//! Volume, mute and brightness are set directly and read back. Play and pause
//! are the commands macOS's own Now Playing controls send, never the toggle
//! the keyboard has, so neither can do the opposite of what was asked. Next
//! and previous are the media keys. All four go to whichever app played last.

use std::ffi::c_void;

use async_trait::async_trait;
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

/// Play or pause whatever played last. macOS says only that it took the
/// command, not that an app acted on it.
fn send_playback(play: bool) -> Result<(), String> {
    type Send = unsafe extern "C" fn(i32, *const c_void) -> u8;
    static F: std::sync::OnceLock<Option<Send>> = std::sync::OnceLock::new();
    let send = F
        .get_or_init(|| {
            let path = c"/System/Library/PrivateFrameworks/MediaRemote.framework/MediaRemote";
            // SAFETY: a system framework, kept open; the symbol has this C signature.
            unsafe {
                let lib = libc::dlopen(path.as_ptr(), libc::RTLD_LAZY);
                if lib.is_null() {
                    return None;
                }
                let f = libc::dlsym(lib, c"MRMediaRemoteSendCommand".as_ptr());
                (!f.is_null()).then(|| std::mem::transmute::<*mut c_void, Send>(f))
            }
        })
        .ok_or("this macOS has no playback control")?;
    // SAFETY: a command number and no options.
    if unsafe { send(if play { 0 } else { 1 }, std::ptr::null()) } != 0 {
        Ok(())
    } else {
        Err("macOS did not take the playback command".into())
    }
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

fn state() -> Value {
    json!({ "volume": volume(), "muted": muted(), "brightness": brightness() })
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
            Ok((
                volume().is_some_and(|v| v.abs_diff(level) <= 3),
                level != now,
            ))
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
            Ok((
                brightness().is_some_and(|v| v.abs_diff(level) <= 3),
                level != now,
            ))
        }
        "play" | "pause" => {
            send_playback(action == "play")?;
            Ok((false, true))
        }
        "next" | "previous" => {
            press_media_key(if action == "next" {
                KEY_NEXT
            } else {
                KEY_PREVIOUS
            })?;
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
                 that app instead. play and pause never toggle. Brightness is the built-in \
                 screen's. status only reads. Returns volume, muted and brightness; effect is `confirmed` when read back, `unverifiable` when only sent."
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
        let Some(action) = args
            .get("action")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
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
                body["effect"] = json!(if confirmed {
                    "confirmed"
                } else {
                    "unverifiable"
                });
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
}
