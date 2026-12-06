//! 播放列表叠层：按 Tab 显示文件名列表，并标出当前正在播放的条目。
//!
//! 只读展示，不提供编辑；默认隐藏，避免遮挡画面。列表较长时只显示当前
//! 条目附近的窗口，两端用 `...` 提示还有更多。

use std::path::Path;

const MAX_ITEMS: usize = 12;
const MAX_NAME_CHARS: usize = 48;

pub(crate) struct PlaylistOverlay {
    entries: Vec<String>,
    current: usize,
    visible: bool,
    dirty: bool,
    lines: Vec<String>,
    highlight_line: Option<usize>,
    // 左上角位置文本（如 `2/5`）的缓存：绘制回调每帧都要它，
    // 只随 current / 条目数变化，不能每帧 format! 一次
    label: Option<String>,
    label_dirty: bool,
}

impl PlaylistOverlay {
    pub(crate) fn new() -> Self {
        let visible = std::env::var_os("AUV_PLAYLIST").is_some_and(|value| value != "0");
        Self {
            entries: Vec::new(),
            current: 0,
            visible,
            dirty: visible,
            lines: Vec::new(),
            highlight_line: None,
            label: None,
            label_dirty: true,
        }
    }

    /// 换源/初始化播放列表时更新全部条目。
    pub(crate) fn set_playlist(&mut self, entries: Vec<String>, current: usize) {
        self.entries = entries;
        self.current = current;
        self.dirty = true;
        self.label_dirty = true;
    }

    /// 播放位置变化时只更新下标。
    pub(crate) fn set_current(&mut self, current: usize) {
        if self.current != current {
            self.current = current;
            self.dirty = true;
            self.label_dirty = true;
        }
    }

    /// Tab 开关；返回切换后的可见状态。
    pub(crate) fn toggle(&mut self) -> bool {
        self.visible = !self.visible;
        self.dirty = true;
        self.visible
    }

    pub(crate) fn visible(&self) -> bool {
        self.visible
    }

    /// 左上角的简短位置（`2/5`）；与叠层同时显示时由调用方省略。
    /// 绘制回调每帧都调它：文本只在 current / 条目数变化时重建。
    pub(crate) fn label(&mut self) -> Option<&str> {
        if self.label_dirty {
            self.label_dirty = false;
            self.label = (self.entries.len() > 1)
                .then(|| format!("{}/{}", self.current + 1, self.entries.len()));
        }
        self.label.as_deref()
    }

    /// 叠层文本与当前条目的行号；只在打开且内容变化时重建。
    pub(crate) fn draw_data(&mut self) -> (&[String], Option<usize>) {
        if self.dirty {
            self.dirty = false;
            self.rebuild();
        }
        (&self.lines, self.highlight_line)
    }

    fn rebuild(&mut self) {
        self.lines.clear();
        self.highlight_line = None;
        let len = self.entries.len();
        if len == 0 {
            return;
        }
        self.lines
            .push(format!("PLAYLIST {}/{}", self.current + 1, len));
        let mut line_index = 1;

        let mut start = self.current.saturating_sub(MAX_ITEMS / 2);
        let end = (start + MAX_ITEMS).min(len);
        start = end.saturating_sub(MAX_ITEMS);
        if start > 0 {
            self.lines.push("...".to_string());
            line_index += 1;
        }
        for (index, source) in self.entries.iter().enumerate().take(end).skip(start) {
            if index == self.current {
                self.highlight_line = Some(line_index);
            }
            self.lines
                .push(format!("{}. {}", index + 1, display_name(source)));
            line_index += 1;
        }
        if end < len {
            self.lines.push("...".to_string());
        }
    }
}

impl Default for PlaylistOverlay {
    fn default() -> Self {
        Self::new()
    }
}

// 只显示文件名（URL 显示最后一段），过长时保留头尾
fn display_name(source: &str) -> String {
    let name = if source.contains("://") {
        source
            .rsplit('/')
            .next()
            .unwrap_or(source)
            .split(['?', '#'])
            .next()
            .unwrap_or(source)
    } else {
        Path::new(source)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(source)
    };
    truncate(name, MAX_NAME_CHARS)
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max.saturating_sub(14)).collect();
    let tail: String = text
        .chars()
        .rev()
        .take(10)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(count: usize) -> Vec<String> {
        (0..count)
            .map(|index| format!("/videos/show-{index:02}.mkv"))
            .collect()
    }

    #[test]
    fn label_is_hidden_for_single_source() {
        let mut overlay = PlaylistOverlay::new();
        overlay.set_playlist(entries(1), 0);
        assert_eq!(overlay.label(), None);
        overlay.set_playlist(entries(5), 2);
        assert_eq!(overlay.label(), Some("3/5"));
    }

    // 位置文本只在 current / 条目数变化时重建：set_current 之后必须刷新，
    // 反复读同一状态不得重新格式化
    #[test]
    fn label_follows_the_current_entry() {
        let mut overlay = PlaylistOverlay::new();
        overlay.set_playlist(entries(5), 0);
        assert_eq!(overlay.label(), Some("1/5"));
        overlay.set_current(3);
        assert_eq!(overlay.label(), Some("4/5"));
        // 重复读不改变内容
        assert_eq!(overlay.label(), Some("4/5"));
    }

    #[test]
    fn overlay_highlights_the_current_item_and_windows_long_lists() {
        let mut overlay = PlaylistOverlay::new();
        overlay.set_playlist(entries(40), 20);
        overlay.toggle();
        let (lines, highlight) = overlay.draw_data();
        assert_eq!(lines.first().unwrap(), "PLAYLIST 21/40");
        let highlight = highlight.expect("current line must be highlighted");
        assert_eq!(lines[highlight], "21. show-20.mkv");
        assert_eq!(lines.get(1).unwrap(), "...");
        assert_eq!(lines.last().unwrap(), "...");
    }

    #[test]
    fn display_name_uses_basename_and_truncates() {
        assert_eq!(display_name("/a/b/movie.mkv"), "movie.mkv");
        assert_eq!(
            display_name("https://example.com/a/stream.m3u8?token=1"),
            "stream.m3u8"
        );
        let long = "x".repeat(100);
        let name = display_name(&long);
        assert!(name.chars().count() < 100);
        assert!(name.contains('…'));
    }
}
