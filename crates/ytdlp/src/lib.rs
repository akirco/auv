//! yt-dlp 子进程桥接：把网页链接解析成一条 stdout 媒体管道。
//!
//! 本 crate 只负责进程与管道，不认识 FFmpeg、FLTK 或任何 GL 上下文；
//! `auv-core` 把 `YtDlpPipe::stdout` 接成 FFmpeg 自定义 IO。

pub mod bridge;

pub use bridge::{
    YtDlpPipe, command_args, command_args_with_format, default_sort, format_expr, reap, reap_child,
    sort_option,
};
