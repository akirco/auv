// 单个媒体源的运行期：从已打开的输入开始，装配音频/视频/demux 线程，
// 把解码结果收敛成帧事件，最后统一收尾。
// 本模块不认识 FLTK：前端驱动自己的事件循环，调用 `poll()` 消费帧事件，
// 由前端决定是否请求重绘。
use std::{
    cell::RefCell,
    fmt::Write as _,
    process::Child,
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use log::{error, info, warn};

use crate::{
    audio::{self, AudioOutput},
    clock::MasterClock,
    demux::{self, SeekCtl, StreamInfo},
    events::FrontendBridge,
    frame::{Message, YuvFrame},
    pause::PauseGate,
    source::{AudioStatus, SourceShared, SourceStats},
    state::{PlayerState, format_time},
    video,
    watchdog::ReadWatchdog,
};

// 消息泵内部的一次排空结果
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum PumpExit {
    Empty,        // 队列已空
    End,          // 正常播完
    Disconnected, // 所有 sender 已释放（视频线程 panic/异常退出）
}

/// 前端每轮事件循环消费到的帧事件。核心只产生事件，不调用 GUI API。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameEvent {
    /// 没有新消息，前端继续等自己的事件。
    Idle,
    /// 有新帧入店，前端应请求重绘。
    FrameReady,
    /// 本源正常播完。
    End,
    /// 帧通道断开（视频线程异常退出），按结束处理。
    Disconnected,
}

// 把一次排空结果折算成「本轮事件 + 下一轮要交付的退出事件」。
// 队列里同时有新帧和 End 时，先让前端画最后一帧（与原消息泵先 redraw 再退出
// 的顺序一致），退出留到下一轮，避免丢掉最后一帧的重绘请求。
fn fold_pump_exit(reason: PumpExit, frame_ready: bool) -> (FrameEvent, Option<FrameEvent>) {
    let exit = match reason {
        PumpExit::Empty => {
            return (
                if frame_ready {
                    FrameEvent::FrameReady
                } else {
                    FrameEvent::Idle
                },
                None,
            );
        }
        PumpExit::End => FrameEvent::End,
        PumpExit::Disconnected => FrameEvent::Disconnected,
    };
    if frame_ready {
        (FrameEvent::FrameReady, Some(exit))
    } else {
        (exit, None)
    }
}

// 构造 SourceSession 所需的全部输入：由 Player 在 open+extract 之后打包
pub struct SessionInputs<'a> {
    pub ictx: ffmpeg_next::format::context::Input,
    pub ytdlp_child: Option<Child>,
    pub watchdog: Option<ReadWatchdog>,
    pub info: StreamInfo,
    pub dur: f64,
    pub paused: Arc<PauseGate>,
    pub volume: Arc<AtomicU32>,
    pub mute: Arc<AtomicBool>,
    pub audio: &'a AudioOutput,
    // 前端注入的唤醒回调与 DMA-BUF 能力标志（核心不认识任何 GUI）
    pub events: Arc<FrontendBridge>,
    // 该源是否支持定位（seek）：yt-dlp 管道为 false，UI 不应发起 seek
    pub seekable: bool,
}

pub struct SourceSession {
    info: StreamInfo,
    dur: f64,
    paused: Arc<PauseGate>,
    volume: Arc<AtomicU32>,
    mute: Arc<AtomicBool>,
    audio_device: Option<cpal::Device>,
    audio_config: Option<cpal::StreamConfig>,
    audio_rate: u32,
    audio_channels: u32,
    ictx: Option<ffmpeg_next::format::context::Input>,
    ytdlp_child: Option<Child>,
    watchdog: Option<ReadWatchdog>,
    // 该源是否支持定位（seek）
    seekable: bool,
    events: Arc<FrontendBridge>,
    // 运行期句柄（start 之后才有）
    rx: Option<mpsc::Receiver<Message>>,
    shared: Option<Arc<SourceShared>>,
    seek_ctl: Option<Arc<SeekCtl>>,
    // 线程句柄：收尾时先 stop/断通道，再短暂 join，避免主线程先退出时
    // 后台解码器（尤其 CUDA 设备）仍在做 FFmpeg 清理而崩溃
    video_handle: Option<std::thread::JoinHandle<()>>,
    audio_handle: Option<std::thread::JoinHandle<()>>,
    demux_handle: Option<std::thread::JoinHandle<()>>,
    // UI 侧状态句柄（与窗口回调共用同一份 Rc）
    frame_store: Rc<RefCell<Option<YuvFrame>>>,
    recycle_handle: Rc<RefCell<Option<mpsc::Sender<YuvFrame>>>>,
    stream_handle: Rc<RefCell<Option<cpal::Stream>>>,
    seek_handle: Rc<RefCell<Option<Arc<SeekCtl>>>>,
    dur_handle: Rc<RefCell<f64>>,
    // 右上角时间 OSD 文本（窗口标题只留媒体名）
    overlay_handle: Rc<RefCell<String>>,
    // 帧事件状态机：只持有数据句柄，持久化 OSD 整秒缓存
    pump: PumpCore,
    // 同一轮里既收到新帧又收到结束消息时，先交付 FrameReady，下一轮再交付退出
    pending_exit: Option<FrameEvent>,
}

// 有界 join：正常情况线程几毫秒内退出；网络读/驱动清理卡住时不能让 UI
// 永久挂起，超时后 detach（进程退出前至少已给解码器清理留出时间）。
fn join_bounded(handle: Option<std::thread::JoinHandle<()>>, timeout: Duration) {
    let Some(handle) = handle else { return };
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

// 帧事件状态机：不依赖任何 GUI，便于纯逻辑测试。
// 每轮把通道里的消息清一次，返回退出原因；frame/recycle/stream/dur/overlay
// 是跨源共享的 Rc 句柄（测试可自行构造）。
struct PumpCore {
    frame_store: Rc<RefCell<Option<YuvFrame>>>,
    recycle: Rc<RefCell<Option<mpsc::Sender<YuvFrame>>>>,
    stream: Rc<RefCell<Option<cpal::Stream>>>,
    dur_handle: Rc<RefCell<f64>>,
    overlay: Rc<RefCell<String>>,
    // 时间 OSD 只在整秒变化时重写（窗口标题只保留媒体名）
    last_overlay_sec: u64,
}

impl PumpCore {
    fn store_frame(
        &mut self,
        new_frame: YuvFrame,
        seek_epoch: u64,
        redraw: &mut impl FnMut(),
    ) -> bool {
        if new_frame.seek_epoch != seek_epoch {
            if let Some(tx) = self.recycle.borrow().as_ref() {
                let _ = tx.send(new_frame);
            }
            return false;
        }
        let cur_sec = new_frame.pts_sec;
        if cur_sec as u64 != self.last_overlay_sec {
            self.last_overlay_sec = cur_sec as u64;
            let dur = *self.dur_handle.borrow();
            // 复用 overlay 自己的缓冲，避免每次都新建一个 String。
            let mut overlay = self.overlay.borrow_mut();
            overlay.clear();
            if dur > 0.0 {
                let _ = write!(overlay, "{} / {}", format_time(cur_sec), format_time(dur));
            } else {
                overlay.push_str(&format_time(cur_sec));
            }
            drop(overlay);
        }
        if let Some(old_frame) = self.frame_store.borrow_mut().replace(new_frame)
            && let Some(tx) = self.recycle.borrow().as_ref()
        {
            let _ = tx.send(old_frame);
        }
        redraw();
        true
    }

    // 清空一次消息队列。seek_epoch 为当前 seek 代数：旧代数的残留帧直接回收。
    // redraw 在新帧入店后调用（真实泵里是 win.redraw()）
    fn drain(
        &mut self,
        rx: &mpsc::Receiver<Message>,
        seek_epoch: u64,
        mut redraw: impl FnMut(),
    ) -> PumpExit {
        loop {
            match rx.try_recv() {
                Ok(Message::Frame(new_frame)) => {
                    self.store_frame(new_frame, seek_epoch, &mut redraw);
                }
                Ok(Message::End) => return PumpExit::End,
                Err(mpsc::TryRecvError::Disconnected) => return PumpExit::Disconnected,
                Err(mpsc::TryRecvError::Empty) => return PumpExit::Empty,
            }
        }
    }

    // End/Disconnected 的统一收尾：清帧内存池与音频流。
    // 流句柄置 None 会 Drop cpal Stream，让设备在源结束前释放
    fn finish(&self) {
        self.frame_store.borrow_mut().take();
        *self.recycle.borrow_mut() = None;
        *self.stream.borrow_mut() = None;
    }

    // 换源时把占位句柄换成前端/PlayerState 实际持有的那一批
    fn bind_state(&mut self, state: &PlayerState) {
        self.frame_store = state.frame_store.clone();
        self.recycle = state.recycle_handle.clone();
        self.stream = state.stream_handle.clone();
        self.dur_handle = state.dur_handle.clone();
        self.overlay = state.overlay.clone();
    }
}

impl SourceSession {
    pub fn new(inputs: SessionInputs<'_>) -> Self {
        let SessionInputs {
            ictx,
            ytdlp_child,
            watchdog,
            info,
            dur,
            paused,
            volume,
            mute,
            audio,
            events,
            seekable,
        } = inputs;
        let frame_store = Rc::new(RefCell::new(None));
        let recycle_handle = Rc::new(RefCell::new(None));
        let stream_handle = Rc::new(RefCell::new(None));
        let dur_handle = Rc::new(RefCell::new(0.0));
        let overlay_handle = Rc::new(RefCell::new(String::new()));
        let pump = PumpCore {
            frame_store: frame_store.clone(),
            recycle: recycle_handle.clone(),
            stream: stream_handle.clone(),
            dur_handle: dur_handle.clone(),
            overlay: overlay_handle.clone(),
            last_overlay_sec: u64::MAX,
        };
        Self {
            info,
            dur,
            paused,
            volume,
            mute,
            audio_device: audio.device.clone(),
            audio_config: audio.config,
            audio_rate: audio.sample_rate,
            audio_channels: audio.channels,
            ictx: Some(ictx),
            ytdlp_child,
            watchdog,
            seekable,
            events,
            rx: None,
            shared: None,
            seek_ctl: None,
            video_handle: None,
            audio_handle: None,
            demux_handle: None,
            frame_store,
            recycle_handle,
            stream_handle,
            seek_handle: Rc::new(RefCell::new(None)),
            dur_handle,
            overlay_handle,
            pump,
            pending_exit: None,
        }
    }

    // 用 PlayerState 里共享的 Rc 句柄替换本会话自己的占位句柄，
    // 让前端的窗口回调（绘制/按键）能看到本源的数据
    fn bind_state(&mut self, state: &PlayerState) {
        self.frame_store = state.frame_store.clone();
        self.recycle_handle = state.recycle_handle.clone();
        self.stream_handle = state.stream_handle.clone();
        self.seek_handle = state.seek_handle.clone();
        self.dur_handle = state.dur_handle.clone();
        self.overlay_handle = state.overlay.clone();
        self.pump.bind_state(state);
    }

    // 装配并启动本源的全部线程。音频输出失败会降级为无声/墙钟，不返回 Err。
    pub fn start(&mut self, state: &PlayerState) {
        self.bind_state(state);
        let Some(ictx) = self.ictx.take() else {
            // 每个源只用一次 SourceSession；重复 start 时优雅收尾，
            // 不在 UI 线程 panic（否则已 spawn 的线程会失去 shutdown/join）
            warn!("session already started; skipping thread setup");
            return;
        };
        let video_index = self.info.video_index;
        let audio_index = self.info.audio_index;
        let video_params = self.info.video_params.take();
        let audio_params = self.info.audio_params.take();
        let video_time_base = self.info.video_time_base;
        let timeline_origin = self.info.timeline_origin;

        *self.dur_handle.borrow_mut() = self.dur;
        self.paused.reset();

        // 该源的主时钟（每个源独立计时，从 0 开始）。
        // has_audio 必须同时满足「有可用音频输出」与「本源确实有音频轨」：
        // 纯视频源若被当成有音频，采样计数永不推进，主时钟停在 0，视频会卡死首帧。
        let audio_state = Arc::new(AudioStatus::new());
        let has_audio = self.audio_config.is_some() && audio_index.is_some();
        let (master_clock, samples_played_arc) = MasterClock::new(
            self.audio_rate,
            self.audio_channels,
            has_audio,
            audio_state.clone(),
        );
        // 设备播放延迟由 cpal 回调写入，主时钟用它扣掉"已交付但还没出声"的样本
        let latency_arc = master_clock.latency_handle();

        // 环形缓冲清空标记：seek 时由音频线程置位，cpal 回调下次运行时清空
        let ring_clear = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(SourceStats::new());

        // 该源的音频输出流与环形缓冲（纯视频源不建流，避免白占设备节点）
        let (audio_stream_opt, mut audio_producer) = if let (Some(device), Some(config)) =
            (self.audio_device.as_ref(), self.audio_config.as_ref())
            && audio_index.is_some()
        {
            let build = |cfg: &cpal::StreamConfig| {
                audio::build_output_stream(audio::AudioOutParams {
                    device,
                    config: cfg,
                    samples_played: &samples_played_arc,
                    latency: &latency_arc,
                    audio_state: &audio_state,
                    volume: &self.volume,
                    mute: &self.mute,
                    ring_clear: &ring_clear,
                    stats: &stats,
                })
            };
            // 先试首选 period；失败依次回退 2048 帧、设备默认缓冲。
            // 这是设备能力层面的自适应，不改变已建流运行中的 buffer。
            let mut candidates = vec![*config];
            if !matches!(config.buffer_size, cpal::BufferSize::Fixed(2048)) {
                candidates.push(cpal::StreamConfig {
                    buffer_size: cpal::BufferSize::Fixed(2048),
                    ..*config
                });
            }
            candidates.push(cpal::StreamConfig {
                buffer_size: cpal::BufferSize::Default,
                ..*config
            });
            let mut built = None;
            let mut last_err = None;
            for (i, cfg) in candidates.iter().enumerate() {
                match build(cfg) {
                    Ok(v) => {
                        // 连实际被接受的配置一起留下：主时钟的外推上限
                        // 要按真实缓冲周期推导（见下方 set_output_period_frames）
                        built = Some((v, *cfg));
                        break;
                    }
                    Err(e) => {
                        warn!(
                            "Audio: buffer config {} rejected ({}), trying next",
                            i + 1,
                            e
                        );
                        last_err = Some(e);
                    }
                }
            }
            match built {
                Some(((stream, producer, space), cfg)) => {
                    // 平滑时钟的回调间外推上限取实际缓冲周期：Fixed(n) 用 n；
                    // Default 由驱动决定、无法查询，保留 50ms 默认值
                    if let cpal::BufferSize::Fixed(frames) = cfg.buffer_size {
                        master_clock.set_output_period_frames(frames);
                    }
                    (Some(stream), Some((producer, space)))
                }
                None => {
                    // 建流彻底失败：置失效标记让主时钟退回墙钟
                    audio_state.mark_failed();
                    if let Some(e) = last_err {
                        error!("Audio output init failed: {}", e);
                    }
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
        *self.stream_handle.borrow_mut() = audio_stream_opt;

        // 是否真的会启动音频解码线程。没有消费者时不能建音频包通道，
        // 否则 demux 会在音频 send 上永久阻塞（A1）
        let audio_thread = match (audio_producer.take(), audio_params) {
            (Some((producer, space)), Some(parameters)) if audio_index.is_some() => {
                Some((producer, space, parameters))
            }
            _ => None,
        };
        let has_audio_thread = audio_thread.is_some();
        log::debug!(
            "audio: track={} output={} thread={}",
            audio_index.is_some(),
            self.audio_config.is_some(),
            has_audio_thread
        );

        // seek 协调器：视频线程恒 1，音频线程按需 +1
        let seek_ctl = Arc::new(SeekCtl::new(1 + usize::from(has_audio_thread)));
        // 不可 seek 的源（yt-dlp 管道）：UI 不发起 seek，定位失败也不会复位解码器
        seek_ctl.set_seekable(self.seekable);
        *self.seek_handle.borrow_mut() = Some(seek_ctl.clone());

        // 有界通道：UI 卡顿时视频线程在 send 上背压，防止帧无限堆积
        let (tx, rx) = mpsc::sync_channel::<Message>(2);
        let (recycle_tx, recycle_rx) = mpsc::channel::<YuvFrame>();
        *self.recycle_handle.borrow_mut() = Some(recycle_tx);

        let stop = Arc::new(AtomicBool::new(false));
        let (video_tx, video_rx) = mpsc::sync_channel::<demux::TimedPacket>(100);
        let (audio_tx, audio_rx) = if has_audio_thread {
            let (tx, rx) = mpsc::sync_channel::<demux::TimedPacket>(200);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        self.demux_handle = Some(demux::spawn_demux_thread(demux::DemuxCtx {
            ictx,
            video_index,
            audio_index,
            video_tx,
            audio_tx,
            ctl: seek_ctl.clone(),
            timeline_origin,
            stop: stop.clone(),
            watchdog: self.watchdog.take(),
            paused: self.paused.clone(),
            stats: Some(stats.clone()),
        }));

        let sync = Arc::new((Mutex::new(()), Condvar::new()));
        if !has_audio_thread {
            audio_state.mark_finished();
            sync.1.notify_all();
        }

        // 这几个 Arc 在本函数内不再使用，直接 move 到 shared，省掉一次引用计数
        let shared = Arc::new(SourceShared::new(
            self.paused.clone(),
            audio_state,
            sync,
            seek_ctl.clone(),
            stop,
            stats,
        ));

        if let Some((producer, space, audio_parameters)) = audio_thread {
            let Some(audio_rx) = audio_rx else {
                warn!("audio channel missing while spawning audio thread");
                return;
            };
            self.audio_handle = Some(audio::spawn_audio_thread(audio::AudioThreadCtx {
                audio_rx,
                audio_parameters,
                producer,
                sample_rate: self.audio_rate,
                channels: self.audio_channels,
                shared: shared.clone(),
                samples_played: samples_played_arc,
                ring_clear,
                space,
            }));
        }

        self.video_handle = Some(video::spawn_video_thread(video::VideoThreadCtx {
            tx,
            recycle_rx,
            clock: master_clock,
            shared: shared.clone(),
            video_rx,
            video_parameters: video_params,
            video_time_base,
            timeline_origin,
            has_audio,
            events: self.events.clone(),
        }));

        self.rx = Some(rx);
        self.seek_ctl = Some(seek_ctl);
        self.shared = Some(shared);
    }

    // 源已收尾：摘掉 UI 侧的 seek 协调器并关闭 seekable。否则 End 之后到
    // shutdown 之前按键仍会发 seek，而解码线程已退出、只会丢包，用户看到
    // "按了方向键却停在片尾"的坏状态。
    fn disable_seek(&self) {
        self.seek_handle.borrow_mut().take();
        if let Some(ctl) = self.seek_ctl.as_ref() {
            ctl.set_seekable(false);
        }
    }

    /// 当前源的运行期计数（`start` 之后可用），供前端 HUD 读取实时值。
    pub fn stats(&self) -> Option<Arc<SourceStats>> {
        self.shared.as_ref().map(|shared| shared.stats.clone())
    }

    /// 消费一次帧事件（非阻塞，也不驱动任何事件循环）。
    ///
    /// 前端在自己的事件循环里调用：`Idle` 继续等待，`FrameReady` 由前端
    /// 请求重绘，`End` / `Disconnected` 结束本源。核心不调用 wait/redraw。
    /// 首帧等待也走同一个接口，前端在收到首个 `FrameReady` 后再显示窗口。
    pub fn poll(&mut self) -> FrameEvent {
        if let Some(exit) = self.pending_exit.take() {
            return exit;
        }
        let (Some(rx), Some(seek_ctl)) = (self.rx.as_ref(), self.seek_ctl.as_ref()) else {
            warn!("poll called before start (frame channel missing)");
            return FrameEvent::Disconnected;
        };
        let mut frame_ready = false;
        let reason = self.pump.drain(rx, seek_ctl.epoch(), || frame_ready = true);
        if matches!(reason, PumpExit::Empty) {
            return if frame_ready {
                FrameEvent::FrameReady
            } else {
                FrameEvent::Idle
            };
        }
        self.pump.finish();
        self.disable_seek();
        if matches!(reason, PumpExit::Disconnected) {
            error!("frame channel closed before End; ending source");
        }
        let (event, pending) = fold_pump_exit(reason, frame_ready);
        self.pending_exit = pending;
        event
    }

    // 统一收尾：置 stop 唤醒所有阻塞线程、丢弃帧通道、回收 yt-dlp、打印统计
    pub fn shutdown(&mut self) {
        if let Some(shared) = self.shared.as_ref() {
            shared.stop.store(true, Ordering::Relaxed);
            shared.audio_state.mark_finished();
            shared.paused.wake();
            shared.done_cond.1.notify_all();
            info!(
                "source stats: {} seeks={}",
                shared.stats.summary(),
                self.seek_ctl.as_ref().map_or(0, |c| c.request_count())
            );
        }
        // 丢弃接收端：阻塞在 send 上的视频线程会立刻拿到 Err
        self.rx = None;
        // 清空 UI 侧句柄，避免下一个源/关闭阶段的按键或绘制读到旧数据
        self.frame_store.borrow_mut().take();
        *self.recycle_handle.borrow_mut() = None;
        *self.stream_handle.borrow_mut() = None;
        *self.seek_handle.borrow_mut() = None;
        *self.dur_handle.borrow_mut() = 0.0;
        self.overlay_handle.borrow_mut().clear();
        // 先等视频/音频线程把解码器、CUDA 设备等资源释放掉，再让进程退出；
        // 否则 release 下主线程可能先 exit，后台 av_buffer_unref 会踩空。
        join_bounded(self.video_handle.take(), Duration::from_secs(3));
        join_bounded(self.audio_handle.take(), Duration::from_secs(2));
        join_bounded(self.demux_handle.take(), Duration::from_secs(1));
        crate::reap_child(&mut self.ytdlp_child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::YuvFrame;
    use ffmpeg_next::util::color::{Range, Space};

    // 新边界：核心把一次排空折算成帧事件，不依赖任何 GUI
    #[test]
    fn frame_events_fold_drain_results_without_gui() {
        assert_eq!(
            fold_pump_exit(PumpExit::Empty, false),
            (FrameEvent::Idle, None)
        );
        assert_eq!(
            fold_pump_exit(PumpExit::Empty, true),
            (FrameEvent::FrameReady, None)
        );
        assert_eq!(
            fold_pump_exit(PumpExit::End, false),
            (FrameEvent::End, None)
        );
        // 同一轮既有新帧又结束：先重绘，退出事件留到下一轮
        assert_eq!(
            fold_pump_exit(PumpExit::End, true),
            (FrameEvent::FrameReady, Some(FrameEvent::End))
        );
        assert_eq!(
            fold_pump_exit(PumpExit::Disconnected, true),
            (FrameEvent::FrameReady, Some(FrameEvent::Disconnected))
        );
    }

    // 构造一个只有元数据意义的 2x2 帧（PumpCore 只读 pts_sec/seek_epoch，
    // 不碰像素；缓冲区仍是真实 YUV420P，满足 YuvFrame 的布局不变式）
    fn frame(pts_sec: f64, seek_epoch: u64) -> YuvFrame {
        YuvFrame::new_shared(
            Box::new(ffmpeg_next::util::frame::video::Video::new(
                ffmpeg_next::format::Pixel::YUV420P,
                2,
                2,
            )),
            pts_sec,
            Space::Unspecified,
            Range::Unspecified,
            2,
            2,
            seek_epoch,
        )
    }

    // 默认构造一个与 fltk 无关的泵核心；回收发送端可选装配
    fn core_with(dur: f64, recycle: Rc<RefCell<Option<mpsc::Sender<YuvFrame>>>>) -> PumpCore {
        PumpCore {
            frame_store: Rc::new(RefCell::new(None)),
            recycle,
            stream: Rc::new(RefCell::new(None)),
            dur_handle: Rc::new(RefCell::new(dur)),
            overlay: Rc::new(RefCell::new(String::new())),
            last_overlay_sec: u64::MAX,
        }
    }

    // 正常帧：入店 + 重绘一次 + 右上角 OSD 显示"当前 / 总时长"
    #[test]
    fn pump_stores_current_frame_and_formats_overlay() {
        let mut core = core_with(125.0, Rc::new(RefCell::new(None)));
        let (tx, rx) = mpsc::channel();
        tx.send(Message::Frame(frame(5.0, 7))).unwrap();

        let mut redraws = 0;
        assert!(matches!(
            core.drain(&rx, 7, || redraws += 1),
            PumpExit::Empty
        ));
        assert_eq!(redraws, 1, "新帧入店必须请求重绘");
        assert!(core.frame_store.borrow().is_some(), "当前代数的帧应上屏");
        assert_eq!(&*core.overlay.borrow(), "00:05 / 02:05");
    }

    // seek 之前压进通道的旧代数帧：不能上屏，必须原样回收给解码线程复用
    #[test]
    fn pump_recycles_frames_from_older_seek_epochs() {
        let recycle = Rc::new(RefCell::new(None));
        let mut core = core_with(0.0, recycle.clone());
        let (r_tx, r_rx) = mpsc::channel();
        *recycle.borrow_mut() = Some(r_tx);

        let (tx, rx) = mpsc::channel();
        tx.send(Message::Frame(frame(1.0, 1))).unwrap(); // 旧代数 1，当前 2
        let mut redraws = 0;
        assert!(matches!(
            core.drain(&rx, 2, || redraws += 1),
            PumpExit::Empty
        ));
        assert_eq!(redraws, 0, "旧代数帧不能触发重绘");
        assert!(core.frame_store.borrow().is_none(), "旧代数帧不能上屏");
        let recycled = r_rx.try_recv().expect("旧帧必须回收到解码线程");
        assert_eq!(recycled.seek_epoch, 1);
    }

    // 新帧替换旧帧时，旧帧同样要回收（帧池复用路径）
    #[test]
    fn pump_recycles_the_replaced_frame() {
        let recycle = Rc::new(RefCell::new(None));
        let mut core = core_with(0.0, recycle.clone());
        let (r_tx, r_rx) = mpsc::channel();
        *recycle.borrow_mut() = Some(r_tx);

        let (tx, rx) = mpsc::channel();
        tx.send(Message::Frame(frame(1.0, 0))).unwrap();
        tx.send(Message::Frame(frame(2.0, 0))).unwrap();
        core.drain(&rx, 0, || {});

        assert_eq!(
            core.frame_store.borrow().as_ref().unwrap().pts_sec,
            2.0,
            "后到的帧覆盖先到的帧"
        );
        let old = r_rx.try_recv().expect("被替换的旧帧应回收");
        assert_eq!(old.pts_sec, 1.0);
    }

    // End：统一收尾清空帧池、回收端与音频流句柄
    #[test]
    fn pump_end_finish_clears_state() {
        let recycle = Rc::new(RefCell::new(None));
        let mut core = core_with(0.0, recycle.clone());
        let (r_tx, _r_rx) = mpsc::channel();
        *recycle.borrow_mut() = Some(r_tx);
        *core.frame_store.borrow_mut() = Some(frame(1.0, 0));

        let (tx, rx) = mpsc::channel();
        tx.send(Message::End).unwrap();
        assert!(matches!(core.drain(&rx, 0, || {}), PumpExit::End));

        core.finish();
        assert!(core.frame_store.borrow().is_none());
        assert!(recycle.borrow().is_none(), "音频流句柄必须释放");
    }

    // 所有 sender 消失（视频线程异常退出）：必须报 Disconnected 而不是 End，
    // 让上层能记错误日志并继续下一个源
    #[test]
    fn pump_reports_disconnected_not_end() {
        let mut core = core_with(0.0, Rc::new(RefCell::new(None)));
        let (tx, rx) = mpsc::channel::<Message>();
        drop(tx);
        assert!(matches!(core.drain(&rx, 0, || {}), PumpExit::Disconnected));
    }
}
