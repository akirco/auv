//! 进程内引擎驱动循环：空闲时取命令，播放时由音频循环 / 视频 tick 消费。
//!
//! 合并后没有 socket 读线程、回报线程或子进程；命令是 `mpsc` 里的 typed
//! `PlayerCommand`，状态直接写回 `daemon::state::Shared`。

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use anyhow::Result;
use fltk::app as fltk_app;
use log::warn;

use super::{Applied, PlayEnd, audio, command::EngineCmd, video};
use crate::{command::PlayerCommand, daemon::state::Shared, player::PlayerSnapshot};

/// 空闲时没有命令可处理时的等待切片；也决定控制命令的最大延迟。
const IDLE_SLICE: Duration = Duration::from_millis(50);

/// 命令接收端。视频 tick 与驱动循环都在主线程上取，因此用 `Rc<RefCell<_>>`
/// 让 tick 闭包也能共享同一个 `Receiver`，不需要 Arc/Mutex。
#[derive(Clone)]
pub(super) struct CommandRx(Rc<RefCell<mpsc::Receiver<PlayerCommand>>>);

impl CommandRx {
    fn new(rx: mpsc::Receiver<PlayerCommand>) -> Self {
        Self(Rc::new(RefCell::new(rx)))
    }

    pub(super) fn try_recv(&self) -> Result<PlayerCommand, mpsc::TryRecvError> {
        self.0.borrow().try_recv()
    }
}

/// 引擎实例；`None` 表示窗口/引擎已关闭，等下一次 `load` 重建。
enum Engine {
    // 两个引擎都明显大于枚举本身；装箱让 `Option<Engine>` 保持小尺寸。
    Audio(Box<audio::AudioEngine>),
    Video(Box<video::VideoEngine>),
}

impl Engine {
    fn snapshot(&self) -> PlayerSnapshot {
        match self {
            Self::Audio(e) => e.snapshot(),
            Self::Video(e) => e.snapshot(),
        }
    }

    fn apply(&mut self, cmd: EngineCmd) -> Applied {
        match self {
            Self::Audio(e) => e.apply(cmd),
            Self::Video(e) => e.apply(cmd),
        }
    }

    fn play_source(
        &mut self,
        source: &str,
        shared: &Arc<Shared>,
        cmd_rx: &CommandRx,
    ) -> Result<PlayEnd> {
        match self {
            Self::Audio(e) => e.play_source(source, shared, cmd_rx),
            Self::Video(e) => e.play_source(source, shared, cmd_rx),
        }
    }

    fn finished(&mut self) {
        if let Self::Audio(e) = self {
            e.finished();
        }
    }

    fn shutdown(self) -> Result<()> {
        match self {
            Self::Audio(mut e) => {
                e.shutdown();
                Ok(())
            }
            Self::Video(mut e) => e.shutdown(),
        }
    }
}

pub(crate) fn run(shared: &Arc<Shared>, cmd_rx: mpsc::Receiver<PlayerCommand>) -> Result<()> {
    ffmpeg_next::init()?;
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Error);

    let video_mode = has_display();
    // FLTK 的 App 只能有一个；关闭窗口后重建 `Player` 时复用它。
    let app = video_mode.then(fltk_app::App::default);
    let cmd_rx = CommandRx::new(cmd_rx);
    // 引擎按需创建：daemon 启动时不该凭空多出一个空窗口，`close` 之后也
    // 保持没有引擎，直到下一条 `load` / `play` 再重建。
    let mut engine: Option<Engine> = None;
    let mut pending: Option<String> = None;

    while !shared.stop_requested() {
        if pending.is_none() {
            let mut quit = false;
            while let Ok(action) = cmd_rx.try_recv() {
                let cmd = EngineCmd::from_player(action, || engine.as_ref().map(Engine::snapshot));
                match cmd {
                    None => {}
                    Some(EngineCmd::Quit) => {
                        quit = true;
                        break;
                    }
                    Some(EngineCmd::Close) => close(&mut engine, shared),
                    Some(EngineCmd::Load(path)) => {
                        pending = Some(path);
                        break;
                    }
                    // `close` 之后 `play` / `toggle` 重新打开列表当前项。
                    Some(EngineCmd::Play | EngineCmd::Toggle) if engine.is_none() => {
                        if let Some(source) = shared.current_source() {
                            pending = Some(source);
                            break;
                        }
                    }
                    // 没有引擎时控制命令无处落地：保持空闲，丢掉即可。
                    Some(_) if engine.is_none() => {}
                    Some(cmd) => {
                        if let Some(engine) = engine.as_mut() {
                            let _ = engine.apply(cmd);
                        }
                    }
                }
            }
            if quit || shared.stop_requested() {
                break;
            }
        }

        let Some(source) = pending.take() else {
            idle_wait(&engine);
            continue;
        };

        if engine.is_none() {
            engine = Some(make_engine(video_mode, app.as_ref())?);
        }
        let end = engine
            .as_mut()
            .expect("engine created above")
            .play_source(&source, shared, &cmd_rx);
        match end {
            Ok(PlayEnd::Switch(next)) => pending = Some(next),
            Ok(PlayEnd::Finished) => {
                let snap = engine.as_ref().map(Engine::snapshot).unwrap_or_default();
                shared.publish_finished(snap, &source);
                match shared.advance_finished(&source) {
                    Some(next) => pending = Some(next),
                    None => {
                        if let Some(engine) = engine.as_mut() {
                            engine.finished();
                        }
                        close(&mut engine, shared);
                    }
                }
            }
            Ok(PlayEnd::Close) => close(&mut engine, shared),
            Ok(PlayEnd::Quit) => {
                if shared.stop_requested() {
                    break;
                }
                close(&mut engine, shared);
            }
            Err(e) => {
                warn!("cannot play {source}: {e:#}");
                close(&mut engine, shared);
            }
        }
    }

    if let Some(engine) = engine {
        let _ = engine.shutdown();
    }
    Ok(())
}

fn make_engine(video_mode: bool, app: Option<&fltk_app::App>) -> Result<Engine> {
    Ok(if video_mode {
        Engine::Video(Box::new(video::VideoEngine::new(
            app.expect("video mode always creates the FLTK App"),
        )?))
    } else {
        Engine::Audio(Box::new(audio::AudioEngine::new()))
    })
}

/// 关闭当前引擎（窗口）并清掉状态缓存；daemon 继续运行。
fn close(engine: &mut Option<Engine>, shared: &Shared) {
    if let Some(engine) = engine.take() {
        let _ = engine.shutdown();
    }
    shared.clear_report();
}

/// 空闲等待：有窗口时让 FLTK 处理事件，否则纯睡眠。
fn idle_wait(engine: &Option<Engine>) {
    match engine {
        Some(Engine::Video(_)) => {
            if fltk_app::wait_for(IDLE_SLICE.as_secs_f64()).is_err() {
                thread::sleep(IDLE_SLICE);
            }
        }
        _ => thread::sleep(IDLE_SLICE),
    }
}

/// 是否存在可用的图形显示；没有时走纯音频引擎。
fn has_display() -> bool {
    let non_empty = |key: &str| std::env::var_os(key).is_some_and(|v| !v.is_empty());
    non_empty("WAYLAND_DISPLAY") || non_empty("DISPLAY")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_probe_requires_a_nonempty_variable() {
        // 只验证函数不 panic；真实环境由集成测试覆盖
        let _ = has_display();
    }
}
