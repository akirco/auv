//! daemon 与进程内引擎共享的状态。
//!
//! socket 线程读列表/状态，引擎线程发布快照并推进列表；两边都只通过
//! `Mutex<View>` 交接，不再有 `PLAYER {json}` 回报或子进程通道。

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Instant,
};

use crate::{
    command::PlayerCommand,
    daemon::{
        ipc::Hub,
        playlist::{Playlist, Transition},
    },
    ipc::PlaybackState,
    player::PlayerSnapshot,
};

pub(crate) struct Shared {
    pub(crate) hub: Arc<Hub>,
    pub(crate) view: Mutex<View>,
    /// 播放命令出口；引擎线程持有接收端。有界：socket 线程用 `try_send`，
    /// 队列满时直接回 `ERR`，不阻塞控制线程、也不无限堆积。
    pub(crate) cmd_tx: mpsc::SyncSender<PlayerCommand>,
    stop: AtomicBool,
}

/// 播放列表 + 引擎最近一次发布的快照。
#[derive(Debug, Default)]
pub(crate) struct View {
    pub(crate) playlist: Playlist,
    /// 引擎最近一次快照；`None` 表示引擎空闲/已关闭
    pub(crate) report: Option<PlayerReport>,
    /// 收到上一条快照的时刻，用于判定 stalled
    pub(crate) last_report: Option<Instant>,
}

/// 引擎发布的状态子集；`StatusSnapshot` 的其余字段由列表补上。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlayerReport {
    pub(crate) state: PlaybackState,
    pub(crate) time_pos: f64,
    pub(crate) duration: f64,
    pub(crate) volume: u32,
    pub(crate) mute: bool,
    pub(crate) source: String,
}

impl Shared {
    pub(crate) fn new(hub: Arc<Hub>, cmd_tx: mpsc::SyncSender<PlayerCommand>) -> Self {
        Self {
            hub,
            view: Mutex::new(View::default()),
            cmd_tx,
            stop: AtomicBool::new(false),
        }
    }

    pub(crate) fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub(crate) fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// 发布一次播放快照；`source` 为空表示没有活跃源。
    pub(crate) fn publish(&self, snap: PlayerSnapshot, source: Option<&str>) {
        self.publish_report(PlayerReport {
            state: state_of(&snap, source.is_some()),
            time_pos: snap.time_pos,
            duration: snap.duration,
            volume: snap.volume,
            mute: snap.mute,
            source: source.unwrap_or("").to_string(),
        });
    }

    /// 明确发布「某个源已播完」：`state` 固定 `idle` 并带上源名。
    pub(crate) fn publish_finished(&self, snap: PlayerSnapshot, source: &str) {
        self.publish_report(PlayerReport {
            state: PlaybackState::Idle,
            time_pos: snap.time_pos,
            duration: snap.duration,
            volume: snap.volume,
            mute: snap.mute,
            source: source.to_string(),
        });
    }

    fn publish_report(&self, report: PlayerReport) {
        let mut view = lock(&self.view);
        view.report = Some(report);
        view.last_report = Some(Instant::now());
    }

    /// 关闭/出错后清掉缓存，`status` 回落到列表当前项与 idle。
    pub(crate) fn clear_report(&self) {
        let mut view = lock(&self.view);
        view.report = None;
        view.last_report = None;
    }

    /// 列表当前项；`close` 之后 `play` 用它重新打开引擎。
    pub(crate) fn current_source(&self) -> Option<String> {
        lock(&self.view).playlist.current().map(str::to_string)
    }

    /// 自然播完后推进列表；只有刚播完的源仍是当前项时才推进，
    /// 避免与并发的 `msg playlist` 编辑互相踩。
    pub(crate) fn advance_finished(&self, source: &str) -> Option<String> {
        let mut view = lock(&self.view);
        if view.playlist.current() != Some(source) {
            return None;
        }
        match view.playlist.next() {
            Transition::Load(next) => Some(next),
            Transition::Stop | Transition::None => None,
        }
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn state_of(snap: &PlayerSnapshot, has_source: bool) -> PlaybackState {
    if !has_source {
        PlaybackState::Idle
    } else if snap.paused {
        PlaybackState::Paused
    } else {
        PlaybackState::Playing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> (Arc<Shared>, mpsc::Receiver<PlayerCommand>) {
        let (tx, rx) = mpsc::sync_channel(8);
        (Arc::new(Shared::new(Arc::new(Hub::default()), tx)), rx)
    }

    fn snapshot(paused: bool) -> PlayerSnapshot {
        PlayerSnapshot {
            paused,
            time_pos: 1.0,
            duration: 2.0,
            volume: 100,
            mute: false,
            gl_ready: false,
        }
    }

    #[test]
    fn publish_tracks_play_pause_and_idle() {
        let (shared, _rx) = shared();
        shared.publish(snapshot(false), Some("/tmp/a.mp4"));
        assert_eq!(
            lock(&shared.view).report.as_ref().unwrap().state,
            PlaybackState::Playing
        );
        shared.publish(snapshot(true), Some("/tmp/a.mp4"));
        assert_eq!(
            lock(&shared.view).report.as_ref().unwrap().state,
            PlaybackState::Paused
        );
        shared.publish(snapshot(false), None);
        assert_eq!(
            lock(&shared.view).report.as_ref().unwrap().state,
            PlaybackState::Idle
        );
    }

    #[test]
    fn advance_only_moves_when_the_finished_source_is_current() {
        let (shared, _rx) = shared();
        lock(&shared.view)
            .playlist
            .set(vec!["a".into(), "b".into()]);
        assert_eq!(shared.advance_finished("stale"), None);
        assert_eq!(shared.advance_finished("a"), Some("b".into()));
        assert_eq!(shared.advance_finished("b"), None, "last entry stops");
    }
}
