//! Node-API interception: the codec settings that only exist as JavaScript.
//!
//! # Why this layer exists
//!
//! The voice module is a N-API addon. The renderer hands it an options object
//! built in JavaScript - `channels`, `encodingVoiceBitRate`, `fec`,
//! `packetLossRate` - and the addon reads those through
//! `napi_get_named_property` before it opens the Opus encoder. Patching bytes
//! that compare against a number only works until the compiler folds the
//! comparison; intercepting the property read works as long as the addon keeps
//! asking for the property by name, which is the whole point of a stable API.
//!
//! # Where the interception attaches
//!
//! Not in the addon's import table. The voice engine does not run in the
//! browser process - Discord loads `discord_voice.node` inside the renderer,
//! and in that build the addon's imports are resolved lazily, so there is no
//! populated slot to rewrite at the moment the module appears.
//!
//! The host is the stable address: `Discord.exe` exports the whole Node-API
//! surface by name (`napi_get_named_property`, `napi_create_int32`, ...), which
//! is exactly how the addon binds to it. One detour on the exported function
//! covers every caller in the process, including a caller that resolved the
//! symbol with `GetProcAddress` instead of through its import table.
//!
//! # What is spoofed, and only what
//!
//! Four names, each with a value that can be unset. When a value is unset the
//! hook is a pure pass-through for that name, so a default install changes
//! nothing. The encoding parameters that follow from `channels` and
//! `encodingVoiceBitRate` are the renderer's job; this file only answers the
//! questions it is asked.
//!
//! # Failure
//!
//! No host module, no export, no detour - all of them log and return. A host
//! that does not export `napi_get_named_property` is not the Electron build
//! this was written for, and guessing at an offset inside it is how hooks break
//! audio for people.

use crate::log;

use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

type NapiEnv = *mut c_void;
type NapiValue = *mut c_void;
type NapiStatus = i32;
const NAPI_OK: NapiStatus = 0;

/// `napi_get_named_property(env, object, name, result)`.
type GetNamedProperty =
    unsafe extern "system" fn(NapiEnv, NapiValue, *const c_char, *mut NapiValue) -> NapiStatus;
type CreateInt32 = unsafe extern "system" fn(NapiEnv, i32, *mut NapiValue) -> NapiStatus;
type CreateDouble = unsafe extern "system" fn(NapiEnv, f64, *mut NapiValue) -> NapiStatus;
type GetBoolean = unsafe extern "system" fn(NapiEnv, u8, *mut NapiValue) -> NapiStatus;
/// `napi_create_function(env, name, length, callback, data, result)`.
type NapiCallback = unsafe extern "system" fn(NapiEnv, *mut c_void) -> NapiValue;
type CreateFunction = unsafe extern "system" fn(
    NapiEnv,
    *const c_char,
    usize,
    NapiCallback,
    *mut c_void,
    *mut NapiValue,
) -> NapiStatus;

/// `napi_define_class(env, name, length, constructor, data, count, properties, result)`.
type DefineClass = unsafe extern "system" fn(
    NapiEnv,
    *const c_char,
    usize,
    NapiCallback,
    *mut c_void,
    usize,
    *const PropertyDescriptor,
    *mut NapiValue,
) -> NapiStatus;
/// `napi_define_properties(env, object, count, properties)`.
type DefineProperties = unsafe extern "system" fn(
    NapiEnv,
    NapiValue,
    usize,
    *const PropertyDescriptor,
) -> NapiStatus;

/// One entry of the `napi_property_descriptor` array. The field order and the
/// eight-byte `data` slot after a four-byte enum are fixed by the ABI.
#[repr(C)]
#[derive(Clone, Copy)]
struct PropertyDescriptor {
    utf8name: *const c_char,
    name: NapiValue,
    method: Option<NapiCallback>,
    getter: Option<NapiCallback>,
    setter: Option<NapiCallback>,
    value: NapiValue,
    attributes: i32,
    data: *mut c_void,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const u8;
}

/// What the renderer is allowed to see. `UNSET` is not zero: a bitrate of zero
/// is a legal request ("let Opus choose"), and refusing to spoof it would make
/// the panel disagree with the log.
const UNSET: u32 = u32::MAX;

static CHANNELS: AtomicU32 = AtomicU32::new(UNSET);
static BITRATE: AtomicU32 = AtomicU32::new(UNSET);
static FEC: AtomicU32 = AtomicU32::new(UNSET);
/// `packetLossRate` as `f32` bits. The renderer sends a percentage (`1.0` is one
/// percent), not a fraction, so the value is stored exactly as it will be
/// answered.
static PACKET_LOSS: AtomicU32 = AtomicU32::new(UNSET);
/// Whether the renderer's speaking callbacks are replaced with a no-op.
static STEALTH: AtomicBool = AtomicBool::new(false);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static SPOOFS_SERVED: AtomicUsize = AtomicUsize::new(0);

/// One line the first time each property is actually answered. A spoof that is
/// configured but never served is the difference between "Discord never asked"
/// and "we answered wrong", and the log is where that gets settled.
static SAW_CHANNELS: AtomicBool = AtomicBool::new(false);
static SAW_BITRATE: AtomicBool = AtomicBool::new(false);
static SAW_FEC: AtomicBool = AtomicBool::new(false);
static SAW_LOSS: AtomicBool = AtomicBool::new(false);
static SAW_STEALTH: AtomicBool = AtomicBool::new(false);
static SAW_CLASS: AtomicBool = AtomicBool::new(false);

/// The functions taken from the host before the detour was installed.
struct Original {
    get_named_property: GetNamedProperty,
    create_int32: Option<CreateInt32>,
    create_double: Option<CreateDouble>,
    get_boolean: Option<GetBoolean>,
    create_function: Option<CreateFunction>,
    define_class: Option<DefineClass>,
    define_properties: Option<DefineProperties>,
}

/// Set the channel count the renderer will report to the addon.
///
/// `0` clears the spoof, which is how the panel says "let Discord decide".
pub fn set_channels(channels: u32) {
    CHANNELS.store(if channels == 0 { UNSET } else { channels }, Ordering::Release);
    log(&format!("node-api: channels spoof = {channels}"));
}

/// Set `encodingVoiceBitRate`. `0` clears the spoof.
pub fn set_bitrate(bits_per_second: u32) {
    BITRATE.store(
        if bits_per_second == 0 {
            UNSET
        } else {
            bits_per_second
        },
        Ordering::Release,
    );
    log(&format!("node-api: bitrate spoof = {bits_per_second} bps"));
}

/// Set `fec`. `None` clears the spoof.
pub fn set_fec(on: Option<bool>) {
    FEC.store(
        match on {
            Some(true) => 1,
            Some(false) => 0,
            None => UNSET,
        },
        Ordering::Release,
    );
    log(&format!("node-api: fec spoof = {on:?}"));
}

/// Set `packetLossRate`, in the percent units the renderer uses. `None` clears.
pub fn set_packet_loss(percent: Option<f32>) {
    PACKET_LOSS.store(
        match percent {
            Some(value) => value.to_bits(),
            None => UNSET,
        },
        Ordering::Release,
    );
    log(&format!("node-api: packet loss spoof = {percent:?}"));
}

/// Replace the renderer's speaking callbacks with a no-op.
///
/// The addon calls back into JavaScript when it decides the local user has
/// started or stopped speaking, and the renderer turns that into a SPEAKING
/// opcode on the voice websocket. Swallowing the callback means the opcode is
/// never sent while the audio path keeps running untouched - the packets still
/// go out, the green ring never appears.
pub fn set_stealth(on: bool) {
    STEALTH.store(on, Ordering::Release);
    sync_stealth_marker(on);
    log(&format!("node-api: stealth speaking = {on}"));
}

/// Mirror the switch into the marker file the patched voice wrapper reads.
///
/// The wrapper runs in JavaScript and cannot see this process's atomics, so the
/// file is the handshake: absent means stealth, present means the callback goes
/// through untouched. A failed write leaves the safer state (stealth on) and is
/// not worth a panic in a renderer.
fn sync_stealth_marker(on: bool) {
    let Ok(local) = std::env::var("LOCALAPPDATA") else {
        return;
    };
    let dir = std::path::Path::new(&local).join("nukevoice");
    let file = dir.join("stealth.off");
    if on {
        let _ = std::fs::remove_file(&file);
    } else {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&file, b"stealth speaking is off\n");
    }
}

/// Whether the intercept is live.
pub fn installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

/// How many property reads were answered with a spoofed value. A number that
/// stays zero while a user says "stereo does nothing" is the difference between
/// "the renderer never asked" and "we answered wrong".
pub fn served() -> usize {
    SPOOFS_SERVED.load(Ordering::Relaxed)
}

/// The interception itself. Every field is read through this pointer once at
/// install, so the hot path is one static load.
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
/// `napi_get_undefined`, resolved once, used by the swallowed speaking callback.
static GET_UNDEFINED: AtomicUsize = AtomicUsize::new(0);
/// `napi_get_value_string_utf8`, resolved once, used to read descriptor names
/// that arrive as `napi_value` rather than as a C string.
static GET_STRING_UTF8: AtomicUsize = AtomicUsize::new(0);

unsafe fn original<'a>() -> Option<&'a Original> {
    let pointer = ORIGINAL.load(Ordering::Acquire) as *const Original;
    pointer.as_ref()
}

/// Case-sensitive comparison against a N-API property name.
///
/// N-API names are C strings, and every one of the four is ASCII, so a byte
/// comparison is exact and allocation-free.
unsafe fn name_is(name: *const c_char, wanted: &str) -> bool {
    if name.is_null() {
        return false;
    }
    let bytes = CStr::from_ptr(name).to_bytes();
    bytes == wanted.as_bytes()
}

/// Log once, the first time a property is answered, then stay quiet.
fn note_first(seen: &AtomicBool, what: &str) {
    if !seen.swap(true, Ordering::AcqRel) {
        log(&format!("node-api: served {what}"));
    }
}

/// The function handed to the addon in place of the renderer's speaking
/// callback. It returns `undefined` because that is what a well-behaved callback
/// returns; the addon never reads the value, but Node-API requires one.
unsafe extern "system" fn swallowed_speaking(_env: NapiEnv, _info: *mut c_void) -> NapiValue {
    let mut value: NapiValue = std::ptr::null_mut();
    let get = GET_UNDEFINED.load(Ordering::Acquire) as *const u8;
    if !get.is_null() {
        let function: unsafe extern "system" fn(NapiEnv, *mut NapiValue) -> NapiStatus =
            std::mem::transmute(get);
        if function(_env, &mut value) == NAPI_OK {
            return value;
        }
    }
    std::ptr::null_mut()
}

/// Swap the speaking callbacks out of a property descriptor array.
///
/// This is where the stealth switch actually bites. The addon registers its
/// `VoiceConnection` class through `napi_define_class`, and every method in that
/// class arrives here as a descriptor with a name and a C callback. Copying the
/// array and replacing two entries means the JavaScript wrapper's
/// `instance.setOnSpeakingCallback(...)` installs our no-op instead of its own
/// function-of-interest, and the renderer never learns the local user started
/// speaking - so it has nothing to turn into a SPEAKING opcode.
///
/// The caller's array is never written to: it is normally in a read-only
/// section, and `napi_define_class` copies what it needs before returning.
unsafe fn patch_descriptors(
    env: NapiEnv,
    properties: *const PropertyDescriptor,
    count: usize,
) -> Option<Vec<PropertyDescriptor>> {
    if properties.is_null() || count == 0 {
        return None;
    }
    let mut copy = std::slice::from_raw_parts(properties, count).to_vec();
    let mut changed = false;
    let mut buffer = [0u8; 64];
    for descriptor in copy.iter_mut() {
        if descriptor.method.is_none() {
            continue;
        }
        let Some(len) = descriptor_name(env, descriptor, &mut buffer) else {
            continue;
        };
        let name = &buffer[..len];
        if name == b"setOnSpeakingCallback" || name == b"setOnSpeakingWhileMutedCallback" {
            descriptor.method = Some(swallowed_speaking);
            changed = true;
        }
    }
    if changed {
        note_first(&SAW_STEALTH, "stealth speaking method");
        Some(copy)
    } else {
        None
    }
}

/// The two class methods whose implementations are replaced for stealth.
const SPEAKING_METHODS: [&[u8]; 2] = [
    b"setOnSpeakingCallback\0",
    b"setOnSpeakingWhileMutedCallback\0",
];

const DESCRIPTOR_SIZE: usize = std::mem::size_of::<PropertyDescriptor>();

/// Find a byte string in a mapped image.
fn find_bytes(image: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > image.len() {
        return None;
    }
    image
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_usize(image: &[u8], offset: usize) -> usize {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&image[offset..offset + 8]);
    usize::from_le_bytes(bytes)
}

/// Follow a class-method name to the descriptor that registered it, and return
/// that descriptor's `method` pointer.
///
/// The descriptor is validated before its method is trusted: the method must
/// land inside the addon image, and `attributes` must be a small enum rather
/// than whatever the adjacent bytes happen to be. A pointer to the name string
/// also exists in relocations and the string table, so the shape check is what
/// keeps this from patching a coincidence.
unsafe fn find_method_pointer(
    image: &[u8],
    base: usize,
    string_address: usize,
) -> Option<usize> {
    let mut cursor = 0;
    while cursor + DESCRIPTOR_SIZE <= image.len() {
        if read_usize(image, cursor) == string_address {
            let method = read_usize(image, cursor + 16);
            let attributes = u32::from_le_bytes([
                image[cursor + 48],
                image[cursor + 49],
                image[cursor + 50],
                image[cursor + 51],
            ]);
            if method >= base && method < base + image.len() && attributes <= 0xFFFF {
                return Some(method);
            }
        }
        cursor += 8;
    }
    None
}

/// Replace the addon's own speaking-setter implementations, after the class has
/// already been registered.
///
/// # Why this exists next to `install_descriptor_hooks`
///
/// V8 copies each method pointer into its function template when
/// `napi_define_class` runs, so patching the descriptor afterwards would only
/// edit data nothing reads again. The function body is the durable address: the
/// template holds it, and every `instance.setOnSpeakingCallback(...)` call
/// lands there. Finding it means following the module's own read-only data -
/// the name string, then a pointer to that name, which is the first field of
/// the descriptor that registered the method.
///
/// # Safety
///
/// `base` and `size` must describe the mapped addon image.
pub unsafe fn install_speaking_hooks(base: usize, size: usize) -> bool {
    if base == 0 || size == 0 {
        return false;
    }
    let image = std::slice::from_raw_parts(base as *const u8, size);
    let mut installed = 0;
    for wanted in SPEAKING_METHODS {
        let label = String::from_utf8_lossy(&wanted[..wanted.len() - 1]);
        let Some(string_offset) = find_bytes(image, wanted) else {
            log(&format!("stealth: {label} not found in the addon image"));
            continue;
        };
        let Some(method) = find_method_pointer(image, base, base + string_offset) else {
            log(&format!("stealth: no descriptor points at {label}"));
            continue;
        };
        match crate::detour::Detour::install(method as *mut u8, swallowed_speaking as *const u8) {
            Ok(detour) => {
                // The trampoline is never called: the addon's storage of the
                // callback is exactly what stealth removes. Keeping the detour
                // alive keeps the jump in place.
                std::mem::forget(detour);
                installed += 1;
                log(&format!("stealth: replaced {label} at {method:#x}"));
            }
            Err(error) => log(&format!(
                "stealth: {label} at {method:#x} not replaced ({error})"
            )),
        }
    }
    installed > 0
}

/// Read a descriptor's name, whichever of the two fields the addon filled in.
/// Node-API lets a property be named either by a UTF-8 C string or by a
/// `napi_value`. Rust-side addons favour the first, but this one was built with
/// a C++ wrapper that uses the second, so both have to be readable.
unsafe fn descriptor_name(
    env: NapiEnv,
    descriptor: &PropertyDescriptor,
    buffer: &mut [u8],
) -> Option<usize> {
    if !descriptor.utf8name.is_null() {
        let bytes = CStr::from_ptr(descriptor.utf8name).to_bytes();
        let len = bytes.len().min(buffer.len());
        buffer[..len].copy_from_slice(&bytes[..len]);
        return Some(len);
    }
    let get = GET_STRING_UTF8.load(Ordering::Acquire) as *const u8;
    if get.is_null() || descriptor.name.is_null() {
        return None;
    }
    let function: unsafe extern "system" fn(
        NapiEnv,
        NapiValue,
        *mut c_char,
        usize,
        *mut usize,
    ) -> NapiStatus = std::mem::transmute(get);
    let mut written = 0usize;
    if function(
        env,
        descriptor.name,
        buffer.as_mut_ptr() as *mut c_char,
        buffer.len(),
        &mut written,
    ) == NAPI_OK
    {
        Some(written.min(buffer.len()))
    } else {
        None
    }
}

/// Replacement for `napi_define_class`.
unsafe extern "system" fn hooked_define_class(
    env: NapiEnv,
    name: *const c_char,
    length: usize,
    constructor: NapiCallback,
    data: *mut c_void,
    count: usize,
    properties: *const PropertyDescriptor,
    result: *mut NapiValue,
) -> NapiStatus {
    let Some(original) = original() else {
        return 1;
    };
    let Some(call) = original.define_class else {
        return 1;
    };
    // One line naming the class and how many descriptors it carries. Without it
    // a failed name match is indistinguishable from the hook never being called.
    if !SAW_CLASS.swap(true, Ordering::AcqRel) {
        let class = if name.is_null() {
            "?".to_string()
        } else {
            String::from_utf8_lossy(std::slice::from_raw_parts(name as *const u8, length))
                .into_owned()
        };
        log(&format!(
            "node-api: define_class {class} with {count} descriptors"
        ));
    }
    if STEALTH.load(Ordering::Acquire) {
        if let Some(copy) = patch_descriptors(env, properties, count) {
            return call(
                env,
                name,
                length,
                constructor,
                data,
                count,
                copy.as_ptr(),
                result,
            );
        }
    }
    call(env, name, length, constructor, data, count, properties, result)
}

/// Replacement for `napi_define_properties`, which some addons use to add
/// methods to an already-created object.
unsafe extern "system" fn hooked_define_properties(
    env: NapiEnv,
    object: NapiValue,
    count: usize,
    properties: *const PropertyDescriptor,
) -> NapiStatus {
    let Some(original) = original() else {
        return 1;
    };
    let Some(call) = original.define_properties else {
        return 1;
    };
    if STEALTH.load(Ordering::Acquire) {
        if let Some(copy) = patch_descriptors(env, properties, count) {
            return call(env, object, count, copy.as_ptr());
        }
    }
    call(env, object, count, properties)
}

/// The replacement for `napi_get_named_property`.
unsafe extern "system" fn hooked_get_named_property(
    env: NapiEnv,
    object: NapiValue,
    name: *const c_char,
    result: *mut NapiValue,
) -> NapiStatus {
    let Some(original) = original() else {
        return 1; // napi_generic_failure; nothing was installed, so nothing lies
    };

    // Stealth speaking first: it is a property the wrapper reads exactly once
    // per connection, before anything else, and the answer is a function rather
    // than a value.
    if STEALTH.load(Ordering::Acquire)
        && (name_is(name, "setOnSpeakingCallback")
            || name_is(name, "setOnSpeakingWhileMutedCallback"))
    {
        if let Some(create) = original.create_function {
            const NAME: &[u8] = b"nukevoice_silent\0";
            if create(
                env,
                NAME.as_ptr() as *const c_char,
                NAME.len() - 1,
                swallowed_speaking,
                std::ptr::null_mut(),
                result,
            ) == NAPI_OK
            {
                SPOOFS_SERVED.fetch_add(1, Ordering::Relaxed);
                note_first(&SAW_STEALTH, "stealth speaking callback");
                return NAPI_OK;
            }
        }
    }

    // `channels` decides mono/stereo/5.1 for everything downstream, so it is
    // answered as an int32 - the same type the renderer would have supplied.
    let channels = CHANNELS.load(Ordering::Acquire);
    if channels != UNSET && name_is(name, "channels") {
        if let Some(create) = original.create_int32 {
            if create(env, channels as i32, result) == NAPI_OK {
                SPOOFS_SERVED.fetch_add(1, Ordering::Relaxed);
                note_first(&SAW_CHANNELS, &format!("channels = {channels}"));
                return NAPI_OK;
            }
        }
    }

    let bitrate = BITRATE.load(Ordering::Acquire);
    if bitrate != UNSET && name_is(name, "encodingVoiceBitRate") {
        if let Some(create) = original.create_int32 {
            if create(env, bitrate as i32, result) == NAPI_OK {
                SPOOFS_SERVED.fetch_add(1, Ordering::Relaxed);
                note_first(&SAW_BITRATE, &format!("encodingVoiceBitRate = {bitrate}"));
                return NAPI_OK;
            }
        }
    }

    let fec = FEC.load(Ordering::Acquire);
    if fec != UNSET && name_is(name, "fec") {
        if let Some(create) = original.get_boolean {
            if create(env, u8::from(fec == 1), result) == NAPI_OK {
                SPOOFS_SERVED.fetch_add(1, Ordering::Relaxed);
                note_first(&SAW_FEC, &format!("fec = {}", fec == 1));
                return NAPI_OK;
            }
        }
    }

    let loss = PACKET_LOSS.load(Ordering::Acquire);
    if loss != UNSET && name_is(name, "packetLossRate") {
        if let Some(create) = original.create_double {
            if create(env, f32::from_bits(loss) as f64, result) == NAPI_OK {
                SPOOFS_SERVED.fetch_add(1, Ordering::Relaxed);
                note_first(&SAW_LOSS, &format!("packetLossRate = {}", f32::from_bits(loss)));
                return NAPI_OK;
            }
        }
    }

    (original.get_named_property)(env, object, name, result)
}

/// Follow the two jump forms a linker emits for an exported symbol.
///
/// An export can be the function itself or a thunk to it. Detouring a six-byte
/// `jmp [rip+disp]` would either fail the length check or eat the next
/// function's prologue, so the thunk is peeled first and the detour lands on the
/// body.
///
/// # Safety
///
/// `address` must point at readable executable memory.
unsafe fn peel(mut address: *const u8) -> *const u8 {
    for _ in 0..4 {
        if address.is_null() {
            return address;
        }
        let bytes = std::slice::from_raw_parts(address, 16);
        if bytes[0] == 0xE9 {
            let rel = i32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
            address = address.offset(5 + rel as isize);
        } else if bytes[0] == 0xFF && bytes[1] == 0x25 {
            let disp = i32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
            let slot = address.offset(6 + disp as isize) as *const usize;
            address = std::ptr::read_unaligned(slot) as *const u8;
        } else {
            break;
        }
    }
    address
}

/// Resolve a Node-API export out of the host executable.
///
/// # Safety
///
/// Must be called with the host module already loaded, which it is: the addon
/// cannot have asked for a property otherwise.
unsafe fn host_export(name: &[u8]) -> *const u8 {
    let host = GetModuleHandleW(std::ptr::null());
    if host.is_null() {
        return std::ptr::null();
    }
    GetProcAddress(host, name.as_ptr())
}

/// Detour `napi_define_class` and `napi_define_properties` if the host exports
/// them. Returns the trampolines, either of which may be `None`.
///
/// # Safety
///
/// Same contract as [`install`]: the host must be loaded.
unsafe fn install_descriptor_hooks() -> (Option<DefineClass>, Option<DefineProperties>) {
    let class = host_export(b"napi_define_class\0");
    let properties = host_export(b"napi_define_properties\0");

    let class = if class.is_null() {
        None
    } else {
        let body = peel(class);
        match crate::detour::Detour::install(body as *mut u8, hooked_define_class as *const u8) {
            Ok(detour) => {
                let original = std::mem::transmute::<*const u8, DefineClass>(detour.original());
                std::mem::forget(detour);
                log(&format!(
                    "node-api: napi_define_class at {body:p} detoured for stealth speaking"
                ));
                Some(original)
            }
            Err(error) => {
                log(&format!(
                    "node-api: napi_define_class at {body:p} not detoured ({error}); \
                     stealth speaking unavailable"
                ));
                None
            }
        }
    };

    let properties = if properties.is_null() {
        None
    } else {
        let body = peel(properties);
        match crate::detour::Detour::install(
            body as *mut u8,
            hooked_define_properties as *const u8,
        ) {
            Ok(detour) => {
                let original =
                    std::mem::transmute::<*const u8, DefineProperties>(detour.original());
                std::mem::forget(detour);
                log(&format!(
                    "node-api: napi_define_properties at {body:p} detoured for stealth speaking"
                ));
                Some(original)
            }
            Err(error) => {
                log(&format!(
                    "node-api: napi_define_properties at {body:p} not detoured ({error})"
                ));
                None
            }
        }
    };

    (class, properties)
}

/// Find and detour the host's `napi_get_named_property`.
///
/// Returns whether the interception is live.
///
/// # Safety
///
/// Called from the module-watch worker once `discord_voice.node` is mapped, so
/// the host is up and the addon is about to use the API.
pub unsafe fn install() -> bool {
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return true;
    }

    let get = host_export(b"napi_get_named_property\0");
    if get.is_null() {
        log("node-api: the host does not export napi_get_named_property; codec spoofing unavailable");
        INSTALLED.store(false, Ordering::Release);
        return false;
    }
    let create_int32 = host_export(b"napi_create_int32\0");
    let create_double = host_export(b"napi_create_double\0");
    let get_boolean = host_export(b"napi_get_boolean\0");
    let create_function = host_export(b"napi_create_function\0");
    let get_undefined = host_export(b"napi_get_undefined\0");
    GET_UNDEFINED.store(get_undefined as usize, Ordering::Release);
    let get_string_utf8 = host_export(b"napi_get_value_string_utf8\0");
    GET_STRING_UTF8.store(get_string_utf8 as usize, Ordering::Release);

    let body = peel(get);
    let detour = match crate::detour::Detour::install(
        body as *mut u8,
        hooked_get_named_property as *const u8,
    ) {
        Ok(detour) => detour,
        Err(error) => {
            log(&format!(
                "node-api: napi_get_named_property at {body:p} could not be detoured ({error}); \
                 codec spoofing unavailable"
            ));
            INSTALLED.store(false, Ordering::Release);
            return false;
        }
    };

    // The class registration is a separate export from the property read. It is
    // optional: when it cannot be detoured the codec spoof still works and the
    // only casualty is stealth speaking, which is what the log line says.
    let (define_class, define_properties) = install_descriptor_hooks();

    let original = Box::into_raw(Box::new(Original {
        get_named_property: std::mem::transmute(detour.original()),
        define_class,
        define_properties,
        create_int32: if create_int32.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*const u8, CreateInt32>(create_int32))
        },
        create_double: if create_double.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*const u8, CreateDouble>(create_double))
        },
        get_boolean: if get_boolean.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*const u8, GetBoolean>(get_boolean))
        },
        create_function: if create_function.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*const u8, CreateFunction>(
                create_function,
            ))
        },
    }));
    ORIGINAL.store(original as usize, Ordering::Release);
    // The detour owns the trampoline for the life of the process; dropping it
    // here would unpatch the function the moment install returns.
    std::mem::forget(detour);

    log(&format!(
        "node-api: napi_get_named_property exported at {get:p}, body at {body:p}; \
         detoured ({} creators resolved)",
        [
            ("int32", !create_int32.is_null()),
            ("double", !create_double.is_null()),
            ("bool", !get_boolean.is_null()),
            ("function", !create_function.is_null()),
        ]
        .iter()
        .filter(|(_, present)| *present)
        .count()
    ));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_values_are_outside_the_legal_range() {
        // Channels can only be 1, 2 or 6, and a bitrate is positive; `UNSET`
        // must not be reachable by any value a caller could mean.
        assert!(UNSET > 6);
        assert_eq!(UNSET, u32::MAX);
    }

    #[test]
    fn clearing_a_spoof_restores_the_pass_through() {
        set_channels(2);
        assert_eq!(CHANNELS.load(Ordering::Acquire), 2);
        set_channels(0);
        assert_eq!(CHANNELS.load(Ordering::Acquire), UNSET);

        set_bitrate(510_000);
        assert_eq!(BITRATE.load(Ordering::Acquire), 510_000);
        set_bitrate(0);
        assert_eq!(BITRATE.load(Ordering::Acquire), UNSET);

        set_fec(Some(false));
        assert_eq!(FEC.load(Ordering::Acquire), 0);
        set_fec(None);
        assert_eq!(FEC.load(Ordering::Acquire), UNSET);

        set_packet_loss(Some(1.5));
        assert_eq!(f32::from_bits(PACKET_LOSS.load(Ordering::Acquire)), 1.5);
        set_packet_loss(None);
        assert_eq!(PACKET_LOSS.load(Ordering::Acquire), UNSET);
    }

    #[test]
    fn stealth_is_a_plain_switch() {
        set_stealth(true);
        assert!(STEALTH.load(Ordering::Acquire));
        set_stealth(false);
        assert!(!STEALTH.load(Ordering::Acquire));
        // Leave the shared marker file in the default (stealth on) state.
        set_stealth(true);
    }

    #[test]
    fn a_property_name_matches_only_itself() {
        let name = b"channels\0";
        unsafe {
            assert!(name_is(name.as_ptr() as *const c_char, "channels"));
            assert!(!name_is(name.as_ptr() as *const c_char, "channel"));
            assert!(!name_is(name.as_ptr() as *const c_char, "Channels"));
            assert!(!name_is(std::ptr::null(), "channels"));
        }
    }

    #[test]
    fn a_direct_jump_is_peeled_to_its_destination() {
        // jmp +5 lands on the byte after the next instruction.
        let code = [0xE9u8, 0x00, 0x00, 0x00, 0x00, 0x90, 0x90];
        unsafe {
            assert_eq!(peel(code.as_ptr()), code.as_ptr().add(5));
        }
    }

    #[test]
    fn an_ordinary_prologue_is_left_alone() {
        let code = [0x48u8, 0x89, 0x5C, 0x24, 0x08];
        unsafe {
            assert_eq!(peel(code.as_ptr()), code.as_ptr());
        }
    }
}
