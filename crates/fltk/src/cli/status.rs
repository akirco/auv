//! `auv status`：向 daemon 要一份状态快照，渲染成状态行、播放列表或 JSON。
//!
//! 形态对标 pigma 的 `cli/status.rs`：`--list` 列出播放队列，其余情况输出
//! 一行人读状态或 `--json` 完整快照。快照里已经带 `playlist` /
//! `playlist_pos`，所以不需要第二条 wire 请求。

use std::{fmt::Write, path::Path};

use anyhow::{Context, Result, bail};

use crate::{
    command::IpcRequest,
    ipc::{self, StatusSnapshot},
};

pub(crate) fn status(json: bool, list: bool, socket: Option<&Path>) -> Result<()> {
    let snapshot = fetch(socket)?;
    if list {
        if json {
            let view = serde_json::json!({
                "playlist": snapshot.playlist,
                "playlist_pos": snapshot.playlist_pos,
            });
            println!("{}", serde_json::to_string_pretty(&view)?);
        } else {
            print!("{}", render_playlist(&snapshot));
        }
        return Ok(());
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
    } else {
        println!("{}", format_status(&snapshot));
    }
    Ok(())
}

/// 取一份完整快照；状态行与 `--list` 复用同一个请求，不重复解析 wire。
pub(crate) fn fetch(socket: Option<&Path>) -> Result<StatusSnapshot> {
    let request = IpcRequest::Status
        .encode()
        .context("cannot encode IPC status request")?;
    let reply = ipc::round_trip(socket, &request)?;
    if let Some(reason) = reply.strip_prefix("ERR ") {
        bail!("daemon refused the status request: {reason}");
    }
    let payload = reply
        .strip_prefix("STATUS ")
        .with_context(|| format!("unexpected daemon reply: {reply}"))?;
    serde_json::from_str(payload).context("invalid status snapshot from daemon")
}

/// 照 pigma 的 `render_queue`：`>` 标当前项，行尾是源路径，可直接喂给 `auv msg load`。
fn render_playlist(s: &StatusSnapshot) -> String {
    if s.playlist.is_empty() {
        return "(empty playlist)\n".to_string();
    }
    // 每行 = "> 12   <entry>\n"，按条目长度加固定开销一次预分配。
    let capacity = s
        .playlist
        .iter()
        .map(|entry| entry.len() + 8)
        .sum::<usize>()
        + 1;
    let mut out = String::with_capacity(capacity);
    for (index, entry) in s.playlist.iter().enumerate() {
        let position = index + 1;
        let marker = if position == s.playlist_pos { ">" } else { " " };
        let _ = writeln!(out, "{marker} {position:<3} {entry}");
    }
    out
}

fn format_status(s: &StatusSnapshot) -> String {
    let source = if s.source.is_empty() { "-" } else { &s.source };
    format!(
        "{}  {}/{}  volume={}  mute={}  playlist={}/{}  source={source}",
        s.state,
        auv_core::format_time(s.time_pos),
        auv_core::format_time(s.duration),
        s.volume,
        u8::from(s.mute),
        s.playlist_pos,
        s.playlist.len(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::PlaybackState;

    fn snapshot(entries: &[&str], pos: usize) -> StatusSnapshot {
        StatusSnapshot {
            state: PlaybackState::Idle,
            pause: false,
            time_pos: 0.0,
            duration: 0.0,
            volume: 100,
            mute: false,
            source: String::new(),
            playlist: entries.iter().map(|e| (*e).to_string()).collect(),
            playlist_pos: pos,
        }
    }

    #[test]
    fn list_marks_the_current_entry_and_handles_an_empty_queue() {
        let rendered = render_playlist(&snapshot(&["a.mp4", "b.mkv", "c.mp4"], 2));
        assert_eq!(rendered, "  1   a.mp4\n> 2   b.mkv\n  3   c.mp4\n");
        assert_eq!(render_playlist(&snapshot(&[], 0)), "(empty playlist)\n");
    }

    #[test]
    fn plain_status_is_script_friendly() {
        let line = format_status(&StatusSnapshot {
            state: PlaybackState::Playing,
            pause: false,
            time_pos: 12.0,
            duration: 300.0,
            volume: 42,
            mute: false,
            source: "/tmp/a b.mp4".to_string(),
            playlist: vec!["/tmp/a b.mp4".to_string(), "next.mkv".to_string()],
            playlist_pos: 1,
        });
        assert_eq!(
            line,
            "playing  00:12/05:00  volume=42  mute=0  playlist=1/2  source=/tmp/a b.mp4"
        );
    }

    #[test]
    fn idle_status_marks_the_missing_source() {
        let line = format_status(&snapshot(&[], 0));
        assert!(line.starts_with("idle  00:00/00:00"), "{line}");
        assert!(line.contains("playlist=0/0"), "{line}");
        assert!(line.ends_with("source=-"), "{line}");
    }

    #[test]
    fn json_reply_is_accepted_by_the_snapshot_model() {
        let snapshot = StatusSnapshot {
            state: PlaybackState::Paused,
            pause: true,
            time_pos: 1.5,
            duration: 10.0,
            volume: 100,
            mute: true,
            source: "x.mp4".to_string(),
            playlist: vec!["x.mp4".to_string()],
            playlist_pos: 1,
        };
        let line = ipc::status_line(&snapshot).unwrap();
        let payload = line.strip_prefix("STATUS ").unwrap();
        assert_eq!(
            serde_json::from_str::<StatusSnapshot>(payload).unwrap(),
            snapshot
        );
    }
}
