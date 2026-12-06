//! 跨源共享的播放状态：解码/会话层与前端回调共用的句柄。
//!
//! 这里只有数据句柄与纯文本格式化，不含窗口、事件循环或 GL 资源。
//! 前端负责窗口、键盘、标题/OSD 绘制与截图读回；GL readback 的请求位
//! 属于前端，不放进本结构。

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32},
        mpsc,
    },
};

use crate::{demux::SeekCtl, frame::YuvFrame, pause::PauseGate};

/// 生命周期长于单个源；源切换时各字段按需更新。成组持有避免散落的
/// `Rc<RefCell>` / `Arc` 相互传递出错位。
pub struct PlayerState {
    pub stream_handle: Rc<RefCell<Option<cpal::Stream>>>,
    pub recycle_handle: Rc<RefCell<Option<mpsc::Sender<YuvFrame>>>>,
    pub frame_store: Rc<RefCell<Option<YuvFrame>>>,
    pub seek_handle: Rc<RefCell<Option<Arc<SeekCtl>>>>,
    pub dur_handle: Rc<RefCell<f64>>,
    pub paused: Arc<PauseGate>,
    pub volume: Arc<AtomicU32>,
    pub mute: Arc<AtomicBool>,
    // 右上角时间 OSD 文本（"01:23 / 05:00"）；空串表示不画。
    // 文本由核心的帧事件产生，实际绘制归前端。
    pub overlay: Rc<RefCell<String>>,
}

impl Default for PlayerState {
    fn default() -> Self {
        Self::new()
    }
}

impl PlayerState {
    pub fn new() -> Self {
        Self {
            stream_handle: Rc::new(RefCell::new(None)),
            recycle_handle: Rc::new(RefCell::new(None)),
            frame_store: Rc::new(RefCell::new(None)),
            seek_handle: Rc::new(RefCell::new(None)),
            dur_handle: Rc::new(RefCell::new(0.0)),
            paused: Arc::new(PauseGate::new()),
            volume: Arc::new(AtomicU32::new(100)),
            mute: Arc::new(AtomicBool::new(false)),
            overlay: Rc::new(RefCell::new(String::new())),
        }
    }
}

/// 秒 → mm:ss（时间进度 OSD 文本用）
pub fn format_time(sec: f64) -> String {
    let s = sec.max(0.0) as u64;
    format!("{:02}:{:02}", s / 60, s % 60)
}
