//! AUV 的 FLTK + OpenGL 前端：窗口生命周期、事件循环、键盘交互、标题/OSD，
//! 以及当前唯一的渲染实现（OpenGL 上下文、PBO、EGLImage、GL readback）。
//!
//! 依赖方向单向：`auv-fltk -> auv-core -> auv-ytdlp`。核心不依赖本 crate，
//! 只通过 `auv_core::FrontendBridge` 与 `auv_core::session::FrameEvent` 交互。
//! `-d`/`--idle` daemon 在同一个进程里既协调又播放：socket 线程服务
//! `status` / `msg`，主线程运行进程内引擎（`engine`，有显示走 FLTK，无显示
//! 走纯音频）。`command` 是唯一的 clap 命令定义（`cli`、`daemon` 共用），
//! `ipc` 放共享的 wire 格式与客户端。目前仅支持 OpenGL；Vulkan 尚未实现，
//! 不要为此预埋通用 Renderer 抽象。

pub mod app;
mod cli;
mod command;
mod daemon;
pub mod egl;
mod engine;
mod font;
mod hud;
mod ipc;
pub mod osd;
pub mod player;
mod playlist_osd;
pub mod render;
mod subtitle;
mod subtitle_sidecar;
mod text_render;
pub mod ui;

pub use app::run;
