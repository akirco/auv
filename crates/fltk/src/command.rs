//! 播放器命令的唯一语法定义（clap）：CLI 与 daemon 服务端共用。
//!
//! `auv msg <action>` 与 IPC wire 上的 argv 都通过这里的 `PlayerCommand`
//! 解析；任何一层都不再自己 `split_whitespace` 判断语义。wire 一行是一个
//! JSON 字符串数组（argv），既能无损传含空格的路径，也能直接喂给 clap 的
//! `try_parse_from`。`auv-capi` 的字符串命令属于 C ABI 契约，不在这里。

use std::{fmt, str::FromStr};

use clap::{Parser, Subcommand, ValueEnum, ValueHint};

/// 数值参数：绝对值或带符号增量；`FromStr` 让 clap 承担全部校验。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Number {
    Absolute(f64),
    Relative(f64),
}

impl Number {
    /// `Some(delta)` 表示需要基于当前属性换算的增量。
    pub(crate) fn delta(self) -> Option<f64> {
        match self {
            Self::Absolute(_) => None,
            Self::Relative(d) => Some(d),
        }
    }

    pub(crate) fn absolute(self) -> f64 {
        match self {
            Self::Absolute(v) | Self::Relative(v) => v,
        }
    }
}

impl FromStr for Number {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let value: f64 = raw
            .parse()
            .map_err(|_| format!("expected a finite number, got `{raw}`"))?;
        if !value.is_finite() {
            return Err(format!("expected a finite number, got `{raw}`"));
        }
        if raw.starts_with('+') || raw.starts_with('-') {
            Ok(Self::Relative(value))
        } else {
            Ok(Self::Absolute(value))
        }
    }
}

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absolute(v) => write!(f, "{v}"),
            // `+` 号必须带过去，否则增量到了服务端会退化成绝对值
            Self::Relative(v) => write!(f, "{v:+}"),
        }
    }
}

/// 开关参数；别名让 `auv msg mute 1` 与 `auv msg mute on` 等价。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Switch {
    #[value(name = "on", alias = "1", alias = "yes", alias = "true")]
    On,
    #[value(name = "off", alias = "0", alias = "no", alias = "false")]
    Off,
}

impl Switch {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }

    pub(crate) fn is_on(self) -> bool {
        self == Self::On
    }
}

/// `auv msg` 的动作集合，同时是 daemon 侧 wire 命令的定义。
#[derive(Debug, Clone, PartialEq, Subcommand)]
pub(crate) enum PlayerCommand {
    /// Load and play a file or URL (replaces the current source).
    #[command(alias = "loadfile", alias = "replace")]
    Load {
        /// Path or URL; quote names containing spaces.
        #[arg(value_name = "PATH", value_hint = ValueHint::Other)]
        path: String,
        /// Append to the playlist without interrupting the current source.
        #[arg(long, alias = "insert-next")]
        append: bool,
    },
    /// Resume playback (unpause).
    Play,
    /// Pause playback.
    Pause,
    /// Toggle pause / play.
    #[command(alias = "toggle-play", alias = "cycle-pause")]
    Toggle,
    /// Stop and unload the current source (daemon stays alive).
    Stop,
    /// Close the player engine/window; the daemon keeps running.
    #[command(alias = "close-window")]
    Close,
    /// Shut down the daemon.
    Quit,
    /// Seek to seconds, or by a relative `+10` / `-10`.
    Seek {
        #[arg(value_name = "SECONDS", allow_hyphen_values = true)]
        seconds: Number,
    },
    /// Set volume 0..200, or adjust with `+5` / `-5`.
    Volume {
        #[arg(value_name = "LEVEL", allow_hyphen_values = true)]
        level: Number,
    },
    /// Mute on / off (aliases 1/0/yes/no/true/false).
    Mute {
        #[arg(value_name = "ON_OFF")]
        state: Switch,
    },
    /// Inspect or edit the playlist.
    #[command(alias = "pl")]
    Playlist {
        #[command(subcommand)]
        action: PlaylistCommand,
    },
}

/// `auv msg playlist <action>`：列表的增删改查与跳转。索引一律是 1-based，
/// 与 mpv 的 `playlist-pos` 习惯一致（0 只用于 status 表示"无当前项"）。
#[derive(Debug, Clone, PartialEq, Subcommand)]
pub(crate) enum PlaylistCommand {
    /// Replace the whole playlist and start playing its first entry.
    #[command(alias = "replace")]
    Set {
        // 不设 allow_hyphen_values：多值参数会吞掉后面的 global --socket。
        // 以 '-' 开头的路径用 `--` 分隔（wire 编码会自动补）。
        #[arg(
            value_name = "PATH",
            num_args = 1..,
            required = true,
            value_hint = ValueHint::Other
        )]
        sources: Vec<String>,
    },
    /// Append entries to the end (starts playback if the list was empty).
    #[command(alias = "append")]
    Add {
        // 不设 allow_hyphen_values：多值参数会吞掉后面的 global --socket。
        // 以 '-' 开头的路径用 `--` 分隔（wire 编码会自动补）。
        #[arg(
            value_name = "PATH",
            num_args = 1..,
            required = true,
            value_hint = ValueHint::Other
        )]
        sources: Vec<String>,
    },
    /// Remove entries by 1-based position or by exact path.
    #[command(alias = "rm", alias = "delete")]
    Remove {
        #[arg(value_name = "TARGET", num_args = 1.., required = true)]
        targets: Vec<String>,
    },
    /// Remove every entry and stop playback.
    Clear,
    /// Play the next entry.
    #[command(alias = "playlist-next")]
    Next,
    /// Play the previous entry.
    #[command(alias = "previous", alias = "playlist-prev")]
    Prev,
    /// Jump to a 1-based position.
    #[command(alias = "jump")]
    Go {
        #[arg(value_name = "POS")]
        position: usize,
    },
}

impl PlaylistCommand {
    pub(crate) fn to_argv(&self) -> Vec<String> {
        let mut argv = vec!["playlist".to_string()];
        match self {
            Self::Set { sources } => {
                argv.push("set".to_string());
                push_values(&mut argv, sources);
            }
            Self::Add { sources } => {
                argv.push("add".to_string());
                push_values(&mut argv, sources);
            }
            Self::Remove { targets } => {
                argv.push("remove".to_string());
                push_values(&mut argv, targets);
            }
            Self::Clear => argv.push("clear".to_string()),
            Self::Next => argv.push("next".to_string()),
            Self::Prev => argv.push("prev".to_string()),
            Self::Go { position } => {
                argv.push("go".to_string());
                argv.push(position.to_string());
            }
        }
        argv
    }
}

/// 值里出现以 `-` 开头的路径时补 `--`，否则 clap 会把它当成选项。
fn push_values(argv: &mut Vec<String>, values: &[String]) {
    if values.iter().any(|v| v.starts_with('-')) {
        argv.push("--".to_string());
    }
    argv.extend_from_slice(values);
}

impl PlayerCommand {
    /// typed → clap argv；路径里的空格由 JSON 编码保住，不在这里切词。
    pub(crate) fn to_argv(&self) -> Vec<String> {
        match self {
            Self::Load { path, append } => {
                let mut argv = vec!["load".to_string()];
                if *append {
                    argv.push("--append".to_string());
                }
                argv.push(path.clone());
                argv
            }
            Self::Play => vec!["play".to_string()],
            Self::Pause => vec!["pause".to_string()],
            Self::Toggle => vec!["toggle".to_string()],
            Self::Stop => vec!["stop".to_string()],
            Self::Close => vec!["close".to_string()],
            Self::Quit => vec!["quit".to_string()],
            Self::Seek { seconds } => vec!["seek".to_string(), seconds.to_string()],
            Self::Volume { level } => vec!["volume".to_string(), level.to_string()],
            Self::Mute { state } => vec!["mute".to_string(), state.as_str().to_string()],
            Self::Playlist { action } => action.to_argv(),
        }
    }
}

/// wire 上的请求：`STATUS` 与 `MSG <player command>` 的 typed 形式。
#[derive(Debug, Clone, PartialEq, Subcommand)]
pub(crate) enum IpcRequest {
    /// Query the playback status.
    Status,
    /// Send a player command.
    Msg {
        #[command(subcommand)]
        action: PlayerCommand,
    },
}

impl IpcRequest {
    pub(crate) fn to_argv(&self) -> Vec<String> {
        match self {
            Self::Status => vec!["status".to_string()],
            Self::Msg { action } => {
                let mut argv = vec!["msg".to_string()];
                argv.extend(action.to_argv());
                argv
            }
        }
    }

    /// 一行 JSON argv；`serde_json` 会转义换行，物理上始终是一行。
    pub(crate) fn encode(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&self.to_argv())
    }

    /// JSON argv → 同一套 clap 定义；空行返回 `None`（心跳，不产生回复）。
    pub(crate) fn decode(line: &str) -> Option<Result<Self, String>> {
        if line.trim().is_empty() {
            return None;
        }
        let argv: Vec<String> = match serde_json::from_str(line) {
            Ok(argv) => argv,
            Err(e) => return Some(Err(format!("invalid IPC request: {e}"))),
        };
        Some(IpcLine::parse(&argv))
    }
}

/// 服务端解析入口：`no_binary_name` 让 argv 直接以子命令开头。
#[derive(Debug, Parser)]
#[command(name = "auv-ipc", no_binary_name = true, disable_help_flag = true)]
pub(crate) struct IpcLine {
    #[command(subcommand)]
    request: IpcRequest,
}

impl IpcLine {
    fn parse(argv: &[String]) -> Result<IpcRequest, String> {
        Self::try_parse_from(argv)
            .map(|line| line.request)
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_keep_the_sign_as_a_relative_marker() {
        assert_eq!(Number::from_str("42"), Ok(Number::Absolute(42.0)));
        assert_eq!(Number::from_str("+10"), Ok(Number::Relative(10.0)));
        assert_eq!(Number::from_str("-2.5"), Ok(Number::Relative(-2.5)));
        assert_eq!(Number::Relative(10.0).to_string(), "+10");
        assert_eq!(Number::Relative(-2.5).to_string(), "-2.5");
        assert_eq!(Number::Absolute(42.0).to_string(), "42");
        assert!(Number::from_str("NaN").is_err());
        assert!(Number::from_str("loud").is_err());
    }

    #[test]
    fn status_and_every_action_round_trip_through_the_wire() {
        let requests = [
            IpcRequest::Status,
            IpcRequest::Msg {
                action: PlayerCommand::Load {
                    path: "/tmp/a b.mp4".to_string(),
                    append: false,
                },
            },
            IpcRequest::Msg {
                action: PlayerCommand::Load {
                    path: "/tmp/c.mp4".to_string(),
                    append: true,
                },
            },
            IpcRequest::Msg {
                action: PlayerCommand::Play,
            },
            IpcRequest::Msg {
                action: PlayerCommand::Pause,
            },
            IpcRequest::Msg {
                action: PlayerCommand::Toggle,
            },
            IpcRequest::Msg {
                action: PlayerCommand::Stop,
            },
            IpcRequest::Msg {
                action: PlayerCommand::Close,
            },
            IpcRequest::Msg {
                action: PlayerCommand::Quit,
            },
            IpcRequest::Msg {
                action: PlayerCommand::Seek {
                    seconds: Number::Relative(10.0),
                },
            },
            IpcRequest::Msg {
                action: PlayerCommand::Volume {
                    level: Number::Relative(-5.0),
                },
            },
            IpcRequest::Msg {
                action: PlayerCommand::Mute { state: Switch::On },
            },
        ];
        for request in requests {
            let line = request.encode().unwrap();
            assert!(!line.contains('\n'), "{line}");
            assert_eq!(IpcRequest::decode(&line).unwrap().unwrap(), request);
        }
    }

    #[test]
    fn paths_with_spaces_survive_the_wire() {
        let line = IpcRequest::Msg {
            action: PlayerCommand::Load {
                path: "/tmp/a b.mp4".to_string(),
                append: false,
            },
        }
        .encode()
        .unwrap();
        assert_eq!(line, r#"["msg","load","/tmp/a b.mp4"]"#);
        assert_eq!(
            IpcRequest::Msg {
                action: PlayerCommand::Load {
                    path: "/tmp/c.mp4".to_string(),
                    append: true,
                },
            }
            .encode()
            .unwrap(),
            r#"["msg","load","--append","/tmp/c.mp4"]"#
        );
    }

    #[test]
    fn every_playlist_action_round_trips_through_the_wire() {
        let actions = [
            PlaylistCommand::Set {
                sources: vec!["a.mp4".to_string(), "/tmp/b c.mkv".to_string()],
            },
            PlaylistCommand::Add {
                sources: vec!["d.mp4".to_string()],
            },
            PlaylistCommand::Remove {
                targets: vec!["2".to_string(), "a.mp4".to_string()],
            },
            PlaylistCommand::Clear,
            PlaylistCommand::Next,
            PlaylistCommand::Prev,
            PlaylistCommand::Go { position: 3 },
        ];
        for action in actions {
            let request = IpcRequest::Msg {
                action: PlayerCommand::Playlist { action },
            };
            let line = request.encode().unwrap();
            assert_eq!(IpcRequest::decode(&line).unwrap().unwrap(), request);
        }
        assert_eq!(
            IpcRequest::Msg {
                action: PlayerCommand::Playlist {
                    action: PlaylistCommand::Set {
                        sources: vec!["/tmp/a b.mp4".to_string(), "c.mkv".to_string()],
                    },
                },
            }
            .encode()
            .unwrap(),
            r#"["msg","playlist","set","/tmp/a b.mp4","c.mkv"]"#
        );
    }

    #[test]
    fn playlist_aliases_and_option_like_paths_are_accepted() {
        assert_eq!(
            IpcRequest::decode(r#"["msg","pl","append","--","-weird.mp4"]"#)
                .unwrap()
                .unwrap(),
            IpcRequest::Msg {
                action: PlayerCommand::Playlist {
                    action: PlaylistCommand::Add {
                        sources: vec!["-weird.mp4".to_string()],
                    },
                },
            }
        );
        assert_eq!(
            IpcRequest::decode(r#"["msg","playlist","rm","2"]"#)
                .unwrap()
                .unwrap(),
            IpcRequest::Msg {
                action: PlayerCommand::Playlist {
                    action: PlaylistCommand::Remove {
                        targets: vec!["2".to_string()],
                    },
                },
            }
        );
    }

    #[test]
    fn aliases_are_accepted_by_the_same_clap_definition() {
        assert_eq!(
            IpcRequest::decode(r#"["msg","loadfile","x.mp4"]"#)
                .unwrap()
                .unwrap(),
            IpcRequest::Msg {
                action: PlayerCommand::Load {
                    path: "x.mp4".to_string(),
                    append: false,
                }
            }
        );
        assert_eq!(
            IpcRequest::decode(r#"["msg","mute","1"]"#)
                .unwrap()
                .unwrap(),
            IpcRequest::Msg {
                action: PlayerCommand::Mute { state: Switch::On }
            }
        );
        assert_eq!(
            IpcRequest::decode(r#"["msg","toggle-play"]"#)
                .unwrap()
                .unwrap(),
            IpcRequest::Msg {
                action: PlayerCommand::Toggle
            }
        );
        assert_eq!(
            IpcRequest::decode(r#"["msg","close-window"]"#)
                .unwrap()
                .unwrap(),
            IpcRequest::Msg {
                action: PlayerCommand::Close
            }
        );
    }

    #[test]
    fn hyphen_prefixed_paths_round_trip_with_a_double_dash() {
        let request = IpcRequest::Msg {
            action: PlayerCommand::Playlist {
                action: PlaylistCommand::Add {
                    sources: vec!["-weird.mp4".to_string()],
                },
            },
        };
        let line = request.encode().unwrap();
        assert_eq!(line, r#"["msg","playlist","add","--","-weird.mp4"]"#);
        assert_eq!(IpcRequest::decode(&line).unwrap().unwrap(), request);
    }

    #[test]
    fn blank_lines_are_heartbeats_and_bad_requests_are_errors() {
        assert!(IpcRequest::decode("   ").is_none());
        for line in [
            "STATUS",
            r#"["msg","frobnicate"]"#,
            r#"["msg","seek","NaN"]"#,
            r#"["msg","mute","maybe"]"#,
            r#"["msg","playlist","frobnicate"]"#,
            r#"["msg","playlist","set"]"#,
            r#"["msg","playlist","go","abc"]"#,
        ] {
            assert!(
                matches!(IpcRequest::decode(line), Some(Err(_))),
                "{line} should be rejected"
            );
        }
    }
}
