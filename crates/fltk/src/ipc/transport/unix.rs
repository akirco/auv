//! Unix domain socket 传输。

use std::{
    fs, io,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
};

pub(crate) type Stream = UnixStream;

/// 持有期间保证 socket 文件存在；退出时删除，避免留下无法连接的残留路径。
pub(crate) struct SocketGuard {
    path: PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// UnixListener 的薄包装，把 accept 的 (stream, addr) 收敛成 stream。
pub(crate) struct Listener(UnixListener);

impl Listener {
    pub(crate) fn accept(&self) -> io::Result<Stream> {
        self.0.accept().map(|(stream, _)| stream)
    }
}

pub(crate) fn connect(path: &Path) -> io::Result<Stream> {
    UnixStream::connect(path)
}

/// 绑定监听 socket（非阻塞）。已有 daemon 在监听时明确报占用，
/// 陈旧 socket 才删除重建；非 socket 文件一律拒绝，避免误删用户数据。
pub(crate) fn bind(path: &Path) -> io::Result<(Listener, SocketGuard)> {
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
        Listener(listener),
        SocketGuard {
            path: path.to_path_buf(),
        },
    ))
}
