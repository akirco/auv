// 集成测试是独立 crate；package 的第三方依赖由库 crate 使用，
// unused_crate_dependencies 是 crate 级 lint，无法收敛到更小作用域。
#![allow(unused_crate_dependencies)]
#![cfg(unix)]

//! 真实进程冒烟测试：`auv -d` 起 daemon（无显示环境），再用 clap 子命令
//! `auv status` / `auv msg <action>` 控制它。全程不需要显示服务器。

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn unique_socket() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    std::env::temp_dir().join(format!("auv-ipc-test-{}-{nanos}.sock", std::process::id()))
}

fn deadline(seconds: u64) -> Instant {
    Instant::now() + Duration::from_secs(seconds)
}

fn wait_until(end: Instant, mut ready: impl FnMut() -> bool, what: &str) {
    while !ready() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn start() -> Daemon {
    start_with(&[])
}

fn start_with(sources: &[&str]) -> Daemon {
    start_with_env(sources, &[])
}

/// 以额外环境变量启动 daemon；`envs` 里值为 `None` 表示删除该变量
/// （例如清空 `DISPLAY` / `WAYLAND_DISPLAY` 强制音频模式）。
fn start_with_env(sources: &[&str], envs: &[(&str, Option<&str>)]) -> Daemon {
    let socket = unique_socket();
    let mut command = Command::new(env!("CARGO_BIN_EXE_auv"));
    command
        .arg("-d")
        .arg(format!("--socket={}", socket.display()))
        .args(sources)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in envs {
        match value {
            Some(v) => command.env(key, v),
            None => command.env_remove(key),
        };
    }
    let child = command.spawn().unwrap();
    let daemon = Daemon { child, socket };
    let end = deadline(10);
    // 文件出现后还要等监听器真正 accept，用一次连接探测
    wait_until(
        end,
        || UnixStream::connect(&daemon.socket).is_ok(),
        "daemon socket",
    );
    daemon
}

/// 运行一个 clap 子命令，末尾的 global `--socket` 指向测试 daemon。
fn cli(socket: &Path, subcommand: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_auv"));
    cmd.args(subcommand).arg("--socket").arg(socket);
    cmd.output().unwrap()
}

fn expect_ok(socket: &Path, subcommand: &[&str]) {
    let out = cli(socket, subcommand);
    assert!(
        out.status.success(),
        "{subcommand:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn status_json(socket: &Path) -> String {
    wait_for_output(socket, &["status", "--json"], "\"state\"")
}

/// 打开不存在的源时 Engine 可能短暂回 `engine busy`；状态类断言重试到稳定。
fn wait_for_output(socket: &Path, subcommand: &[&str], needle: &str) -> String {
    let end = deadline(10);
    loop {
        let out = cli(socket, subcommand);
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        if out.status.success() && text.contains(needle) {
            return text;
        }
        assert!(
            Instant::now() < end,
            "timed out waiting for {needle:?} from {subcommand:?}: stdout={text} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn status_and_msg_subcommands_drive_a_running_daemon() {
    let daemon = start();
    let socket = daemon.socket.as_path();

    let plain = cli(socket, &["status"]);
    assert!(plain.status.success());
    let plain = String::from_utf8_lossy(&plain.stdout).to_string();
    assert!(plain.contains("idle"), "{plain}");
    assert!(plain.contains("volume=100"), "{plain}");
    assert!(plain.contains("source=-"), "{plain}");

    let json = status_json(socket);
    assert!(json.contains("\"state\": \"idle\""), "{json}");
    assert!(json.contains("\"volume\": 100"), "{json}");

    // 没有源时控制命令也应返回 OK；状态由进程内引擎发布，空闲时保持默认值。
    // 播放中的状态变化由端到端测试覆盖。
    expect_ok(socket, &["msg", "volume", "42"]);
    expect_ok(socket, &["msg", "volume", "-5"]);
    expect_ok(socket, &["msg", "mute", "on"]);
    expect_ok(socket, &["msg", "pause"]);
    expect_ok(socket, &["msg", "toggle"]);
    expect_ok(socket, &["msg", "stop"]);

    // 坏参数在 CLI 层就失败，不该把请求发给 daemon
    assert!(!cli(socket, &["msg", "mute", "maybe"]).status.success());
    assert!(!cli(socket, &["msg", "frobnicate"]).status.success());

    expect_ok(socket, &["msg", "quit"]);
    wait_until(deadline(5), || !daemon.socket.exists(), "socket cleanup");
}

#[test]
fn wire_requests_are_decoded_by_the_shared_clap_definition() {
    let daemon = start();
    let stream = UnixStream::connect(&daemon.socket).unwrap();
    let mut reader = BufReader::new(&stream);
    let mut ready = String::new();
    reader.read_line(&mut ready).unwrap();
    assert_eq!(ready.trim_end(), "EVENT ready");

    let mut writer = &stream;
    writeln!(writer, r#"["status"]"#).unwrap();
    writer.flush().unwrap();
    loop {
        let mut reply = String::new();
        assert!(reader.read_line(&mut reply).unwrap() > 0);
        if reply.starts_with("EVENT ") {
            continue;
        }
        assert!(reply.starts_with("STATUS {"), "{reply}");
        break;
    }

    // 坏请求在服务端同样由 clap 拒绝，回一条单行 ERR 而不是断开连接
    writeln!(writer, r#"["msg","frobnicate"]"#).unwrap();
    writer.flush().unwrap();
    loop {
        let mut reply = String::new();
        assert!(reader.read_line(&mut reply).unwrap() > 0);
        if reply.starts_with("EVENT ") {
            continue;
        }
        assert!(reply.starts_with("ERR "), "{reply}");
        assert!(!reply.trim_end().contains('\n'));
        break;
    }

    writeln!(writer, r#"["msg","quit"]"#).unwrap();
    writer.flush().unwrap();
    wait_until(deadline(5), || !daemon.socket.exists(), "socket cleanup");
}

/// `close` 只关闭进程内引擎，daemon 的 socket 与列表必须继续可用。
#[test]
fn close_stops_only_the_engine_and_keeps_the_daemon_alive() {
    let daemon = start_with_env(&[], &[("DISPLAY", None), ("WAYLAND_DISPLAY", None)]);
    let socket = daemon.socket.as_path();

    // 没有源时 close 是无害的 no-op
    expect_ok(socket, &["msg", "close"]);
    let json = status_json(socket);
    assert!(json.contains("\"state\": \"idle\""), "{json}");

    // 重复 close 仍然安全，daemon 继续响应
    expect_ok(socket, &["msg", "close"]);
    assert!(cli(socket, &["status"]).status.success());

    expect_ok(socket, &["msg", "quit"]);
    wait_until(deadline(5), || !daemon.socket.exists(), "socket cleanup");
}

#[test]
fn daemon_not_running_gives_a_clean_error() {
    let missing = unique_socket();
    let out = cli(&missing, &["status"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("cannot connect"), "{stderr}");
}

#[test]
fn events_are_broadcast_to_every_connected_client() {
    // 直接连 wire 协议验证广播；clap 客户端会自行跳过 EVENT 行
    let daemon = start();
    let first = UnixStream::connect(&daemon.socket).unwrap();
    let second = UnixStream::connect(&daemon.socket).unwrap();
    let mut first_reader = BufReader::new(&first);
    let mut second_reader = BufReader::new(&second);
    for reader in [&mut first_reader, &mut second_reader] {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "EVENT ready");
    }

    let mut sender = &first;
    // wire 请求是 `crate::command` 编码的一行 JSON argv；clap 子命令走同一套定义
    writeln!(sender, r#"["msg","quit"]"#).unwrap();
    sender.flush().unwrap();

    let mut saw_bye = false;
    for _ in 0..5 {
        let mut line = String::new();
        if first_reader.read_line(&mut line).unwrap() == 0 {
            break;
        }
        saw_bye |= line.trim_end() == "OK bye";
    }
    let mut saw_shutdown = false;
    for _ in 0..5 {
        let mut line = String::new();
        if second_reader.read_line(&mut line).unwrap() == 0 {
            break;
        }
        saw_shutdown |= line.trim_end().starts_with("EVENT shutdown");
    }
    assert!(saw_bye, "commanding client must get its reply");
    assert!(
        saw_shutdown,
        "other clients must receive the shutdown broadcast"
    );
    wait_until(deadline(5), || !daemon.socket.exists(), "socket cleanup");
}

#[test]
fn playlist_crud_and_navigation_are_msg_subcommands() {
    let daemon = start();
    let socket = daemon.socket.as_path();

    let empty = status_json(socket);
    assert!(empty.contains("\"playlist\": []"), "{empty}");
    let shown = wait_for_output(socket, &["status", "--list"], "(empty playlist)");
    assert!(shown.contains("(empty playlist)"), "{shown}");

    // set 一次下发多条，路径里的空格必须原样保住
    expect_ok(
        socket,
        &["msg", "playlist", "set", "a.mp4", "/tmp/b c.mkv", "d.mp4"],
    );
    let json = status_json(socket);
    assert!(json.contains("\"playlist_pos\": 1"), "{json}");
    assert!(json.contains("/tmp/b c.mkv"), "{json}");

    // 列表信息在 status 下（对标 pigma 的 status -L），用 > 标出当前项
    let listing = wait_for_output(socket, &["status", "--list"], "> 1   a.mp4");
    assert!(listing.contains("/tmp/b c.mkv"), "{listing}");
    let listed = wait_for_output(socket, &["status", "-L", "--json"], "\"playlist_pos\": 1");
    assert!(listed.contains("\"playlist\""), "{listed}");

    // 两种追加写法都不打断当前项
    expect_ok(socket, &["msg", "playlist", "add", "e.mp4"]);
    expect_ok(socket, &["msg", "load", "--append", "f.mp4"]);
    let json = status_json(socket);
    assert!(json.contains("f.mp4"), "{json}");
    assert!(json.contains("\"playlist_pos\": 1"), "{json}");

    // 跳转：go / prev / next
    expect_ok(socket, &["msg", "playlist", "go", "3"]);
    wait_for_output(socket, &["status", "--json"], "\"playlist_pos\": 3");
    expect_ok(socket, &["msg", "playlist", "prev"]);
    wait_for_output(socket, &["status", "--json"], "\"playlist_pos\": 2");
    expect_ok(socket, &["msg", "playlist", "next"]);
    wait_for_output(socket, &["status", "--json"], "\"playlist_pos\": 3");

    // 移除：按 1-based 位置 + 按精确路径，可一次给多个目标
    expect_ok(socket, &["msg", "playlist", "remove", "1", "f.mp4"]);
    let json = wait_for_output(socket, &["status", "--json"], "\"playlist_pos\": 2");
    assert!(!json.contains("a.mp4"), "{json}");
    assert!(!json.contains("f.mp4"), "{json}");

    // 越界 / 未知目标在 daemon 侧回 ERR，CLI 非零退出
    assert!(
        !cli(socket, &["msg", "playlist", "remove", "999"])
            .status
            .success()
    );
    assert!(
        !cli(socket, &["msg", "playlist", "go", "999"])
            .status
            .success()
    );
    expect_ok(socket, &["msg", "playlist", "go", "1"]);
    assert!(!cli(socket, &["msg", "playlist", "prev"]).status.success());

    expect_ok(socket, &["msg", "playlist", "clear"]);
    let json = wait_for_output(socket, &["status", "--json"], "\"playlist_pos\": 0");
    assert!(json.contains("\"playlist\": []"), "{json}");

    expect_ok(socket, &["msg", "quit"]);
    wait_until(deadline(5), || !daemon.socket.exists(), "socket cleanup");
}

#[test]
fn startup_sources_become_the_whole_playlist() {
    let daemon = start_with(&["one.mp4", "two.mkv", "three.ts"]);
    let socket = daemon.socket.as_path();

    let json = status_json(socket);
    assert!(json.contains("\"playlist_pos\": 1"), "{json}");
    let listing = wait_for_output(socket, &["status", "--list"], "three.ts");
    assert!(listing.contains("> 1   one.mp4"), "{listing}");
    assert!(listing.contains("  3   three.ts"), "{listing}");

    expect_ok(socket, &["msg", "playlist", "next"]);
    wait_for_output(socket, &["status", "--json"], "\"playlist_pos\": 2");
    expect_ok(socket, &["msg", "quit"]);
    wait_until(deadline(5), || !daemon.socket.exists(), "socket cleanup");
}

/// 端到端：daemon 的进程内引擎真实播放，`status` 能看到进度回报。
///
/// 需要 `ffmpeg` 生成测试媒体；没有则跳过（不把环境缺失算失败）。
/// 清空显示环境，强制走纯音频引擎，避免 CI 无显示服务器。
#[test]
fn daemon_engine_reports_progress() {
    let ffmpeg = which_ffmpeg();
    let Some(_ffmpeg) = ffmpeg else {
        eprintln!("skipping: ffmpeg not found");
        return;
    };
    let media = std::env::temp_dir().join(format!("auv-e2e-{}.mp4", std::process::id()));
    let built = Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=8:size=160x120:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=8",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&media)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !built {
        eprintln!("skipping: ffmpeg could not build the test clip");
        return;
    }

    let daemon = start_with_env(&[], &[("DISPLAY", None), ("WAYLAND_DISPLAY", None)]);
    let socket = daemon.socket.as_path();
    // 无源：状态空闲、无当前源
    let idle = status_json(socket);
    assert!(idle.contains("\"state\": \"idle\""), "{idle}");

    expect_ok(socket, &["msg", "load", media.to_str().unwrap()]);
    // 进程内引擎开始播放：state 变成 playing，source 指向该文件
    let playing = wait_for_output(socket, &["status", "--json"], "\"state\": \"playing\"");
    assert!(playing.contains("\"source\": \""), "{playing}");

    // 暂停即时生效（音频引擎在播放中处理命令）
    expect_ok(socket, &["msg", "pause"]);
    wait_for_output(socket, &["status", "--json"], "\"state\": \"paused\"");

    // close 只关闭引擎；daemon 仍能应答 status
    expect_ok(socket, &["msg", "close"]);
    wait_for_output(socket, &["status", "--json"], "\"state\": \"idle\"");

    // close 之后 play 用列表当前项重建引擎
    expect_ok(socket, &["msg", "play"]);
    wait_for_output(socket, &["status", "--json"], "\"state\": \"playing\"");
    expect_ok(socket, &["msg", "close"]);
    wait_for_output(socket, &["status", "--json"], "\"state\": \"idle\"");

    expect_ok(socket, &["msg", "quit"]);
    wait_until(deadline(5), || !daemon.socket.exists(), "socket cleanup");
    let _ = std::fs::remove_file(&media);
}

fn which_ffmpeg() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("ffmpeg"))
        .find(|candidate| candidate.is_file())
}
