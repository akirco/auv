//! yt-dlp 子进程的启动、stderr 尾部保留与回收。
//!
//! 从 `auv-core::media_open` 拆出：格式选择（`-f` / `-S`）、管道排空、
//! 子进程 kill/wait 都是「yt-dlp 桥接」这一种变化原因，与 FFmpeg 打开逻辑无关。

use anyhow::{Result, bail};
use std::{
    io::Read,
    process::{Child, ChildStdout, Command, Stdio},
    sync::{Arc, Mutex},
};

const DEFAULT_SORT: &str = "hdr:SDR";
const STDERR_TAIL_MAX: usize = 8192;

/// 内置排序默认值（不读环境变量，便于纯逻辑测试）。
pub fn default_sort() -> &'static str {
    DEFAULT_SORT
}

/// `-S` 排序选项：默认同分辨率下优先 SDR，可用 `AUV_YTDLP_SORT` 覆盖。
pub fn sort_option() -> String {
    std::env::var("AUV_YTDLP_SORT").unwrap_or_else(|_| default_sort().to_string())
}

// 格式选择的两个事实来源：
//
// 1) 视频流得让本机能硬解。YouTube 等站点默认给 AV1（压缩率最高），
//    而多数核显没有 AV1 硬解，一旦选中就整条流掉到软解。调用方把
//    「本机解不了的编码前缀」传进来，这里生成排除表达式。
// 2) 分辨率不能因此下降。`-S codec:...` 会让编码优先级压过分辨率
//    （实测 `-S codec:h264` 直接从 4K 掉到 1080p），所以排除走 `-f`
//    的过滤器（`[vcodec!^=av01]`），只筛掉解不了的，其余仍按分辨率挑。

/// 生成 `-f` 的格式表达式。
///
/// `bv*` = 最佳视频流（可含音频），`ba` = 最佳纯音频；末尾 `/b` 是兜底，
/// 保证排除掉全部编码后仍能选出可播放的流（例如站点只提供被排除的编码）。
/// `excluded` 为空时退回原来的 `bv*+ba/b`，行为与改进前完全一致。
pub fn format_expr(excluded: &[&str]) -> String {
    if excluded.is_empty() {
        return "bv*+ba/b".to_string();
    }
    let filters: String = excluded
        .iter()
        .map(|prefix| format!("[vcodec!^={prefix}]"))
        .collect();
    format!("bv*{filters}+ba/b")
}

/// 生成 yt-dlp 参数（纯函数，便于锁住格式选择行为）。
///
/// `bv*+ba/b` = 最佳视频流 + 最佳音频流，失败再退回最佳单文件。必须显式指定：
/// yt-dlp 默认会在 DASH 分片站点挑「已合一的最佳单文件」（YouTube 上是 360p）。
/// `-S hdr:SDR` 让原生 SDR 版本优先于 HDR10（本播放器渲染管线是 SDR）。
/// 合并容器强制 mkv：默认 mpegts 会把 AV1 等编成私有流，FFmpeg 探测不到视频轨。
pub fn command_args(source: &str, sort: &str) -> Vec<String> {
    command_args_with_format(source, sort, "bv*+ba/b")
}

/// 同 [`command_args`]，但显式指定 `-f` 表达式（见 [`format_expr`]）。
pub fn command_args_with_format(source: &str, sort: &str, format: &str) -> Vec<String> {
    let mut args: Vec<String> = [
        "-q",
        "--no-playlist",
        "-f",
        format,
        "-S",
        sort,
        "--merge-output-format",
        "mkv",
        "-o",
        "-",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    args.push(source.to_string());
    args
}

/// 一条正在输出的 yt-dlp 管道。`stdout` 由调用方取走接给 FFmpeg；
/// `child` 必须在整段播放期间存活，结束后由 `reap` / `reap_child` 回收。
pub struct YtDlpPipe {
    pub child: Child,
    pub stdout: Option<ChildStdout>,
    tail: Arc<Mutex<Vec<u8>>>,
}

impl YtDlpPipe {
    /// 启动 yt-dlp，不限制视频编码（行为与改进前一致）。
    pub fn spawn(source: &str) -> Result<Self> {
        Self::spawn_excluding(source, &[])
    }

    /// 启动 yt-dlp，并排除 `excluded` 里的编码前缀（`-f` 过滤器，见 [`format_expr`]）。
    ///
    /// 排除只会筛掉解不了的流，不会降低分辨率：4K 只有 AV1/VP9 时，排掉 AV1
    /// 仍会选 4K VP9，而不是掉回 1080p H.264。
    ///
    /// 管道由 `Stdio::piped()` 保证存在；真拿不到时先杀掉子进程，
    /// 否则 `Child` 的 Drop 不会 kill/wait，会留下孤儿进程继续下载。
    pub fn spawn_excluding(source: &str, excluded: &[&str]) -> Result<Self> {
        let args = command_args_with_format(source, &sort_option(), &format_expr(excluded));
        let mut child = Command::new("yt-dlp")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                anyhow::anyhow!("spawning yt-dlp failed: {e} (install yt-dlp to play page links)")
            })?;
        let Some(stdout) = child.stdout.take() else {
            reap(&mut child);
            bail!("yt-dlp stdout pipe missing");
        };
        let Some(mut stderr) = child.stderr.take() else {
            reap(&mut child);
            bail!("yt-dlp stderr pipe missing");
        };

        // 持续排空 stderr：管道写满会让 yt-dlp 阻塞。只保留尾部 8KB，
        // 打开失败时拼进错误信息（"-q 之后只剩一句 Cannot open" 的问题）。
        let tail = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writer = tail.clone();
        let _reader = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // 毒化恢复：tail 只是被排空的字节窗，无损坏可言
                        let mut t = writer.lock().unwrap_or_else(|e| e.into_inner());
                        t.extend_from_slice(&buf[..n]);
                        if t.len() > STDERR_TAIL_MAX {
                            let drain = t.len() - STDERR_TAIL_MAX;
                            t.drain(..drain);
                        }
                    }
                }
            }
        });
        Ok(Self {
            child,
            stdout: Some(stdout),
            tail,
        })
    }

    /// yt-dlp 报错时给用户看的最后几行 stderr（可能为空）。
    pub fn stderr_tail(&self) -> String {
        String::from_utf8_lossy(&self.tail.lock().unwrap_or_else(|e| e.into_inner()))
            .trim()
            .to_string()
    }
}

/// 提前结束或源收尾时终止并回收子进程。自然结束也需要 wait，避免僵尸。
pub fn reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub fn reap_child(child: &mut Option<Child>) {
    if let Some(c) = child.as_mut() {
        reap(c);
    }
}
