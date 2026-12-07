//! Windows 命名管道传输。
//!
//! 服务端每个连接一个管道实例；bind 先用 FILE_FLAG_FIRST_PIPE_INSTANCE
//! 占住名字（已有实例时 CreateNamedPipeW 会失败），再由后台线程阻塞
//! ConnectNamedPipe，把接到的实例通过 channel 交给 accept 循环。
//! 客户端用 CreateFileW 打开同名管道，ERROR_PIPE_BUSY 时 WaitNamedPipeW 重试。
//!
//! 安全：每个实例都带 owner-only DACL（SY + OW），与 Unix socket 的 0600 对齐。

use std::{
    ffi::OsStr,
    io::{self, Read, Write},
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr,
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};

use windows_sys::Win32::{
    Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED,
        ERROR_BROKEN_PIPE, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE,
        GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
    },
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
    },
    System::{
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
            PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
        },
        Threading::GetCurrentProcess,
    },
};

const PIPE_BUFFER: u32 = 64 * 1024;
const ACCEPT_POLL: Duration = Duration::from_millis(50);
const CONNECT_WAIT_MS: u32 = 5_000;
/// LocalSystem + Owner 完全访问，其余主体无权限。
const SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;OW)";

/// 一端命名管道连接。HANDLE 不是 Send，但管道句柄可以跨线程使用。
pub(crate) struct Stream {
    handle: HANDLE,
}

unsafe impl Send for Stream {}

impl Stream {
    /// 复制句柄，供写线程与读线程各持一份。
    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        let mut cloned: HANDLE = ptr::null_mut();
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.handle,
                GetCurrentProcess(),
                &mut cloned,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(Self { handle: cloned })
    }

    /// 命名管道不支持 std 级别的读写超时；这里保持接口一致，实际不生效。
    pub(crate) fn set_read_timeout(&self, _timeout: Option<Duration>) -> io::Result<()> {
        Ok(())
    }

    /// 同上。
    pub(crate) fn set_write_timeout(&self, _timeout: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(u32::MAX as usize) as u32;
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(
                self.handle,
                buf.as_mut_ptr(),
                len,
                &mut read,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            // 对端关闭管道时 ReadFile 返回 ERROR_BROKEN_PIPE，等价于 EOF。
            if err == ERROR_BROKEN_PIPE {
                return Ok(0);
            }
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        Ok(read as usize)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_handle(self.handle, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        flush_handle(self.handle)
    }
}

// 与 std 的 UnixStream 保持一致：&Stream 也能写，客户端可以直接借用连接。
impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_handle(self.handle, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        flush_handle(self.handle)
    }
}

fn write_handle(handle: HANDLE, buf: &[u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let len = buf.len().min(u32::MAX as usize) as u32;
    let mut written = 0u32;
    let ok = unsafe { WriteFile(handle, buf.as_ptr(), len, &mut written, ptr::null_mut()) };
    if ok == 0 {
        return Err(last_error());
    }
    Ok(written as usize)
}

fn flush_handle(handle: HANDLE) -> io::Result<()> {
    if unsafe { FlushFileBuffers(handle) } == 0 {
        return Err(last_error());
    }
    Ok(())
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

/// 服务端监听器：名字由 bind 预留，后台线程负责逐个实例的 ConnectNamedPipe。
pub(crate) struct Listener {
    rx: mpsc::Receiver<Stream>,
}

impl Listener {
    /// 非阻塞语义：后台线程接到连接后投递，这里最多等一个轮询间隔。
    pub(crate) fn accept(&self) -> io::Result<Stream> {
        match self.rx.recv_timeout(ACCEPT_POLL) {
            Ok(stream) => Ok(stream),
            Err(RecvTimeoutError::Timeout) => Err(io::Error::from(io::ErrorKind::WouldBlock)),
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::from(io::ErrorKind::BrokenPipe)),
        }
    }
}

/// Windows 没有需要清理的 socket 文件；保留类型是为了与 Unix 侧接口一致。
pub(crate) struct SocketGuard;

/// 绑定命名管道。另一个 daemon 已占住名字时返回 AddrInUse。
pub(crate) fn bind(path: &Path) -> io::Result<(Listener, SocketGuard)> {
    let name = path.as_os_str().to_string_lossy().into_owned();
    let first = create_pipe(&name, true).map_err(|e| {
        if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("another auv daemon is listening on {name}"),
            )
        } else {
            e
        }
    })?;

    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("auv-ipc-pipe".to_string())
        .spawn(move || {
            let mut pending = Some(first);
            loop {
                let server = match pending.take() {
                    Some(server) => server,
                    None => match create_pipe(&name, false) {
                        Ok(server) => server,
                        Err(_) => break,
                    },
                };
                if connect_pipe(&server).is_err() {
                    break;
                }
                if tx.send(server).is_err() {
                    break;
                }
            }
        })?;

    Ok((Listener { rx }, SocketGuard))
}

/// 客户端连接命名管道。
pub(crate) fn connect(path: &Path) -> io::Result<Stream> {
    let name = wide(path.as_os_str());
    loop {
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            return Ok(Stream { handle });
        }
        let err = unsafe { GetLastError() };
        // 所有实例都忙时等一会儿再试；别让 CLI 无限挂住。
        if err != ERROR_PIPE_BUSY || unsafe { WaitNamedPipeW(name.as_ptr(), CONNECT_WAIT_MS) } == 0
        {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
    }
}

fn connect_pipe(server: &Stream) -> io::Result<()> {
    let ok = unsafe { ConnectNamedPipe(server.handle, ptr::null_mut()) };
    if ok != 0 {
        return Ok(());
    }
    let err = unsafe { GetLastError() };
    // 客户端在 ConnectNamedPipe 之前就连上了。
    if err == ERROR_PIPE_CONNECTED {
        return Ok(());
    }
    Err(io::Error::from_raw_os_error(err as i32))
}

fn create_pipe(name: &str, first_instance: bool) -> io::Result<Stream> {
    let name = wide(OsStr::new(name));
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    let sddl = wide(OsStr::new(SDDL));
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first_instance {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            &attributes,
        )
    };
    unsafe {
        LocalFree(descriptor as HLOCAL);
    }
    if handle == INVALID_HANDLE_VALUE {
        return Err(last_error());
    }
    Ok(Stream { handle })
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn last_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
}
