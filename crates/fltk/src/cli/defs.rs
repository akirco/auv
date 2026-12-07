//! clap 定义：`auv` 的全局选项与 `status` / `msg` 子命令。
//!
//! 参数只做解析与校验；播放动作的语法定义在 `crate::command::PlayerCommand`，
//! 与 daemon 服务端共用同一份 clap 定义。CLI 层不维护第二套命令语义，也不
//! 自己校验数值 / 开关（交给 `Number` 与 `Switch` 的 clap 解析器）。

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueHint};

use crate::command::PlayerCommand;

#[derive(Debug, Parser)]
#[command(
    name = "auv",
    version,
    about = "A lightweight FLTK/OpenGL media player",
    long_about = "AUV media player.\n\nNo subcommand plays the given files/URLs in a window. `-d` starts a daemon that also plays in-process; `status` and `msg` query or control a running instance over a local socket.",
    args_conflicts_with_subcommands = true,
    // 顶层只保留 status / msg 两个子命令；`--help` 与 `<子命令> --help` 仍可用
    disable_help_subcommand = true
)]
pub(crate) struct Cli {
    /// Run as a daemon (no window until a source is loaded).
    #[arg(long, short = 'd', visible_alias = "idle")]
    pub daemon: bool,

    /// IPC endpoint: socket path on Unix (default $XDG_RUNTIME_DIR/auv.sock),
    /// named pipe on Windows (default \\.\pipe\auv).
    // global：让 --socket 在动作前后都能写，不必记参数位置
    #[arg(
        long = "socket",
        visible_alias = "input-ipc-server",
        global = true,
        value_name = "PATH",
        value_hint = ValueHint::FilePath
    )]
    pub socket: Option<PathBuf>,

    /// Load sources from a playlist file (one per line, '#' comments).
    #[arg(short = 'p', long, value_name = "FILE", value_hint = ValueHint::FilePath)]
    pub playlist: Option<PathBuf>,

    /// Load an external subtitle file (.srt).
    #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath)]
    pub sub: Option<PathBuf>,

    /// Media files or URLs; use `--` for names starting with '-'.
    #[arg(value_name = "FILE_OR_URL", value_hint = ValueHint::Other)]
    pub sources: Vec<String>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// 窗口模式的播放请求（CLI 解析完交给 `app`）。
#[derive(Debug)]
pub(crate) struct PlayRequest {
    pub sources: Vec<String>,
    pub subtitle: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Subcommand)]
pub(crate) enum Command {
    /// Show the running daemon's playback status.
    Status {
        /// Print the status as pretty JSON.
        #[arg(long)]
        json: bool,
        /// List the playback queue (`>` marks the current source).
        #[arg(short = 'L', long)]
        list: bool,
    },
    /// Send a control command to the running daemon.
    Msg {
        #[command(subcommand)]
        action: PlayerCommand,
    },
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::Parser;

    use super::*;
    use crate::command::{Number, Switch};

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }

    #[test]
    fn positional_sources_and_playlist_options() {
        let cli = parse(&["auv", "-p", "list.txt", "--sub", "a.srt", "a.mp4", "b.mkv"]);
        assert_eq!(cli.sources, vec!["a.mp4", "b.mkv"]);
        assert_eq!(cli.playlist.as_deref(), Some(Path::new("list.txt")));
        assert_eq!(cli.sub.as_deref(), Some(Path::new("a.srt")));
        assert!(cli.command.is_none());
        assert!(!cli.daemon);
    }

    #[test]
    fn daemon_flag_has_both_short_and_mpv_style_alias() {
        assert!(parse(&["auv", "-d"]).daemon);
        assert!(parse(&["auv", "--daemon"]).daemon);
        assert!(parse(&["auv", "--idle"]).daemon);
    }

    #[test]
    fn global_socket_works_on_either_side_of_an_action() {
        assert_eq!(
            parse(&["auv", "--socket", "/tmp/a.sock", "status"])
                .socket
                .as_deref(),
            Some(Path::new("/tmp/a.sock"))
        );
        assert_eq!(
            parse(&["auv", "msg", "load", "x.mp4", "--socket", "/tmp/a.sock"])
                .socket
                .as_deref(),
            Some(Path::new("/tmp/a.sock"))
        );
    }

    #[test]
    fn status_and_msg_are_subcommands_not_sources() {
        match parse(&["auv", "status", "--json"]).command {
            Some(Command::Status { json, list }) => {
                assert!(json);
                assert!(!list);
            }
            other => panic!("expected status subcommand, got {other:?}"),
        }
        match parse(&["auv", "status", "-L"]).command {
            Some(Command::Status { json, list }) => {
                assert!(!json);
                assert!(list);
            }
            other => panic!("expected status subcommand, got {other:?}"),
        }
        match parse(&["auv", "msg", "load", "/tmp/a b.mp4"]).command {
            Some(Command::Msg { action }) => assert_eq!(
                action,
                PlayerCommand::Load {
                    path: "/tmp/a b.mp4".to_string(),
                    append: false,
                }
            ),
            other => panic!("expected msg subcommand, got {other:?}"),
        }
    }

    #[test]
    fn playlist_edits_live_under_msg_not_as_a_top_level_command() {
        assert!(Cli::try_parse_from(["auv", "playlist"]).is_ok());
        assert_eq!(parse(&["auv", "playlist"]).sources, vec!["playlist"]);
        assert!(Cli::try_parse_from(["auv", "playlist", "--json"]).is_err());
        match parse(&["auv", "msg", "load", "--append", "b.mp4"]).command {
            Some(Command::Msg { action }) => assert_eq!(
                action,
                PlayerCommand::Load {
                    path: "b.mp4".to_string(),
                    append: true,
                }
            ),
            other => panic!("expected msg subcommand, got {other:?}"),
        }
        assert!(Cli::try_parse_from(["auv", "msg", "playlist", "set"]).is_err());
        assert!(Cli::try_parse_from(["auv", "msg", "playlist", "go", "-1"]).is_err());
    }

    #[test]
    fn clap_typed_arguments_reject_bad_values() {
        assert_eq!(
            parse(&["auv", "msg", "volume", "-5"]).command,
            Some(Command::Msg {
                action: PlayerCommand::Volume {
                    level: Number::Relative(-5.0)
                }
            })
        );
        assert_eq!(
            parse(&["auv", "msg", "mute", "on"]).command,
            Some(Command::Msg {
                action: PlayerCommand::Mute { state: Switch::On }
            })
        );
        assert!(Cli::try_parse_from(["auv", "msg", "seek", "NaN"]).is_err());
        assert!(Cli::try_parse_from(["auv", "msg", "mute", "maybe"]).is_err());
        assert!(Cli::try_parse_from(["auv", "msg", "load"]).is_err());
        assert!(Cli::try_parse_from(["auv", "msg"]).is_err());
    }

    #[test]
    fn double_dash_keeps_option_like_file_names() {
        let cli = parse(&["auv", "--", "-p", "--help"]);
        assert_eq!(cli.sources, vec!["-p", "--help"]);
    }

    #[test]
    fn unknown_options_and_actions_are_rejected() {
        assert!(Cli::try_parse_from(["auv", "--vol", "50"]).is_err());
        assert!(Cli::try_parse_from(["auv", "msg", "frobnicate"]).is_err());
    }
}
