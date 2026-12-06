//! daemon 的启动配置，由 `cli/run.rs` 组装。

use std::path::PathBuf;

#[derive(Debug)]
pub(crate) struct DaemonOptions {
    /// `None` 表示用 `crate::ipc::default_socket_path()`。
    pub socket: Option<PathBuf>,
    /// 启动时的播放列表；`cli/run.rs` 已把 `-p` 与位置参数展开，第一条立即播放。
    pub sources: Vec<String>,
}
