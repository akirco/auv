use std::{
    cell::Cell,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::source::{AudioState, AudioStatus};

pub struct SampleCounter {
    samples: AtomicU64,
    epoch: AtomicU64,
    update_lock: Mutex<()>,
}

impl SampleCounter {
    pub fn new() -> Self {
        Self {
            samples: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            update_lock: Mutex::new(()),
        }
    }

    pub(crate) fn callback_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    // Audio callbacks never wait for a seek reset. A contended callback is
    // skipped; ring_clear ensures it cannot be a newly decoded period.
    pub(crate) fn add_callback_samples(
        &self,
        epoch: u64,
        samples: u64,
        lock_contended: &AtomicU64,
    ) {
        let _guard = match self.update_lock.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                lock_contended.fetch_add(1, Ordering::Relaxed);
                return;
            }
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        };
        if self.epoch.load(Ordering::Relaxed) == epoch {
            self.samples.fetch_add(samples, Ordering::Release);
        }
    }

    pub(crate) fn reset_for_seek(&self) {
        let _guard = self
            .update_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.epoch.fetch_add(1, Ordering::Release);
        self.samples.store(0, Ordering::Release);
    }

    fn load(&self) -> u64 {
        self.samples.load(Ordering::Acquire)
    }
}

impl Default for SampleCounter {
    fn default() -> Self {
        Self::new()
    }
}

// 回调间外推上限的默认值：50ms，覆盖 2048 帧@48k 的一个缓冲周期。
// 实际设备周期由 session 在建流成功后用 set_output_period_frames 覆盖——
// BufferSize::Default 时驱动周期可能远大于 50ms，写死会让时钟比回调推进慢
const DEFAULT_EXTRAPOLATE_CAP: f64 = 0.050;
// 驱动上报异常大的周期时截断，与设备延迟的上限（250ms）保持一致
const MAX_EXTRAPOLATE_CAP: f64 = 0.250;

// Audio Master Clock
pub struct MasterClock {
    samples_played: Arc<SampleCounter>,
    sample_rate: u32,
    channels: u32,
    start_instant: Cell<Instant>,
    // keep get_time_sec 的基准偏移：seek 后把基准跳到目标点，各处时间线对齐
    base_sec: Cell<f64>,
    has_audio: bool,
    audio_state: Arc<AudioStatus>,
    // 音频输出延迟（样本数 = 帧数×声道）：回调写入的样本要等驱动缓冲排空才真正
    // 从设备播出。样本时钟减去它才是"此刻听到的位置"，否则视频会提前一个 period
    latency_samples: Arc<AtomicU64>,
    // 无音频模式下累计的暂停时长（纳秒）：暂停期间墙钟仍在走，
    // 恢复后扣除这部分，避免视频帧被误判为迟到而全部丢弃
    paused_nanos: AtomicU64,
    // 平滑时钟：回调按缓冲块（约 43ms）增加 samples_played，直接用它会
    // 让视频在每次回调后成批放行。这里记住上次观察到的样本数与时刻，
    // 在两次回调之间按墙钟外推——上限一个输出缓冲周期（见
    // set_output_period_frames），避免欠载时无限跑快
    last_samples: Cell<u64>,
    last_sample_instant: Cell<Instant>,
    // 外推上限（秒）：实际输出缓冲周期，默认见 DEFAULT_EXTRAPOLATE_CAP
    extrapolate_cap: Cell<f64>,
}

impl MasterClock {
    /// 创建主时钟，同时返回用于音频回调的共享采样计数器 Arc
    pub fn new(
        sample_rate: u32,
        channels: u32,
        has_audio: bool,
        audio_state: Arc<AudioStatus>,
    ) -> (Self, Arc<SampleCounter>) {
        let samples_played = Arc::new(SampleCounter::new());
        let clock = Self {
            samples_played: samples_played.clone(),
            sample_rate,
            channels,
            start_instant: Cell::new(Instant::now()),
            base_sec: Cell::new(0.0),
            has_audio,
            audio_state,
            latency_samples: Arc::new(AtomicU64::new(0)),
            paused_nanos: AtomicU64::new(0),
            last_samples: Cell::new(0),
            last_sample_instant: Cell::new(Instant::now()),
            extrapolate_cap: Cell::new(DEFAULT_EXTRAPOLATE_CAP),
        };
        (clock, samples_played)
    }

    // 累加一次暂停时长（由视频线程在暂停等待结束后调用）。
    // 有音频时采样计数随流暂停而冻结，本值不参与计算；
    // 无音频（墙钟路径）时暂停期间时间仍往前走，需扣除这部分。
    pub fn add_pause_duration(&self, d: Duration) {
        self.paused_nanos
            .fetch_add(d.as_nanos() as u64, Ordering::Relaxed);
    }

    // seek 后更新时间线基准。采样计数在音频线程完成回调清环后单独复位，
    // 避免旧回调在此之后把 seek 前的样本加进新时间轴。
    pub fn seek_to(&self, target_sec: f64) {
        // 设备播放延迟也要清：seek 前的样本已被丢弃，声卡里不再有旧音频，
        // 留着旧值会让接下来 ~一个 period 的时钟被错误地扣掉这段延迟
        self.latency_samples.store(0, Ordering::Relaxed);
        self.paused_nanos.store(0, Ordering::Relaxed);
        self.base_sec.set(target_sec);
        self.start_instant.set(Instant::now());
        self.last_samples.set(self.samples_played.load());
        self.last_sample_instant.set(Instant::now());
    }

    // 把"当前时刻"对齐到 t：seek 后首个解码帧的 pts 与之对齐，修正解码器
    // 选中关键帧与请求点的偏差（保持已累计的采样/墙钟量，只平移基准）
    pub fn rebase(&self, t: f64) {
        self.base_sec
            .set(self.base_sec.get() + t - self.get_time_sec());
    }

    // 已交付给声卡的样本数（帧数×声道）。音频收尾看门狗用它判断"是否还有进展"：
    // get_time_sec 在无音频时会退回墙钟，不能用于这个判断
    pub fn audio_samples(&self) -> u64 {
        self.samples_played.load()
    }

    // 供音频回调写入设备播放延迟（样本数）的共享句柄
    pub fn latency_handle(&self) -> Arc<AtomicU64> {
        self.latency_samples.clone()
    }

    // 建流成功后设置实际输出缓冲周期（帧数），作为回调间外推的上限。
    // 上限必须覆盖一个完整周期：缓冲周期大于 50ms 的设备上，写死 50ms 会
    // 让时钟比回调推进得慢，视频在每个回调边界周期性顿一下
    pub fn set_output_period_frames(&self, frames: u32) {
        let sec = frames as f64 / self.sample_rate.max(1) as f64;
        self.extrapolate_cap
            .set(sec.clamp(0.001, MAX_EXTRAPOLATE_CAP));
    }

    // 获取声卡当前播放到的绝对时间（秒）
    pub fn get_time_sec(&self) -> f64 {
        // 采样时钟只在"还有音频样本会到达"时有效：
        // 音频输出失效（设备坏了）或音频轨播完（EOF 后计数不再前进）时，
        // 采样时钟会冻结——视频帧全被判为"提前"而不再节流，片尾变成快进。
        let state = self.audio_state.state();
        let audio_ok = self.has_audio && self.sample_rate > 0 && state == AudioState::Active;
        if audio_ok {
            self.sample_time()
        } else if self.has_audio
            && matches!(
                state,
                AudioState::Failed | AudioState::Finished | AudioState::FailedFinished
            )
        {
            // 音频刚失效/刚播完：以"最后听到的位置"接管墙钟基准。
            // 直接切墙钟会把欠载/停顿累计的时间一次性算进去，时间瞬间前跳，
            // 视频侧会判全体迟到并丢帧/追帧
            let t = self.sample_time();
            if self.audio_state.hand_over_to_wall_clock(state) {
                self.base_sec.set(t);
                self.start_instant.set(Instant::now());
                self.paused_nanos.store(0, Ordering::Relaxed);
                t
            } else {
                self.get_time_sec()
            }
        } else {
            // 音频轨缺失、音频输出失效或声卡不可用时，退回系统时钟，
            // 并扣除暂停期间的墙钟漂移
            let paused = self.paused_nanos.load(Ordering::Relaxed) as f64 / 1_000_000_000.0;
            let wall = (self.start_instant.get().elapsed().as_secs_f64() - paused).max(0.0);
            self.base_sec.get() + wall
        }
    }

    // 样本时钟：已交付样本 - 设备播放延迟，再在两次回调之间按墙钟外推。
    // 外推上限取实际输出缓冲周期（默认 50ms，由 set_output_period_frames
    // 覆盖）；欠载/暂停时不会无限跑快
    fn sample_time(&self) -> f64 {
        let raw = self
            .samples_played
            .load()
            .saturating_sub(self.latency_samples.load(Ordering::Relaxed));
        if raw != self.last_samples.get() {
            self.last_samples.set(raw);
            self.last_sample_instant.set(Instant::now());
        }
        let elapsed = self.last_sample_instant.get().elapsed().as_secs_f64();
        let denom = self.sample_rate as f64 * self.channels as f64;
        if denom <= 0.0 {
            // 采样率/声道数为 0（设备配置异常）：没有可用的采样时钟，
            // 直接用基准值，别把 NaN 传播到整个时间线
            return self.base_sec.get();
        }
        let extra = (elapsed * denom).min(denom * self.extrapolate_cap.get());
        self.base_sec.get() + (raw as f64 + extra) / denom
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static LOCK_CONTENTIONS: AtomicU64 = AtomicU64::new(0);

    fn add_samples(counter: &SampleCounter, epoch: u64, samples: u64) {
        counter.add_callback_samples(epoch, samples, &LOCK_CONTENTIONS);
    }
    use crate::source::AudioStatus;

    // 48kHz 立体声的主时钟
    fn test_clock(state: Arc<AudioStatus>) -> (MasterClock, Arc<SampleCounter>) {
        MasterClock::new(48_000, 2, true, state)
    }

    // 收尾看门狗依赖 audio_samples 的原始计数：它与 get_time_sec 不同，
    // 在无音频/音频失效时不会退回墙钟；seek 后必须归零
    #[test]
    fn audio_samples_track_and_reset_on_seek() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state);
        add_samples(&samples, samples.callback_epoch(), 96_000); // 1 秒立体声
        assert_eq!(clock.audio_samples(), 96_000);
        assert!((clock.get_time_sec() - 1.0).abs() < 0.01);

        samples.reset_for_seek();
        clock.seek_to(10.0);
        assert_eq!(clock.audio_samples(), 0);
        assert!((clock.get_time_sec() - 10.0).abs() < 0.01);
    }

    #[test]
    fn late_callback_from_previous_seek_epoch_is_ignored() {
        let samples = SampleCounter::new();
        let old_epoch = samples.callback_epoch();
        add_samples(&samples, old_epoch, 48_000);
        assert_eq!(samples.load(), 48_000);

        samples.reset_for_seek();
        assert_eq!(samples.load(), 0);
        // Models a callback that started before the reset but reached its
        // sample-accounting step afterward.
        add_samples(&samples, old_epoch, 2_048);
        assert_eq!(samples.load(), 0, "pre-seek samples must not cross epochs");

        let new_epoch = samples.callback_epoch();
        add_samples(&samples, new_epoch, 1_024);
        assert_eq!(samples.load(), 1_024);
    }

    #[test]
    fn contended_callback_sample_update_is_skipped_and_counted() {
        let samples = SampleCounter::new();
        let epoch = samples.callback_epoch();
        let contentions = AtomicU64::new(0);
        let _seek_guard = samples.update_lock.lock().unwrap();

        samples.add_callback_samples(epoch, 1_024, &contentions);

        assert_eq!(samples.load(), 0);
        assert_eq!(contentions.load(Ordering::Relaxed), 1);
    }

    // 平滑时钟：两次回调之间按墙钟外推，但不能超过一个缓冲周期（50ms）；
    // seek 后必须重新从目标点开始，不能带着之前的 extrapolation
    #[test]
    fn clock_extrapolates_between_callbacks_with_cap() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state);
        add_samples(&samples, samples.callback_epoch(), 96_000); // 1 秒
        let t0 = clock.get_time_sec();
        std::thread::sleep(Duration::from_millis(20));
        let t1 = clock.get_time_sec();
        assert!(t1 > t0, "两次回调之间应向前外推");
        assert!(t1 - t0 <= 0.051, "外推不得超过一个缓冲周期: {}", t1 - t0);
        samples.reset_for_seek();
        clock.seek_to(5.0);
        assert!((clock.get_time_sec() - 5.0).abs() < 0.01);
    }

    // 设备播放延迟：已交付样本里还没真正出声的那部分不能算进当前时刻，
    // 否则视频会系统性提前一个 period
    #[test]
    fn playback_latency_shifts_clock_back() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state);
        add_samples(&samples, samples.callback_epoch(), 96_000); // 1 秒已交付
        clock.latency_handle().store(48_000, Ordering::Relaxed); // 0.5 秒仍在缓冲里
        assert!(
            (clock.get_time_sec() - 0.5).abs() < 0.06,
            "应扣掉设备延迟: {}",
            clock.get_time_sec()
        );
        clock.latency_handle().store(0, Ordering::Relaxed);
        assert!((clock.get_time_sec() - 1.0).abs() < 0.06);
    }

    // 音频输出中途失效：切到墙钟必须在"最后听到的位置"上接管，
    // 不能把欠载/驱动停顿累计的墙钟时间一次性算进去（时间前跳会引发丢帧风暴）
    #[test]
    fn audio_clock_hands_over_to_wall_clock_without_jump() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state.clone());
        add_samples(&samples, samples.callback_epoch(), 96_000); // 1 秒
        assert!((clock.get_time_sec() - 1.0).abs() < 0.06);

        // 墙钟又走了 200ms 但样本计数没动（欠载）：直接切墙钟会前跳 200ms
        std::thread::sleep(Duration::from_millis(200));
        state.mark_failed();
        let at_switch = clock.get_time_sec();
        assert!(
            (at_switch - 1.0).abs() < 0.08,
            "切换瞬间必须停在音频位置: {at_switch}"
        );

        // 之后按墙钟继续前进
        std::thread::sleep(Duration::from_millis(30));
        let later = clock.get_time_sec();
        assert!(later > at_switch, "切墙钟后必须继续走");
        assert!(
            (later - at_switch - 0.03).abs() < 0.04,
            "墙钟只应计入切换后的时间: {later} vs {at_switch}"
        );
    }

    // 无音频（墙钟）模式：暂停期间墙钟仍在走，恢复后必须扣掉这段，
    // 否则暂停 1 秒回来视频会被判全体迟到、连续丢帧
    #[test]
    fn wall_clock_subtracts_paused_duration() {
        let state = Arc::new(AudioStatus::new());
        // has_audio=false：主时钟走墙钟路径，paused_nanos 才参与计算
        let (clock, _) = MasterClock::new(48_000, 2, false, state);
        clock.seek_to(10.0); // 基准设为 10s，起算点从现在开始
        std::thread::sleep(Duration::from_millis(20));
        let before = clock.get_time_sec();
        assert!((before - 10.02).abs() < 0.02, "墙钟应正常前进: {before}");

        // 暂停 1 秒：这段时间必须从墙钟里扣掉，而不是让时间前跳
        clock.add_pause_duration(Duration::from_millis(1000));
        let after = clock.get_time_sec();
        assert!(
            after <= before + 0.001,
            "暂停时长必须从墙钟扣除: {before} -> {after}"
        );
        assert!(
            after >= before - 0.05,
            "扣除不能过量（最多扣到暂停前的时刻）: {before} -> {after}"
        );
    }

    // rebase 只平移时间轴，不重置已累计的采样/墙钟量：
    // seek 后首帧要停在它的真实 pts 上，之后的推进从新基准继续
    #[test]
    fn rebase_shifts_baseline_without_resetting_progress() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state);
        add_samples(&samples, samples.callback_epoch(), 96_000); // 已累计 1 秒
        samples.reset_for_seek();
        clock.seek_to(10.0); // 请求点 10s

        // 解码器实际选中的关键帧在 9.6s：rebase 把当前时刻对齐到帧 pts
        clock.rebase(9.6);
        assert!(
            (clock.get_time_sec() - 9.6).abs() < 0.01,
            "rebase 后当前时刻应等于首帧 pts: {}",
            clock.get_time_sec()
        );

        // 基准已平移（10.0 → 9.6），后续采样推进照常叠加，不重新从 0 起
        add_samples(&samples, samples.callback_epoch(), 48_000); // +0.5s
        assert!(
            (clock.get_time_sec() - 10.1).abs() < 0.06,
            "rebase 后应在新基准上继续推进: {}",
            clock.get_time_sec()
        );
    }

    // 外推上限必须跟随实际输出缓冲周期：设备周期 100ms 时不能仍按 50ms
    // 截断，否则时钟比回调周期慢，视频在每个回调边界周期性顿一下
    #[test]
    fn extrapolation_cap_follows_output_period() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = test_clock(state);
        add_samples(&samples, samples.callback_epoch(), 96_000); // 1 秒
        clock.set_output_period_frames(4_800); // 100ms @48kHz

        let t0 = clock.get_time_sec();
        std::thread::sleep(Duration::from_millis(70));
        let t1 = clock.get_time_sec();
        assert!(
            t1 - t0 > 0.055,
            "上限应跟随 100ms 缓冲周期（默认 50ms 会截断）: {}",
            t1 - t0
        );
        assert!(t1 - t0 < 0.12, "外推仍须有上限: {}", t1 - t0);
    }

    // 音频轨正常播完（EOF）：采样计数不再前进，主时钟必须从"最后听到的位置"
    // 接管墙钟继续走。否则时钟冻结 → 视频帧全被判"提前"且不再节流 → 片尾快进
    #[test]
    fn audio_eof_hands_over_to_wall_clock_and_keeps_moving() {
        let state = Arc::new(AudioStatus::new());
        let (clock, samples) = MasterClock::new(48_000, 2, true, state.clone());
        add_samples(&samples, samples.callback_epoch(), 96_000); // 1 秒
        assert!((clock.get_time_sec() - 1.0).abs() < 0.06);

        // EOF：样本计数停在 1 秒，不再前进
        state.mark_finished();
        let at_eof = clock.get_time_sec();
        assert!(
            (at_eof - 1.0).abs() < 0.08,
            "接管瞬间必须停在音频结束位置: {at_eof}"
        );

        // 之后主时钟必须继续按实时速度前进（否则视频片尾会快进）
        std::thread::sleep(Duration::from_millis(50));
        let later = clock.get_time_sec();
        assert!(
            later > at_eof,
            "EOF 后主时钟必须继续走，否则片尾快进: {at_eof} -> {later}"
        );
        assert!(
            (later - at_eof - 0.05).abs() < 0.04,
            "EOF 后应按墙钟实时前进: {later} vs {at_eof}"
        );
    }
}
