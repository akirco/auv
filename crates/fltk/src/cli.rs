//! CLI 入口：clap 参数定义与 `status` / `msg` 两个子命令。
//!
//! 结构对标 pigma 的 `src/cli`：`defs` 只放 clap 定义，`run` 做分发，
//! `status` / `msg` 各自是一个 IPC 客户端。播放列表的所有动作都是
//! `auv msg playlist <action>`，不另设顶层子命令。动作语法来自
//! `crate::command`，与 daemon 共用一套 clap 解析。无子命令时交给前台窗口
//! 或 `-d` daemon（daemon 内部直接运行播放引擎）。这里不放播放逻辑、
//! 窗口代码或 socket 监听器。

mod defs;
mod msg;
mod run;
mod status;

pub(crate) use defs::{Cli, Command, PlayRequest};
pub(crate) use run::{parse_args, print_usage, run_cli};
