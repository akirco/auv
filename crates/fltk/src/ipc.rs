//! 本地 socket 的共享协议与 CLI 客户端（`status` / `msg` 子命令用）。
//!
//! 对标 pigma 的 `src/ipc`：`protocol` 放 wire 上的状态模型与回复行格式，
//! `client` 放 socket 路径解析与一次请求-响应往返。请求语法由
//! `crate::command` 的 clap 定义生成/解析；daemon 侧的监听器在
//! `crate::daemon::ipc`，两边共用这里的类型，不各自维护一套格式。

mod client;
mod protocol;
pub(crate) mod transport;

pub(crate) use client::{default_socket_path, round_trip};
pub(crate) use protocol::{OK, PlaybackState, StatusSnapshot, error_line, event_line, status_line};
