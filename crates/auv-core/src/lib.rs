//! AUV 播放器核心：媒体打开、demux/解码、音频、时钟同步、seek/pause、
//! 看门狗、帧所有权与源级会话。
//!
//! 本 crate **不依赖** FLTK、窗口系统、GUI 事件循环或 OpenGL 上下文，
//! 可以在无显示服务器的环境里编译并运行纯逻辑测试。与前端的窄接口见
//! [`events`]（唤醒 + DMA-BUF 能力）与 [`session::FrameEvent`]（帧事件）。
//! EGLImage、GL 纹理、PBO、GL readback 等资源全部留在 OpenGL 前端。
//!
//! 对外 API 由文件末尾的根级 `pub use` 收敛；模块保留 `pub` 是因为
//! `auv-fltk` 与集成测试是独立 crate。

pub mod audio;
pub mod clock;
pub mod demux;
pub mod dmabuf;
pub mod events;
pub mod frame;
pub mod hwdecode;
pub mod logging;
pub mod media_open;
pub mod pause;
pub mod screenshot;
pub mod session;
pub mod source;
pub mod state;
pub mod video;
pub mod watchdog;

pub use audio::AudioOutput;
pub use auv_ytdlp::reap_child;
pub use demux::seek_range_us;
pub use events::FrontendBridge;
pub use frame::color_matrix;
pub use logging::init as init_logging;
pub use media_open::{OpenedInput, duration_sec, open_input, open_input_with_cancel};
pub use pause::PauseGate;
pub use session::{FrameEvent, PumpExit, SessionInputs, SourceSession};
pub use source::{SourceStats, StatsSnapshot};
pub use state::{PlayerState, format_time};
pub use watchdog::ReadWatchdog;
