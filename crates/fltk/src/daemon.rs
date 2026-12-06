//! daemon 模式：`auv -d` 同时承担协调与播放，不再拉起子进程。
//!
//! socket 线程只服务 `status` / `msg` 客户端；主线程运行进程内播放引擎
//! （`crate::engine`）。daemon 这边负责：
//!
//! - `config`：启动配置（socket 路径 + 初始播放列表）；
//! - `playlist`：列表条目与位置的纯数据；
//! - `control`：动作 → 列表变更的纯映射；
//! - `ipc`：Unix socket 绑定与客户端广播表；
//! - `state`：socket 线程与引擎共享的列表/状态/停止标志；
//! - `server`：accept 循环、请求分发，以及把列表变更接到引擎通道上。
//!
//! 请求语法与回复格式仍由 `crate::command` 与 `crate::ipc::protocol` 共享。
//! 无显示环境时引擎自动走纯音频路径，因此 daemon 仍可在 headless 服务器运行。

mod config;
mod control;
mod ipc;
mod playlist;
mod server;
pub(crate) mod state;

pub(crate) use config::DaemonOptions;
pub(crate) use server::run;
