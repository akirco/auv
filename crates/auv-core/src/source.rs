// 一个媒体源内多个线程共享的句柄集合。
// 这些 Arc 原本分别重复出现在 VideoThreadCtx / AudioThreadCtx 里，
// 收成一份后各线程 ctx 只保留自己独有的字段，构造处也不易错位。
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

use crate::{demux::SeekCtl, pause::PauseGate};

// Combined variants preserve independent failure/completion transitions while
// keeping wall-clock handover one-way and atomic across the audio threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum AudioState {
    Active = 0,
    Failed = 1,
    Finished = 2,
    FailedFinished = 3,
    WallAfterFailure = 4,
    WallAfterFinished = 5,
    WallAfterFailureFinished = 6,
}

pub struct AudioStatus(AtomicU8);

impl AudioStatus {
    pub fn new() -> Self {
        Self(AtomicU8::new(AudioState::Active as u8))
    }

    fn decode(value: u8) -> AudioState {
        match value {
            0 => AudioState::Active,
            1 => AudioState::Failed,
            2 => AudioState::Finished,
            3 => AudioState::FailedFinished,
            4 => AudioState::WallAfterFailure,
            5 => AudioState::WallAfterFinished,
            6 => AudioState::WallAfterFailureFinished,
            _ => unreachable!("audio status only stores AudioState discriminants"),
        }
    }

    pub fn state(&self) -> AudioState {
        Self::decode(self.0.load(Ordering::Acquire))
    }

    pub fn is_failed(&self) -> bool {
        matches!(
            self.state(),
            AudioState::Failed
                | AudioState::FailedFinished
                | AudioState::WallAfterFailure
                | AudioState::WallAfterFailureFinished
        )
    }

    pub fn is_finished(&self) -> bool {
        matches!(
            self.state(),
            AudioState::Finished
                | AudioState::FailedFinished
                | AudioState::WallAfterFinished
                | AudioState::WallAfterFailureFinished
        )
    }

    // Returns true only for the first transition to a failed state.
    pub fn mark_failed(&self) -> bool {
        loop {
            let current = self.state();
            let next = match current {
                AudioState::Active => AudioState::Failed,
                AudioState::Finished => AudioState::FailedFinished,
                AudioState::WallAfterFinished => AudioState::WallAfterFailureFinished,
                AudioState::Failed
                | AudioState::FailedFinished
                | AudioState::WallAfterFailure
                | AudioState::WallAfterFailureFinished => return false,
            };
            if self
                .0
                .compare_exchange(
                    current as u8,
                    next as u8,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return true;
            }
        }
    }

    pub fn mark_finished(&self) {
        loop {
            let current = self.state();
            let next = match current {
                AudioState::Active => AudioState::Finished,
                AudioState::Failed => AudioState::FailedFinished,
                AudioState::WallAfterFailure => AudioState::WallAfterFailureFinished,
                AudioState::Finished
                | AudioState::FailedFinished
                | AudioState::WallAfterFinished
                | AudioState::WallAfterFailureFinished => return,
            };
            if self
                .0
                .compare_exchange(
                    current as u8,
                    next as u8,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return;
            }
        }
    }

    pub fn hand_over_to_wall_clock(&self, current: AudioState) -> bool {
        let next = match current {
            AudioState::Failed => AudioState::WallAfterFailure,
            AudioState::Finished => AudioState::WallAfterFinished,
            AudioState::FailedFinished => AudioState::WallAfterFailureFinished,
            AudioState::Active
            | AudioState::WallAfterFailure
            | AudioState::WallAfterFinished
            | AudioState::WallAfterFailureFinished => return false,
        };
        self.0
            .compare_exchange(
                current as u8,
                next as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

impl Default for AudioStatus {
    fn default() -> Self {
        Self::new()
    }
}

// 一个源的运行期计数：只在源结束时汇总一次 info! 输出，
// 用于区分"解码慢 / 丢帧 / 音频欠载 / seek 频繁"这几类问题。
#[derive(Default)]
pub struct SourceStats {
    pub decoded: AtomicU64,
    pub displayed: AtomicU64,
    // 因严重迟到被丢弃的空闲帧（不含 catch-up 自己跳过的）
    pub late_dropped: AtomicU64,
    // 因持续迟到而发起的"追帧 seek"次数
    pub catchups: AtomicU64,
    // 解码器返回的无效数据/硬件错误次数（EAGAIN 背压不计）。流损坏、驱动故障
    // 时它增长，而画面只表现为"停住"，没有这个计数就完全看不出来
    pub decode_errors: AtomicU64,
    // 走 EGL/DMABUF 零拷贝上屏的硬件帧数
    pub dmabuf_frames: AtomicU64,
    // cpal 报告的 xrun / 欠载
    pub xruns: AtomicU64,
    pub underruns: AtomicU64,
    // Audio callback diagnostics: sampled wall-time and seek-reset lock misses.
    pub audio_callback_samples: AtomicU64,
    pub audio_callback_total_ns: AtomicU64,
    pub audio_callback_max_ns: AtomicU64,
    pub audio_counter_lock_contended: AtomicU64,
    // demux 读错误次数（网络中断/磁盘错误等）。正常播完不算错误。
    // 没有它就无法把"文件读坏了"和"播放结束"区分开
    pub read_errors: AtomicU64,
}

impl SourceStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// 一次性读取全部计数，供前端 HUD 显示；避免逐字段跨线程读取。
    pub fn snapshot(&self) -> StatsSnapshot {
        let callback_samples = Self::get(&self.audio_callback_samples);
        let callback_avg_us = Self::get(&self.audio_callback_total_ns)
            .checked_div(callback_samples)
            .unwrap_or(0)
            / 1000;
        StatsSnapshot {
            decoded: Self::get(&self.decoded),
            displayed: Self::get(&self.displayed),
            late_dropped: Self::get(&self.late_dropped),
            catchups: Self::get(&self.catchups),
            dmabuf_frames: Self::get(&self.dmabuf_frames),
            xruns: Self::get(&self.xruns),
            underruns: Self::get(&self.underruns),
            decode_errors: Self::get(&self.decode_errors),
            read_errors: Self::get(&self.read_errors),
            audio_callback_samples: callback_samples,
            audio_callback_avg_us: callback_avg_us,
            audio_callback_max_us: Self::get(&self.audio_callback_max_ns) / 1000,
        }
    }

    fn get(c: &AtomicU64) -> u64 {
        c.load(Ordering::Relaxed)
    }

    pub fn summary(&self) -> String {
        let s = self.snapshot();
        format!(
            "decoded={} displayed={} late_dropped={} catchups={} dmabuf={} xruns={} underruns={} audio_cb_samples={} audio_cb_avg_us={} audio_cb_max_us={} audio_counter_lock_contended={} decode_errors={} read_errors={}",
            s.decoded,
            s.displayed,
            s.late_dropped,
            s.catchups,
            s.dmabuf_frames,
            s.xruns,
            s.underruns,
            s.audio_callback_samples,
            s.audio_callback_avg_us,
            s.audio_callback_max_us,
            Self::get(&self.audio_counter_lock_contended),
            s.decode_errors,
            s.read_errors,
        )
    }
}

/// `SourceStats` 的一致快照；字段与 HUD 展示一一对应。
#[derive(Clone, Copy, Debug, Default)]
pub struct StatsSnapshot {
    pub decoded: u64,
    pub displayed: u64,
    pub late_dropped: u64,
    pub catchups: u64,
    pub dmabuf_frames: u64,
    pub xruns: u64,
    pub underruns: u64,
    pub decode_errors: u64,
    pub read_errors: u64,
    pub audio_callback_samples: u64,
    pub audio_callback_avg_us: u64,
    pub audio_callback_max_us: u64,
}

pub struct SourceShared {
    // 暂停门（UI 翻转，解码线程等待）
    pub paused: Arc<PauseGate>,
    // 音频生命周期与时钟接管状态，避免 done/dead/handover 标志组合不一致
    pub audio_state: Arc<AudioStatus>,
    // 视频线程等待"音频播完"时挂起于此，由音频线程唤醒
    pub done_cond: Arc<(Mutex<()>, Condvar)>,
    // 跨线程 seek 协调器
    pub ctl: Arc<SeekCtl>,
    // 本源已进入收尾：所有阻塞等待（解码/环缓冲/暂停/seek）都应尽快退出。
    // cpal 回调被 drop 后环缓冲不再排空，没有这个标志音频线程会永久驻留
    pub stop: Arc<AtomicBool>,
    // 运行期计数（视频线程 + 音频回调 + 收尾日志共用）
    pub stats: Arc<SourceStats>,
}

impl SourceShared {
    pub fn new(
        paused: Arc<PauseGate>,
        audio_state: Arc<AudioStatus>,
        done_cond: Arc<(Mutex<()>, Condvar)>,
        ctl: Arc<SeekCtl>,
        stop: Arc<AtomicBool>,
        stats: Arc<SourceStats>,
    ) -> Self {
        Self {
            paused,
            audio_state,
            done_cond,
            ctl,
            stop,
            stats,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AudioState, AudioStatus};

    #[test]
    fn failure_and_exit_cleanup_preserve_both_states() {
        let state = AudioStatus::new();
        assert!(state.mark_failed());
        assert!(!state.mark_failed());
        assert!(state.is_failed());
        assert!(!state.is_finished());
        state.mark_finished();

        assert_eq!(state.state(), AudioState::FailedFinished);
        assert!(state.is_failed());
        assert!(state.is_finished());
    }

    #[test]
    fn wall_handover_preserves_failure_state() {
        let state = AudioStatus::new();
        assert!(state.mark_failed());
        assert!(state.hand_over_to_wall_clock(AudioState::Failed));

        assert_eq!(state.state(), AudioState::WallAfterFailure);
        assert!(state.is_failed());
        assert!(!state.is_finished());
        assert!(!state.hand_over_to_wall_clock(AudioState::WallAfterFailure));

        state.mark_finished();
        assert_eq!(state.state(), AudioState::WallAfterFailureFinished);
        assert!(state.is_finished());
    }

    #[test]
    fn normal_completion_transitions_to_wall_clock_once() {
        let state = AudioStatus::new();
        state.mark_finished();
        assert_eq!(state.state(), AudioState::Finished);
        assert!(state.is_finished());
        assert!(state.hand_over_to_wall_clock(AudioState::Finished));
        assert_eq!(state.state(), AudioState::WallAfterFinished);
    }
}
