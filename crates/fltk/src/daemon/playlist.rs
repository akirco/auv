//! daemon 侧的播放列表状态：条目、当前位置与"该让 Engine 做什么"。
//!
//! 只做纯数据变换，不碰 socket、Engine 或锁；`server` 把返回的 `Transition`
//! 翻译成真正的 `EngineCommand`。位置一律 1-based 对外（与 mpv 一致），
//! 内部 `pos: Option<usize>` 为 0-based，`None` 只在列表为空时出现。

/// 列表变更对 Engine 提出的要求。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Transition {
    /// 当前播放不受影响（例如往列表末尾追加）。
    None,
    /// 加载并播放这个源。
    Load(String),
    /// 卸载当前源（列表被清空）。
    Stop,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Playlist {
    entries: Vec<String>,
    pos: Option<usize>,
}

impl Playlist {
    pub(crate) fn entries(&self) -> &[String] {
        &self.entries
    }

    /// 1-based 当前位置；`0` 表示没有当前项。
    pub(crate) fn position(&self) -> usize {
        self.pos.map_or(0, |p| p + 1)
    }

    pub(crate) fn current(&self) -> Option<&str> {
        self.pos
            .and_then(|p| self.entries.get(p))
            .map(String::as_str)
    }

    /// 替换整个列表并从第一条开始播。
    pub(crate) fn set(&mut self, sources: Vec<String>) -> Transition {
        self.entries = sources;
        self.pos = (!self.entries.is_empty()).then_some(0);
        self.load_current_or_stop()
    }

    /// 追加到末尾；列表原本为空时直接开始播第一个。
    pub(crate) fn add(&mut self, sources: Vec<String>) -> Transition {
        let was_empty = self.pos.is_none();
        self.entries.extend(sources);
        if was_empty && !self.entries.is_empty() {
            self.pos = Some(0);
            return self.load_current_or_stop();
        }
        Transition::None
    }

    /// 不带 `--append` 的 `load`：替换当前条目（空列表时新建单元素列表）。
    pub(crate) fn replace_current(&mut self, path: String) -> Transition {
        match self.pos {
            Some(p) => self.entries[p].clone_from(&path),
            None => {
                self.entries.push(path.clone());
                self.pos = Some(0);
            }
        }
        Transition::Load(path)
    }

    /// 按 1-based 位置或精确路径删除；当前项被删时接上后一个（没有则最后一项）。
    pub(crate) fn remove(&mut self, targets: &[String]) -> Result<Transition, String> {
        let mut indices = Vec::with_capacity(targets.len());
        for target in targets {
            match target.parse::<usize>() {
                Ok(n) if n >= 1 && n <= self.entries.len() => indices.push(n - 1),
                Ok(n) => {
                    return Err(format!(
                        "playlist position {n} out of range (1..={})",
                        self.entries.len()
                    ));
                }
                Err(_) => {
                    let found: Vec<usize> = self
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, entry)| *entry == target)
                        .map(|(i, _)| i)
                        .collect();
                    if found.is_empty() {
                        return Err(format!("playlist entry not found: {target}"));
                    }
                    indices.extend(found);
                }
            }
        }
        indices.sort_unstable();
        indices.dedup();

        let old_pos = self.pos;
        let current_removed = old_pos.is_some_and(|p| indices.contains(&p));
        for i in indices.iter().rev() {
            self.entries.remove(*i);
        }
        if self.entries.is_empty() {
            self.pos = None;
            return Ok(Transition::Stop);
        }
        if let Some(p) = old_pos {
            let shift = indices.iter().filter(|&&i| i < p).count();
            let next = (p - shift).min(self.entries.len() - 1);
            self.pos = Some(next);
        }
        if current_removed {
            Ok(self.load_current_or_stop())
        } else {
            Ok(Transition::None)
        }
    }

    pub(crate) fn clear(&mut self) -> Transition {
        self.entries.clear();
        self.pos = None;
        Transition::Stop
    }

    /// 下一条；已在末尾时返回 `None`（自动推进会安静停住，手动命令回 ERR）。
    pub(crate) fn next(&mut self) -> Transition {
        let Some(p) = self.pos else {
            return Transition::None;
        };
        if p + 1 >= self.entries.len() {
            return Transition::None;
        }
        self.pos = Some(p + 1);
        self.load_current_or_stop()
    }

    pub(crate) fn prev(&mut self) -> Transition {
        let Some(p) = self.pos.filter(|p| *p > 0) else {
            return Transition::None;
        };
        self.pos = Some(p - 1);
        self.load_current_or_stop()
    }

    /// 跳到 1-based 位置。
    pub(crate) fn go(&mut self, position: usize) -> Result<Transition, String> {
        if position == 0 || position > self.entries.len() {
            return Err(format!(
                "playlist position {position} out of range (1..={})",
                self.entries.len()
            ));
        }
        self.pos = Some(position - 1);
        Ok(self.load_current_or_stop())
    }

    fn load_current_or_stop(&mut self) -> Transition {
        let source = self.current().map(str::to_string);
        match source {
            Some(source) => Transition::Load(source),
            None => {
                self.pos = None;
                Transition::Stop
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playlist(sources: &[&str]) -> Playlist {
        let mut list = Playlist::default();
        list.set(sources.iter().map(|s| (*s).to_string()).collect());
        list
    }

    #[test]
    fn set_starts_at_the_first_entry() {
        let mut list = Playlist::default();
        assert_eq!(
            list.set(vec!["a".into(), "b".into()]),
            Transition::Load("a".into())
        );
        assert_eq!(list.entries().len(), 2);
        assert_eq!(list.position(), 1);
        assert_eq!(list.current(), Some("a"));
    }

    #[test]
    fn add_keeps_the_current_source_and_starts_when_empty() {
        let mut list = playlist(&["a"]);
        assert_eq!(list.add(vec!["b".into(), "c".into()]), Transition::None);
        assert_eq!(list.current(), Some("a"));
        assert_eq!(list.entries(), &["a", "b", "c"]);

        let mut empty = Playlist::default();
        assert_eq!(
            empty.add(vec!["x".into(), "y".into()]),
            Transition::Load("x".into())
        );
        assert_eq!(empty.position(), 1);
    }

    #[test]
    fn replace_current_rewrites_the_entry_not_the_whole_list() {
        let mut list = playlist(&["a", "b"]);
        assert_eq!(
            list.replace_current("new".into()),
            Transition::Load("new".into())
        );
        assert_eq!(list.entries(), &["new", "b"]);

        let mut empty = Playlist::default();
        assert_eq!(
            empty.replace_current("only".into()),
            Transition::Load("only".into())
        );
        assert_eq!(empty.entries(), &["only"]);
    }

    #[test]
    fn remove_by_position_keeps_playing_when_current_is_untouched() {
        let mut list = playlist(&["a", "b", "c"]);
        assert_eq!(list.remove(&["3".into()]), Ok(Transition::None));
        assert_eq!(list.entries(), &["a", "b"]);
        assert_eq!(list.current(), Some("a"));
    }

    #[test]
    fn remove_by_exact_path_and_multiple_targets() {
        // "a" 命中 0 和 2，"3" 指向同一个条目，去重后不能多删
        let mut list = playlist(&["a", "b", "a", "c"]);
        assert_eq!(
            list.remove(&["a".into(), "3".into()]),
            Ok(Transition::Load("b".into()))
        );
        assert_eq!(list.entries(), &["b", "c"]);
        assert_eq!(list.position(), 1);
    }

    #[test]
    fn removing_the_last_entry_stops_playback() {
        let mut list = playlist(&["a"]);
        assert_eq!(list.remove(&["1".into()]), Ok(Transition::Stop));
        assert_eq!(list.entries().len(), 0);
        assert_eq!(list.position(), 0);
    }

    #[test]
    fn removing_current_falls_back_to_the_last_entry() {
        let mut list = playlist(&["a", "b", "c"]);
        list.go(3).unwrap();
        assert_eq!(list.remove(&["3".into()]), Ok(Transition::Load("b".into())));
        assert_eq!(list.entries(), &["a", "b"]);
        assert_eq!(list.position(), 2);
    }

    #[test]
    fn out_of_range_and_unknown_targets_are_errors() {
        let mut list = playlist(&["a", "b"]);
        assert!(list.remove(&["0".into()]).is_err());
        assert!(list.remove(&["9".into()]).is_err());
        assert!(list.remove(&["nope".into()]).is_err());
        assert!(list.go(0).is_err());
        assert!(list.go(3).is_err());
        assert_eq!(list.entries(), &["a", "b"]);
    }

    #[test]
    fn next_prev_and_go_move_the_position() {
        let mut list = playlist(&["a", "b", "c"]);
        assert_eq!(list.next(), Transition::Load("b".into()));
        assert_eq!(list.position(), 2);
        assert_eq!(list.go(3), Ok(Transition::Load("c".into())));
        assert_eq!(list.next(), Transition::None, "no wrap at the end");
        assert_eq!(list.prev(), Transition::Load("b".into()));
        assert_eq!(list.prev(), Transition::Load("a".into()));
        assert_eq!(list.prev(), Transition::None, "no wrap at the start");
    }

    #[test]
    fn clear_stops_and_resets_everything() {
        let mut list = playlist(&["a", "b"]);
        assert_eq!(list.clear(), Transition::Stop);
        assert_eq!(list.position(), 0);
        assert_eq!(list.current(), None);
        assert_eq!(list.next(), Transition::None);
    }
}
