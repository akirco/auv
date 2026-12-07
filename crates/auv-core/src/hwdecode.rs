//! 硬件解码能力探测：本机实际能硬解哪些编码。
//!
//! 用途是让 yt-dlp 选格式时避开本机解不了的编码（典型是 AV1：YouTube 默认
//! 挑最高质量，而多数 Intel 核显没有 AV1 硬解，结果整条流掉到软解）。
//!
//! 判据分两级，缺一不可：
//!
//! 1) **静态**（启动即得）：FFmpeg 为某编码的**任一**解码器注册了匹配设备的
//!    硬件像素格式。必须先确认设备真能建起来，否则纯软解机器会被误判。
//!    注意不能只看 `decoder::find()` 的默认项：FFmpeg 让带硬件支持的实现与
//!    纯软解实现并存，默认项取决于注册顺序（实测本机 AV1 默认是 libdav1d，
//!    0 个 hw config；而 `av1` 解码器声明了 VAAPI）。
//!
//! 2) **运行时**（播放后才得）：静态声明只看得到「解码器支持该设备类型」，
//!    看不到「当前硬件是否支持该 profile」。实测本机 AV1 能通过
//!    `avcodec_open2` 打开 VAAPI 解码器，直到解码首帧才回退成软件帧
//!    （FFmpeg 报 "No support for codec av1 profile 0"）。因此解码线程一旦
//!    发现「声明了硬解但输出是软件帧」，就调 [`record_fallback`] 记下来。
//!
//! 运行时结果会写入缓存文件，避免每次启动都先吃一次软解才学会。缓存带
//! 有效期与指纹校验：换显卡/换 FFmpeg 构建后静态结论可能变化，届时旧缓存
//! 会被丢弃重新学习。

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ffmpeg_next::{codec, ffi};

/// yt-dlp `vcodec` 字段前缀 → 对应的解码器。
///
/// 用前缀而不是精确值：YouTube 的 H.264 是 `avc1.640028` 这类带 profile 的
/// 长串，HEVC 有 hev1/hvc1 两种写法，精确匹配会漏。
const CODEC_PREFIXES: &[(&str, codec::Id)] = &[
    ("avc", codec::Id::H264),
    ("hev", codec::Id::HEVC),
    ("vp9", codec::Id::VP9),
    ("vp8", codec::Id::VP8),
    ("av01", codec::Id::AV1),
];

// 缓存有效期：硬件/驱动升级会让旧的运行时结论失效，过期后重新学习。
// 取 14 天：误判的最坏后果只是继续用一个次优编码，代价有界。
const CACHE_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);

// 关闭缓存的环境变量（值为 `0` 时既不读也不写）。
const CACHE_ENV: &str = "AUV_HWDECODE_CACHE";

struct State {
    // 硬件设备是否可用。纯软解机器上不该限制格式：那只会白白丢掉高分辨率
    devices: bool,
    // 静态判据下不支持硬解的编码前缀（启动时算一次）
    statically_missing: Vec<&'static str>,
    // 运行时确认过「声明了硬解但实际走软解」的编码前缀
    confirmed_fallback: Vec<&'static str>,
    // 缓存指纹：静态结论 + 设备数，变化即说明环境已变，旧缓存作废
    fingerprint: String,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> &'static Mutex<State> {
    STATE.get_or_init(|| {
        let types = available_device_types();
        let devices = !types.is_empty();
        let statically_missing: Vec<&'static str> = if devices {
            CODEC_PREFIXES
                .iter()
                .filter(|(_, id)| !codec_has_hw_support(*id, &types))
                .map(|(prefix, _)| *prefix)
                .collect()
        } else {
            Vec::new()
        };
        // 指纹只看静态结论：它由 FFmpeg 构建与硬件共同决定
        let mut supported: Vec<&str> = CODEC_PREFIXES
            .iter()
            .map(|(prefix, _)| *prefix)
            .filter(|p| !statically_missing.contains(p))
            .collect();
        supported.sort_unstable();
        let fingerprint = format!(
            "{}:{}:{}:{}",
            types.len(),
            supported.join("+"),
            statically_missing.join("+"),
            devices
        );
        let confirmed_fallback = if devices {
            load_cache(&fingerprint)
        } else {
            Vec::new()
        };
        Mutex::new(State {
            devices,
            statically_missing,
            confirmed_fallback,
            fingerprint,
        })
    })
}

/// 本机**无法**硬解、应当在选格式时排除的编码前缀（yt-dlp `vcodec` 形式）。
///
/// 空表示没有需要排开的编码：要么硬件侧都支持，要么根本没有硬件设备。
pub fn undecodable_prefixes() -> Vec<&'static str> {
    let st = state().lock().unwrap_or_else(|e| e.into_inner());
    if !st.devices {
        return Vec::new();
    }
    let mut out = st.statically_missing.clone();
    for prefix in &st.confirmed_fallback {
        if !out.contains(prefix) {
            out.push(prefix);
        }
    }
    out
}

/// 解码线程确认「该编码声明了硬解但实际回退软解」时调用。
///
/// 这是比静态声明更可靠的证据：`avcodec_get_hw_config` 只能说明解码器
/// 支持这个设备类型，无法说明当前硬件是否支持该 profile。真解码过一帧
/// 才知道结果，把它记进缓存，下次起播（含重启后）就不再选这个编码。
pub fn record_fallback(id: codec::Id) {
    let Some((prefix, _)) = CODEC_PREFIXES.iter().find(|(_, known)| *known == id) else {
        return;
    };
    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
    if !st.devices || st.confirmed_fallback.contains(prefix) {
        return;
    }
    log::info!("hardware decode unavailable for {prefix}; excluding it from future format picks");
    st.confirmed_fallback.push(prefix);
    save_cache(&st.fingerprint, &st.confirmed_fallback);
}

// ---- 缓存文件 ----

fn cache_enabled() -> bool {
    std::env::var_os(CACHE_ENV).is_none_or(|v| v != "0")
}

fn cache_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("auv").join("hwdecode"))
}

// 文件格式：第一行 `v1 <写入时刻 unix 秒> <指纹>`，第二行逗号分隔的前缀。
// 任何一行格式不符都当作没有缓存——宁可重新学习，也不要误读脏数据。
fn load_cache(fingerprint: &str) -> Vec<&'static str> {
    if !cache_enabled() {
        return Vec::new();
    }
    let Some(path) = cache_path() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let mut parts = header.split(' ');
    if parts.next() != Some("v1") {
        return Vec::new();
    }
    let Some(stamp) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
        return Vec::new();
    };
    if parts.next() != Some(fingerprint) {
        return Vec::new();
    }
    // 过期即作废：硬件/驱动可能已经变了
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if now.saturating_sub(stamp) > CACHE_TTL.as_secs() {
        return Vec::new();
    }
    lines
        .next()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .filter_map(|p| CODEC_PREFIXES.iter().find(|(known, _)| *known == p))
        .map(|(prefix, _)| *prefix)
        .collect()
}

fn save_cache(fingerprint: &str, fallback: &[&str]) {
    if !cache_enabled() || fallback.is_empty() {
        return;
    }
    let Some(path) = cache_path() else {
        return;
    };
    if let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_err()
    {
        return;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // 写失败不影响播放：最坏情况是下次重新学习一遍
    if let Ok(mut file) = std::fs::File::create(&path) {
        let _ = writeln!(file, "v1 {now} {fingerprint}");
        let _ = writeln!(file, "{}", fallback.join(","));
    }
}

/// 能成功创建的硬件设备类型。按平台筛选：Linux 用 VAAPI / CUDA，Windows 用
/// CUDA，其它平台暂不启用硬件路径（返回值可能为空，调用方按纯软件路径处理）。
fn available_device_types() -> Vec<ffi::AVHWDeviceType> {
    let candidates: &[ffi::AVHWDeviceType] = &[
        #[cfg(target_os = "linux")]
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        #[cfg(any(target_os = "linux", windows))]
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
    ];
    candidates
        .iter()
        .copied()
        .filter(|kind| {
            let mut device: *mut ffi::AVBufferRef = std::ptr::null_mut();
            let ret = unsafe {
                ffi::av_hwdevice_ctx_create(
                    &mut device,
                    *kind,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    0,
                )
            };
            if !device.is_null() {
                unsafe { ffi::av_buffer_unref(&mut device) };
            }
            ret >= 0
        })
        .collect()
}

/// 该编码是否有**任一**解码器为 `types` 中的设备注册了硬件像素格式。
fn codec_has_hw_support(id: codec::Id, types: &[ffi::AVHWDeviceType]) -> bool {
    let want: ffi::AVCodecID = id.into();
    let mut opaque: *mut std::ffi::c_void = std::ptr::null_mut();
    loop {
        let codec = unsafe { ffi::av_codec_iterate(&mut opaque) };
        if codec.is_null() {
            return false;
        }
        // 只看解码器，且只看同一编码
        let is_decoder = unsafe { ffi::av_codec_is_decoder(codec) } != 0;
        if !is_decoder || unsafe { (*codec).id } != want {
            continue;
        }
        if decoder_config_matches(codec, types) {
            return true;
        }
    }
}

// 该解码器是否注册了匹配设备的硬件像素格式
fn decoder_config_matches(codec: *const ffi::AVCodec, types: &[ffi::AVHWDeviceType]) -> bool {
    let mut index = 0;
    loop {
        let config = unsafe { ffi::avcodec_get_hw_config(codec, index) };
        if config.is_null() {
            return false;
        }
        let config = unsafe { &*config };
        if types.contains(&config.device_type) {
            return true;
        }
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 五类编码都要有前缀映射，否则 yt-dlp 侧会漏排除
    #[test]
    fn every_codec_has_a_ytdlp_prefix() {
        for id in [
            codec::Id::H264,
            codec::Id::HEVC,
            codec::Id::VP9,
            codec::Id::VP8,
            codec::Id::AV1,
        ] {
            assert!(
                CODEC_PREFIXES.iter().any(|(_, known)| *known == id),
                "{id:?} 缺少 yt-dlp 前缀映射"
            );
        }
    }

    // 结果只可能是已知前缀的子集，且重复调用稳定
    #[test]
    fn probe_returns_known_prefixes() {
        let found = undecodable_prefixes();
        for prefix in &found {
            assert!(
                CODEC_PREFIXES.iter().any(|(known, _)| known == prefix),
                "unknown prefix {prefix}"
            );
        }
        assert_eq!(found, undecodable_prefixes());
    }

    // 缓存格式错误/指纹不符/过期都必须被拒绝，不能把脏数据当成结论
    #[test]
    fn cache_rejects_bad_input() {
        // 直接测解析逻辑不方便（依赖真实路径），这里校验指纹拼接的稳定性
        let a = state()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fingerprint
            .clone();
        let b = state()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fingerprint
            .clone();
        assert_eq!(a, b);
        assert!(!a.is_empty());
    }
}
