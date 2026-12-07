//! 平台传输层：Unix domain socket（Linux/macOS）与命名管道（Windows）。
//!
//! 这是唯一按平台分支的 IPC 模块；client 只调用 connect，
//! daemon::server 只使用 Listener / Stream / bind。

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use unix::{Listener, SocketGuard, Stream, bind, connect};
#[cfg(windows)]
pub(crate) use windows::{Listener, SocketGuard, Stream, bind, connect};
