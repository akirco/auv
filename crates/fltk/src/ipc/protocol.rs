//! wire 上的共享格式：请求是 `crate::command` 编码的一行 JSON argv，
//! 状态回复是 `STATUS <json>`，控制回复是 `OK` / `OK bye` / `ERR <reason>`，
//! 广播是 `EVENT <kind> [message]`。
//!
//! CLI 的 `auv status --json` 可以直接透传快照，人类可读渲染在
//! `cli/status.rs`，两边不重复解析 key=value。请求侧的语法不在这里，
//! 由 clap 定义（`crate::command`）统一负责。

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

pub(crate) const OK: &str = "OK";

/// 播放状态：用强类型代替散落的魔法字符串，比较和序列化都走枚举。
///
/// 同一 `auv` 二进制既是 daemon 又是播放器，两端版本一致，因此不需要为未知
/// 值预留兜底变体。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PlaybackState {
    Idle,
    Playing,
    Paused,
    /// daemon 在引擎回报超时后派生。
    Stalled,
}

impl PlaybackState {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Playing => "playing",
            Self::Paused => "paused",
            Self::Stalled => "stalled",
        }
    }
}

impl std::fmt::Display for PlaybackState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct StatusSnapshot {
    pub state: PlaybackState,
    pub pause: bool,
    pub time_pos: f64,
    pub duration: f64,
    pub volume: u32,
    pub mute: bool,
    pub source: String,
    /// 完整播放列表（按播放顺序）；daemon 侧的列表状态直接透传。
    #[serde(default)]
    pub playlist: Vec<String>,
    /// 1-based 当前位置；`0` 表示列表为空或没有当前项。
    #[serde(default)]
    pub playlist_pos: usize,
}

/// 编码成 daemon 回复的一行；序列化失败时由调用方转成 `ERR` 行。
pub(crate) fn status_line(s: &StatusSnapshot) -> Result<String, serde_json::Error> {
    serde_json::to_string(s).map(|json| format!("STATUS {json}"))
}

pub(crate) fn event_line(kind: &str, message: &str) -> String {
    let message = one_line(message);
    if message.is_empty() {
        format!("EVENT {kind}")
    } else {
        format!("EVENT {kind} {message}")
    }
}

pub(crate) fn error_line(reason: &str) -> String {
    format!("ERR {}", one_line(reason))
}

// 协议是行分隔的，clap 的错误提示和引擎报错都可能带换行；不压平的话客户端
// 会把一条消息误读成两条。无换行时保持借用，避免每条回复都分配。
fn one_line(text: &str) -> Cow<'_, str> {
    if text.chars().any(|c| matches!(c, '\n' | '\r')) {
        Cow::Owned(
            text.chars()
                .map(|c| if matches!(c, '\n' | '\r') { ' ' } else { c })
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_round_trips_through_the_wire_format() {
        let snapshot = StatusSnapshot {
            state: PlaybackState::Paused,
            pause: true,
            time_pos: 12.5,
            duration: 300.0,
            volume: 42,
            mute: false,
            source: "/tmp/a b.mp4".to_string(),
            playlist: vec!["/tmp/a b.mp4".to_string(), "next.mkv".to_string()],
            playlist_pos: 1,
        };
        let line = status_line(&snapshot).unwrap();
        assert!(line.starts_with("STATUS {"), "{line}");
        let payload = line.strip_prefix("STATUS ").unwrap();
        let decoded: StatusSnapshot = serde_json::from_str(payload).unwrap();
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn idle_snapshot_serializes_every_field() {
        let idle = StatusSnapshot {
            state: PlaybackState::Idle,
            pause: false,
            time_pos: 0.0,
            duration: 0.0,
            volume: 100,
            mute: false,
            source: String::new(),
            playlist: Vec::new(),
            playlist_pos: 0,
        };
        let line = status_line(&idle).unwrap();
        for key in [
            "state",
            "pause",
            "time_pos",
            "duration",
            "volume",
            "mute",
            "source",
            "playlist",
            "playlist_pos",
        ] {
            assert!(line.contains(key), "{key} missing from {line}");
        }
    }

    #[test]
    fn events_and_errors_stay_on_one_line() {
        assert_eq!(event_line("end", ""), "EVENT end");
        assert_eq!(event_line("error", "bad\npath"), "EVENT error bad path");
        assert_eq!(error_line("oops\r\nagain"), "ERR oops  again");
        // clap 的多行错误提示也必须压平，否则客户端会读成两条回复
        assert!(!error_line("unknown argument\n\nUsage: ...").contains('\n'));
    }
}
