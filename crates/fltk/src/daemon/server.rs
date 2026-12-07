//! daemon 主循环：播放列表 + IPC 协调 + 进程内播放引擎。
//!
//! 合并后 daemon 自己就是播放器：socket 线程只服务 `status` / `msg` 客户端，
//! 播放命令通过 `Shared::cmd_tx` 交给主线程上的引擎，状态由引擎直接写回
//! `Shared::view`。没有播放器子进程、`PLAYER hello` 或 `RELAY` 协议。

use std::{
    io::{BufRead, BufReader, Write},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use log::{info, warn};

use super::{
    DaemonOptions,
    ipc::Hub,
    playlist::Transition,
    state::{Shared, lock},
};
use crate::ipc::transport::{Listener, SocketGuard, Stream, bind};
use crate::{
    command::{IpcRequest, PlayerCommand},
    ipc::{
        OK, PlaybackState, StatusSnapshot, default_socket_path, error_line, event_line, status_line,
    },
};

const ACCEPT_IDLE: Duration = Duration::from_millis(50);
/// 控制命令队列上限。命令都很小、引擎消费很快；给一个足够大的余量，
/// 真被塞满说明调用方在狂刷，直接回 ERR 比无限堆积好。
const COMMAND_QUEUE: usize = 64;
// 引擎超过这个时长没有发布新状态，视为卡住（stalled）
const REPORT_TIMEOUT: Duration = Duration::from_millis(3000);

pub(crate) fn run(req: DaemonOptions) -> Result<()> {
    let path = req.socket.unwrap_or_else(default_socket_path);
    let (listener, guard): (Listener, SocketGuard) =
        bind(&path).with_context(|| format!("cannot listen on {}", path.display()))?;
    // stdout 只输出 socket 路径，方便脚本取用
    println!("{}", path.display());
    info!("daemon listening on {}", path.display());

    let (cmd_tx, cmd_rx) = mpsc::sync_channel(COMMAND_QUEUE);
    let shared = Arc::new(Shared::new(Arc::new(Hub::default()), cmd_tx));

    // 初始列表：命令先进入通道，引擎启动后立即消费。
    if !req.sources.is_empty() {
        let transition = lock(&shared.view).playlist.set(req.sources);
        if let Err(e) = send_transition(&shared, transition) {
            warn!("cannot queue the initial source: {e}");
        }
    }

    let serve_shared = Arc::clone(&shared);
    let server = thread::Builder::new()
        .name("auv-ipc-accept".to_string())
        .spawn(move || serve(listener, serve_shared))
        .context("cannot start the IPC accept thread")?;

    // 引擎必须占用主线程：视频路径要跑 FLTK 事件循环。
    let result = crate::engine::run(&shared, cmd_rx);
    shared.request_stop();
    let _ = server.join();
    drop(guard);
    result
}

/// socket 线程：accept 客户端，直到 `quit` 或引擎退出。
fn serve(listener: Listener, shared: Arc<Shared>) {
    while !shared.stop_requested() {
        match listener.accept() {
            Ok(stream) => {
                if let Err(e) = spawn_client(stream, Arc::clone(&shared)) {
                    warn!("cannot serve IPC client: {e}");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(ACCEPT_IDLE),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                warn!("IPC accept failed: {e}");
                break;
            }
        }
    }
    shared
        .hub
        .broadcast(&event_line("shutdown", "daemon exiting"));
    // 广播只是把行投进各客户端的写线程队列；立刻返回会让 socket 在写线程
    // 把最后一行刷出去之前就关闭。给写线程一点时间落盘。
    thread::sleep(Duration::from_millis(100));
}

/// 处理新连接：每个客户端一个读线程 + 一个写线程。
fn spawn_client(stream: Stream, shared: Arc<Shared>) -> std::io::Result<()> {
    let mut writer = stream.try_clone()?;
    let (id, tx, rx) = shared.hub.subscribe();
    thread::Builder::new()
        .name(format!("auv-ipc-write-{id}"))
        .spawn(move || {
            for line in rx {
                if writeln!(writer, "{line}")
                    .and_then(|()| writer.flush())
                    .is_err()
                {
                    break;
                }
            }
        })?;
    let _ = tx.send(event_line("ready", ""));

    thread::Builder::new()
        .name(format!("auv-ipc-read-{id}"))
        .spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                let reply = match IpcRequest::decode(&line) {
                    None => continue,
                    Some(Err(reason)) => error_line(&reason),
                    Some(Ok(request)) => handle(request, &shared),
                };
                if tx.send(reply).is_err() {
                    break;
                }
            }
            shared.hub.unsubscribe(id);
        })?;
    Ok(())
}

fn handle(request: IpcRequest, shared: &Shared) -> String {
    match request {
        IpcRequest::Status => status_reply(shared),
        IpcRequest::Msg { action } => apply(action, shared),
    }
}

fn apply(action: PlayerCommand, shared: &Shared) -> String {
    match action {
        PlayerCommand::Quit => {
            shared.request_stop();
            // 队列满也不影响退出：引擎每轮都会检查停止标志。
            let _ = shared.cmd_tx.try_send(PlayerCommand::Quit);
            "OK bye".to_string()
        }
        PlayerCommand::Close => reply(dispatch(shared, PlayerCommand::Close)),
        // 列表动作在 daemon 里完成，然后把「播放哪一条」交给引擎。
        PlayerCommand::Load { path, append } => {
            let mut view = lock(&shared.view);
            let before = view.playlist.clone();
            let transition = if append {
                view.playlist.add(vec![path])
            } else {
                view.playlist.replace_current(path)
            };
            match send_transition(shared, transition) {
                Ok(()) => OK.to_string(),
                Err(e) => {
                    // 队列满时撤销列表改动，避免 daemon 与引擎看到不同的列表。
                    view.playlist = before;
                    error_line(&e)
                }
            }
        }
        PlayerCommand::Playlist { action } => {
            let mut view = lock(&shared.view);
            let before = view.playlist.clone();
            let transition = match super::control::playlist_change_edit(&action, &mut view.playlist)
            {
                Ok(t) => t,
                Err(reason) => return error_line(&reason),
            };
            match send_transition(shared, transition) {
                Ok(()) => OK.to_string(),
                Err(e) => {
                    view.playlist = before;
                    error_line(&e)
                }
            }
        }
        // 非列表动作：直接交给引擎。
        other => reply(dispatch(shared, other)),
    }
}

/// 把命令投进有界队列；满/引擎已退出时返回给客户端的原因。
fn dispatch(shared: &Shared, cmd: PlayerCommand) -> Result<(), String> {
    shared.cmd_tx.try_send(cmd).map_err(|e| match e {
        mpsc::TrySendError::Full(_) => "player command queue is full; retry".to_string(),
        mpsc::TrySendError::Disconnected(_) => "player engine is not running".to_string(),
    })
}

fn reply(result: Result<(), String>) -> String {
    match result {
        Ok(()) => OK.to_string(),
        Err(reason) => error_line(&reason),
    }
}

/// 列表变更 → 引擎命令。`None` 表示当前播放不受影响。
fn send_transition(shared: &Shared, transition: Transition) -> Result<(), String> {
    let cmd = match transition {
        Transition::Load(path) => PlayerCommand::Load {
            path,
            append: false,
        },
        Transition::Stop => PlayerCommand::Stop,
        Transition::None => return Ok(()),
    };
    dispatch(shared, cmd)
}

fn status_reply(shared: &Shared) -> String {
    let view = lock(&shared.view);
    let (pause, time_pos, duration, volume, mute, source, state) = match &view.report {
        Some(r) => {
            let stalled = view
                .last_report
                .is_none_or(|t| t.elapsed() > REPORT_TIMEOUT);
            let state = if stalled && r.state != PlaybackState::Idle {
                PlaybackState::Stalled
            } else {
                r.state
            };
            (
                r.state == PlaybackState::Paused,
                r.time_pos,
                r.duration,
                r.volume,
                r.mute,
                r.source.clone(),
                state,
            )
        }
        // 引擎空闲/已关闭：用 daemon 自己的列表说明空闲
        None => (
            false,
            0.0,
            0.0,
            100,
            false,
            view.playlist.current().unwrap_or("").to_string(),
            PlaybackState::Idle,
        ),
    };
    let snapshot = StatusSnapshot {
        state,
        pause,
        time_pos,
        duration,
        volume,
        mute,
        source,
        playlist: view.playlist.entries().to_vec(),
        playlist_pos: view.playlist.position(),
    };
    match status_line(&snapshot) {
        Ok(line) => line,
        Err(e) => error_line(&format!("cannot encode status: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn shared() -> (Arc<Shared>, mpsc::Receiver<PlayerCommand>) {
        let (tx, rx) = mpsc::sync_channel(8);
        (Arc::new(Shared::new(Arc::new(Hub::default()), tx)), rx)
    }

    #[test]
    fn load_replaces_the_current_entry_and_reaches_the_engine() {
        let (shared, rx) = shared();
        assert_eq!(
            apply(
                PlayerCommand::Load {
                    path: "/tmp/a.mp4".into(),
                    append: false,
                },
                &shared
            ),
            OK
        );
        assert_eq!(
            rx.recv().unwrap(),
            PlayerCommand::Load {
                path: "/tmp/a.mp4".into(),
                append: false,
            }
        );
        assert_eq!(lock(&shared.view).playlist.current(), Some("/tmp/a.mp4"));
    }

    #[test]
    fn append_on_a_nonempty_playlist_does_not_touch_the_engine() {
        let (shared, rx) = shared();
        apply(
            PlayerCommand::Load {
                path: "a.mp4".into(),
                append: false,
            },
            &shared,
        );
        let _ = rx.recv().unwrap();

        apply(
            PlayerCommand::Load {
                path: "b.mp4".into(),
                append: true,
            },
            &shared,
        );
        assert!(rx.try_recv().is_err(), "append must not interrupt playback");
        assert_eq!(lock(&shared.view).playlist.entries(), &["a.mp4", "b.mp4"]);
    }

    #[test]
    fn a_full_command_queue_returns_an_error_instead_of_blocking() {
        let (tx, _rx) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared::new(Arc::new(Hub::default()), tx));
        assert_eq!(apply(PlayerCommand::Pause, &shared), OK);
        let reply = apply(PlayerCommand::Pause, &shared);
        assert!(reply.starts_with("ERR "), "{reply}");
        assert!(reply.contains("queue is full"), "{reply}");
    }

    #[test]
    fn a_rejected_load_rolls_the_playlist_back() {
        let (tx, _rx) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared::new(Arc::new(Hub::default()), tx));
        assert_eq!(
            apply(
                PlayerCommand::Load {
                    path: "a.mp4".into(),
                    append: false,
                },
                &shared
            ),
            OK
        );
        // 队列已满：第二次 load 必须失败，并且不能把列表改成 b.mp4
        let reply = apply(
            PlayerCommand::Load {
                path: "b.mp4".into(),
                append: false,
            },
            &shared,
        );
        assert!(reply.starts_with("ERR "), "{reply}");
        assert_eq!(lock(&shared.view).playlist.current(), Some("a.mp4"));
    }

    #[test]
    fn quit_stops_the_daemon_and_reaches_the_engine() {
        let (shared, rx) = shared();
        assert_eq!(apply(PlayerCommand::Quit, &shared), "OK bye");
        assert!(shared.stop_requested());
        assert_eq!(rx.recv().unwrap(), PlayerCommand::Quit);
    }

    #[test]
    fn close_only_touches_the_engine_not_the_playlist() {
        let (shared, rx) = shared();
        lock(&shared.view)
            .playlist
            .set(vec!["a.mp4".into(), "b.mp4".into()]);
        assert_eq!(apply(PlayerCommand::Close, &shared), OK);
        assert_eq!(rx.recv().unwrap(), PlayerCommand::Close);
        assert!(!shared.stop_requested());
        assert_eq!(lock(&shared.view).playlist.current(), Some("a.mp4"));
    }

    #[test]
    fn idle_status_falls_back_to_the_playlist_current_entry() {
        let (shared, _rx) = shared();
        lock(&shared.view).playlist.set(vec!["a.mp4".into()]);
        let line = status_reply(&shared);
        let json = line.strip_prefix("STATUS ").unwrap();
        let snapshot: StatusSnapshot = serde_json::from_str(json).unwrap();
        assert_eq!(snapshot.state, PlaybackState::Idle);
        assert_eq!(snapshot.source, "a.mp4");
        assert_eq!(snapshot.playlist_pos, 1);
    }

    #[test]
    fn a_fresh_report_is_not_reported_as_stalled() {
        let (shared, _rx) = shared();
        shared.publish(
            crate::player::PlayerSnapshot {
                time_pos: 1.0,
                duration: 10.0,
                volume: 100,
                ..crate::player::PlayerSnapshot::default()
            },
            Some("a.mp4"),
        );
        let line = status_reply(&shared);
        assert!(line.contains("\"state\":\"playing\""), "{line}");
    }

    #[test]
    fn an_old_report_becomes_stalled_but_idle_never_does() {
        let (shared, _rx) = shared();
        shared.publish(crate::player::PlayerSnapshot::default(), Some("a.mp4"));
        {
            let mut view = lock(&shared.view);
            view.last_report = Some(Instant::now() - REPORT_TIMEOUT - Duration::from_secs(1));
        }
        assert!(status_reply(&shared).contains("\"state\":\"stalled\""));

        shared.publish_finished(crate::player::PlayerSnapshot::default(), "a.mp4");
        {
            let mut view = lock(&shared.view);
            view.last_report = Some(Instant::now() - REPORT_TIMEOUT - Duration::from_secs(1));
        }
        assert!(status_reply(&shared).contains("\"state\":\"idle\""));
    }
}
