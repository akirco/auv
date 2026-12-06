//! `auv msg <action>`：把 typed clap 动作编码成一行 IPC 请求。
//!
//! 与 pigma 的 `cli/msg.rs` 一样，这里只做 wire 映射，不持有播放状态；
//! 动作与数值/开关的校验已全部由 `crate::command` 的 clap 定义完成，
//! 相对量（`+10` / `-5`）由 daemon 用当前属性换算。播放列表的增删改查是
//! `auv msg playlist <子命令>`，列表**信息**归 `auv status --list`。

use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::{
    command::{IpcRequest, PlayerCommand},
    ipc,
};

/// 发送控制命令，并把 daemon 的 `OK` / `ERR` 回复翻成进程结果。
pub(crate) fn msg(action: PlayerCommand, socket: Option<&Path>) -> Result<()> {
    let request = request_line(action)?;
    let reply = ipc::round_trip(socket, &request)?;
    match reply.as_str() {
        "OK" | "OK bye" => Ok(()),
        _ if reply.starts_with("ERR ") => {
            bail!("daemon rejected the command: {}", &reply[4..])
        }
        _ => bail!("unexpected daemon reply: {reply}"),
    }
}

fn request_line(action: PlayerCommand) -> Result<String> {
    IpcRequest::Msg { action }
        .encode()
        .context("cannot encode IPC request")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{Number, PlaylistCommand, Switch};

    #[test]
    fn actions_encode_as_clap_argv_lines() {
        assert_eq!(
            request_line(PlayerCommand::Pause).unwrap(),
            r#"["msg","pause"]"#
        );
        assert_eq!(
            request_line(PlayerCommand::Load {
                path: "/tmp/a b.mp4".to_string(),
                append: false,
            })
            .unwrap(),
            r#"["msg","load","/tmp/a b.mp4"]"#
        );
        assert_eq!(
            request_line(PlayerCommand::Quit).unwrap(),
            r#"["msg","quit"]"#
        );
    }

    #[test]
    fn relative_values_keep_their_sign_on_the_wire() {
        assert_eq!(
            request_line(PlayerCommand::Seek {
                seconds: Number::Relative(10.0)
            })
            .unwrap(),
            r#"["msg","seek","+10"]"#
        );
        assert_eq!(
            request_line(PlayerCommand::Volume {
                level: Number::Relative(-5.0)
            })
            .unwrap(),
            r#"["msg","volume","-5"]"#
        );
        assert_eq!(
            request_line(PlayerCommand::Mute { state: Switch::Off }).unwrap(),
            r#"["msg","mute","off"]"#
        );
    }

    #[test]
    fn playlist_edits_and_append_encode_as_argv_lines() {
        assert_eq!(
            request_line(PlayerCommand::Load {
                path: "x.mp4".to_string(),
                append: true,
            })
            .unwrap(),
            r#"["msg","load","--append","x.mp4"]"#
        );
        assert_eq!(
            request_line(PlayerCommand::Playlist {
                action: PlaylistCommand::Set {
                    sources: vec!["a.mp4".to_string(), "/tmp/b c.mkv".to_string()],
                },
            })
            .unwrap(),
            r#"["msg","playlist","set","a.mp4","/tmp/b c.mkv"]"#
        );
        assert_eq!(
            request_line(PlayerCommand::Playlist {
                action: PlaylistCommand::Remove {
                    targets: vec!["2".to_string()],
                },
            })
            .unwrap(),
            r#"["msg","playlist","remove","2"]"#
        );
    }
}
