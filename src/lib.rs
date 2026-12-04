//! mchr_hook v0.4: pembatas FPS + render-distance ramp untuk Minecraft Bedrock Android (arm64).
//!
//! Cara kerja: GOT hook pada `eglSwapBuffers`. Hook memanggil swap ASLI lebih dulu,
//! lalu tidur sampai deadline frame berikutnya, sehingga loop render game melambat
//! dan GPU/CPU benar-benar menganggur (hemat daya dan suhu).
//!
//! Render-distance ramp: pointer vtable `LevelRendererCamera::setViewArea` dicari di
//! `.data.rel.ro` saat runtime lalu diganti dengan hook. Hook hanya MENURUNKAN nilai
//! permintaan view distance per frame selama masa transisi, lalu menaikkannya sedikit
//! demi sedikit sampai nilai asli dari game. Nilai setelan game tidak pernah diubah
//! dan tidak pernah dilampaui; saat hook dimatikan, frame berikutnya langsung memakai
//! nilai asli. Ramp berhenti menaik saat baterai panas/lemah atau FPS aktual rendah.
//!
//! Auto-start (v0.3): begitu library di-load (constructor `.init_array`, `JNI_OnLoad`,
//! atau `mchr_start()`), ENABLED menjadi true dan thread "mchr-search" mencari
//! `libminecraftpe.so` di /proc/self/maps, mencoba lagi sampai library game muncul.
//! Tidak perlu kelas Java `MCHookActivity`. Jika config JSON tidak ditemukan atau
//! tidak terbaca, setelan default dipakai (FPS 60, tanpa LOD/adaptif).
//!
//! Keamanan:
//!  - Slot GOT (offset 0x13fec0b8 untuk libminecraftpe.so 1.26.66.1) divalidasi:
//!    harus berada di pemetaan milik modul itu DAN isinya harus sama dengan alamat
//!    `eglSwapBuffers` asli dari libEGL. Jika tidak (versi game berbeda), hook DITOLAK.
//!  - Proteksi halaman dikembalikan persis seperti semula (bukan RX).
//!  - Jalur hook tanpa alokasi, tanpa I/O, tanpa lock. Baterai/suhu/config dibaca
//!    di thread latar belakang.
//!
//! Tidak ada di build ini: skala resolusi dan HUD (nilainya hanya disimpan).

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::fs;
use std::os::raw::{c_char, c_float, c_int};
use std::path::Path;
use std::ptr;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU64, AtomicUsize};
use std::sync::Mutex;
use std::time::Duration;

// =============================================================================
// Log (logcat, tag "MCHR")
// =============================================================================

const LOG_INFO: c_int = 4;
const LOG_WARN: c_int = 5;
const LOG_ERROR: c_int = 6;

#[cfg(target_os = "android")]
#[link(name = "log")]
extern "C" {
    fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

/// Pesan dikirim apa adanya (bukan sebagai format string).
fn log(prio: c_int, msg: &str) {
    #[cfg(target_os = "android")]
    {
        let clean: String = msg.chars().filter(|c| *c != '\0').collect();
        if let Ok(c) = std::ffi::CString::new(clean) {
            unsafe {
                __android_log_write(prio, b"MCHR\0".as_ptr() as *const c_char, c.as_ptr());
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        eprintln!("[MCHR:{}] {}", prio, msg);
    }
}

// =============================================================================
// Konstanta target
// =============================================================================

type EGLDisplay = *mut c_void;
type EGLSurface = *mut c_void;
type EGLBoolean = c_int;
type EglSwapBuffers = unsafe extern "C" fn(EGLDisplay, EGLSurface) -> EGLBoolean;
const EGL_FALSE: EGLBoolean = 0;

/// Offset slot GOT eglSwapBuffers dari base libminecraftpe.so 1.26.66.1
/// (build-id e96ddd68541814923c35460f8b99f27a66c51232).
const EGL_SWAP_BUFFERS_GOT_OFFSET: usize = 0x13fec0b8;
const LIB_NAME: &str = "libminecraftpe.so";

/// Offset `LevelRendererCamera::setViewArea` (implementasi dasar yang dipakai
/// LevelRendererCamera, LevelRendererCameraListeners, dan LevelRendererPlayer).
const SET_VIEW_AREA_OFFSET: usize = 0xb7b074c;
/// Rentang `.data.rel.ro` (VA) tempat pointer vtable dicari saat runtime.
const DATA_REL_RO_START: usize = 0x1368b520;
const DATA_REL_RO_END: usize = 0x13f958f8;
/// Minimal slot vtable yang harus ditemukan: LRC, Listeners, Player.
const RAMP_MIN_SLOTS: usize = 3;
/// Offset field permintaan view distance (blok) di LevelRenderPreRenderUpdateParameters.
const PARAMS_VIEW_DISTANCE_OFFSET: usize = 0x2c;
/// Offset field jarak view area saat ini (blok) di LevelRendererCamera.
const VIEW_AREA_DISTANCE_OFFSET: usize = 0x598;
/// Kenaikan maksimum per langkah ramp (blok).
const RAMP_STEP_MAX: i32 = 16;

/// Label versi library, berakhiran NUL (siap untuk NewStringUTF / C):
/// "mchr_hook v<versi Cargo.toml> Rust".
const VERSION_LABEL: &str = concat!("mchr_hook v", env!("CARGO_PKG_VERSION"), " Rust\0");

/// Label tanpa NUL penutup, untuk log dan tes.
fn version_text() -> &'static str {
    &VERSION_LABEL[..VERSION_LABEL.len() - 1]
}

/// Lantai FPS saat throttle adaptif aktif.
const THROTTLE_FLOOR_FPS: u64 = 24;
const MAX_FPS: u64 = 240;

// =============================================================================
// LOD (di build ini hanya memilih target FPS)
// =============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i32)]
pub enum LodLevel {
    Ultra = 0,
    High = 1,
    Medium = 2,
    Low = 3,
}

impl LodLevel {
    pub fn from_i32(v: i32) -> Self {
        match v {
            0 => LodLevel::Ultra,
            1 => LodLevel::High,
            2 => LodLevel::Medium,
            _ => LodLevel::Low,
        }
    }
    pub fn fps_target(self) -> u64 {
        match self {
            LodLevel::Ultra => 60,
            LodLevel::High => 45,
            LodLevel::Medium => 30,
            LodLevel::Low => 20,
        }
    }
    /// Nama berakhiran NUL (siap untuk NewStringUTF).
    fn name_nul(self) -> &'static [u8] {
        match self {
            LodLevel::Ultra => b"Ultra\0",
            LodLevel::High => b"High\0",
            LodLevel::Medium => b"Medium\0",
            LodLevel::Low => b"Low\0",
        }
    }
}

// =============================================================================
// State global (semua atomik, tanpa static mut)
// =============================================================================

static ENABLED: AtomicBool = AtomicBool::new(false);
static HOOKED: AtomicBool = AtomicBool::new(false);
static LOD_ENABLED: AtomicBool = AtomicBool::new(false);
static ADAPTIVE_FPS: AtomicBool = AtomicBool::new(false);
static SCALE_WARNED: AtomicBool = AtomicBool::new(false);

static FRAME_COUNT: AtomicU64 = AtomicU64::new(0);
static PACED_COUNT: AtomicU64 = AtomicU64::new(0);
static NEXT_DEADLINE: AtomicU64 = AtomicU64::new(0);

static FPS_LIMIT: AtomicU64 = AtomicU64::new(60);
static LOD_LEVEL: AtomicI32 = AtomicI32::new(LodLevel::Medium as i32);
static BAT_MIN: AtomicI32 = AtomicI32::new(30);
static TEMP_MAX: AtomicI32 = AtomicI32::new(42);
static RES_SCALE: AtomicI32 = AtomicI32::new(75);
static SURFACE_W: AtomicI32 = AtomicI32::new(0);
static SURFACE_H: AtomicI32 = AtomicI32::new(0);

// Cache sensor (diisi thread latar belakang atau setBatteryInfo dari Java).
const TEMP_UNKNOWN: i32 = i32::MIN;
static BAT_PCT: AtomicI32 = AtomicI32::new(-1);
static BAT_TEMP_C: AtomicI32 = AtomicI32::new(TEMP_UNKNOWN);
/// 0 tidak diketahui, 1 mengisi, 2 tidak mengisi (baterai terpakai), 3 penuh/tersambung daya.
static BAT_STATUS: AtomicI32 = AtomicI32::new(0);
static EXT_BAT_NS: AtomicU64 = AtomicU64::new(0);

static ORIGINAL_SWAP: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static HOOK_GOT_ADDR: AtomicUsize = AtomicUsize::new(0);
static BG_GEN: AtomicU64 = AtomicU64::new(0);

// Render-distance ramp
static RENDER_RAMP_ENABLED: AtomicBool = AtomicBool::new(true);
static RAMP_START_PCT: AtomicI32 = AtomicI32::new(50);
static RAMP_STEP_MS: AtomicU64 = AtomicU64::new(2000);
/// Alamat asli `setViewArea` (base + offset). Tidak pernah dikosongkan setelah valid.
static RAMP_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static RAMP_SLOT_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Permintaan view distance terakhir dari game (0 = belum ada).
static RAMP_REQ: AtomicI32 = AtomicI32::new(0);
/// Batas view distance yang sedang dipakai (0 = ramp tidak aktif).
static RAMP_LIMIT: AtomicI32 = AtomicI32::new(0);
/// Waktu langkah berikutnya boleh naik. 0 = belum diinisialisasi.
static RAMP_LAST_STEP_MS: AtomicU64 = AtomicU64::new(0);
/// 0 = lancar, 1 = jeda termal/baterai, 2 = jeda FPS.
static RAMP_PAUSE: AtomicI32 = AtomicI32::new(0);
/// Pengukuran FPS aktual dari delta FRAME_COUNT (diisi thread latar belakang).
static RAMP_FPS_FRAMES: AtomicU64 = AtomicU64::new(0);
static RAMP_FPS_MS: AtomicU64 = AtomicU64::new(0);
static RAMP_FPS_MEASURED: AtomicI32 = AtomicI32::new(0);
/// Slot vtable yang sudah dipasangi hook (untuk stopHook).
static PATCHED_SLOTS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

// Auto-start / pencarian libminecraftpe.so
static AUTO_STARTED: AtomicBool = AtomicBool::new(false);
static SEARCHING: AtomicBool = AtomicBool::new(false);
static SEARCH_GEN: AtomicU64 = AtomicU64::new(0);
static CONFIG_WARNED: AtomicBool = AtomicBool::new(false);
static INSTALL_LOCK: Mutex<()> = Mutex::new(());

// =============================================================================
// Waktu & pacing
// =============================================================================

fn now_nanos() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

fn now_millis() -> u64 {
    now_nanos() / 1_000_000
}

/// Rencana pacing murni: kembalikan (tidur_sampai, deadline_berikutnya).
/// `next == 0` berarti belum ada deadline. Frame terlambat > 2 interval
/// (stall, loading, kembali dari background) mereset deadline, tidak dikejar.
fn plan_pace(now: u64, next: u64, interval: u64) -> (Option<u64>, u64) {
    if next == 0 || now > next.saturating_add(interval.saturating_mul(2)) {
        (None, now.saturating_add(interval))
    } else if now < next {
        (Some(next), next.saturating_add(interval))
    } else {
        (None, next.saturating_add(interval))
    }
}

fn sleep_until(deadline_ns: u64) {
    let ts = libc::timespec {
        tv_sec: (deadline_ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (deadline_ns % 1_000_000_000) as libc::c_long,
    };
    loop {
        let r = unsafe {
            libc::clock_nanosleep(libc::CLOCK_MONOTONIC, libc::TIMER_ABSTIME, &ts, ptr::null_mut())
        };
        if r != libc::EINTR {
            break;
        }
    }
}

fn pace(fps: u64) {
    let interval = 1_000_000_000u64 / fps;
    let (sleep, next) = plan_pace(now_nanos(), NEXT_DEADLINE.load(Relaxed), interval);
    if let Some(t) = sleep {
        sleep_until(t);
        PACED_COUNT.fetch_add(1, Relaxed);
    }
    NEXT_DEADLINE.store(next, Relaxed);
}

// =============================================================================
// FPS efektif
// =============================================================================

/// Turunkan target (2/3, tidak di bawah lantai). 0 (tanpa batas) menjadi 30.
fn throttled(fps: u64) -> u64 {
    if fps == 0 {
        30
    } else {
        fps.min(((fps * 2) / 3).max(THROTTLE_FLOOR_FPS))
    }
}

/// Murni: tentukan FPS dari target dasar dan kondisi throttle. 0 = tanpa batas.
fn fps_from(base: u64, adaptive: bool, throttle_now: bool) -> u64 {
    let base = base.min(MAX_FPS);
    if adaptive && throttle_now {
        throttled(base)
    } else {
        base
    }
}

fn throttle_condition() -> bool {
    let bat = BAT_PCT.load(Relaxed);
    let temp = BAT_TEMP_C.load(Relaxed);
    let status = BAT_STATUS.load(Relaxed);
    let bat_low = bat >= 0 && bat < BAT_MIN.load(Relaxed) && status == 2;
    let hot = temp != TEMP_UNKNOWN && temp > TEMP_MAX.load(Relaxed);
    bat_low || hot
}

fn compute_effective_fps() -> u64 {
    let base = if LOD_ENABLED.load(Relaxed) {
        LodLevel::from_i32(LOD_LEVEL.load(Relaxed)).fps_target()
    } else {
        FPS_LIMIT.load(Relaxed)
    };
    fps_from(base, ADAPTIVE_FPS.load(Relaxed), throttle_condition())
}

// =============================================================================
// Config JSON
// =============================================================================

#[derive(Default, Debug, PartialEq)]
struct Config {
    enabled: Option<bool>,
    lod_level: Option<i32>,
    lod_enabled: Option<bool>,
    resolution_scale: Option<f32>,
    fps_limit: Option<u64>,
    adaptive: Option<bool>,
    bat_min: Option<i32>,
    temp_max: Option<i32>,
    render_ramp: Option<bool>,
    ramp_start_pct: Option<i32>,
    ramp_step_ms: Option<u64>,
}

/// Folder tempat library ini sendiri berada (config boleh diletakkan di sebelahnya).
fn lib_dir() -> Option<String> {
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(lib_dir as *const () as *const c_void, &mut info) == 0
            || info.dli_fname.is_null()
        {
            return None;
        }
        let p = std::ffi::CStr::from_ptr(info.dli_fname).to_str().ok()?;
        Path::new(p).parent().map(|d| d.to_string_lossy().into_owned())
    }
}

/// Nama paket proses dari /proc/self/cmdline ("com.x.y" atau "com.x.y:suffix").
/// Hanya karakter aman (tanpa "/" atau "..") agar bisa dipakai membentuk path.
fn parse_package(cmdline: &[u8]) -> Option<String> {
    let end = cmdline.iter().position(|b| *b == 0).unwrap_or(cmdline.len());
    let s = std::str::from_utf8(&cmdline[..end]).ok()?;
    let pkg = s.split(':').next()?;
    let ok = !pkg.is_empty()
        && !pkg.starts_with('.')
        && !pkg.contains("..")
        && pkg.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
    ok.then(|| pkg.to_string())
}

fn config_dirs() -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    if let Some(d) = lib_dir() {
        dirs.push(d);
    }
    if let Some(pkg) = fs::read("/proc/self/cmdline").ok().and_then(|c| parse_package(&c)) {
        for base in ["/sdcard/Android/data", "/storage/emulated/0/Android/data"] {
            dirs.push(format!("{}/{}/files", base, pkg));
            dirs.push(format!("{}/{}/files/config", base, pkg));
            dirs.push(format!("{}/{}", base, pkg));
        }
        dirs.push(format!("/data/data/{}/files", pkg));
        dirs.push(format!("/data/data/{}/files/config", pkg));
    }
    // Fallback generik (tanpa hardcode nama paket)
    for d in [
        "/data/local/tmp",
        "/sdcard/Android/data",
        "/storage/emulated/0/Android/data",
        "/data/data",
    ] {
        dirs.push(d.to_string());
    }
    dirs
}

fn find_config_path() -> Option<String> {
    if let Ok(p) = std::env::var("MCHR_CONFIG_PATH") {
        if Path::new(&p).exists() {
            return Some(p);
        }
    }

    // 1. Folder yang sama dengan .so (langsung)
    // 2. Folder config di sebelah .so: <dir>/config/config.json
    // 3. Folder config di sebelah .so: <dir>/config/mchr_config.json
    if let Some(lib) = lib_dir() {
        for sub in ["", "config"] {
            for name in ["config.json", "mchr_config.json"] {
                let p = if sub.is_empty() {
                    format!("{}/{}", lib, name)
                } else {
                    format!("{}/{}/{}", lib, sub, name)
                };
                if Path::new(&p).exists() {
                    return Some(p);
                }
            }
        }
    }

    // 4. Candidate folder lain (fallback)
    for dir in config_dirs() {
        for name in ["config.json", "mchr_config.json"] {
            let p = format!("{}/{}", dir, name);
            if Path::new(&p).exists() {
                return Some(p);
            }
        }
    }
    None
}

/// Ambil token mentah untuk `key` (string tanpa tanda kutip, angka, atau true/false).
fn json_raw<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{}\"", key);
    for (i, _) in text.match_indices(&pat) {
        let rest = text[i + pat.len()..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else { continue };
        let rest = rest.trim_start();
        if let Some(s) = rest.strip_prefix('"') {
            let end = s.find('"')?;
            return Some(&s[..end]);
        }
        let end = rest
            .find(|c: char| c == ',' || c == '}' || c == ']' || c.is_whitespace())
            .unwrap_or(rest.len());
        let tok = &rest[..end];
        return if tok.is_empty() { None } else { Some(tok) };
    }
    None
}

fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

fn parse_config(text: &str) -> Config {
    let b = |k: &str| json_raw(text, k).and_then(parse_bool);
    Config {
        enabled: b("enabled"),
        lod_level: json_raw(text, "lod_level")
            .and_then(|v| v.parse::<i32>().ok())
            .map(|v| v.clamp(0, 3)),
        lod_enabled: b("lod_enabled"),
        resolution_scale: json_raw(text, "resolution_scale")
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.25, 1.0)),
        fps_limit: json_raw(text, "fps_limit")
            .and_then(|v| v.parse::<u64>().ok())
            .map(|v| v.min(MAX_FPS)),
        adaptive: b("adaptive"),
        bat_min: json_raw(text, "battery_min")
            .and_then(|v| v.parse::<i32>().ok())
            .map(|v| v.clamp(1, 100)),
        temp_max: json_raw(text, "temp_max")
            .and_then(|v| v.parse::<i32>().ok())
            .map(|v| v.clamp(20, 80)),
        render_ramp: b("render_ramp"),
        ramp_start_pct: json_raw(text, "ramp_start_pct")
            .and_then(|v| v.parse::<i32>().ok())
            .map(|v| v.clamp(10, 100)),
        ramp_step_ms: json_raw(text, "ramp_step_ms")
            .and_then(|v| v.parse::<u64>().ok())
            .map(|v| v.clamp(1_000, 30_000)),
    }
}

/// Hanya kunci yang ADA di file yang diterapkan (tidak menimpa setelan JNI dengan default).
fn apply_config(c: &Config) {
    if let Some(v) = c.enabled {
        ENABLED.store(v, Relaxed);
    }
    if let Some(v) = c.lod_level {
        LOD_LEVEL.store(v, Relaxed);
    }
    if let Some(v) = c.lod_enabled {
        LOD_ENABLED.store(v, Relaxed);
    }
    if let Some(v) = c.resolution_scale {
        RES_SCALE.store((v * 100.0) as i32, Relaxed);
    }
    if let Some(v) = c.fps_limit {
        FPS_LIMIT.store(v, Relaxed);
    }
    if let Some(v) = c.adaptive {
        ADAPTIVE_FPS.store(v, Relaxed);
    }
    if let Some(v) = c.bat_min {
        BAT_MIN.store(v, Relaxed);
    }
    if let Some(v) = c.temp_max {
        TEMP_MAX.store(v, Relaxed);
    }
    if let Some(v) = c.render_ramp {
        RENDER_RAMP_ENABLED.store(v, Relaxed);
    }
    if let Some(v) = c.ramp_start_pct {
        RAMP_START_PCT.store(v, Relaxed);
    }
    if let Some(v) = c.ramp_step_ms {
        RAMP_STEP_MS.store(v, Relaxed);
    }
}

fn fnv1a(data: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Baca file config; terapkan hanya jika isinya berubah sejak pembacaan terakhir.
/// Config hilang / tidak terbaca / tidak berisi kunci dikenal: setelan yang sedang
/// berlaku (default) dibiarkan. Peringatan dicatat sekali saja.
fn poll_config(last_hash: &mut u64) {
    let Some(path) = find_config_path() else {
        if !CONFIG_WARNED.swap(true, Relaxed) {
            log(LOG_INFO, "config JSON tidak ditemukan; memakai setelan default");
        }
        return;
    };
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            if !CONFIG_WARNED.swap(true, Relaxed) {
                log(
                    LOG_WARN,
                    &format!("config {} tidak terbaca ({}); memakai setelan default", path, e),
                );
            }
            return;
        }
    };
    CONFIG_WARNED.store(false, Relaxed);
    let h = fnv1a(text.as_bytes());
    if h == *last_hash {
        return;
    }
    *last_hash = h;
    apply_config(&parse_config(&text));
    log(LOG_INFO, &format!("config JSON diterapkan dari {}", path));
}

// =============================================================================
// Sensor baterai / suhu (sysfs, hanya dari thread latar belakang)
// =============================================================================

const POWER_DIRS: [&str; 3] = ["battery", "Battery", "batt"];

fn read_trim(path: &str) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// "Discharging" mengandung "charg"; urutan pengecekan penting.
fn parse_status(s: &str) -> i32 {
    let s = s.to_lowercase();
    if s.contains("not charg") {
        3
    } else if s.contains("discharg") {
        2
    } else if s.contains("full") {
        3
    } else if s.contains("charg") {
        1
    } else {
        0
    }
}

/// BatteryManager: 2 mengisi, 3 tidak mengisi, 4 tidak mengisi (tersambung), 5 penuh.
fn map_android_status(s: i32) -> i32 {
    match s {
        2 => 1,
        3 => 2,
        4 | 5 => 3,
        _ => 0,
    }
}

fn read_battery_percent() -> Option<i32> {
    for d in POWER_DIRS {
        let p = format!("/sys/class/power_supply/{}/capacity", d);
        if let Some(v) = read_trim(&p).and_then(|s| s.parse::<i32>().ok()) {
            return Some(v.clamp(0, 100));
        }
    }
    None
}

fn read_battery_status() -> Option<i32> {
    for d in POWER_DIRS {
        let p = format!("/sys/class/power_supply/{}/status", d);
        if let Some(s) = read_trim(&p) {
            return Some(parse_status(&s));
        }
    }
    None
}

/// Suhu baterai (derajat C). Cadangan: zona termal bernama baterai/skin saja,
/// bukan maksimum semua zona (zona CPU/GPU hampir selalu > 42 C).
fn read_temp_c() -> Option<i32> {
    for d in POWER_DIRS {
        let p = format!("/sys/class/power_supply/{}/temp", d);
        if let Some(v) = read_trim(&p).and_then(|s| s.parse::<i32>().ok()) {
            let c = v / 10; // satuan 0,1 C
            if (0..=100).contains(&c) {
                return Some(c);
            }
        }
    }
    let mut best: Option<i32> = None;
    if let Ok(rd) = fs::read_dir("/sys/class/thermal") {
        for e in rd.flatten() {
            let dir = e.path();
            let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.starts_with("thermal_zone") {
                continue;
            }
            let ty = read_trim(&format!("{}/type", dir.display()))
                .unwrap_or_default()
                .to_lowercase();
            if !(ty.contains("batt") || ty.contains("skin")) {
                continue;
            }
            if let Some(v) =
                read_trim(&format!("{}/temp", dir.display())).and_then(|s| s.parse::<i32>().ok())
            {
                let c = if v.abs() >= 1000 { v / 1000 } else { v };
                if (0..=100).contains(&c) {
                    best = Some(best.map_or(c, |b| b.max(c)));
                }
            }
        }
    }
    best
}

fn refresh_sysinfo() {
    // Jika Java baru saja memberi data lewat setBatteryInfo (< 30 dtk), pakai itu.
    let ext = EXT_BAT_NS.load(Relaxed);
    if ext != 0 && now_nanos().saturating_sub(ext) < 30_000_000_000 {
        return;
    }
    if let Some(v) = read_battery_percent() {
        BAT_PCT.store(v, Relaxed);
    }
    if let Some(v) = read_temp_c() {
        BAT_TEMP_C.store(v, Relaxed);
    }
    if let Some(v) = read_battery_status() {
        BAT_STATUS.store(v, Relaxed);
    }
}

// =============================================================================
// Thread latar belakang: config (2 dtk), sensor (5 dtk), statistik (10 dtk)
// =============================================================================

fn start_background() {
    let gen = BG_GEN.fetch_add(1, AcqRel) + 1;
    let res = std::thread::Builder::new().name("mchr-bg".into()).spawn(move || {
        let mut last_hash = 0u64;
        let mut tick = 0u64;
        while BG_GEN.load(Acquire) == gen {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if tick % 2 == 0 {
                    poll_config(&mut last_hash);
                }
                if tick % 5 == 0 {
                    refresh_sysinfo();
                }
                ramp_tick();
                if tick % 10 == 0 && tick > 0 {
                    log(
                        LOG_INFO,
                        &format!(
                            "stats frames={} paced={} fps_target={} ramp={}/{} slots={} pause={}",
                            FRAME_COUNT.load(Relaxed),
                            PACED_COUNT.load(Relaxed),
                            compute_effective_fps(),
                            RAMP_LIMIT.load(Relaxed),
                            RAMP_REQ.load(Relaxed),
                            RAMP_SLOT_COUNT.load(Relaxed),
                            RAMP_PAUSE.load(Relaxed)
                        ),
                    );
                }
            }));
            std::thread::sleep(Duration::from_secs(1));
            tick += 1;
        }
    });
    if res.is_err() {
        log(LOG_WARN, "gagal memulai thread latar belakang (config/sensor tidak dipoll)");
    }
}

fn stop_background() {
    BG_GEN.fetch_add(1, AcqRel);
}

// =============================================================================
// /proc/self/maps
// =============================================================================

#[derive(Debug, Clone, PartialEq)]
struct Mapping {
    start: usize,
    end: usize,
    perms: String,
    path: String,
}

fn parse_maps_line(line: &str) -> Option<Mapping> {
    let mut it = line.split_whitespace();
    let range = it.next()?;
    let perms = it.next()?;
    let _offset = it.next()?;
    let _dev = it.next()?;
    let _inode = it.next()?;
    let path = it.collect::<Vec<_>>().join(" ");
    let (s, e) = range.split_once('-')?;
    Some(Mapping {
        start: usize::from_str_radix(s, 16).ok()?,
        end: usize::from_str_radix(e, 16).ok()?,
        perms: perms.to_string(),
        path,
    })
}

fn read_maps() -> Option<Vec<Mapping>> {
    let text = fs::read_to_string("/proc/self/maps").ok()?;
    Some(text.lines().filter_map(parse_maps_line).collect())
}

/// Nama berkas (komponen terakhir path) harus sama persis; juga cocok untuk
/// ".../base.apk!/lib/arm64-v8a/libminecraftpe.so".
fn path_matches(path: &str, name: &str) -> bool {
    path.rsplit('/').next() == Some(name)
}

fn find_module_base(maps: &[Mapping], name: &str) -> Option<usize> {
    maps.iter().filter(|m| path_matches(&m.path, name)).map(|m| m.start).min()
}

fn perms_to_prot(perms: &str) -> c_int {
    let mut p = libc::PROT_NONE;
    let b = perms.as_bytes();
    if b.first() == Some(&b'r') {
        p |= libc::PROT_READ;
    }
    if b.get(1) == Some(&b'w') {
        p |= libc::PROT_WRITE;
    }
    if b.get(2) == Some(&b'x') {
        p |= libc::PROT_EXEC;
    }
    p
}

// =============================================================================
// Pemasangan / pelepasan GOT hook
// =============================================================================

unsafe fn resolve_real_egl_swap_buffers() -> usize {
    let name = b"eglSwapBuffers\0".as_ptr() as *const c_char;
    let lib = b"libEGL.so\0".as_ptr() as *const c_char;
    let h = libc::dlopen(lib, libc::RTLD_NOW);
    if !h.is_null() {
        let p = libc::dlsym(h, name);
        if !p.is_null() {
            return p as usize;
        }
    }
    libc::dlsym(libc::RTLD_DEFAULT, name) as usize
}

/// Tulis satu pointer ke slot GOT lalu pulihkan proteksi halaman seperti aslinya.
unsafe fn write_got(got_addr: usize, perms: &str, value: usize) -> Result<(), String> {
    let ps = libc::sysconf(libc::_SC_PAGESIZE);
    let page = if ps > 0 { ps as usize } else { 4096 };
    let start = got_addr & !(page - 1);
    let orig_prot = perms_to_prot(perms);
    let writable = orig_prot & libc::PROT_WRITE != 0;
    if !writable
        && libc::mprotect(start as *mut c_void, page, orig_prot | libc::PROT_WRITE) != 0
    {
        return Err(format!("mprotect RW gagal ({})", std::io::Error::last_os_error()));
    }
    ptr::write_volatile(got_addr as *mut usize, value);
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    if !writable && libc::mprotect(start as *mut c_void, page, orig_prot) != 0 {
        log(LOG_WARN, "mprotect pemulihan proteksi gagal (hook tetap terpasang)");
    }
    Ok(())
}

fn hook_addr() -> usize {
    hooked_egl_swap_buffers as *const () as usize
}

/// `NotLoaded`: libminecraftpe.so belum ada di pemetaan (cukup dicoba lagi nanti).
/// `Failed`: validasi gagal (versi game berbeda, mprotect gagal, dst).
#[derive(Debug)]
enum InstallError {
    NotLoaded,
    Failed(String),
}

impl From<&str> for InstallError {
    fn from(s: &str) -> Self {
        InstallError::Failed(s.to_string())
    }
}

impl From<String> for InstallError {
    fn from(s: String) -> Self {
        InstallError::Failed(s)
    }
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstallError::NotLoaded => f.write_str("libminecraftpe.so tidak ditemukan di /proc/self/maps"),
            InstallError::Failed(e) => f.write_str(e),
        }
    }
}

unsafe fn install_hook() -> Result<(), InstallError> {
    let maps = read_maps().ok_or("gagal membaca /proc/self/maps")?;
    let base = find_module_base(&maps, LIB_NAME).ok_or(InstallError::NotLoaded)?;
    let got_addr = base
        .checked_add(EGL_SWAP_BUFFERS_GOT_OFFSET)
        .ok_or("alamat GOT meluap")?;
    if got_addr % std::mem::align_of::<usize>() != 0 {
        return Err("alamat GOT tidak sejajar".into());
    }
    let m = maps
        .iter()
        .find(|m| got_addr >= m.start && got_addr + 8 <= m.end)
        .ok_or("slot GOT di luar pemetaan mana pun (versi game berbeda?)")?;
    if !path_matches(&m.path, LIB_NAME) {
        return Err("slot GOT bukan milik libminecraftpe.so (versi game berbeda?)".into());
    }
    if !m.perms.starts_with('r') {
        return Err("slot GOT tidak terbaca".into());
    }

    let real = resolve_real_egl_swap_buffers();
    if real == 0 {
        return Err("eglSwapBuffers asli tidak ditemukan".into());
    }
    let current = ptr::read_volatile(got_addr as *const usize);
    if current == hook_addr() {
        if ORIGINAL_SWAP.load(Acquire).is_null() {
            return Err("slot sudah berisi hook tetapi pointer asli hilang".into());
        }
        HOOK_GOT_ADDR.store(got_addr, Release);
        install_render_ramp_logged(base, &maps);
        return Ok(()); // sudah terpasang
    }
    if current != real {
        return Err(format!(
            "slot GOT tidak cocok: isi={:#x} asli={:#x} (versi game berbeda?)",
            current, real
        )
        .into());
    }

    // Simpan pointer asli satu kali saja; tidak pernah ditimpa dengan alamat hook.
    let _ = ORIGINAL_SWAP.compare_exchange(
        ptr::null_mut(),
        real as *mut c_void,
        AcqRel,
        Acquire,
    );
    write_got(got_addr, &m.perms, hook_addr())?;
    HOOK_GOT_ADDR.store(got_addr, Release);
    install_render_ramp_logged(base, &maps);
    Ok(())
}

/// Ramp bersifat opsional: bila tidak cocok, pembatas FPS tetap dipasang.
unsafe fn install_render_ramp_logged(base: usize, maps: &[Mapping]) {
    if let Err(e) = install_render_ramp(base, maps) {
        reset_ramp_state();
        RAMP_SLOT_COUNT.store(0, Relaxed);
        log(
            LOG_WARN,
            &format!("render ramp tidak aktif (pembatas FPS tetap jalan): {}", e),
        );
    }
}

/// Pasang hook (aman dipanggil berulang dan dari banyak thread).
fn try_install() -> Result<(), InstallError> {
    let _g = INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if HOOKED.load(Acquire) && HOOK_GOT_ADDR.load(Acquire) != 0 {
        return Ok(());
    }
    let result = std::panic::catch_unwind(|| unsafe { install_hook() })
        .unwrap_or_else(|_| Err(InstallError::Failed("panic saat memasang hook".to_string())));
    match result {
        Ok(()) => {
            HOOKED.store(true, Release);
            NEXT_DEADLINE.store(0, Relaxed);
            start_background();
            log(LOG_INFO, "hook terpasang (eglSwapBuffers)");
            Ok(())
        }
        Err(e) => {
            HOOKED.store(false, Release); // izinkan percobaan ulang
            Err(e)
        }
    }
}

// =============================================================================
// Pencarian libminecraftpe.so + auto-start
// =============================================================================

/// Percobaan cepat (250 ms) untuk 10 detik pertama, sesudahnya tiap 1 detik.
const SEARCH_FAST_TRIES: u32 = 40;
/// Total percobaan (~16 menit) sebelum menyerah bila library game tidak pernah muncul.
const SEARCH_MAX_TRIES: u32 = 1000;
/// Kegagalan validasi (bukan "belum ter-load") sebelum menyerah (~10 detik).
const SEARCH_MAX_FAILS: u32 = 40;

fn search_loop(gen: u64) {
    // Terapkan config lebih dulu (bila ada) supaya "enabled"/FPS sudah benar sejak awal.
    let mut last_hash = 0u64;
    poll_config(&mut last_hash);

    let mut attempt = 0u32;
    let mut fails = 0u32;
    loop {
        if SEARCH_GEN.load(Acquire) != gen {
            log(LOG_INFO, "pencarian dihentikan");
            return;
        }
        match try_install() {
            Ok(()) => return,
            Err(InstallError::NotLoaded) => {
                if attempt % 20 == 0 {
                    log(LOG_INFO, "menunggu libminecraftpe.so ter-load...");
                }
            }
            Err(InstallError::Failed(e)) => {
                fails += 1;
                if fails == 1 || fails % 10 == 0 {
                    log(
                        LOG_WARN,
                        &format!("pemasangan hook gagal ({}/{}): {}", fails, SEARCH_MAX_FAILS, e),
                    );
                }
                if fails >= SEARCH_MAX_FAILS {
                    log(LOG_ERROR, "pemasangan hook menyerah (versi game tidak cocok?)");
                    return;
                }
            }
        }
        attempt += 1;
        if attempt >= SEARCH_MAX_TRIES {
            log(LOG_WARN, "libminecraftpe.so tidak pernah muncul; pencarian berhenti");
            return;
        }
        let ms = if attempt < SEARCH_FAST_TRIES { 250 } else { 1000 };
        std::thread::sleep(Duration::from_millis(ms));
    }
}

fn start_search() {
    if SEARCHING.swap(true, AcqRel) {
        return;
    }
    let gen = SEARCH_GEN.load(Acquire);
    let res = std::thread::Builder::new().name("mchr-search".into()).spawn(move || {
        let _ = std::panic::catch_unwind(|| search_loop(gen));
        SEARCHING.store(false, Release);
    });
    if res.is_err() {
        SEARCHING.store(false, Release);
        log(LOG_ERROR, "gagal memulai thread pencarian");
    }
}

/// Hanya sekali per proses; pekerjaan berat dilakukan di thread, bukan di constructor.
fn auto_start() {
    if AUTO_STARTED.swap(true, AcqRel) {
        return;
    }
    ENABLED.store(true, Relaxed);
    log(LOG_INFO, &format!("{} auto-start: mencari libminecraftpe.so", version_text()));
    start_search();
}

/// Kembalikan slot GOT ke eglSwapBuffers asli (dipakai stopHook).
unsafe fn uninstall_hook() {
    let got_addr = HOOK_GOT_ADDR.load(Acquire);
    let orig = ORIGINAL_SWAP.load(Acquire);
    if got_addr == 0 || orig.is_null() {
        return;
    }
    let Some(maps) = read_maps() else { return };
    let Some(m) = maps.iter().find(|m| got_addr >= m.start && got_addr + 8 <= m.end) else {
        return;
    };
    if ptr::read_volatile(got_addr as *const usize) != hook_addr() {
        return;
    }
    match write_got(got_addr, &m.perms, orig as usize) {
        Ok(()) => HOOK_GOT_ADDR.store(0, Release),
        Err(e) => log(LOG_ERROR, &format!("gagal memulihkan GOT: {}", e)),
    }
}

// =============================================================================
// Render-distance ramp (hook vtable setViewArea)
// =============================================================================

/// Batas awal ramp: persentase dari permintaan game, dijepit 10..=100%.
fn ramp_initial(req: i32, start_pct: i32) -> i32 {
    if req <= 0 {
        return 0;
    }
    let pct = start_pct.clamp(10, 100) as i64;
    ((req as i64 * pct) / 100).clamp(1, req as i64) as i32
}

/// Langkah kenaikan: 1/8 jarak, minimal 1 dan maksimal 16 blok.
fn ramp_step(req: i32) -> i32 {
    (req / 8).clamp(1, RAMP_STEP_MAX)
}

fn ramp_next(req: i32, limit: i32) -> i32 {
    if req <= 0 {
        return 0;
    }
    if limit >= req {
        return req;
    }
    limit.max(0).saturating_add(ramp_step(req)).min(req)
}

/// Lantai FPS untuk ramp: setengah target, tidak di bawah 15 FPS.
fn ramp_fps_floor(target: u64) -> u64 {
    if target == 0 {
        20
    } else {
        (target / 2).max(15)
    }
}

fn reset_ramp_state() {
    RAMP_LIMIT.store(0, Relaxed);
    RAMP_LAST_STEP_MS.store(0, Relaxed);
    RAMP_PAUSE.store(0, Relaxed);
    RAMP_FPS_MEASURED.store(0, Relaxed);
    RAMP_FPS_FRAMES.store(FRAME_COUNT.load(Relaxed), Relaxed);
    RAMP_FPS_MS.store(now_millis().max(1), Relaxed);
    RAMP_REQ.store(0, Relaxed);
}

/// Pulihkan slot yang sudah terlanjur dipatch (dipakai saat pemasangan gagal).
unsafe fn restore_ramp_slots(slots: &[usize], original: usize, maps: &[Mapping]) {
    let hook = hook_set_view_area as *const () as usize;
    for &slot in slots {
        let Some(m) = maps.iter().find(|m| slot >= m.start && slot + 8 <= m.end) else {
            continue;
        };
        if ptr::read_volatile(slot as *const usize) == hook {
            if let Err(e) = write_got(slot, &m.perms, original) {
                log(LOG_WARN, &format!("gagal memulihkan slot vtable {:#x}: {}", slot, e));
            }
        }
    }
}

/// Pasang hook ke semua slot vtable yang menunjuk implementasi dasar `setViewArea`.
/// Slot ditemukan dengan memindai `.data.rel.ro` saat runtime (relokasi sudah selesai).
unsafe fn install_render_ramp(base: usize, maps: &[Mapping]) -> Result<(), String> {
    if RAMP_ORIGINAL.load(Acquire) != 0 && RAMP_SLOT_COUNT.load(Acquire) > 0 {
        return Ok(()); // sudah terpasang
    }

    let target = base
        .checked_add(SET_VIEW_AREA_OFFSET)
        .ok_or("alamat setViewArea meluap")?;
    let end_target = target.checked_add(8).ok_or("alamat setViewArea meluap")?;
    let Some(tm) = maps.iter().find(|m| target >= m.start && end_target <= m.end) else {
        return Err("setViewArea di luar pemetaan mana pun".into());
    };
    if !path_matches(&tm.path, LIB_NAME) {
        return Err("setViewArea bukan milik libminecraftpe.so".into());
    }
    if !tm.perms.starts_with("r-x") {
        return Err(format!("setViewArea tidak executable ({})", tm.perms));
    }

    // Validasi 8 instruksi pertama; build lain harus ditolak, bukan dipaksa.
    const PROLOG: [u32; 8] = [
        0xb9402c28, // ldr w8, [x1, #0x2c]
        0xb9459809, // ldr w9, [x0, #0x598]
        0x6b09011f, // cmp w8, w9
        0x54000041, // b.ne +8
        0xd65f03c0, // ret
        0x3100053f, // cmn w9, #1
        0xb9059808, // str w8, [x0, #0x598]
        0x1a9f17e1, // cset w1, eq
    ];
    for (i, expected) in PROLOG.iter().enumerate() {
        let got = ptr::read_volatile((target + i * 4) as *const u32);
        if got != *expected {
            return Err(format!(
                "prolog setViewArea +{:#x} tidak cocok: {:#010x} != {:#010x}",
                i * 4,
                got,
                expected
            ));
        }
    }

    let start = base
        .checked_add(DATA_REL_RO_START)
        .ok_or("alamat .data.rel.ro meluap")?;
    let end = base
        .checked_add(DATA_REL_RO_END)
        .ok_or("alamat .data.rel.ro meluap")?;
    if end <= start {
        return Err("rentang .data.rel.ro tidak valid".into());
    }

    // Pastikan seluruh rentang benar-benar termapping dan milik game (hindari SIGSEGV).
    let mut cursor = start;
    for m in maps {
        if m.end <= cursor || m.start >= end {
            continue;
        }
        if m.start > cursor {
            return Err(format!(".data.rel.ro berlubang di {:#x}", cursor));
        }
        if !path_matches(&m.path, LIB_NAME) || !m.perms.starts_with('r') {
            return Err(format!(".data.rel.ro bukan milik game di {:#x}", cursor));
        }
        cursor = m.end.min(end);
        if cursor >= end {
            break;
        }
    }
    if cursor < end {
        return Err(format!(".data.rel.ro tidak termapping sampai {:#x}", end));
    }

    // Cari semua pointer ke setViewArea (LRC, Listeners, Player, dan salinan lain).
    let mut slots = Vec::new();
    let mut addr = start;
    while addr + 8 <= end {
        if ptr::read_volatile(addr as *const usize) == target {
            slots.push(addr);
        }
        addr += 8;
    }
    if slots.len() < RAMP_MIN_SLOTS {
        return Err(format!(
            "hanya {} slot vtable setViewArea ditemukan (butuh minimal {})",
            slots.len(),
            RAMP_MIN_SLOTS
        ));
    }

    // Simpan alamat asli SEBELUM patch pertama, agar hook yang terlanjur dipanggil
    // tetap bisa meneruskan ke implementasi asli.
    RAMP_ORIGINAL.store(target, Release);

    let hook = hook_set_view_area as *const () as usize;
    let mut patched = Vec::with_capacity(slots.len());
    for &slot in &slots {
        let Some(sm) = maps.iter().find(|m| slot >= m.start && slot + 8 <= m.end) else {
            restore_ramp_slots(&patched, target, maps);
            return Err(format!("slot vtable {:#x} di luar pemetaan", slot));
        };
        if !path_matches(&sm.path, LIB_NAME) {
            restore_ramp_slots(&patched, target, maps);
            return Err(format!("slot vtable {:#x} bukan milik game", slot));
        }
        if let Err(e) = write_got(slot, &sm.perms, hook) {
            restore_ramp_slots(&patched, target, maps);
            return Err(e);
        }
        patched.push(slot);
    }

    {
        let mut guard = PATCHED_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        guard.extend_from_slice(&slots);
    }
    RAMP_SLOT_COUNT.store(slots.len(), Release);
    log(
        LOG_INFO,
        &format!(
            "render ramp: {} slot vtable setViewArea dipasang (offset {:#x})",
            slots.len(),
            SET_VIEW_AREA_OFFSET
        ),
    );
    Ok(())
}

/// Lepas hook vtable dan pulihkan jarak asli (dipanggil stopHook).
unsafe fn uninstall_render_ramp() {
    let original = RAMP_ORIGINAL.load(Acquire);
    let Some(maps) = read_maps() else {
        log(LOG_WARN, "gagal membaca maps saat melepas render ramp");
        return;
    };
    let slots: Vec<usize> = {
        let mut guard = PATCHED_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    };
    if original != 0 && !slots.is_empty() {
        restore_ramp_slots(&slots, original, &maps);
    }
    RAMP_SLOT_COUNT.store(0, Release);
    reset_ramp_state();
}

/// Hook `setViewArea(this, params)`: tulis batas ramp sementara ke `params+0x2c`,
/// panggil implementasi asli, lalu kembalikan nilai permintaan game.
unsafe extern "C" fn hook_set_view_area(this: *mut c_void, params: *mut c_void) {
    let original = RAMP_ORIGINAL.load(Acquire);
    if original == 0 {
        return; // belum siap; jangan panggil apa pun
    }
    let orig: unsafe extern "C" fn(*mut c_void, *mut c_void) =
        std::mem::transmute::<usize, unsafe extern "C" fn(*mut c_void, *mut c_void)>(original);

    if !ENABLED.load(Relaxed) || !RENDER_RAMP_ENABLED.load(Relaxed) {
        if RAMP_REQ.swap(0, Relaxed) != 0 {
            RAMP_LIMIT.store(0, Relaxed);
            RAMP_LAST_STEP_MS.store(0, Relaxed);
            RAMP_PAUSE.store(0, Relaxed);
            log(LOG_INFO, "render ramp nonaktif: jarak asli dipulihkan");
        }
        orig(this, params);
        return;
    }
    if params.is_null() {
        orig(this, params);
        return;
    }

    let req_ptr = (params as usize + PARAMS_VIEW_DISTANCE_OFFSET) as *mut i32;
    let req = ptr::read_volatile(req_ptr);
    if req <= 0 {
        orig(this, params);
        return;
    }

    let prev = RAMP_REQ.load(Relaxed);
    let mut limit = RAMP_LIMIT.load(Relaxed);
    if req != prev {
        RAMP_REQ.store(req, Relaxed);
        if prev == 0 {
            limit = ramp_initial(req, RAMP_START_PCT.load(Relaxed));
            RAMP_LIMIT.store(limit, Relaxed);
            RAMP_LAST_STEP_MS.store(now_millis().max(1), Relaxed);
            RAMP_PAUSE.store(0, Relaxed);
            let now_area = if this.is_null() {
                0
            } else {
                ptr::read_volatile(
                    (this as usize + VIEW_AREA_DISTANCE_OFFSET) as *const i32,
                )
            };
            log(
                LOG_INFO,
                &format!(
                    "render ramp mulai: minta={} blok, sekarang={} blok, mulai={} blok ({}%)",
                    req,
                    now_area,
                    limit,
                    RAMP_START_PCT.load(Relaxed).clamp(10, 100)
                ),
            );
        } else {
            // Jangan pernah melebihi permintaan terbaru (mis. user menurunkan setelan).
            if limit <= 0 || limit > req {
                limit = req;
                RAMP_LIMIT.store(limit, Relaxed);
                log(
                    LOG_INFO,
                    &format!("render ramp: permintaan turun ke {} blok, batas disesuaikan", req),
                );
            }
        }
    }

    if limit <= 0 || limit >= req {
        orig(this, params);
        return;
    }

    ptr::write_volatile(req_ptr, limit);
    orig(this, params);
    ptr::write_volatile(req_ptr, req);
}

/// Dipanggil thread latar belakang setiap detik: ukur FPS dan naikkan batas
/// perlahan selama tidak panas dan FPS masih sehat.
fn ramp_tick() {
    let now = now_millis();
    let frames = FRAME_COUNT.load(Relaxed);
    let last_ms = RAMP_FPS_MS.swap(now, Relaxed);
    let last_frames = RAMP_FPS_FRAMES.swap(frames, Relaxed);
    let dt = now.saturating_sub(last_ms);
    if last_ms != 0 && dt >= 250 {
        let fps = frames.saturating_sub(last_frames).saturating_mul(1000) / dt;
        RAMP_FPS_MEASURED.store(fps.min(i32::MAX as u64) as i32, Relaxed);
    }

    if !ENABLED.load(Relaxed) || !RENDER_RAMP_ENABLED.load(Relaxed) {
        if RAMP_REQ.load(Relaxed) != 0 || RAMP_LIMIT.load(Relaxed) != 0 {
            reset_ramp_state();
        }
        return;
    }

    let req = RAMP_REQ.load(Relaxed);
    let mut limit = RAMP_LIMIT.load(Relaxed);
    if req <= 0 || limit <= 0 || limit >= req {
        return; // belum mulai atau sudah mencapai jarak asli
    }

    let last = RAMP_LAST_STEP_MS.load(Relaxed);
    if last == 0 {
        RAMP_LAST_STEP_MS.store(now.max(1), Relaxed);
        return;
    }
    if now.saturating_sub(last) < RAMP_STEP_MS.load(Relaxed).max(1_000) {
        return;
    }

    if throttle_condition() {
        if RAMP_PAUSE.swap(1, Relaxed) != 1 {
            log(LOG_INFO, "render ramp dijeda: suhu/baterai di atas batas");
        }
        RAMP_LAST_STEP_MS.store(now, Relaxed); // jangan langsung naik setelah dingin
        return;
    }

    let measured = RAMP_FPS_MEASURED.load(Relaxed);
    if measured <= 0 {
        // Belum ada frame (loading/pause): tahan dulu, jangan menaikkan jarak.
        RAMP_LAST_STEP_MS.store(now, Relaxed);
        return;
    }
    let floor = ramp_fps_floor(compute_effective_fps());
    if (measured as u64) < floor {
        if RAMP_PAUSE.swap(2, Relaxed) != 2 {
            log(
                LOG_INFO,
                &format!("render ramp dijeda: FPS {} < {}", measured, floor),
            );
        }
        RAMP_LAST_STEP_MS.store(now, Relaxed);
        return;
    }
    if RAMP_PAUSE.swap(0, Relaxed) != 0 {
        log(LOG_INFO, "render ramp lanjut");
    }

    limit = ramp_next(req, limit);
    RAMP_LIMIT.store(limit, Relaxed);
    RAMP_LAST_STEP_MS.store(now, Relaxed);
    log(
        LOG_INFO,
        &format!("render ramp naik: {}/{} blok (FPS {})", limit, req, measured),
    );
}

// =============================================================================
// Hook eglSwapBuffers
// =============================================================================

unsafe extern "C" fn hooked_egl_swap_buffers(display: EGLDisplay, surface: EGLSurface) -> EGLBoolean {
    let f = ORIGINAL_SWAP.load(Acquire);
    if f.is_null() {
        return EGL_FALSE; // tidak terjadi: hook hanya dipasang setelah pointer asli tersimpan
    }
    let orig: EglSwapBuffers = std::mem::transmute::<*mut c_void, EglSwapBuffers>(f);
    let result = orig(display, surface);

    if ENABLED.load(Relaxed) {
        let fps = compute_effective_fps();
        if fps > 0 {
            pace(fps);
        } else {
            NEXT_DEADLINE.store(0, Relaxed);
        }
    } else {
        NEXT_DEADLINE.store(0, Relaxed);
    }
    FRAME_COUNT.fetch_add(1, Relaxed);
    result
}

// =============================================================================
// JNI
// =============================================================================

/// Buat jstring lewat tabel fungsi JNIEnv (NewStringUTF = indeks 167). `s` harus berakhiran NUL.
unsafe fn new_jstring(env: *mut c_void, s: &'static [u8]) -> *mut c_void {
    if env.is_null() || s.last() != Some(&0) {
        return ptr::null_mut();
    }
    let table = *(env as *const *const usize);
    if table.is_null() {
        return ptr::null_mut();
    }
    let f = *table.add(167);
    if f == 0 {
        return ptr::null_mut();
    }
    let new_string_utf: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void =
        std::mem::transmute::<usize, unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void>(f);
    new_string_utf(env, s.as_ptr() as *const c_char)
}

/// jboolean hanya 8 bit; bit atas register tidak boleh dipercaya.
fn jbool(v: c_int) -> bool {
    (v & 0xFF) != 0
}

#[no_mangle]
pub unsafe extern "C" fn JNI_OnLoad(_vm: *mut c_void, _reserved: *mut c_void) -> c_int {
    log(LOG_INFO, "JNI_OnLoad dipanggil");
    auto_start();
    0x00010006 // JNI_VERSION_1_6
}

/// Titik masuk manual untuk loader yang hanya memakai dlopen/dlsym.
#[no_mangle]
pub unsafe extern "C" fn mchr_start() {
    auto_start();
}

/// Label versi untuk pemanggil C/dlsym: string C statis "mchr_hook vX.Y.Z Rust".
#[no_mangle]
pub extern "C" fn mchr_version() -> *const c_char {
    VERSION_LABEL.as_ptr() as *const c_char
}

/// Label versi untuk Java: "mchr_hook vX.Y.Z Rust".
#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getVersionLabel(
    env: *mut c_void,
    _class: *mut c_void,
) -> *mut c_void {
    new_jstring(env, VERSION_LABEL.as_bytes())
}

/// Dipanggil linker saat library di-load (dlopen / System.load), tanpa Java sama sekali.
#[cfg(all(target_os = "android", not(test)))]
extern "C" fn mchr_ctor() {
    auto_start();
}

#[cfg(all(target_os = "android", not(test)))]
#[used]
#[link_section = ".init_array"]
static MCHR_INIT_ARRAY: extern "C" fn() = mchr_ctor;

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setEnabled(
    _env: *mut c_void,
    _class: *mut c_void,
    enabled: c_int,
) {
    let en = jbool(enabled);
    ENABLED.store(en, Relaxed);
    if !en {
        NEXT_DEADLINE.store(0, Relaxed);
    }
    log(LOG_INFO, &format!("setEnabled {}", en as i32));
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_isEnabled(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    ENABLED.load(Relaxed) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setLodEnabled(
    _env: *mut c_void,
    _class: *mut c_void,
    enabled: c_int,
) {
    LOD_ENABLED.store(jbool(enabled), Relaxed);
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_isLodEnabled(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    LOD_ENABLED.load(Relaxed) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_initHook(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    if !ENABLED.load(Relaxed) {
        log(LOG_WARN, "initHook ditolak (disabled)");
        return 0;
    }
    match try_install() {
        Ok(()) => 1,
        Err(e) => {
            log(LOG_ERROR, &format!("gagal pasang hook: {}", e));
            0
        }
    }
}

/// Catatan: bila LOD aktif, target FPS dari LOD yang dipakai, bukan nilai ini.
#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setFpsLimit(
    _env: *mut c_void,
    _class: *mut c_void,
    fps: c_int,
) {
    let v = if fps > 0 { (fps as u64).min(MAX_FPS) } else { 0 };
    FPS_LIMIT.store(v, Relaxed);
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setLodLevel(
    _env: *mut c_void,
    _class: *mut c_void,
    level: c_int,
) {
    let lvl = level.clamp(0, 3);
    LOD_LEVEL.store(lvl, Relaxed);
    FPS_LIMIT.store(LodLevel::from_i32(lvl).fps_target(), Relaxed);
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getLodLevel(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    LOD_LEVEL.load(Relaxed)
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getLodName(
    env: *mut c_void,
    _class: *mut c_void,
) -> *mut c_void {
    new_jstring(env, LodLevel::from_i32(LOD_LEVEL.load(Relaxed)).name_nul())
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setResolutionScale(
    _env: *mut c_void,
    _class: *mut c_void,
    scale: c_float,
) {
    let s = if scale.is_finite() { scale.clamp(0.25, 1.0) } else { 1.0 };
    RES_SCALE.store((s * 100.0) as i32, Relaxed);
    if !SCALE_WARNED.swap(true, Relaxed) {
        log(LOG_WARN, "resolution scale hanya disimpan; belum diterapkan di build ini");
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getResolutionScale(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_float {
    RES_SCALE.load(Relaxed) as c_float / 100.0
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setAdaptiveFps(
    _env: *mut c_void,
    _class: *mut c_void,
    enabled: c_int,
) {
    ADAPTIVE_FPS.store(jbool(enabled), Relaxed);
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_isAdaptiveFpsEnabled(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    ADAPTIVE_FPS.load(Relaxed) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setRenderRampEnabled(
    _env: *mut c_void,
    _class: *mut c_void,
    enabled: c_int,
) {
    RENDER_RAMP_ENABLED.store(jbool(enabled), Relaxed);
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_isRenderRampEnabled(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    RENDER_RAMP_ENABLED.load(Relaxed) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setRampStartPct(
    _env: *mut c_void,
    _class: *mut c_void,
    percent: c_int,
) {
    RAMP_START_PCT.store(percent.clamp(10, 100), Relaxed);
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getRampStartPct(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    RAMP_START_PCT.load(Relaxed)
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setRampStepMs(
    _env: *mut c_void,
    _class: *mut c_void,
    millis: c_int,
) {
    RAMP_STEP_MS.store((millis.max(0) as u64).clamp(1_000, 30_000), Relaxed);
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getRampStepMs(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    RAMP_STEP_MS.load(Relaxed).min(i32::MAX as u64) as c_int
}

/// 0 = ramp belum aktif; selebihnya batas view distance saat ini (blok).
#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getRenderDistanceLimit(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    RAMP_LIMIT.load(Relaxed)
}

/// Permintaan view distance terakhir dari game (blok), 0 = belum teramati.
#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getRenderDistanceRequested(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    RAMP_REQ.load(Relaxed)
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getRampSlotCount(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    RAMP_SLOT_COUNT.load(Relaxed).min(i32::MAX as usize) as c_int
}

/// 0 = lancar, 1 = jeda termal/baterai, 2 = jeda FPS.
#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getRampPauseReason(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    RAMP_PAUSE.load(Relaxed)
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setTempThresholdC(
    _env: *mut c_void,
    _class: *mut c_void,
    temp: c_int,
) {
    if temp > 0 {
        TEMP_MAX.store(temp.clamp(20, 80), Relaxed);
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getTempThresholdC(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    TEMP_MAX.load(Relaxed)
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setBatteryThreshold(
    _env: *mut c_void,
    _class: *mut c_void,
    percent: c_int,
) {
    if percent > 0 {
        BAT_MIN.store(percent.clamp(1, 100), Relaxed);
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getBatteryThreshold(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    BAT_MIN.load(Relaxed)
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_nativeBatteryPercent(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    let c = BAT_PCT.load(Relaxed);
    if c >= 0 {
        c
    } else {
        read_battery_percent().unwrap_or(100)
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_nativeDeviceTempC(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    let c = BAT_TEMP_C.load(Relaxed);
    if c != TEMP_UNKNOWN {
        c
    } else {
        read_temp_c().unwrap_or(35)
    }
}

/// Baru (opsional dipanggil dari Java; data BatteryManager lebih andal daripada sysfs):
/// level 0-100, suhu dalam 0,1 C (EXTRA_TEMPERATURE), status = EXTRA_STATUS.
#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setBatteryInfo(
    _env: *mut c_void,
    _class: *mut c_void,
    level: c_int,
    temp_tenths_c: c_int,
    status: c_int,
) {
    if (0..=100).contains(&level) {
        BAT_PCT.store(level, Relaxed);
    }
    let c = temp_tenths_c / 10;
    if (0..=100).contains(&c) {
        BAT_TEMP_C.store(c, Relaxed);
    }
    BAT_STATUS.store(map_android_status(status), Relaxed);
    EXT_BAT_NS.store(now_nanos().max(1), Relaxed);
}

/// 0 berarti tanpa batas.
#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getEffectiveFps(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    compute_effective_fps() as c_int
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getFrameCount(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    FRAME_COUNT.load(Relaxed).min(i32::MAX as u64) as c_int
}

/// Jumlah frame yang ditidurkan oleh pembatas (nama lama dipertahankan).
#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getSkipCount(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    PACED_COUNT.load(Relaxed).min(i32::MAX as u64) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_getHookStatus(
    _env: *mut c_void,
    _class: *mut c_void,
) -> c_int {
    (HOOKED.load(Relaxed) && HOOK_GOT_ADDR.load(Relaxed) != 0) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_resetStats(
    _env: *mut c_void,
    _class: *mut c_void,
) {
    FRAME_COUNT.store(0, Relaxed);
    PACED_COUNT.store(0, Relaxed);
    RAMP_FPS_FRAMES.store(0, Relaxed);
    RAMP_FPS_MS.store(now_millis().max(1), Relaxed);
    RAMP_FPS_MEASURED.store(0, Relaxed);
}

/// Hentikan semuanya: pencarian, thread latar belakang, hook GOT, dan ramp vtable.
/// Idempoten; dipakai stopHook (JNI) dan PLMod_Disable/PLMod_Unload.
unsafe fn stop_all() {
    ENABLED.store(false, Relaxed);
    SEARCH_GEN.fetch_add(1, AcqRel); // hentikan pencarian yang masih berjalan
    stop_background();
    uninstall_hook(); // pointer asli sengaja TIDAK dikosongkan
    uninstall_render_ramp();
    HOOKED.store(false, Release);
    NEXT_DEADLINE.store(0, Relaxed);
    log(LOG_INFO, "hook dihentikan");
}

#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_stopHook(
    _env: *mut c_void,
    _class: *mut c_void,
) {
    stop_all();
}

/// Hanya disimpan (belum dipakai di build ini).
#[no_mangle]
pub unsafe extern "C" fn Java_com_example_mchr_MCHookActivity_setSurfaceSize(
    _env: *mut c_void,
    _class: *mut c_void,
    width: c_int,
    height: c_int,
) {
    SURFACE_W.store(width, Relaxed);
    SURFACE_H.store(height, Relaxed);
}

// =============================================================================
// Tes (jalan di host: cargo test)
// =============================================================================

// =============================================================================
// Lifecycle resmi LeviLauncher Preloader (ABI C)
// =============================================================================
//
// Alur Preloader (preloader-android, internal/NativeModLifecycle.cpp):
//   1. dlopen(RTLD_NOW | RTLD_GLOBAL): constructor `.init_array` kita sudah auto-start.
//   2. PLMod_Load(JavaVM*, const PLModInfo*) -> bool
//   3. PLMod_Enable() -> bool, saat game siap; PLMod_Disable() / PLMod_Unload() -> bool.
// Tanpa ekspor ini Preloader hanya mencatat peringatan bahwa library tidak punya
// lifecycle entry (library tetap termuat).

/// Tata letak sama dengan `PLModInfo` di Preloader SDK (legacy/LegacyMod.h).
#[repr(C)]
pub struct PlModInfo {
    pub size: u32,
    pub mod_id: *const c_char,
    pub display_name: *const c_char,
    pub author: *const c_char,
    pub version: *const c_char,
    pub entry_path: *const c_char,
    pub entry_file_name: *const c_char,
    pub library_path: *const c_char,
    pub icon_path: *const c_char,
    pub manifest_path: *const c_char,
    pub mod_root_path: *const c_char,
}

/// true setelah PLMod_Disable/PLMod_Unload, supaya PLMod_Enable berikutnya memulai ulang.
static LIFECYCLE_STOPPED: AtomicBool = AtomicBool::new(false);

unsafe fn cstr_opt(p: *const c_char) -> Option<String> {
    if p.is_null() {
        None
    } else {
        Some(std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
    }
}

#[no_mangle]
pub unsafe extern "C" fn PLMod_Load(_vm: *mut c_void, info: *const PlModInfo) -> bool {
    if !info.is_null() && (*info).size as usize >= std::mem::size_of::<PlModInfo>() {
        let i = &*info;
        log(
            LOG_INFO,
            &format!(
                "PLMod_Load id={} root={} ({})",
                cstr_opt(i.mod_id).unwrap_or_default(),
                cstr_opt(i.mod_root_path).unwrap_or_default(),
                version_text()
            ),
        );
    } else {
        log(LOG_INFO, "PLMod_Load (info kosong atau lebih kecil dari yang diharapkan)");
    }
    auto_start(); // idempoten; constructor biasanya sudah memulai
    true
}

#[no_mangle]
pub extern "C" fn PLMod_Enable() -> bool {
    if LIFECYCLE_STOPPED.swap(false, AcqRel) {
        AUTO_STARTED.store(false, Release); // setelah Disable: mulai ulang
    }
    auto_start();
    true
}

#[no_mangle]
pub unsafe extern "C" fn PLMod_Disable() -> bool {
    LIFECYCLE_STOPPED.store(true, Release);
    stop_all();
    true
}

#[no_mangle]
pub unsafe extern "C" fn PLMod_Unload() -> bool {
    LIFECYCLE_STOPPED.store(true, Release);
    stop_all();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tes yang menyentuh state global harus berjalan bergantian.
    static GLOBAL_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn pace_pertama_dan_stall_mereset() {
        let iv = 16_666_666;
        assert_eq!(plan_pace(1_000, 0, iv), (None, 1_000 + iv));
        // terlambat > 2 interval: reset, tidak dikejar
        assert_eq!(plan_pace(100 * iv, iv, iv), (None, 100 * iv + iv));
    }

    #[test]
    fn pace_tidur_sampai_deadline() {
        let iv = 33_333_333;
        let (sleep, next) = plan_pace(10_000_000, 30_000_000, iv);
        assert_eq!(sleep, Some(30_000_000));
        assert_eq!(next, 30_000_000 + iv);
    }

    #[test]
    fn pace_terlambat_ringan_tidak_tidur() {
        let iv = 33_333_333;
        let (sleep, next) = plan_pace(40_000_000, 30_000_000, iv);
        assert_eq!(sleep, None);
        assert_eq!(next, 30_000_000 + iv);
    }

    #[test]
    fn pace_simulasi_menahan_fps() {
        // game mampu 200 FPS (5 ms/frame), batas 60 FPS: rata-rata harus ~16,67 ms
        let iv = 1_000_000_000u64 / 60;
        let (mut now, mut next, mut frames) = (1_000_000u64, 0u64, 0u64);
        let start = now;
        while frames < 600 {
            now += 5_000_000; // render
            let (sleep, n) = plan_pace(now, next, iv);
            if let Some(t) = sleep {
                now = t;
            }
            next = n;
            frames += 1;
        }
        let avg = (now - start) / frames;
        assert!((avg as i64 - iv as i64).abs() < 100_000, "avg={}", avg);
    }

    #[test]
    fn throttle_dan_lantai() {
        assert_eq!(throttled(60), 40);
        assert_eq!(throttled(45), 30);
        assert_eq!(throttled(30), 24);
        assert_eq!(throttled(24), 24);
        assert_eq!(throttled(20), 20);
        assert_eq!(throttled(0), 30);
    }

    #[test]
    fn fps_nol_berarti_tanpa_batas() {
        assert_eq!(fps_from(0, false, false), 0);
        assert_eq!(fps_from(60, true, false), 60);
        assert_eq!(fps_from(60, true, true), 40);
        assert_eq!(fps_from(60, false, true), 60);
        assert_eq!(fps_from(999, false, false), MAX_FPS);
    }

    #[test]
    fn ramp_awal_langkah_dan_lantai_fps() {
        assert_eq!(ramp_initial(160, 50), 80);
        assert_eq!(ramp_initial(160, 0), 16); // persentase dijepit ke 10%
        assert_eq!(ramp_initial(160, 200), 160); // dijepit ke 100%
        assert_eq!(ramp_initial(1, 50), 1);
        assert_eq!(ramp_initial(0, 50), 0);
        assert_eq!(ramp_step(160), 16); // 20 blok dijepit ke 16
        assert_eq!(ramp_step(64), 8);
        assert_eq!(ramp_step(4), 1);
        assert_eq!(ramp_next(160, 80), 96);
        assert_eq!(ramp_next(160, 150), 160);
        assert_eq!(ramp_next(160, 160), 160);
        assert_eq!(ramp_next(64, 56), 64);
        assert_eq!(ramp_fps_floor(60), 30);
        assert_eq!(ramp_fps_floor(30), 15);
        assert_eq!(ramp_fps_floor(20), 15);
        assert_eq!(ramp_fps_floor(0), 20);
    }

    #[test]
    fn status_discharging_bukan_charging() {
        assert_eq!(parse_status("Discharging"), 2);
        assert_eq!(parse_status("Charging"), 1);
        assert_eq!(parse_status("Full"), 3);
        assert_eq!(parse_status("Not charging"), 3);
        assert_eq!(parse_status("???"), 0);
        assert_eq!(map_android_status(2), 1);
        assert_eq!(map_android_status(3), 2);
        assert_eq!(map_android_status(5), 3);
        assert_eq!(map_android_status(1), 0);
    }

    #[test]
    fn json_dan_config() {
        let t = r#"{ "name": "enabled", "enabled": true, "fps_limit": 45,
            "resolution_scale": 0.5, "lod_level": 9, "battery_min": "25", "temp_max": 99,
            "render_ramp": false, "ramp_start_pct": 5, "ramp_step_ms": 999999 }"#;
        let c = parse_config(t);
        assert_eq!(c.enabled, Some(true));
        assert_eq!(c.fps_limit, Some(45));
        assert_eq!(c.resolution_scale, Some(0.5));
        assert_eq!(c.lod_level, Some(3)); // dijepit
        assert_eq!(c.bat_min, Some(25));
        assert_eq!(c.temp_max, Some(80)); // dijepit
        assert_eq!(c.render_ramp, Some(false));
        assert_eq!(c.ramp_start_pct, Some(10)); // dijepit
        assert_eq!(c.ramp_step_ms, Some(30_000)); // dijepit
        assert_eq!(c.adaptive, None); // kunci tak ada: tidak menimpa
        assert_eq!(parse_config(r#"{"ramp_step_ms": 100}"#).ramp_step_ms, Some(1_000));
        assert_eq!(parse_config("{}"), Config::default());
        assert_eq!(parse_config("bukan json \u{20ac}\u{20ac}"), Config::default());
    }

    #[test]
    fn maps_parser_dan_base() {
        let a = "7a00000000-7a00100000 r--p 00000000 fd:01 123 /data/app/x/lib/arm64/libminecraftpe.so";
        let b = "7a00100000-7a10000000 r-xp 00100000 fd:01 123 /data/app/x/lib/arm64/libminecraftpe.so";
        let c = "7b00000000-7b00001000 r--p 00000000 fd:01 9 /data/app/x/lib/arm64/libminecraftpe.so.bak";
        let d = "7c00000000-7c00001000 rw-p 00000000 00:00 0";
        let maps: Vec<Mapping> = [c, b, a, d].iter().filter_map(|l| parse_maps_line(l)).collect();
        assert_eq!(maps.len(), 4);
        assert_eq!(maps[3].path, "");
        assert_eq!(find_module_base(&maps, LIB_NAME), Some(0x7a00000000));
        assert!(path_matches("/x/base.apk!/lib/arm64-v8a/libminecraftpe.so", LIB_NAME));
        assert!(!path_matches("/x/libminecraftpe.so.bak", LIB_NAME));
        assert_eq!(parse_maps_line("rusak"), None);
    }

    #[test]
    fn proteksi_dari_perms() {
        assert_eq!(perms_to_prot("r--p"), libc::PROT_READ);
        assert_eq!(perms_to_prot("rw-p"), libc::PROT_READ | libc::PROT_WRITE);
        assert_eq!(perms_to_prot("r-xp"), libc::PROT_READ | libc::PROT_EXEC);
        assert_eq!(perms_to_prot("---p"), libc::PROT_NONE);
    }

    #[test]
    fn jbool_abaikan_bit_atas() {
        assert!(!jbool(0x1234_5600u32 as i32));
        assert!(jbool(1));
        assert!(jbool(0xFFFF_FF01u32 as i32));
    }

    #[test]
    fn waktu_monotonik_maju() {
        let a = now_nanos();
        std::thread::sleep(Duration::from_millis(5));
        let b = now_nanos();
        assert!(b > a && b - a >= 4_000_000, "a={} b={}", a, b);
    }

    #[test]
    fn sleep_until_menunggu_sungguhan() {
        let t0 = now_nanos();
        sleep_until(t0 + 20_000_000);
        assert!(now_nanos() - t0 >= 19_000_000);
    }

    static FAKE_CALLS: AtomicU64 = AtomicU64::new(0);
    unsafe extern "C" fn fake_swap(_d: EGLDisplay, _s: EGLSurface) -> EGLBoolean {
        FAKE_CALLS.fetch_add(1, Relaxed);
        1
    }

    #[test]
    fn hook_memanggil_asli_dan_menahan_fps() {
        // Satu-satunya tes yang menyentuh state hook global.
        let _g = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ORIGINAL_SWAP.store(fake_swap as *const () as *mut c_void, Release);
        LOD_ENABLED.store(false, Relaxed);
        ADAPTIVE_FPS.store(false, Relaxed);
        FPS_LIMIT.store(50, Relaxed); // 20 ms per frame
        NEXT_DEADLINE.store(0, Relaxed);
        FAKE_CALLS.store(0, Relaxed);

        // dinonaktifkan: lewat tanpa tidur, asli tetap dipanggil
        ENABLED.store(false, Relaxed);
        let t = std::time::Instant::now();
        for _ in 0..100 {
            assert_eq!(unsafe { hooked_egl_swap_buffers(ptr::null_mut(), ptr::null_mut()) }, 1);
        }
        assert!(t.elapsed() < Duration::from_millis(100));
        assert_eq!(FAKE_CALLS.load(Relaxed), 100);

        // diaktifkan: 26 frame (25 interval) harus memakan ~500 ms
        ENABLED.store(true, Relaxed);
        FAKE_CALLS.store(0, Relaxed);
        let t = std::time::Instant::now();
        for _ in 0..26 {
            assert_eq!(unsafe { hooked_egl_swap_buffers(ptr::null_mut(), ptr::null_mut()) }, 1);
        }
        let ms = t.elapsed().as_millis();
        assert_eq!(FAKE_CALLS.load(Relaxed), 26);
        assert!((470..=620).contains(&(ms as u64)), "elapsed={} ms", ms);
        assert!(PACED_COUNT.load(Relaxed) >= 24);
        ENABLED.store(false, Relaxed);
    }

    static FAKE_VIEW_REQ: AtomicI32 = AtomicI32::new(0);
    unsafe extern "C" fn fake_set_view_area(_this: *mut c_void, params: *mut c_void) {
        let p = (params as usize + PARAMS_VIEW_DISTANCE_OFFSET) as *const i32;
        FAKE_VIEW_REQ.store(ptr::read_volatile(p), Relaxed);
    }

    #[test]
    fn hook_ramp_menurunkan_lalu_mengembalikan_permintaan() {
        let _g = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old_enabled = ENABLED.swap(true, Relaxed);
        let old_ramp = RENDER_RAMP_ENABLED.swap(true, Relaxed);
        let old_original =
            RAMP_ORIGINAL.swap(fake_set_view_area as *const () as usize, Relaxed);
        RAMP_START_PCT.store(50, Relaxed);
        reset_ramp_state();
        FAKE_VIEW_REQ.store(0, Relaxed);

        let mut params = [0u64; 8]; // 64 byte, cukup untuk field di +0x2c
        let req_ptr = (params.as_mut_ptr() as usize + PARAMS_VIEW_DISTANCE_OFFSET) as *mut i32;
        unsafe { ptr::write_volatile(req_ptr, 160) };

        unsafe { hook_set_view_area(ptr::null_mut(), params.as_mut_ptr() as *mut c_void) };
        assert_eq!(FAKE_VIEW_REQ.load(Relaxed), 80);
        assert_eq!(unsafe { ptr::read_volatile(req_ptr) }, 160); // nilai asli dipulihkan
        assert_eq!(RAMP_REQ.load(Relaxed), 160);
        assert_eq!(RAMP_LIMIT.load(Relaxed), 80);

        // Batas naik (seperti thread latar belakang): frame berikut memakai batas baru.
        RAMP_LIMIT.store(96, Relaxed);
        unsafe { hook_set_view_area(ptr::null_mut(), params.as_mut_ptr() as *mut c_void) };
        assert_eq!(FAKE_VIEW_REQ.load(Relaxed), 96);

        // Selesai: permintaan asli diteruskan.
        RAMP_LIMIT.store(160, Relaxed);
        unsafe { hook_set_view_area(ptr::null_mut(), params.as_mut_ptr() as *mut c_void) };
        assert_eq!(FAKE_VIEW_REQ.load(Relaxed), 160);

        // Setelan diturunkan: batas tidak boleh melebihi permintaan baru.
        unsafe { ptr::write_volatile(req_ptr, 128) };
        unsafe { hook_set_view_area(ptr::null_mut(), params.as_mut_ptr() as *mut c_void) };
        assert_eq!(FAKE_VIEW_REQ.load(Relaxed), 128);
        assert_eq!(RAMP_LIMIT.load(Relaxed), 128);

        // Nonaktif: state direset dan nilai asli selalu diteruskan.
        RENDER_RAMP_ENABLED.store(false, Relaxed);
        unsafe { hook_set_view_area(ptr::null_mut(), params.as_mut_ptr() as *mut c_void) };
        assert_eq!(FAKE_VIEW_REQ.load(Relaxed), 128);
        assert_eq!(RAMP_REQ.load(Relaxed), 0);
        assert_eq!(RAMP_LIMIT.load(Relaxed), 0);

        ENABLED.store(old_enabled, Relaxed);
        RENDER_RAMP_ENABLED.store(old_ramp, Relaxed);
        RAMP_ORIGINAL.store(old_original, Relaxed);
        reset_ramp_state();
    }

    #[test]
    fn label_versi_berakhiran_rust() {
        let t = version_text();
        assert!(t.starts_with("mchr_hook v"), "{}", t);
        assert!(t.ends_with(" Rust"), "{}", t);
        assert!(t.contains(env!("CARGO_PKG_VERSION")), "{}", t);
        // versi C: berakhiran NUL tunggal, tanpa NUL di tengah
        assert!(VERSION_LABEL.ends_with('\0'));
        assert_eq!(VERSION_LABEL.matches('\0').count(), 1);
        let c = unsafe { std::ffi::CStr::from_ptr(mchr_version()) };
        assert_eq!(c.to_str().unwrap(), t);
    }

    #[test]
    fn jstring_label_lewat_tabel_jni() {
        // JNIEnv palsu: tabel fungsi dengan NewStringUTF di indeks 167 yang menyimpan penunjuk.
        use std::sync::atomic::AtomicUsize;
        static GOT: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn fake_new_string_utf(_e: *mut c_void, s: *const c_char) -> *mut c_void {
            GOT.store(s as usize, Relaxed);
            0x1234 as *mut c_void
        }
        let mut table = vec![0usize; 300];
        table[167] = fake_new_string_utf as *const () as usize;
        let env: *const usize = table.as_ptr();
        let envp = &env as *const *const usize as *mut c_void;
        let r = unsafe { Java_com_example_mchr_MCHookActivity_getVersionLabel(envp, ptr::null_mut()) };
        assert_eq!(r as usize, 0x1234);
        let got = unsafe { std::ffi::CStr::from_ptr(GOT.load(Relaxed) as *const c_char) };
        assert_eq!(got.to_str().unwrap(), version_text());
        // env null: tidak crash, kembalikan null
        let n = unsafe { Java_com_example_mchr_MCHookActivity_getVersionLabel(ptr::null_mut(), ptr::null_mut()) };
        assert!(n.is_null());
    }

    #[test]
    fn nama_paket_dari_cmdline() {
        assert_eq!(parse_package(b"com.foo.bar\0"), Some("com.foo.bar".into()));
        assert_eq!(parse_package(b"com.foo:svc\0x"), Some("com.foo".into()));
        assert_eq!(parse_package(b"../etc\0"), None);
        assert_eq!(parse_package(b"a/b\0"), None);
        assert_eq!(parse_package(b"\0"), None);
        assert_eq!(parse_package(&[0xff, 0xfe]), None);
    }

    #[test]
    fn config_tanpa_kunci_dikenal_adalah_default() {
        assert_eq!(parse_config(r#"{"foo": 1, "bar": "x"}"#), Config::default());
        assert_eq!(parse_config(""), Config::default());
    }

    #[test]
    fn config_dirs_memuat_lokasi_tetap() {
        let d = config_dirs();
        assert!(d.iter().any(|x| x == "/data/local/tmp"));
    }

    #[test]
    fn install_tanpa_game_adalah_not_loaded() {
        // Di host tidak ada libminecraftpe.so: harus "belum ter-load" (bisa dicoba ulang).
        assert!(matches!(unsafe { install_hook() }, Err(InstallError::NotLoaded)));
        assert!(matches!(try_install(), Err(InstallError::NotLoaded)));
        assert!(!HOOKED.load(Relaxed));
    }

    #[test]
    fn lifecycle_preloader_urutan_dan_layout() {
        let _g = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Tata letak PLModInfo: uint32 + 10 pointer (88 byte pada 64-bit).
        if cfg!(target_pointer_width = "64") {
            assert_eq!(std::mem::size_of::<PlModInfo>(), 88);
        }
        // info null atau terlalu kecil tidak boleh crash
        assert!(unsafe { PLMod_Load(ptr::null_mut(), ptr::null()) });
        let small = PlModInfo {
            size: 4,
            mod_id: ptr::null(),
            display_name: ptr::null(),
            author: ptr::null(),
            version: ptr::null(),
            entry_path: ptr::null(),
            entry_file_name: ptr::null(),
            library_path: ptr::null(),
            icon_path: ptr::null(),
            manifest_path: ptr::null(),
            mod_root_path: ptr::null(),
        };
        assert!(unsafe { PLMod_Load(ptr::null_mut(), &small) });

        // info lengkap
        let id = std::ffi::CString::new("mchr_fps").unwrap();
        let root = std::ffi::CString::new("/data/mods/mchr_fps").unwrap();
        let info = PlModInfo {
            size: std::mem::size_of::<PlModInfo>() as u32,
            mod_id: id.as_ptr(),
            mod_root_path: root.as_ptr(),
            ..small
        };
        assert!(unsafe { PLMod_Load(ptr::null_mut(), &info) });
        assert!(ENABLED.load(Relaxed), "auto-start menyalakan ENABLED");

        // Disable mematikan; Enable menyalakan lagi; Unload mematikan
        assert!(unsafe { PLMod_Disable() });
        assert!(!ENABLED.load(Relaxed));
        assert!(PLMod_Enable());
        assert!(ENABLED.load(Relaxed));
        assert!(unsafe { PLMod_Unload() });
        assert!(!ENABLED.load(Relaxed));
        // idempoten
        assert!(unsafe { PLMod_Unload() });
    }

    #[test]
    fn write_got_pada_halaman_read_only() {
        // Uji nyata mprotect: halaman anonim r--p, tulis pointer, proteksi pulih ke r--p.
        unsafe {
            let page = libc::sysconf(libc::_SC_PAGESIZE) as usize;
            let mem = libc::mmap(
                ptr::null_mut(), page, libc::PROT_READ,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0,
            );
            assert_ne!(mem, libc::MAP_FAILED);
            let slot = mem as usize + 8;
            write_got(slot, "r--p", 0xdead_beef).unwrap();
            assert_eq!(ptr::read_volatile(slot as *const usize), 0xdead_beef);
            // pastikan proteksi kembali read-only
            let maps = read_maps().unwrap();
            let m = maps.iter().find(|m| slot >= m.start && slot < m.end).unwrap();
            assert!(m.perms.starts_with("r-"), "perms={}", m.perms);
            libc::munmap(mem, page);
        }
    }
}
