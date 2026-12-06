//! 进程内播放引擎：daemon 直接持有解码、音频与窗口。
//!
//! 合并后不再有独立的播放器子进程，也没有 `--as-player` / `RELAY` / `PLAYER`
//! 回连协议：daemon 的 socket 线程只服务 `status` / `msg` 客户端，播放命令
//! 通过进程内 `mpsc` 交给本模块，状态直接写回 `daemon::state::Shared`。
//!
//! 两条引擎路径按是否有显示环境二选一：
//! - `audio.rs`：纯 `auv-core` + cpal，不碰 FLTK/GL；
//! - `video.rs`：复用前台 `Player`（FLTK + OpenGL）。
//!
//! 驱动循环在 `driver.rs`。播放期间音频循环/视频 tick 直接消费命令；空闲时
//! 由驱动循环取命令。两条路径共用同一套 `Applied` / `PlayEnd` 语义。

mod audio;
mod command;
mod driver;
mod video;

/// 一次命令的处理结果（音频/视频引擎共用）。
pub(super) enum Applied {
    Continue,
    Load(String),
    /// 关闭窗口/引擎，但进程继续（daemon 保留 socket 与列表）。
    Close,
    /// 退出整个进程。
    Quit,
}

/// 一个源结束的原因（音频/视频引擎共用）。
#[derive(Debug, PartialEq)]
pub(super) enum PlayEnd {
    /// 源自然播完
    Finished,
    /// 播放中收到新的 `Load`：立刻切到这个源
    Switch(String),
    /// 收到 `Close` 或用户关窗：只关闭引擎
    Close,
    /// 收到 `Quit` 或 daemon 停止：退出进程
    Quit,
}

pub(crate) use driver::run;
