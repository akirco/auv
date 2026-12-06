//! Unix domain socket 的生命周期与客户端广播表。
//!
//! 只处理「监听/清理/转发」，不认识播放器命令：`server` 负责把请求接到
//! Engine 上。socket 文件由 guard 在正常退出时删除；被 SIGKILL 留下的
//! 陈旧 socket 会在下次绑定前通过连接探测识别并清掉，不会误删普通文件。

use std::{
    fs, io,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{Mutex, mpsc},
};

/// 持有期间保证 socket 文件存在；退出时删除，避免留下无法连接的残留路径。
pub(crate) struct SocketGuard {
    path: PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// 绑定监听 socket（非阻塞）。已有 daemon 在监听时明确报占用，
/// 陈旧 socket 才删除重建；非 socket 文件一律拒绝，避免误删用户数据。
pub(crate) fn bind(path: &Path) -> io::Result<(UnixListener, SocketGuard)> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.is_dir()
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("socket directory {} does not exist", parent.display()),
        ));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} exists and is not a socket", path.display()),
                ));
            }
            match UnixStream::connect(path) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!("another auv daemon is listening on {}", path.display()),
                    ));
                }
                // 连不上说明是上次异常退出留下的死 socket
                Err(_) => fs::remove_file(path)?,
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let listener = UnixListener::bind(path)?;
    // 命令 socket 只给当前用户用，别让同机其它账号能控制播放
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok((
        listener,
        SocketGuard {
            path: path.to_path_buf(),
        },
    ))
}

#[derive(Default)]
struct HubState {
    next_id: u64,
    clients: Vec<(u64, mpsc::Sender<String>)>,
}

/// 所有已连接客户端的出站队列。事件广播只发文本行，不写 socket，
/// 避免广播线程与连接线程争用同一个 `UnixStream`。
#[derive(Default)]
pub(crate) struct Hub {
    state: Mutex<HubState>,
}

impl Hub {
    /// 返回 `(客户端 id, 回复用 sender, 出站 receiver)`，并登记到广播表。
    pub(crate) fn subscribe(&self) -> (u64, mpsc::Sender<String>, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = state.next_id;
        state.next_id += 1;
        state.clients.push((id, tx.clone()));
        (id, tx, rx)
    }

    pub(crate) fn unsubscribe(&self, id: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.clients.retain(|(client_id, _)| *client_id != id);
    }

    /// 顺带清掉已断开的客户端；没有客户端时是空操作。
    pub(crate) fn broadcast(&self, line: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .clients
            .retain(|(_, tx)| tx.send(line.to_string()).is_ok());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_broadcasts_and_drops_disconnected_clients() {
        let hub = Hub::default();
        let (id, tx, rx) = hub.subscribe();
        hub.broadcast("EVENT end");
        assert_eq!(rx.recv().unwrap(), "EVENT end");
        hub.unsubscribe(id);
        drop(tx);
        hub.broadcast("EVENT shutdown");
        assert!(rx.try_recv().is_err());
    }
}
