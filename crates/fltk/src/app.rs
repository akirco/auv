//! 应用编排：CLI → 子命令 / daemon / 前台窗口播放几条路径。
//!
//! `-d` 与 `status` / `msg` 在 `crate::cli` 里就分流完，只有前台窗口播放
//! 会走到这里。`main.rs` 只做入口转发（AGENTS.md：二进制入口不写业务代码）。

use anyhow::{Result, bail};
use auv_core::init_logging;
use fltk::{app as fltk_app, prelude::*, window::GlWindow};

use crate::{cli, player::Player};

pub fn run() -> Result<()> {
    init_logging();

    // clap 解析；--help / --version 已由 clap 打印
    let Some(args) = cli::parse_args()? else {
        return Ok(());
    };
    // status / msg 子命令与 -d daemon 都在这里执行完，返回 None 直接退出
    let Some(play) = cli::run_cli(args)? else {
        return Ok(());
    };
    if play.sources.is_empty() {
        cli::print_usage();
        bail!("no media source given");
    }

    ffmpeg_next::init()?;
    // 压掉 ffmpeg 的 INFO 日志（如 HLS 每个分片的 "Opening ... for reading"），
    // 只保留真正的错误输出
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Error);

    let app = fltk_app::App::default();
    let screen = fltk_app::screen_size();

    // 预创建窗口（尺寸在首个成功打开的源处确定后再调整并显示）
    let mut win = GlWindow::new(0, 0, 640, 480, "");
    win.set_mode(fltk::enums::Mode::Opengl3);
    // Wayland app_id / X11 class：Hyprland 等合成器可用它给视频窗口下
    // noblur/norounding/opaque 规则，减少合成开销
    win.set_xclass("auv");
    // 尺寸不受限（min 1x1、无上限）。
    //
    // FLTK 的 Fl_Window::default_size_range()：窗口没有 resizable() 子部件时，
    // 默认取 size_range(w(), h(), w(), h())——即 min = max = 当前尺寸。
    // Wayland 下 FLTK 把它作为 xdg_toplevel 的 min/max 尺寸约束发给合成器，
    // 固定尺寸的窗口合成器无法平铺（平铺尺寸会违反约束），只能浮动 +
    // 保持请求的尺寸——这正是"窗口不平铺、尺寸也不对"的根因。
    // 显式声明 min=1x1、无上限，合成器才能自由分配尺寸（平铺时给整屏尺寸），
    // 视频在窗口内按比例留黑边显示。
    win.size_range(1, 1, 0, 0);
    win.end();

    // 播放器负责后续所有源的打开、线程装配与 UI 消息泵。
    // 音频设备在后台探测（见 Player::new），不会挡在窗口出现之前
    let mut player = Player::new(win, app, screen, play.subtitle);
    player.run(&play.sources)
}
