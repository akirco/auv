//! 核心 ⇄ 前端的事件边界：只有两个窄信号，不是通用渲染抽象。
//!
//! 核心不认识 FLTK、窗口、事件循环或 GL 上下文：
//! - 解码线程投递帧/结束消息后调用 `wake()`，由前端决定怎样唤醒自己的事件循环；
//! - 前端的 OpenGL/EGL 实现用 `enable_dmabuf` / `disable_dmabuf` 报告能否导入
//!   DMA-BUF，核心据此决定是否产出零拷贝帧。EGLImage、纹理、PBO 仍归前端。
//!
//! 这里刻意用具体类型而非 trait/泛型：当前只有 FLTK + OpenGL 一个实现，
//! 等出现第二个真实渲染实现时再抽共同扩展点。

use log::warn;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// 前端在装配播放器时构造，传给 `SourceSession` 与视频解码线程。
pub struct FrontendBridge {
    wake: Arc<dyn Fn() + Send + Sync>,
    dmabuf: AtomicBool,
}

impl FrontendBridge {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            wake: Arc::new(wake),
            dmabuf: AtomicBool::new(false),
        }
    }

    /// 有新帧（或结束消息）进入 UI 通道：唤醒前端事件循环来消费事件。
    #[inline]
    pub fn wake(&self) {
        (self.wake)();
    }

    /// 前端的 EGL/DMABUF 导入器探测成功时调用（每个 GL 上下文一次）。
    pub fn enable_dmabuf(&self) {
        self.dmabuf.store(true, Ordering::Relaxed);
    }

    /// 视频解码线程据此决定是否把 VAAPI 帧映射成 DMA-BUF。
    #[inline]
    pub fn dmabuf_available(&self) -> bool {
        self.dmabuf.load(Ordering::Relaxed)
    }

    /// 导入失败或新上下文不支持时全局退回 CPU 下载路径，避免渲染端反复丢帧。
    pub fn disable_dmabuf(&self, reason: &str) {
        if self.dmabuf.swap(false, Ordering::Relaxed) {
            warn!("EGL/DMABUF disabled, falling back to download: {reason}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    // 核心只调用注入的回调，不持有任何 GUI 句柄
    #[test]
    fn wake_uses_the_injected_notifier() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let bridge = FrontendBridge::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        bridge.wake();
        bridge.wake();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    // DMA-BUF 能力由前端单向报告：关闭后核心必须立刻改走下载路径
    #[test]
    fn dmabuf_capability_tracks_the_opengl_frontend() {
        let bridge = FrontendBridge::new(|| {});
        assert!(!bridge.dmabuf_available());
        bridge.enable_dmabuf();
        assert!(bridge.dmabuf_available());
        bridge.disable_dmabuf("test failure");
        assert!(!bridge.dmabuf_available());
    }
}
