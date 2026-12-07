//! `auv status` / `auv msg` 侧的一次性 IPC 客户端。
//!
//! 每条子命令独立连接、发一行请求、读第一行非事件回复就断开；daemon 主动
//! 广播的 `EVENT ...` 行会被跳过，避免与请求回复抢同一行。

use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};

use super::transport;

const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// 默认端点；daemon 启动时也会把最终路径打印到 stdout。
#[cfg(windows)]
pub(crate) fn default_socket_path() -> PathBuf {
    PathBuf::from(r"\\.\pipe\auv")
}

/// 默认 socket 路径。
#[cfg(unix)]
pub(crate) fn default_socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let dir = PathBuf::from(dir);
        if dir.is_dir() {
            return dir.join("auv.sock");
        }
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "default".to_string());
    let user: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    std::env::temp_dir().join(format!("auv-{user}.sock"))
}

pub(crate) fn resolve(explicit: Option<&Path>) -> PathBuf {
    explicit
        .map(Path::to_path_buf)
        .unwrap_or_else(default_socket_path)
}

/// 发送一行请求，返回 daemon 的第一条非事件回复。
pub(crate) fn round_trip(explicit: Option<&Path>, request: &str) -> Result<String> {
    let path = resolve(explicit);
    let stream = transport::connect(&path).with_context(|| {
        format!(
            "cannot connect to {} (is the daemon running? start it with `auv -d`, or pass --socket)",
            path.display()
        )
    })?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    {
        let mut writer = &stream;
        writeln!(writer, "{request}")?;
        writer.flush()?;
    }

    let mut reader = BufReader::new(&stream);
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .context("reading the IPC reply")?;
        if read == 0 {
            bail!("auv daemon closed the connection before replying");
        }
        let line = line.trim_end();
        // 广播事件可能先于回复到达，跳过它们等真正的响应行
        if line.starts_with("EVENT ") {
            continue;
        }
        return Ok(line.to_string());
    }
}
