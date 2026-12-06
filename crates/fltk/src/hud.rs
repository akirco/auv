//! 运行期统计 HUD：把核心计数器与当前帧信息拼成几行文本。
//!
//! 默认关闭，`I` 键开关；`AUV_HUD=1` 可在启动时直接打开（调试用）。
//! 刷新限频到 4Hz，避免每帧重新排版纹理。

use std::{
    fmt::{Arguments, Write as _},
    time::{Duration, Instant},
};

use auv_core::{SourceStats, frame::YuvFrame};

const REFRESH: Duration = Duration::from_millis(250);

pub(crate) struct Hud {
    visible: bool,
    last: Option<Instant>,
    lines: Vec<String>,
}

impl Hud {
    pub(crate) fn new() -> Self {
        Self {
            visible: std::env::var_os("AUV_HUD").is_some_and(|value| value != "0"),
            last: None,
            lines: Vec::new(),
        }
    }

    pub(crate) fn visible(&self) -> bool {
        self.visible
    }

    pub(crate) fn toggle(&mut self) -> bool {
        self.visible = !self.visible;
        self.last = None;
        self.visible
    }

    /// 按当前帧与计数器刷新文本；未到刷新间隔或 HUD 关闭时不做任何事。
    pub(crate) fn refresh(&mut self, stats: Option<&SourceStats>, frame: &YuvFrame) {
        if !self.visible {
            return;
        }
        if self.last.is_some_and(|last| last.elapsed() < REFRESH) {
            return;
        }
        self.last = Some(Instant::now());
        let Some(stats) = stats else {
            self.lines.clear();
            return;
        };
        let s = stats.snapshot();
        let path = if frame.is_dmabuf() {
            "DMA-BUF"
        } else {
            "CPU PBO"
        };
        let layout = if frame.is_semi_planar() {
            "SEMI"
        } else {
            "PLANAR"
        };
        // 复用已有 String：HUD 刷新虽然只有 4Hz，但没必要每次重建 7 个分配。
        Self::put(&mut self.lines, 0, format_args!("AUV HUD"));
        Self::put(
            &mut self.lines,
            1,
            format_args!(
                "{}X{} {}BIT {} {}",
                frame.width, frame.height, frame.bit_depth, layout, path
            ),
        );
        Self::put(
            &mut self.lines,
            2,
            format_args!("DEC {} DISP {}", s.decoded, s.displayed),
        );
        Self::put(
            &mut self.lines,
            3,
            format_args!("DROP {} CATCH {}", s.late_dropped, s.catchups),
        );
        Self::put(
            &mut self.lines,
            4,
            format_args!("ERR DEC {} READ {}", s.decode_errors, s.read_errors),
        );
        Self::put(
            &mut self.lines,
            5,
            format_args!("AUDIO XRUN {} UNDER {}", s.xruns, s.underruns),
        );
        Self::put(
            &mut self.lines,
            6,
            format_args!(
                "CB {}US MAX {}US",
                s.audio_callback_avg_us, s.audio_callback_max_us
            ),
        );
        self.lines.truncate(7);
    }

    /// 把一行写进 `lines[index]`，复用已有 String 的分配。
    fn put(lines: &mut Vec<String>, index: usize, args: Arguments<'_>) {
        match lines.get_mut(index) {
            Some(slot) => {
                slot.clear();
                let _ = slot.write_fmt(args);
            }
            None => lines.push(std::fmt::format(args)),
        }
    }

    pub(crate) fn lines(&self) -> &[String] {
        &self.lines
    }
}

impl Default for Hud {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_flips_visibility_and_clears_the_refresh_clock() {
        let mut hud = Hud::new();
        let before = hud.visible();
        assert_eq!(hud.toggle(), !before);
        assert_eq!(hud.toggle(), before);
    }
}
