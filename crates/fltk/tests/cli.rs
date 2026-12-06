// 集成测试是独立 crate；package 的第三方依赖由库 crate 使用，
// unused_crate_dependencies 是 crate 级 lint，无法收敛到更小作用域。
#![allow(unused_crate_dependencies)]

//! 真实二进制入口的冒烟测试：clap 的 --help / --version / 子命令帮助
//! 都不需要显示服务器，也不需要 daemon 在跑。

use std::process::{Command, Output};

fn auv(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_auv"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn version_and_help_do_not_need_a_display() {
    let out = auv(&["--version"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("auv "));

    let out = auv(&["--help"]);
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("Usage: auv"), "{help}");
    assert!(help.contains("--daemon"), "{help}");
    assert!(help.contains("--idle"), "{help}");
    assert!(help.contains("status"), "{help}");
    assert!(help.contains("msg"), "{help}");
}

#[test]
fn subcommand_help_lists_actions_and_options() {
    let status_help = String::from_utf8_lossy(&auv(&["status", "--help"]).stdout).to_string();
    assert!(status_help.contains("--json"), "{status_help}");
    assert!(status_help.contains("--list"), "{status_help}");
    assert!(status_help.contains("--socket"), "{status_help}");

    let msg_help = String::from_utf8_lossy(&auv(&["msg", "--help"]).stdout).to_string();
    for action in ["load", "pause", "toggle", "seek", "volume", "mute", "quit"] {
        assert!(
            msg_help.contains(action),
            "{action} missing from {msg_help}"
        );
    }
}

#[test]
fn unknown_option_and_unknown_action_are_rejected() {
    assert!(!auv(&["--vol", "50", "x.mp4"]).status.success());
    assert!(!auv(&["msg", "frobnicate"]).status.success());
}

#[test]
fn no_sources_prints_usage_instead_of_opening_a_window() {
    let out = auv(&[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Usage: auv"));
}
