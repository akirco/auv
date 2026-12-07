//! 视频播放引擎：复用前台 `Player`（FLTK + OpenGL）。
//!
//! 只有存在显示环境时使用（`driver::has_display`）。播放循环与前台
//! `auv <file>` 完全一致：`Player::play_source` 内部驱动 FLTK 事件泵，直到源
//! 结束、用户关窗或收到 `Close`/`Quit`。
//!
//! `Player::play_source` 虽然阻塞到源结束，但它每轮事件泵都会调用 tick 回调；
//! 这里把「消费 daemon 命令」也放进 tick，因此 `pause` / `seek` / `volume` /
//! `mute` 在播放中途即时生效，新的 `load` 会立刻中止当前源并切到下一条。

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use fltk::{app as fltk_app, prelude::*, window::GlWindow};
use log::info;

use super::{Applied, PlayEnd, command::EngineCmd, driver::CommandRx};
use crate::{
    daemon::state::Shared,
    player::{Outcome, Player, PlayerSnapshot},
};

/// 播放期间状态回报的最小间隔（tick 每帧都调用，需节流）。
const REPORT_EVERY: Duration = Duration::from_millis(500);

pub(super) struct VideoEngine {
    player: Player,
    // 与 tick 闭包共享同一份源名，避免 load 时同字符串分配两次。
    source: Option<Arc<str>>,
    // 播放中收到的换源目标。跨多个源复用同一个 cell，避免每次起播都分配。
    // tick 与主循环都在 UI 线程，因此用 Rc<RefCell>，不用 Arc<Mutex>。
    switch: Rc<RefCell<Option<String>>>,
    // 播放中收到 Close：中止当前源后关闭窗口，但进程继续。
    close_requested: Rc<Cell<bool>>,
}

impl VideoEngine {
    /// 构建窗口与 `Player`。调用方必须已确认有显示环境。
    pub(super) fn new(app: &fltk_app::App) -> Result<Self> {
        // 上一次用户关窗会留下 FLTK 的退出标志；daemon 重建引擎时必须清掉，
        // 否则新窗口一进入事件泵就会被当成"已经退出"。
        fltk_app::program_should_quit(false);
        let screen = fltk_app::screen_size();
        let mut win = GlWindow::new(0, 0, 640, 480, "");
        win.set_mode(fltk::enums::Mode::Opengl3);
        win.set_xclass("auv");
        win.size_range(1, 1, 0, 0);
        win.end();
        info!("video engine ready");
        Ok(Self {
            player: Player::new(win, *app, screen, None),
            source: None,
            switch: Rc::new(RefCell::new(None)),
            close_requested: Rc::new(Cell::new(false)),
        })
    }

    pub(super) fn apply(&mut self, cmd: EngineCmd) -> Applied {
        match cmd {
            EngineCmd::Quit => Applied::Quit,
            EngineCmd::Close => Applied::Close,
            EngineCmd::Load(source) => Applied::Load(source),
            other => {
                // 立即应用能安全应用的控制；播放中无法生效的排队到源结束
                self.apply_now(other);
                Applied::Continue
            }
        }
    }

    /// 立即应用到 `Player`。`Player` 的控制方法只改原子字段，播放中途调用
    /// 本身是安全的（暂停门/音量都是 atomics），因此不需要排队。
    fn apply_now(&mut self, cmd: EngineCmd) {
        apply_control(&mut self.player, cmd);
    }

    pub(super) fn snapshot(&self) -> PlayerSnapshot {
        self.player.runtime_snapshot()
    }

    /// 阻塞播放一个源直到结束/关窗/换源。`tick` 在 UI 线程的每一轮事件里
    /// 消费 daemon 命令，因此播放中途的 `load` 能立刻切源，而不是等当前源播完。
    pub(super) fn play_source(
        &mut self,
        source: &str,
        shared: &Arc<Shared>,
        cmd_rx: &CommandRx,
    ) -> Result<PlayEnd> {
        let source: Arc<str> = Arc::from(source);
        self.source = Some(Arc::clone(&source));
        // 新源从非暂停开始；上一次的换源/关闭/退出请求也要清掉，
        // 否则第一轮 tick 就退出。
        self.player.set_pause(false);
        self.player.clear_abort();
        let shared = Arc::clone(shared);
        let label = Arc::clone(&source);
        let cmd_rx = cmd_rx.clone();
        // 上一次的请求应在返回时已经取走；清一下防御异常退出路径留下值。
        *self.switch.borrow_mut() = None;
        self.close_requested.set(false);
        let tick_switch = Rc::clone(&self.switch);
        let tick_close = Rc::clone(&self.close_requested);
        // tick 每帧都会调用：消费命令 + 节流到 REPORT_EVERY 才真正发布状态，
        // 避免每帧写锁。`play_source` 会阻塞整段片源，这是播放期间唯一
        // 能回到主循环的钩子。
        let mut last_sent = Instant::now() - REPORT_EVERY;
        self.player.set_tick(Box::new(move |p: &mut Player| {
            if shared.stop_requested() {
                p.abort();
                return;
            }
            // 播放中处理命令：暂停/定位/音量即时生效；Load/Close/Quit 立刻切走。
            while let Ok(action) = cmd_rx.try_recv() {
                let Some(cmd) = EngineCmd::from_player(action, || Some(p.runtime_snapshot()))
                else {
                    continue;
                };
                match cmd {
                    EngineCmd::Load(next) => {
                        *tick_switch.borrow_mut() = Some(next);
                        p.abort();
                        break;
                    }
                    EngineCmd::Close => {
                        tick_close.set(true);
                        p.abort();
                        break;
                    }
                    EngineCmd::Quit => {
                        p.abort();
                        break;
                    }
                    other => apply_control(p, other),
                }
            }
            if last_sent.elapsed() >= REPORT_EVERY {
                shared.publish(p.runtime_snapshot(), Some(label.as_ref()));
                last_sent = Instant::now();
            }
        }));
        let outcome = self.player.play_source(&source);
        // 播完清掉 tick，避免回调持有过期的 shared/source
        self.player.clear_tick();
        self.source = None;
        let next = self.switch.borrow_mut().take();
        Ok(play_end(outcome, next, self.close_requested.get()))
    }

    pub(super) fn shutdown(&mut self) -> Result<()> {
        self.source = None;
        // 一个源都没播过就退出（daemon 让引擎闲置、请求丢失等）不是故障：
        // `finish` 的「No media source」只对前台 `auv <file>` 有意义，
        // 这里降级成日志，避免 daemon 日志里出现惊悚的 Error。
        match self.player.finish() {
            Ok(()) => Ok(()),
            Err(e) => {
                info!("player engine exited without playing a source: {e}");
                Ok(())
            }
        }
    }
}

/// 把控制类命令立即应用到 `Player`。暂停门/音量等都是 atomics，播放中途
/// 调用本身是安全的；`Load` / `Close` / `Quit` 由调用方处理，不会传到这里。
fn apply_control(player: &mut Player, cmd: EngineCmd) {
    match cmd {
        EngineCmd::Play => player.set_pause(false),
        EngineCmd::Pause => player.set_pause(true),
        EngineCmd::Toggle => {
            let paused = player.runtime_snapshot().paused;
            player.set_pause(!paused);
        }
        EngineCmd::Stop => player.set_pause(true),
        EngineCmd::Seek(target) => player.seek(target),
        EngineCmd::Volume(level) => player.set_volume(level),
        EngineCmd::Mute(on) => player.set_mute(on),
        EngineCmd::Load(_) | EngineCmd::Close | EngineCmd::Quit => {}
    }
}

/// 播放中收到换源/关闭请求时，`Player` 会以 `Quit` 结束当前源；请求必须优先
/// 于退出判定，否则引擎会被旧源结束误当成「用户关窗」而停住。
fn play_end(outcome: Outcome, next: Option<String>, close: bool) -> PlayEnd {
    if close {
        PlayEnd::Close
    } else {
        match next {
            Some(next) => PlayEnd::Switch(next),
            None if outcome == Outcome::Ended => PlayEnd::Finished,
            None => PlayEnd::Quit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_requested_switch_wins_over_the_aborted_outcome() {
        assert_eq!(
            play_end(Outcome::Quit, Some("next.mp4".into()), false),
            PlayEnd::Switch("next.mp4".into())
        );
        assert_eq!(play_end(Outcome::Ended, None, false), PlayEnd::Finished);
        assert_eq!(play_end(Outcome::Failed, None, false), PlayEnd::Quit);
        assert_eq!(play_end(Outcome::Quit, None, false), PlayEnd::Quit);
    }

    #[test]
    fn a_requested_close_wins_over_switch_and_quit() {
        assert_eq!(
            play_end(Outcome::Quit, Some("next.mp4".into()), true),
            PlayEnd::Close
        );
        assert_eq!(play_end(Outcome::Ended, None, true), PlayEnd::Close);
    }
}
