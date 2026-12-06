//! 媒体源打开：本地文件/直链直接交给 FFmpeg，页面链接经 `auv-ytdlp` 桥接。
//! yt-dlp 的命令行、管道与子进程生命周期属于独立 crate；这里只负责把
//! 管道接成 FFmpeg 自定义 IO，以及打开阶段的可取消中断回调。

use anyhow::Result;
use ffmpeg_next::format;
use std::{
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::hwdecode;
use crate::watchdog::ReadWatchdog;
use auv_ytdlp::YtDlpPipe;

// 打开媒体源时的最长等待。ffmpeg 的 open_input + find_stream_info 内部是
// 阻塞 I/O：网络不通/服务端不回数据时没有任何内建超时，会一直挂着——
// 表现为"启动后卡在黑窗口，UI 事件循环都还没开始跑，用户无法中断"。
// 这里用 AVIO 中断回调在超时后主动打断（回调返回 true 表示请求中断）。
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);

// 播放期单次读取的最长等待（微秒），与打开期同为 20s。打开阶段的超时不覆盖
// 播放中的阻塞读，网络停发时没有它会永久冻结；http(s)/HLS 等协议实现也设置
// 了 rw_timeout。看门狗复用 new() 传入的 timeout（两处当前都是 20s）。
const READ_TIMEOUT_US: &str = "20000000";

// 打开阶段的流探测上限。FFmpeg 默认 analyzeduration=5s、probesize=5MB：
// find_stream_info 会一直读到分析窗口耗尽才返回，网络源/HLS/yt-dlp 管道的
// 起播延迟主要花在这里。收窄到 1.5s / 2MB 后首帧明显提前；
// 探测不足时 FFmpeg 仍会给出流信息（只是置信度低），不会打不开。
// 两者都可用环境变量覆盖，遇到探测不到流的源时调大即可。
const DEFAULT_ANALYZE_DURATION_US: &str = "1500000";
const DEFAULT_PROBE_SIZE: &str = "2000000";

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

// 打开网络源时传给 avformat_open_input 的选项：播放期读超时 + 收窄的探测窗口。
// 本地文件不走这里（探测几乎瞬时，且不需要读超时）。
fn network_options() -> ffmpeg_next::Dictionary<'static> {
    let mut opts = ffmpeg_next::Dictionary::new();
    opts.set("rw_timeout", READ_TIMEOUT_US);
    opts.set(
        "analyzeduration",
        &env_or("AUV_ANALYZEDURATION", DEFAULT_ANALYZE_DURATION_US),
    );
    opts.set("probesize", &env_or("AUV_PROBESIZE", DEFAULT_PROBE_SIZE));
    opts
}

/// 输入时长（秒）。FFmpeg 以 `AV_NOPTS_VALUE`（负数）或 0 表示未知，
/// 这类值统一折算成 0.0，避免把无效时长当成有效上界传给 seek / UI。
pub fn duration_sec(ictx: &format::context::Input) -> f64 {
    let dur_us = ictx.duration();
    if dur_us > 0 {
        dur_us as f64 / 1_000_000.0
    } else {
        0.0
    }
}

// open_input 的返回值：输入上下文、yt-dlp 子进程、播放期读超时看门狗
pub struct OpenedInput {
    pub ictx: format::context::Input,
    pub child: Option<Child>,
    pub watchdog: Option<ReadWatchdog>,
    // 该输入是否支持定位（seek）：
    // - 本地文件、http(s) 直链（服务端支持 Range）可以；
    // - yt-dlp 管道是单向流，matroska 的 Cues 索引在文件末尾、管道根本读不到，
    //   定位必然失败，这类源要在 UI 上禁用 seek。
    pub seekable: bool,
}

// 打开媒体源：先按本地文件/直链（mp4、m3u8 等）尝试；失败且为 http(s) 链接时
// 回退到 yt-dlp 解析，支持 B 站视频页、YouTube 等站点链接——yt-dlp 负责
// API 签名、鉴权与音视频合并，stdout 流经自定义 IO 直接喂给 ffmpeg。
// 返回输入上下文与（若走了 yt-dlp）需存活的子进程句柄。
pub fn open_input(source: &str) -> Result<OpenedInput> {
    open_input_with_cancel(source, None)
}

// 中断回调 = 看门狗超时 || 外部取消。FFmpeg 在阻塞 I/O 期间会反复轮询它，
// 因此取消能在毫秒级打断 open_input，而不必等满 20s 超时。
fn interrupt_callback(
    guard: &ReadWatchdog,
    cancel: Option<Arc<AtomicBool>>,
) -> impl FnMut() -> bool + Send + 'static {
    let mut watchdog = guard.interrupt_flag();
    move || cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) || watchdog()
}

/// 与 `open_input` 相同，但允许外部在打开阶段主动取消（用于被放弃的预取）。
/// `cancel` 只作用于打开阶段；结果被采用后标志不再置位，不影响播放期读超时。
pub fn open_input_with_cancel(
    source: &str,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<OpenedInput> {
    // 带超时地打开：本地文件几乎瞬时完成，统一的截止时间对它们无副作用
    let is_url = source.starts_with("http://") || source.starts_with("https://");
    let guard = ReadWatchdog::new(OPEN_TIMEOUT);
    let direct = if is_url {
        // 播放期的读超时：除 ReadWatchdog 外，再给 http(s) 协议设置
        // rw_timeout，服务端停发/半开连接时由 FFmpeg 直接返回错误。
        // 该选项只对协议实现生效；自定义 IO（yt-dlp 管道）由 ReadWatchdog 兜底。
        format::input_with_interrupt_and_dictionary(
            source,
            interrupt_callback(&guard, cancel.clone()),
            network_options(),
        )
    } else {
        format::input_with_interrupt(source, interrupt_callback(&guard, cancel.clone()))
    };
    match direct {
        Ok(ictx) => {
            if is_url {
                guard.arm_playback();
                Ok(OpenedInput {
                    ictx,
                    child: None,
                    watchdog: Some(guard),
                    // http(s) 直链由 FFmpeg 的 HTTP 协议按 Range 请求定位
                    seekable: true,
                })
            } else {
                guard.disarm();
                Ok(OpenedInput {
                    ictx,
                    child: None,
                    watchdog: None,
                    seekable: true,
                })
            }
        }
        Err(direct_err) if is_url => {
            // 网页链接的进程/格式选择/管道排空全部交给 auv-ytdlp；
            // 这里只把它的 stdout 接成 FFmpeg 自定义 IO，并沿用同一套超时。
            //
            // 把本机硬解不了的编码排除掉：站点默认按压缩率给 AV1，而多数核显
            // 没有 AV1 硬解，选中就是整条流软解。探测结果带磁盘缓存，
            // 重启后仍生效（见 hwdecode 模块文档）。
            let excluded = hwdecode::undecodable_prefixes();
            if !excluded.is_empty() {
                log::debug!("yt-dlp: excluding codecs without hardware decode: {excluded:?}");
            }
            let mut pipe = YtDlpPipe::spawn_excluding(source, &excluded)
                .map_err(|e| anyhow::anyhow!("direct open failed ({direct_err}); {e}"))?;
            let Some(stdout) = pipe.stdout.take() else {
                auv_ytdlp::reap(&mut pipe.child);
                anyhow::bail!("yt-dlp stdout pipe missing");
            };
            let io = match format::context::StreamIo::from_read(stdout) {
                Ok(io) => io,
                Err(e) => {
                    // 自定义 IO 建立失败时同样要回收 yt-dlp，否则它会继续下载
                    auv_ytdlp::reap(&mut pipe.child);
                    return Err(e.into());
                }
            };
            // yt-dlp 若卡住（网络受限、需要登录而静默等待等）同样会挂死。
            // 同样必须解除武装：yt-dlp 管道要持续供数到播放结束，
            // 武装状态下的截止时间会在打开成功二十秒后把播放打断。
            let stream_guard = ReadWatchdog::new(OPEN_TIMEOUT);
            let opened = format::input_from_stream_with_interrupt(
                io,
                None,
                Some(network_options()),
                interrupt_callback(&stream_guard, cancel),
            );
            match opened {
                Ok(ictx) => {
                    stream_guard.arm_playback();
                    Ok(OpenedInput {
                        ictx,
                        child: Some(pipe.child),
                        watchdog: Some(stream_guard),
                        // 管道是单向流：matroska 的 Cues 索引在文件末尾，
                        // 管道读不到，也无法回退到文件开头，定位必然失败
                        seekable: false,
                    })
                }
                Err(e) => {
                    auv_ytdlp::reap(&mut pipe.child);
                    let detail = pipe.stderr_tail();
                    if detail.is_empty() {
                        anyhow::bail!("Cannot open {source} (direct: {direct_err}; yt-dlp: {e})")
                    } else {
                        anyhow::bail!(
                            "Cannot open {source} (direct: {direct_err}; yt-dlp: {e}); yt-dlp stderr: {detail}"
                        )
                    }
                }
            }
        }
        Err(e) => Err(e.into()),
    }
}
