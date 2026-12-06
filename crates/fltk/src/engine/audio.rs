//! 纯音频播放引擎：不创建 FLTK App / 窗口 / GL 上下文。
//!
//! 用于 daemon 在无显示环境（`DISPLAY` / `WAYLAND_DISPLAY` 都没有）时。
//! 直接使用 `auv-core` 的 `SourceSession`：线程装配、音频输出、主时钟与
//! seek 全部由核心完成；这里负责打开源、驱动 `poll()` 循环、应用暂停/定位/
//! 音量/静音，并把状态做成 `PlayerSnapshot` 交给 `Shared`。
//!
//! 进度说明：纯音频模式没有视频帧，核心不回传 `pts_sec`，所以这里用
//! 「起播墙钟 - 累计暂停」估算 `time_pos`。`seek` 后按目标秒数重置基准。
//! 这是近似值（与真实采样时钟相差一个输出缓冲级别），`status` 展示足够；
//! 精确到采样级需要核心导出采样时钟，属于后续优化。

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use auv_core::{
    AudioOutput, FrameEvent, FrontendBridge, OpenedInput, PlayerState, SessionInputs,
    SourceSession, demux::extract_streams, duration_sec, media_open::open_input_with_cancel,
    reap_child,
};
use log::info;

use super::{Applied, PlayEnd, command::EngineCmd, driver::CommandRx};
use crate::{daemon::state::Shared, player::PlayerSnapshot};

/// 轮询间隔：核心的帧事件在本模式只有 End/Idle，10ms 足够且不空转。
const POLL_SLICE: Duration = Duration::from_millis(10);
/// 播放期间的状态回报节奏；阻塞播放时外层主循环无法自己发。
const REPORT_EVERY: Duration = Duration::from_millis(500);

/// 估算进度用的暂停账本：起播基准 + 暂停累计。
struct Progress {
    base_sec: f64,
    started: Instant,
    paused_at: Option<Instant>,
    paused_total: Duration,
}

impl Progress {
    fn new() -> Self {
        Self {
            base_sec: 0.0,
            started: Instant::now(),
            paused_at: None,
            paused_total: Duration::ZERO,
        }
    }

    /// 从 0 重新计时（每个新源开始）。
    fn restart(&mut self) {
        self.base_sec = 0.0;
        self.started = Instant::now();
        self.paused_at = None;
        self.paused_total = Duration::ZERO;
    }

    /// seek 后把基准跳到目标点，并从此刻重新计时。
    fn seek(&mut self, target: f64) {
        self.base_sec = target.max(0.0);
        self.started = Instant::now();
        self.paused_at = None;
        self.paused_total = Duration::ZERO;
    }

    fn pause(&mut self) {
        if self.paused_at.is_none() {
            self.paused_at = Some(Instant::now());
        }
    }

    fn resume(&mut self) {
        if let Some(at) = self.paused_at.take() {
            self.paused_total += at.elapsed();
        }
    }

    fn secs(&self) -> f64 {
        let mut elapsed = self.started.elapsed();
        if let Some(at) = self.paused_at {
            elapsed = at.duration_since(self.started);
        }
        let played = elapsed.saturating_sub(self.paused_total).as_secs_f64();
        self.base_sec + played.max(0.0)
    }
}

/// 音频引擎。持有跨源共享的 `PlayerState` 与一次探测好的音频设备。
pub(super) struct AudioEngine {
    state: PlayerState,
    audio: AudioOutput,
    events: Arc<FrontendBridge>,
    source: Option<String>,
    paused: Arc<AtomicBool>,
    volume: Arc<AtomicU32>,
    progress: Progress,
    duration: f64,
}

impl AudioEngine {
    /// 探测音频设备并初始化共享状态。`wake` 回调在音频模式没有事件循环可
    /// 唤醒，给一个空实现：
    pub(super) fn new() -> Self {
        let audio = AudioOutput::detect();
        info!("audio-only engine ready");
        Self {
            state: PlayerState::new(),
            audio,
            events: Arc::new(FrontendBridge::new(|| {})),
            source: None,
            paused: Arc::new(AtomicBool::new(false)),
            volume: Arc::new(AtomicU32::new(100)),
            progress: Progress::new(),
            duration: 0.0,
        }
    }

    /// 执行一条命令。`Load` 返回后由调用方调用 `play_source` 阻塞播放。
    pub(super) fn apply(&mut self, cmd: EngineCmd) -> Applied {
        match cmd {
            EngineCmd::Quit => Applied::Quit,
            EngineCmd::Close => Applied::Close,
            EngineCmd::Load(source) => Applied::Load(source),
            EngineCmd::Stop => {
                self.set_paused(true);
                self.source = None;
                Applied::Continue
            }
            EngineCmd::Play => {
                self.set_paused(false);
                Applied::Continue
            }
            EngineCmd::Pause => {
                self.set_paused(true);
                Applied::Continue
            }
            EngineCmd::Toggle => {
                let now = !self.paused.load(Ordering::Relaxed);
                self.set_paused(now);
                Applied::Continue
            }
            EngineCmd::Seek(target) => {
                let target = target.max(0.0);
                if let Some(ctl) = self.state.seek_handle.borrow().as_ref() {
                    ctl.request(target);
                    // 暂停中的解码线程要立刻醒来处理 seek
                    self.state.paused.wake();
                }
                self.progress.seek(target);
                Applied::Continue
            }
            EngineCmd::Volume(level) => {
                self.volume.store(level, Ordering::Relaxed);
                self.state.volume.store(level, Ordering::Relaxed);
                Applied::Continue
            }
            EngineCmd::Mute(on) => {
                self.state.mute.store(on, Ordering::Relaxed);
                Applied::Continue
            }
        }
    }

    /// 设置暂停并记账，避免重复 toggle 把状态翻回去。
    fn set_paused(&mut self, paused: bool) {
        if self.paused.load(Ordering::Relaxed) == paused {
            return;
        }
        self.paused.store(paused, Ordering::Relaxed);
        if self.state.paused.is_paused() != paused {
            self.state.paused.toggle();
        }
        if paused {
            self.progress.pause();
        } else {
            self.progress.resume();
        }
    }

    /// 当前进度/时长/音量快照，供 IPC 回报。
    pub(super) fn snapshot(&self) -> PlayerSnapshot {
        PlayerSnapshot {
            paused: self.paused.load(Ordering::Relaxed),
            time_pos: if self.source.is_some() {
                self.progress.secs().min(self.max_time())
            } else {
                0.0
            },
            duration: self.duration,
            volume: self.volume.load(Ordering::Relaxed),
            mute: self.state.mute.load(Ordering::Relaxed),
            gl_ready: false,
        }
    }

    fn max_time(&self) -> f64 {
        if self.duration > 0.0 {
            self.duration
        } else {
            f64::INFINITY
        }
    }

    pub(super) fn current_source(&self) -> Option<&str> {
        self.source.as_deref()
    }

    /// 打开并阻塞播放一个源，直到结束、daemon 请求停止、或收到
    /// `Load`/`Close`/`Quit`。播放期间**持续处理命令队列**（暂停/定位/音量/
    /// 静音都在这里即时生效），并按 `REPORT_EVERY` 的节奏发布进度——否则阻塞
    /// 期间外层主循环既无法响应 daemon 的控制，也无法让 `status` 看到进度。
    ///
    /// 返回 `PlayEnd` 告诉调用方接下来做什么。
    pub(super) fn play_source(
        &mut self,
        source: &str,
        shared: &Arc<Shared>,
        cmd_rx: &CommandRx,
    ) -> Result<PlayEnd> {
        self.source = Some(source.to_string());
        self.progress.restart();
        self.duration = 0.0;
        // 新源从非暂停开始（与前台模式一致：换源恢复播放）
        if self.paused.load(Ordering::Relaxed) {
            self.paused.store(false, Ordering::Relaxed);
        }
        if self.state.paused.is_paused() {
            self.state.paused.reset();
        }

        let mut opened = open_input_with_cancel(source, None)
            .map_err(|e| anyhow::anyhow!("cannot open {source}: {e:#}"))?;
        self.duration = duration_sec(&opened.ictx);
        let info = match extract_streams(&opened.ictx) {
            Ok(info) => info,
            Err(e) => {
                reap_child(&mut opened.child);
                return Err(anyhow::anyhow!(
                    "cannot extract streams from {source}: {e:#}"
                ));
            }
        };
        let OpenedInput {
            ictx,
            child,
            watchdog,
            seekable,
        } = opened;
        let mut session = SourceSession::new(SessionInputs {
            ictx,
            ytdlp_child: child,
            watchdog,
            info,
            dur: self.duration,
            paused: self.state.paused.clone(),
            volume: self.state.volume.clone(),
            mute: self.state.mute.clone(),
            audio: &self.audio,
            events: self.events.clone(),
            seekable,
        });
        session.start(&self.state);

        let mut last_tick = Instant::now();
        loop {
            if shared.stop_requested() {
                session.shutdown();
                self.source = None;
                return Ok(PlayEnd::Quit);
            }
            // 播放中处理命令：暂停/定位/音量即时生效；Load/Close/Quit 立刻切走
            while let Ok(action) = cmd_rx.try_recv() {
                let Some(cmd) = EngineCmd::from_player(action, || Some(self.snapshot())) else {
                    continue;
                };
                match self.apply(cmd) {
                    Applied::Quit => {
                        session.shutdown();
                        self.source = None;
                        return Ok(PlayEnd::Quit);
                    }
                    Applied::Close => {
                        session.shutdown();
                        self.source = None;
                        return Ok(PlayEnd::Close);
                    }
                    Applied::Load(next) => {
                        session.shutdown();
                        self.source = None;
                        return Ok(PlayEnd::Switch(next));
                    }
                    Applied::Continue => {}
                }
            }
            match session.poll() {
                FrameEvent::End | FrameEvent::Disconnected => {
                    session.shutdown();
                    // 保留 source 与 duration：外层要在 `Finished` 后先发布一条
                    // 带该源的 idle 状态，再决定是否推进列表
                    return Ok(PlayEnd::Finished);
                }
                _ => {
                    if last_tick.elapsed() >= REPORT_EVERY {
                        shared.publish(self.snapshot(), self.current_source());
                        last_tick = Instant::now();
                    }
                    std::thread::sleep(POLL_SLICE);
                }
            }
        }
    }

    pub(super) fn shutdown(&mut self) {
        self.source = None;
    }

    /// 一条源播完、且不再续播下一条时调用：清掉当前源与进度。
    pub(super) fn finished(&mut self) {
        self.source = None;
        self.duration = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_tracks_playback_and_pause() {
        let mut p = Progress::new();
        // 立即读取近似 0
        assert!(p.secs() < 0.5);
        p.pause();
        let paused_value = p.secs();
        std::thread::sleep(Duration::from_millis(20));
        // 暂停期间不推进
        assert_eq!(p.secs(), paused_value);
        p.resume();
        p.seek(42.0);
        assert!(p.secs() >= 42.0 && p.secs() < 43.0);
    }

    #[test]
    fn restart_resets_the_base() {
        let mut p = Progress::new();
        p.seek(100.0);
        p.restart();
        assert!(p.secs() < 0.5);
    }
}
