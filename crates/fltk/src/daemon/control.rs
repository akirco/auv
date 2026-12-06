//! daemon 侧的播放列表变更：动作 → `Transition` 的纯映射。
//!
//! 只有列表类动作在这里完成；控制类动作由 `server` 直接投递到引擎通道。
//! 不碰 socket、锁或线程，纯函数便于单测。

use super::playlist::{Playlist, Transition};
use crate::command::PlaylistCommand;

/// 列表动作 → 变更；列表编辑失败时返回原因。
pub(crate) fn playlist_change_edit(
    action: &PlaylistCommand,
    list: &mut Playlist,
) -> Result<Transition, String> {
    Ok(match action {
        PlaylistCommand::Set { sources } => list.set(sources.clone()),
        PlaylistCommand::Add { sources } => list.add(sources.clone()),
        PlaylistCommand::Remove { targets } => list.remove(targets)?,
        PlaylistCommand::Clear => list.clear(),
        PlaylistCommand::Next => require_move(list.next(), "already at the last playlist entry")?,
        PlaylistCommand::Prev => require_move(list.prev(), "already at the first playlist entry")?,
        PlaylistCommand::Go { position } => list.go(*position)?,
    })
}

fn require_move(transition: Transition, reason: &str) -> Result<Transition, String> {
    if transition == Transition::None {
        Err(reason.to_string())
    } else {
        Ok(transition)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(action: PlaylistCommand, list: &mut Playlist) -> Result<Transition, String> {
        playlist_change_edit(&action, list)
    }

    #[test]
    fn set_add_and_clear_change_the_whole_list() {
        let mut list = Playlist::default();
        assert_eq!(
            edit(
                PlaylistCommand::Set {
                    sources: vec!["a".into(), "b".into()]
                },
                &mut list
            ),
            Ok(Transition::Load("a".into()))
        );
        assert_eq!(list.entries(), &["a", "b"]);
        assert_eq!(
            edit(
                PlaylistCommand::Add {
                    sources: vec!["c".into()]
                },
                &mut list
            ),
            Ok(Transition::None)
        );
        assert_eq!(list.entries(), &["a", "b", "c"]);
        assert_eq!(
            edit(PlaylistCommand::Clear, &mut list),
            Ok(Transition::Stop)
        );
        assert!(list.entries().is_empty());
    }

    #[test]
    fn navigation_reports_boundaries_and_bad_positions() {
        let mut list = Playlist::default();
        list.set(vec!["a".into(), "b".into()]);
        assert_eq!(
            edit(PlaylistCommand::Next, &mut list),
            Ok(Transition::Load("b".into()))
        );
        assert_eq!(
            edit(PlaylistCommand::Next, &mut list),
            Err("already at the last playlist entry".to_string())
        );
        assert_eq!(
            edit(PlaylistCommand::Prev, &mut list),
            Ok(Transition::Load("a".into()))
        );
        assert_eq!(
            edit(PlaylistCommand::Prev, &mut list),
            Err("already at the first playlist entry".to_string())
        );
        assert!(edit(PlaylistCommand::Go { position: 9 }, &mut list).is_err());
        assert_eq!(
            edit(PlaylistCommand::Go { position: 2 }, &mut list),
            Ok(Transition::Load("b".into()))
        );
    }

    #[test]
    fn remove_by_position_deletes_the_entry() {
        let mut list = Playlist::default();
        list.set(vec!["a".into(), "b".into(), "c".into()]);
        assert_eq!(
            edit(
                PlaylistCommand::Remove {
                    targets: vec!["2".into()]
                },
                &mut list
            ),
            Ok(Transition::None)
        );
        assert_eq!(list.entries(), &["a", "c"]);
        assert!(
            edit(
                PlaylistCommand::Remove {
                    targets: vec!["9".into()]
                },
                &mut list
            )
            .is_err()
        );
    }
}
