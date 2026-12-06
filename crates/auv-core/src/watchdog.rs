//! 读超时看门狗：中断回调随 Input 存活，并在其后的每一次读取时被轮询。
//!
//! 打开阶段用绝对截止时间；打开成功后不解除武装，而是切换到"播放期"模式：
//! demux 在每次阻塞读之前调用 refresh()，只有**一次 read 内部**超过 20s
//! 没有数据才触发中断。这样：
//! - 长视频持续供数不会被 20s 绝对时钟误打断；
//! - 暂停/UI 卡住导致 demux 阻塞在通道 send 上时，没有 read 在跑，不会误判；
//! - yt-dlp 管道停发、TCP 半开时，read 会在 20s 后被打断。

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct ReadWatchdog {
    base: Instant,
    deadline_ms: Arc<AtomicU64>,
    armed: Arc<AtomicBool>,
    timeout_ms: u64,
}

impl ReadWatchdog {
    pub(crate) fn new(timeout: Duration) -> Self {
        let base = Instant::now();
        Self {
            base,
            deadline_ms: Arc::new(AtomicU64::new(timeout.as_millis() as u64)),
            armed: Arc::new(AtomicBool::new(true)),
            timeout_ms: timeout.as_millis() as u64,
        }
    }

    fn now_ms(&self) -> u64 {
        self.base.elapsed().as_millis() as u64
    }

    // 进入播放期：保持武装，但把截止时间换成 READ_TIMEOUT
    pub(crate) fn arm_playback(&self) {
        self.armed.store(true, Ordering::Relaxed);
        self.refresh();
    }

    // demux 在每次阻塞读之前调用：重置"无数据"截止时间
    pub fn refresh(&self) {
        let next = self.now_ms() + self.timeout_ms;
        self.deadline_ms.store(next, Ordering::Relaxed);
    }

    pub(crate) fn disarm(&self) {
        self.armed.store(false, Ordering::Relaxed);
    }

    pub(crate) fn interrupt_flag(&self) -> impl FnMut() -> bool + Send + 'static {
        let deadline = self.deadline_ms.clone();
        let armed = self.armed.clone();
        let base = self.base;
        move || {
            armed.load(Ordering::Relaxed)
                && base.elapsed().as_millis() as u64 >= deadline.load(Ordering::Relaxed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReadWatchdog;
    use std::time::Duration;

    // 超时后必须请求中断；disarm 后不得再触发。
    // 关键：必须先睡过 timeout，不能像旧测试那样只 sleep 5ms（20s deadline
    // 下即使 disarm 完全失效也会通过）。
    #[test]
    fn watchdog_fires_then_disarm_stops() {
        let w = ReadWatchdog::new(Duration::from_millis(10));
        let mut probe = w.interrupt_flag();
        assert!(!probe(), "刚创建时不应触发");
        std::thread::sleep(Duration::from_millis(30));
        assert!(probe(), "超时后必须请求中断");
        w.disarm();
        assert!(!probe(), "disarm 后不得再触发");
    }

    // 播放期 refresh 应把"无数据"截止时间往后推
    #[test]
    fn refresh_extends_deadline() {
        let w = ReadWatchdog::new(Duration::from_millis(80));
        let mut probe = w.interrupt_flag();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!probe());
        w.refresh();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!probe(), "refresh 后应重新计时");
        std::thread::sleep(Duration::from_millis(120));
        assert!(probe(), "refresh 后再次超时必须触发");
    }
}
