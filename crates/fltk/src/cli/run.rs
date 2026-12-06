//! CLI 分发：子命令 → IPC 客户端；`-d` → 进程内引擎 + socket daemon；
//! 否则 → 前台窗口播放。
//!
//! 与 pigma 的 `cli/run.rs` 一样，这里只决定「谁来执行」，不自己跑播放循环。
//! `app::run` 拿到 `Some(PlayRequest)` 才进入 FLTK 窗口路径。

use std::{ffi::OsString, path::Path};

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser};

use super::{Cli, Command, PlayRequest, msg, status};
use crate::daemon::DaemonOptions;

/// 解析进程参数；`--help` / `--version` 由 clap 打印后返回 `None`。
pub(crate) fn parse_args() -> Result<Option<Cli>> {
    let args: Vec<OsString> = std::env::args_os().collect();
    match Cli::try_parse_from(args) {
        Ok(cli) => Ok(Some(cli)),
        Err(e) if !e.use_stderr() => {
            e.print()?;
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn print_usage() {
    let _ = Cli::command().print_help();
    println!();
}

/// 返回 `None` 表示子命令或 daemon 已处理完，进程可以直接退出。
pub(crate) fn run_cli(cli: Cli) -> Result<Option<PlayRequest>> {
    // --socket 是 clap 的 global 参数，所有路径（含子命令动作之后）都收在同一个字段
    let socket = cli.socket.clone();

    match cli.command {
        Some(Command::Status { json, list }) => {
            status::status(json, list, socket.as_deref())?;
            return Ok(None);
        }
        Some(Command::Msg { action }) => {
            msg::msg(action, socket.as_deref())?;
            return Ok(None);
        }
        None => {}
    }

    let sources = collect_sources(cli.sources, cli.playlist.as_deref())?;
    if cli.daemon {
        // 字幕渲染属于窗口前端；daemon 的引擎还没有接字幕路径
        if cli.sub.is_some() {
            bail!("--sub is not supported with -d/--idle yet");
        }
        crate::daemon::run(DaemonOptions { socket, sources })?;
        return Ok(None);
    }

    Ok(Some(PlayRequest {
        sources,
        subtitle: cli.sub,
    }))
}

/// 播放列表条目在前，命令行位置参数按给定顺序追加（与旧 CLI 行为一致）。
fn collect_sources(positional: Vec<String>, playlist: Option<&Path>) -> Result<Vec<String>> {
    let mut sources = Vec::new();
    if let Some(path) = playlist {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read playlist {}", path.display()))?;
        for line in content.lines() {
            let line = line.trim();
            if !line.is_empty() && !line.starts_with('#') {
                sources.push(line.to_string());
            }
        }
    }
    sources.extend(positional);
    Ok(sources)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn playlist_skips_comments_and_blank_lines() {
        let path = std::env::temp_dir().join(format!(
            "auv_cli_playlist_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let mut file = std::fs::File::create(&path).unwrap();
        writeln!(file, "# comment\n\none.mp4\nhttps://example.com/x.m3u8").unwrap();
        drop(file);
        let sources = collect_sources(vec!["tail.mp4".to_string()], Some(&path)).unwrap();
        assert_eq!(
            sources,
            vec!["one.mp4", "https://example.com/x.m3u8", "tail.mp4"]
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn missing_playlist_is_an_error() {
        assert!(collect_sources(vec![], Some(Path::new("/definitely/not/a/playlist"))).is_err());
    }

    #[test]
    fn clap_help_lists_the_daemon_and_both_subcommands() {
        use clap::CommandFactory;
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("--daemon"), "{help}");
        assert!(help.contains("status"), "{help}");
        assert!(help.contains("msg"), "{help}");
        assert!(help.contains("--playlist"), "{help}");
        // 顶层就这两个子命令，别再长出第三个
        let names: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect();
        assert_eq!(
            names,
            vec!["status".to_string(), "msg".to_string()],
            "{names:?}"
        );
    }
}
