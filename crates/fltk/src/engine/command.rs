//! 播放引擎里「命令」与「引擎」的共享定义。
//!
//! daemon 把 `PlayerCommand` 通过进程内通道交给引擎；两种引擎（音频 / 视频）
//! 都要把同一组命令映射成自己的动作。为了让映射只写一遍，这里定义：
//!
//! - `EngineCmd`：命令对引擎的中立表述（播放 / 暂停 / 定位 / 音量 / 静音 /
//!   载入 / 关闭 / 退出），两种引擎各自实现怎样执行它；
//! - `EngineCmd::from_player`：把 `PlayerCommand`（含相对量）折叠成
//!   `EngineCmd`，相对量在这里用引擎给出的当前值换算——只有引擎知道实时进度。
//!
//! 这样音频、视频两条路径不必各写一遍 `match`，也不必各算一遍相对量。

use crate::{
    command::{Number, PlayerCommand},
    player::PlayerSnapshot,
};

/// 命令对引擎的中立表述。相对量已经在此换算成绝对值。
#[derive(Debug, Clone, PartialEq)]
pub(super) enum EngineCmd {
    Quit,
    /// 关闭窗口/引擎，但进程继续（daemon 保留 socket 与列表）。
    Close,
    /// 载入并播放这个源（替换当前源）
    Load(String),
    /// 停止当前源（保留引擎）
    Stop,
    Play,
    Pause,
    Toggle,
    Seek(f64),
    Volume(u32),
    Mute(bool),
}

impl EngineCmd {
    /// 把 `PlayerCommand` 折成 `EngineCmd`。`current` 返回引擎当前快照，
    /// 用于换算有符号增量；`None` 表示没有活跃源。
    ///
    /// 返回 `None` 表示这条命令与引擎无关（例如列表编辑由 daemon 持有）。
    pub(super) fn from_player(
        action: PlayerCommand,
        current: impl FnOnce() -> Option<PlayerSnapshot>,
    ) -> Option<EngineCmd> {
        Some(match action {
            PlayerCommand::Quit => EngineCmd::Quit,
            PlayerCommand::Close => EngineCmd::Close,
            PlayerCommand::Load { path, append } => {
                if append {
                    // 追加只改列表，不打断当前播放：daemon 决定何时 go
                    return None;
                }
                EngineCmd::Load(path)
            }
            PlayerCommand::Stop => EngineCmd::Stop,
            PlayerCommand::Play => EngineCmd::Play,
            PlayerCommand::Pause => EngineCmd::Pause,
            PlayerCommand::Toggle => EngineCmd::Toggle,
            PlayerCommand::Seek { seconds } => {
                let base = current().map_or(0.0, |s| s.time_pos);
                EngineCmd::Seek(resolve(seconds, base))
            }
            PlayerCommand::Volume { level } => {
                let base = f64::from(current().map_or(100, |s| s.volume));
                EngineCmd::Volume(resolve(level, base).clamp(0.0, 200.0) as u32)
            }
            PlayerCommand::Mute { state } => EngineCmd::Mute(state.is_on()),
            // 列表编辑由 daemon 持有，这里不参与
            PlayerCommand::Playlist { .. } => return None,
        })
    }
}

/// 绝对值原样返回；相对值加到 `base` 上。
fn resolve(value: Number, base: f64) -> f64 {
    match value.delta() {
        Some(d) => base + d,
        None => value.absolute(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::Switch;

    fn none() -> Option<PlayerSnapshot> {
        None
    }

    #[test]
    fn absolute_commands_pass_through() {
        assert_eq!(
            EngineCmd::from_player(
                PlayerCommand::Seek {
                    seconds: Number::Absolute(12.5)
                },
                none
            ),
            Some(EngineCmd::Seek(12.5))
        );
        assert_eq!(
            EngineCmd::from_player(PlayerCommand::Mute { state: Switch::On }, none),
            Some(EngineCmd::Mute(true))
        );
        assert_eq!(
            EngineCmd::from_player(PlayerCommand::Close, none),
            Some(EngineCmd::Close)
        );
        assert_eq!(
            EngineCmd::from_player(PlayerCommand::Quit, none),
            Some(EngineCmd::Quit)
        );
    }

    #[test]
    fn relative_commands_resolve_against_the_current_snapshot() {
        let snap = PlayerSnapshot {
            time_pos: 30.0,
            volume: 55,
            ..PlayerSnapshot::default()
        };
        assert_eq!(
            EngineCmd::from_player(
                PlayerCommand::Seek {
                    seconds: Number::Relative(10.0)
                },
                || Some(snap)
            ),
            Some(EngineCmd::Seek(40.0))
        );
        assert_eq!(
            EngineCmd::from_player(
                PlayerCommand::Volume {
                    level: Number::Relative(-5.0)
                },
                || Some(snap)
            ),
            Some(EngineCmd::Volume(50))
        );
        // 没有活跃源时，相对 seek 从 0 起算，相对音量从默认 100 起算
        assert_eq!(
            EngineCmd::from_player(
                PlayerCommand::Volume {
                    level: Number::Relative(5.0)
                },
                none
            ),
            Some(EngineCmd::Volume(105))
        );
    }

    #[test]
    fn append_and_playlist_edits_are_ignored_by_the_engine() {
        assert_eq!(
            EngineCmd::from_player(
                PlayerCommand::Load {
                    path: "x".into(),
                    append: true
                },
                none
            ),
            None
        );
        assert_eq!(
            EngineCmd::from_player(
                PlayerCommand::Playlist {
                    action: crate::command::PlaylistCommand::Clear
                },
                none
            ),
            None
        );
    }
}
