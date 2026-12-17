//! A host for the *real* Skyward UI on Android, driven entirely by synthetic
//! data. Everything the phone would normally read from partitions, the
//! network or the package manager here comes from the values in `device_info`
//! and the mock answers to effects. The user can tap, drag, scroll, type and
//! navigate the whole interface exactly as they would inside the recovery.
//!
//! The Java side owns the surface and the clock; this crate owns an `App` and
//! a `Canvas`. Each frame Java asks us to tick and to render the canvas into
//! an `int[]` (ARGB_8888) that it draws onto a `Bitmap`.

use jni::JNIEnv;
use jni::objects::{JClass, JIntArray, JString};
use jni::sys::{jboolean, jfloat, jint, jintArray, jlong};

use skyward_config::Names;
use skyward_info::{Battery, Boot, Charge, Cpu, DeviceInfo, PatchLevel, Storage};
use skyward_ui::app::{App, Data, Effect, Screen, Touch};
use skyward_ui::{Canvas, Fonts, Lang};
use skyward_vab::{Slot, SnapshotState};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// The one engine the activity drives. `None` until `nativeInit`.
static ENGINE: OnceLock<Mutex<Option<Engine>>> = OnceLock::new();

fn engine() -> &'static Mutex<Option<Engine>> {
    ENGINE.get_or_init(|| Mutex::new(None))
}

/// Every access to an `Engine` happens under the mutex below, on whichever
/// thread JNI calls in; the `Rc`s inside `Fonts` never escape the engine, so
/// moving the whole engine behind the mutex cannot share them across threads.
unsafe impl Send for Engine {}

struct Engine {
    fonts: Fonts,
    app: App,
    info: DeviceInfo,
    canvas: Canvas,
    /// Logical size the UI is laid out at (from the device config).
    w: u32,
    h: u32,
    /// Monotonic clock text drawn in the status bar.
    clock_text: String,
    /// The most recent timestamp passed to `tick`, reused when composing so
    /// animations advance on the same clock that drives the state machine.
    now: u64,
    /// Reused ARGB pixel buffer: allocated once, refilled in place each frame.
    pixels: Vec<i32>,
    /// Motor requests collected since Java last asked, carried out there.
    pending_haptic: bool,
    pending_ticks: bool,
    last_dirty: bool,
}

/// Redmi Note 11 Pro (pissarro), the device this fork targets. All synthetic:
/// the panel size comes from the real screen so the UI is laid out at
/// native resolution, and the rest is made-up data for the specs page.
fn device_info(w: u32, h: u32) -> DeviceInfo {
    DeviceInfo {
        model: "Redmi Note 11 Pro".into(),
        codename: "pissarro".into(),
        soc: Some(Names {
            hans: "天玑 920".into(),
            hant: "天璣 920".into(),
            en: "Dimensity 920".into(),
        }),
        cpu: Some(Cpu { cores: 8, max_khz: Some(2_600_000) }),
        ram_kib: Some(11_796_480),
        panel: Some((w, h)),
        screen: Some(6.67),
        os_version: Some("OS2.0.1.0.VLFMIXM".into()),
        android: Some("12".into()),
        locale: Some("zh-CN".into()),
        time_zone: Some("Asia/Shanghai".into()),
        security_patch: Some(PatchLevel { year: 2025, month: 11, day: 1 }),
        kernel: Some("5.10.198-android12-g1f0a2b3c4d5e".into()),
        storage: Some(Storage { total: 128_000_000_000, free: Some(60_000_000_000) }),
        battery: Some(Battery {
            level: 78,
            charge: Charge::Discharging,
            temp: Some(320),
            health: Some("Good".into()),
            cycles: Some(410),
            design: Some(5_000_000),
            full: Some(4_700_000),
            voltage: Some(3_870_000),
            quick: false,
            plugged: false,
        }),
        slot: Some(Slot::A),
        snapshot: SnapshotState::None,
        boot: Boot { unlocked: Some(true), verified: Some("orange".into()) },
    }
}

/// Answer the few requests that would otherwise leave a page waiting. The
/// real recovery carries the rest out against hardware, filesystems and the
/// network; a test install has none of those, so unknown effects are dropped
/// and only the UI state they would eventually set is provided here.
fn answer(app: &mut App, effects: Vec<Effect>, haptic: &mut bool, ticks: &mut bool) {
    for effect in effects {
        match effect {
            Effect::OpenData => app.data_waiting(None),
            Effect::ReadMounts => app.set_mounts(Ok(mount_rows())),
            Effect::Haptic => *haptic = true,
            Effect::Ticks => *ticks = true,
            _ => {}
        }
    }
}

/// The partitions the mount page lists, all presented as already mounted.
fn mount_rows() -> Vec<skyward_ui::app::MountRow> {
    let row = |base: &str, point: &str, mounted: bool| skyward_ui::app::MountRow {
        base: base.into(),
        point: point.into(),
        mounted,
        holders: Vec::new(),
    };
    vec![
        row("system", "/system", true),
        row("vendor", "/vendor", true),
        row("product", "/product", true),
        row("data", "/data", true),
    ]
}

/// Initialise the single engine. Paths come from the app's private files,
/// where Java copied the bundled fonts before calling this.
#[no_mangle]
pub extern "system" fn Java_com_skyward_demo_Native_nativeInit(
    mut env: JNIEnv,
    _class: JClass,
    w: jint,
    h: jint,
    dpi: jfloat,
    font_path: JString,
    mono_path: JString,
) {
    let font = env.get_string(&font_path).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mono = env.get_string(&mono_path).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();

    let fonts = match Fonts::load(PathBuf::from(&font), 0, PathBuf::from(&mono)) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("skyward: font load failed: {e:#}");
            return;
        }
    };

    let (w, h) = (w as u32, h as u32);
    let ppd = dpi / 160.0;
    let mut app = App::new(Screen::Home, w, h, ppd);
    app.state.lang = Lang::Hans;
    app.state.dark = false;
    app.state.data = Data::Open;

    let info = device_info(w, h);
    app.frame(&fonts, &info);

    let canvas = Canvas::new(w, h);
    *engine().lock().expect("engine lock poisoned") = Some(Engine {
        fonts,
        app,
        info,
        canvas,
        w,
        h,
        clock_text: "23:46".into(),
        now: 0,
        pixels: vec![0i32; (w * h) as usize],
        pending_haptic: false,
        pending_ticks: false,
        last_dirty: true,
    });
    eprintln!("skyward: ready at {w}x{h}");
}

/// Set the clock text drawn in the status bar, e.g. "14:03".
#[no_mangle]
pub extern "system" fn Java_com_skyward_demo_Native_nativeSetClock(
    mut env: JNIEnv,
    _class: JClass,
    clock: JString,
) {
    let text = env.get_string(&clock).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(e) = engine().lock().expect("engine lock poisoned").as_mut() {
        e.clock_text = text;
    }
}

/// Switch the whole interface between the light and the dark theme.
#[no_mangle]
pub extern "system" fn Java_com_skyward_demo_Native_nativeSetDark(
    _env: JNIEnv,
    _class: JClass,
    dark: jboolean,
) {
    if let Some(e) = engine().lock().expect("engine lock poisoned").as_mut() {
        e.app.state.dark = dark != 0;
        e.app.refresh();
        e.last_dirty = true;
    }
}

/// A touch event. `action`: 0 down, 1 move, 2 up, 3 cancel.
#[no_mangle]
pub extern "system" fn Java_com_skyward_demo_Native_nativeTouch(
    _env: JNIEnv,
    _class: JClass,
    action: jint,
    finger: jint,
    x: jfloat,
    y: jfloat,
    now: jlong,
) {
    let mut guard = engine().lock().expect("engine lock poisoned");
    let Some(e) = guard.as_mut() else { return };
    let event = match action {
        0 => Touch::Down(finger as u32, x, y),
        1 => Touch::Move(finger as u32, x, y),
        2 | 3 => Touch::Up(finger as u32),
        _ => return,
    };
    e.now = now as u64;
    let fx = e.app.touch(event, &e.fonts, e.now);
    answer(&mut e.app, fx, &mut e.pending_haptic, &mut e.pending_ticks);
    e.last_dirty = true;
}

/// A key event. `key`: 0 power, 1 volume up, 2 volume down, 3 back;
/// `down`: true presses, false releases.
#[no_mangle]
pub extern "system" fn Java_com_skyward_demo_Native_nativeKey(
    _env: JNIEnv,
    _class: JClass,
    key: jint,
    down: jboolean,
    now: jlong,
) {
    use skyward_ui::app::Key;
    let k = match key {
        0 => Key::Power,
        1 => Key::VolumeUp,
        2 => Key::VolumeDown,
        3 => Key::Back,
        _ => return,
    };
    let mut guard = engine().lock().expect("engine lock poisoned");
    let Some(e) = guard.as_mut() else { return };
    e.now = now as u64;
    let fx = if down != 0 { e.app.key(k, e.now) } else { e.app.key_up(k, e.now) };
    answer(&mut e.app, fx, &mut e.pending_haptic, &mut e.pending_ticks);
    e.last_dirty = true;
}

/// Advance animations and report what the host must do this frame. Bit 0
/// says the picture changed, bit 1 asks for a short motor tap (at the
/// strength the settings hold), bit 2 asks for the power key's two ticks.
#[no_mangle]
pub extern "system" fn Java_com_skyward_demo_Native_nativeTick(
    _env: JNIEnv,
    _class: JClass,
    now: jlong,
) -> jint {
    let mut guard = engine().lock().expect("engine lock poisoned");
    let Some(e) = guard.as_mut() else { return 0 };
    e.now = now as u64;
    let fx = e.app.tick(e.now);
    answer(&mut e.app, fx, &mut e.pending_haptic, &mut e.pending_ticks);
    let mut flags = 0;
    if e.app.take_dirty() || e.last_dirty {
        flags |= 1;
    }
    e.last_dirty = false;
    if std::mem::take(&mut e.pending_haptic) {
        flags |= 2;
    }
    if std::mem::take(&mut e.pending_ticks) {
        flags |= 4;
    }
    flags
}

/// How strongly the motor should tap for bit 1 of `nativeTick`, from 0 to
/// 1 as the settings' vibration-intensity slider holds it. Zero strength
/// still means no tap, so Java can skip the vibrator altogether.
#[no_mangle]
pub extern "system" fn Java_com_skyward_demo_Native_nativeHapticStrength(
    _env: JNIEnv,
    _class: JClass,
) -> jfloat {
    match engine().lock().expect("engine lock poisoned").as_ref() {
        // A tap is only asked for while touch vibration is on; the slider
        // then scales how strong it is.
        Some(e) if e.app.state.vibrate => e.app.state.vibration.max(0.0).min(1.0),
        _ => 0.0,
    }
}

/// Feed the phone's real battery state into the synthetic device info, so
/// the status bar and specs page show the charge the handset actually has.
/// `status` is Android's BATTERY_STATUS_*; `temp` is tenths of a degree C;
/// `voltage` is millivolts; `plugged` is nonzero when a supply is online.
#[no_mangle]
pub extern "system" fn Java_com_skyward_demo_Native_nativeSetBattery(
    _env: JNIEnv,
    _class: JClass,
    level: jint,
    status: jint,
    temp: jint,
    voltage: jint,
    plugged: jboolean,
) {
    let mut guard = engine().lock().expect("engine lock poisoned");
    let Some(e) = guard.as_mut() else { return };
    let charge = match status {
        2 => skyward_info::Charge::Charging,
        3 => skyward_info::Charge::Discharging,
        4 => skyward_info::Charge::NotCharging,
        5 => skyward_info::Charge::Full,
        _ => skyward_info::Charge::Unknown,
    };
    if let Some(b) = e.info.battery.as_mut() {
        b.level = level.clamp(0, 100) as u8;
        b.charge = charge;
        b.temp = if temp == 0 { None } else { Some(temp) };
        b.voltage = if voltage > 0 { Some(voltage as u64 * 1000) } else { None };
        b.plugged = plugged != 0;
    }
    e.last_dirty = true;
}

/// Lay out and compose the current frame into `out` as packed ARGB_8888
/// (`0xAARRGGBB`), one int per pixel in row-major order. Returns the pixel
/// count, or 0 when the engine is not ready.
#[no_mangle]
pub extern "system" fn Java_com_skyward_demo_Native_nativeRender(
    env: JNIEnv,
    _class: JClass,
    out: jintArray,
) -> jint {
    let mut guard = engine().lock().expect("engine lock poisoned");
    let Some(e) = guard.as_mut() else { return 0 };

    // Rebuild the page layout before composing, exactly as the host preview
    // does: touch/tick mark pages stale, and `frame` renders what changed.
    let _ = e.app.frame(&e.fonts, &e.info);
    let now = e.now;
    e.app.compose(&mut e.canvas, &e.fonts, &e.info, &e.clock_text, now);

    let len = (e.w * e.h) as usize;
    let data = &e.canvas.data;
    if data.len() < len * 4 {
        return 0;
    }
    // Fill the buffer kept on the engine in place, with no per-frame
    // allocation, then hand it to Java in a single array copy.
    let pixels = &mut e.pixels;
    for (p, px) in pixels.iter_mut().zip(data.chunks_exact(4)) {
        let r = px[0] as i32;
        let g = px[1] as i32;
        let b = px[2] as i32;
        let a = px[3] as i32;
        *p = (a << 24) | (r << 16) | (g << 8) | b;
    }
    let array = unsafe { JIntArray::from_raw(out) };
    if env.set_int_array_region(&array, 0, pixels).is_err() {
        return 0;
    }
    len as jint
}

/// Report the logical size the UI is laid out at, packed as (w << 16) | h.
#[no_mangle]
pub extern "system" fn Java_com_skyward_demo_Native_nativeSize(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    match engine().lock().expect("engine lock poisoned").as_ref() {
        Some(e) => (((e.w & 0xffff) << 16) | (e.h & 0xffff)) as jint,
        None => 0,
    }
}
