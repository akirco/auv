// FLTK 前端的播放列表编排：打开媒体源、窗口生命周期、事件循环与预取。
// 单个源的主时钟、音频输出、解码线程与帧事件都在 auv-core 的 session.rs；
// 核心不调用 FLTK 的 wait/redraw，由本模块驱动轮询并请求重绘。
use anyhow::Result;
use auv_core::{
    AudioOutput, FrameEvent, FrontendBridge, PlayerState, SessionInputs, SourceSession,
    SourceStats,
    demux::extract_streams,
    duration_sec,
    media_open::{OpenedInput, open_input_with_cancel},
    reap_child,
};
use fltk::{app, prelude::*, window::GlWindow};
use log::{info, warn};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::{
    hud, osd, playlist_osd, render, subtitle, subtitle_sidecar,
    ui::{self, calc_display_size},
};

// 事件循环空转时的让出时长。播放循环用非阻塞的 app.check() 处理事件
// （窗口在后台工作区时阻塞式 wait 会永久挂住，触发 Hyprland ANR 弹窗），
// 没有事件时靠这个短睡避免 100% CPU 空转。
// 取 1ms：远小于一帧间隔（60fps 下 16.7ms），不会给帧事件带来可感知延迟，
// 而空转成本（每秒 1000 次 check）实测可忽略。
const IDLE_NAP: Duration = Duration::from_millis(1);

// 打开一个源的结果：成功 / 失败（跳到下一个源，带上给用户看的原因）/
// 用户关闭窗口
enum OpenOutcome {
    Opened(OpenedInput),
    Failed(String),
    Closed,
}

/// 播放列表循环模式；`L` 键在 UI 线程修改，播放循环读取。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoopMode {
    Off,
    All,
    One,
}

impl LoopMode {
    pub(crate) fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Off => "LOOP OFF",
            Self::All => "LOOP ALL",
            Self::One => "LOOP ONE",
        }
    }
}

/// UI 请求的跳转；实际切源由播放循环完成（UI 线程不直接碰播放状态）。
#[derive(Clone, Copy, Debug)]
pub(crate) enum Skip {
    Next,
    Prev,
}

/// 进程内引擎发布给 daemon 的运行时快照。
///
/// 只在 UI 线程读取（`PlayerState` 里的 `dur_handle` / `frame_store` 是
/// `Rc<RefCell<..>>`，非 `Send`），字段全部是拷贝值，因此结构体本身可以
/// 交给 `daemon::state::Shared`。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PlayerSnapshot {
    pub paused: bool,
    pub time_pos: f64,
    pub duration: f64,
    pub volume: u32,
    pub mute: bool,
    /// 是否已建好 GL 上下文；纯音频引擎恒为 false
    pub gl_ready: bool,
}

/// 单个源结束后播放循环的去向。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ended,
    Failed,
    Next,
    Prev,
    Quit,
}

// 纯播放列表推进逻辑：便于单测，也避免把循环/跳转规则散在事件泵里。
// 返回 None 表示播放列表结束。
fn advance(index: usize, len: usize, mode: LoopMode, outcome: Outcome) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match outcome {
        Outcome::Quit => None,
        // 坏源不参与循环，避免被无限重试
        Outcome::Failed => (index + 1 < len).then_some(index + 1),
        Outcome::Next => {
            if index + 1 < len {
                Some(index + 1)
            } else if mode == LoopMode::All {
                Some(0)
            } else {
                None
            }
        }
        Outcome::Prev => Some(index.saturating_sub(1)),
        Outcome::Ended => match mode {
            LoopMode::Off => (index + 1 < len).then_some(index + 1),
            LoopMode::All => Some((index + 1) % len),
            LoopMode::One => Some(index),
        },
    }
}

// 后台打开线程通过通道返回的结果；错误转成字符串以便跨线程传递
type OpenResult = std::result::Result<OpenedInput, String>;

// 预取中的下一个源：后台线程按"临近结尾"的时刻开始打开，结果经通道交回。
// started：线程已进入 open_input（不再处于等待开工的睡眠阶段）；
// cancel：放弃预取（还没开工就退出；已开工的结果没人要时会回收子进程）。
struct Prefetch {
    source: String,
    rx: mpsc::Receiver<OpenResult>,
    started: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    // 线程句柄：放弃预取时不能只丢 rx，否则线程可能还卡在 open_input 里
    handle: Option<JoinHandle<()>>,
}

// 预取开工时间：提前 PREFETCH_LEAD 秒打开下一个源；比它短的源立即开始。
// dur 未知（0，直播等）时返回 None：不预取，避免长时间挂着一个网络连接
fn prefetch_delay(dur: f64) -> Option<Duration> {
    const PREFETCH_LEAD: f64 = 10.0;
    if dur <= 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64((dur - PREFETCH_LEAD).max(0.0)))
}

// 播放器：持有窗口、跨源共享状态与音频配置，逐个源推进播放列表。
/// 播放期间的每轮 tick 回调。视频引擎用它把进度回报给 daemon，并在事件泵里
/// 消费 daemon 命令（换源/暂停等）；运行在 UI 线程，因此能读写全部 `PlayerState`。
type TickFn = Box<dyn FnMut(&mut Player)>;

pub struct Player {
    win: GlWindow,
    app: app::App,
    state: PlayerState,
    // 与核心的事件桥：唤醒回调由前端注入，DMA-BUF 能力由 OpenGL 渲染端报告
    events: Arc<FrontendBridge>,
    // DMA-BUF 帧的 GL readback 截图请求位（属于前端，不进核心状态）
    snap_request: Arc<AtomicBool>,
    // 临时状态提示（暂停/音量/seek 等）；实际绘制在 osd.rs
    osd: Rc<RefCell<osd::State>>,
    // 当前源的外挂字幕（时间轴）；None 表示没有字幕
    subtitle: Rc<RefCell<subtitle::Subtitles>>,
    // 命令行 --sub 指定的字幕；None 时按源文件名自动查找
    subtitle_path: Option<PathBuf>,
    // 鼠标静止后隐藏光标；实际绘制窗口仍归 Player
    cursor: Rc<RefCell<ui::CursorState>>,
    // UI 线程写入的上一曲/下一曲请求，由事件泵消费
    skip: Rc<Cell<Option<Skip>>>,
    // 播放列表循环模式（L 键修改）
    loop_mode: Rc<Cell<LoopMode>>,
    // 当前源的运行期计数（HUD 读取）；start 之前为 None
    stats: Rc<RefCell<Option<Arc<SourceStats>>>>,
    // 统计 HUD 的显示状态与缓存文本
    hud: Rc<RefCell<hud::Hud>>,
    // 播放列表叠层（Tab）：条目、当前位置与显示状态
    playlist: Rc<RefCell<playlist_osd::PlaylistOverlay>>,
    // 屏幕逻辑尺寸（app::screen_size()），用于窗口居中/缩放
    screen: (f64, f64),
    // 音频输出：后台探测完成后由 resolve_audio 填入，起播前一定已就绪
    audio: Option<AudioOutput>,
    // 后台探测中的结果通道（只取一次；探测与打开首个源并行）
    audio_rx: Option<mpsc::Receiver<AudioOutput>>,
    gl_ready: bool,
    // 上次按视频分辨率请求的窗口尺寸：只有视频分辨率变了才重建窗口。
    // 窗口**实际**尺寸由合成器决定（平铺/全屏），拿它和视频分辨率比较会
    // 导致每次换源都重建 GL 上下文
    requested_size: Option<(u32, u32)>,
    // 当前窗口的渲染状态：窗口/GL 上下文销毁前必须先释放 GL/EGL 资源，
    // 因此这里持有一份引用（绘制回调里也有一份）
    rs: Option<Rc<render::RenderState>>,
    // 当前源播放期间提前打开的下一个源（见 start_prefetch）
    prefetch: Option<Prefetch>,
    // 已放弃但仍在收尾的后台线程（音频探测 / 打开 / 预取）。
    // 退出前做一次有界 join，避免进程先退出、线程里的 yt-dlp 子进程变孤儿
    pending_handles: Vec<JoinHandle<()>>,
    played_any: bool,
    // 用户在打开/播放期间关闭了窗口：finish() 不应再报"没有可播放的源"
    closed: bool,
    // 宿主请求中止当前播放（daemon 收到 close/quit 或换源时用）。
    // 与用户关窗走同一条退出路径：`pump_events` 看到它立刻返回 Quit。
    abort: Cell<bool>,
    // 播放期间的每轮回调（进程内视频引擎用来发布进度、消费命令）。
    // 在 UI 线程的事件泵里调用，因此能读写全部 `PlayerState`。
    tick: Option<TickFn>,
}

impl Player {
    pub fn new(
        win: GlWindow,
        app: app::App,
        screen: (f64, f64),
        subtitle_path: Option<PathBuf>,
    ) -> Self {
        // 音频设备探测会枚举支持的配置（PipeWire/ALSA 下可能要几十~几百 ms）。
        // 放到后台与第一个源的打开并行，不能挡在窗口出现之前
        let (audio_tx, audio_rx) = mpsc::channel();
        let detect = std::thread::spawn(move || {
            let _ = audio_tx.send(AudioOutput::detect());
            app::awake(); // 投递事件，让 UI 线程的 app::check() 立即处理
        });
        Self {
            win,
            app,
            state: PlayerState::new(),
            events: Arc::new(FrontendBridge::new(app::awake)),
            snap_request: Arc::new(AtomicBool::new(false)),
            osd: Rc::new(RefCell::new(osd::State::new())),
            subtitle: Rc::new(RefCell::new(subtitle::Subtitles::default())),
            subtitle_path,
            cursor: Rc::new(RefCell::new(ui::CursorState::new())),
            skip: Rc::new(Cell::new(None)),
            loop_mode: Rc::new(Cell::new(LoopMode::Off)),
            stats: Rc::new(RefCell::new(None)),
            hud: Rc::new(RefCell::new(hud::Hud::new())),
            playlist: Rc::new(RefCell::new(playlist_osd::PlaylistOverlay::new())),
            screen,
            audio: None,
            audio_rx: Some(audio_rx),
            gl_ready: false,
            requested_size: None,
            rs: None,
            prefetch: None,
            pending_handles: vec![detect],
            played_any: false,
            closed: false,
            abort: Cell::new(false),
            tick: None,
        }
    }

    // 由 tick 回调请求中止当前源（收到换源/close/quit 时）。只置
    // 标志，不重入：事件泵下一轮就会把它当成关窗，正常走 `finish` 收尾。
    pub(crate) fn abort(&self) {
        self.abort.set(true);
    }

    // 换到下一个源前清掉上一次的中止请求，否则新源会在事件泵第一轮再次退出。
    pub(crate) fn clear_abort(&self) {
        self.abort.set(false);
    }

    // 进程内引擎的单源入口：跑完一个源后返回去向，由驱动循环决定下一步。
    // 与 `run` 的区别是不持有整份播放列表、不在这里 finish。
    pub(crate) fn play_source(&mut self, source: &str) -> Outcome {
        self.play(source, None)
    }

    // 注册播放期间的每轮回调（视频引擎用来把进度回报给 daemon）。
    pub(crate) fn set_tick(&mut self, tick: Box<dyn FnMut(&mut Player)>) {
        self.tick = Some(tick);
    }

    // 撤销 tick 回调（源结束时调用，避免回调持有过期状态）。
    pub(crate) fn clear_tick(&mut self) {
        self.tick = None;
    }

    // 在事件泵每轮调用一次 tick 回调。回调需要 `&mut Player`，而这里处于
    // `&mut self` 上下文，因此先临时 take 出来、调用后再放回。
    fn fire_tick(&mut self) {
        let Some(mut tick) = self.tick.take() else {
            return;
        };
        tick(self);
        self.tick = Some(tick);
    }

    // 换源时更新现有窗口标题；首次打开时等到首帧后再创建窗口。
    fn show_loading(&mut self, source: &str) {
        // 打开期间不应还能对上一个源 seek：先摘掉旧的协调器
        *self.state.seek_handle.borrow_mut() = None;
        self.osd.borrow_mut().clear();
        let title = format!("AUV (A/V Sync Engine) - Loading {}", source);
        if self.gl_ready {
            self.win.set_label(&title);
            self.osd.borrow_mut().show_loading("LOADING");
            self.win.redraw();
        }
    }

    // 窗口已经存在时把失败原因留在画面上；首次打开失败没有窗口，只能看日志。
    // OSD 字体只有 ASCII 点阵，这里只放固定短标签，详细信息留在 stderr。
    fn notify_error(&mut self, text: &str) {
        if self.win.shown() {
            self.osd.borrow_mut().show_error(text);
            self.win.redraw();
        }
    }

    // 换源时加载外挂字幕：优先 --sub，其次同目录 sidecar。失败只告警，
    // 不阻止视频播放；多个语言文件会全部载入，供 `V` 循环切换。
    fn load_subtitle(&mut self, source: &str) {
        let paths = match &self.subtitle_path {
            Some(path) => vec![path.clone()],
            None => subtitle_sidecar::find_sidecars(source),
        };
        let total = paths.len();
        let mut tracks = Vec::new();
        for (index, path) in paths.into_iter().enumerate() {
            match subtitle::Track::load(&path) {
                Ok(track) if !track.is_empty() => {
                    info!(
                        "subtitles: {} ({} cues, track {}/{})",
                        path.display(),
                        track.len(),
                        index + 1,
                        total
                    );
                    tracks.push(track);
                }
                Ok(_) => warn!("subtitle file has no cues: {}", path.display()),
                Err(error) => warn!("cannot load subtitles {}: {error}", path.display()),
            }
        }
        *self.subtitle.borrow_mut() = subtitle::Subtitles::new(tracks);
    }

    // 以下控制方法供进程内引擎在命令到达时调用：只改
    // `PlayerState` 的原子字段 / seek 协调器，不触碰解码循环与窗口对象，
    // 因此可以在 UI 线程的任意时刻安全调用。
    //
    // 暂停：`PauseGate` 的切换是线程安全的，解码线程会在暂停门上挂起。
    pub(crate) fn set_pause(&mut self, paused: bool) {
        if self.state.paused.is_paused() != paused {
            self.state.paused.toggle();
        }
        self.win.redraw();
    }

    // seek：当前源没有 seek 协调器（未起播 / yt-dlp 管道不可定位）时静默忽略，
    // 由调用方通过 `runtime_snapshot` 的 duration 判断是否值得报错。
    pub(crate) fn seek(&mut self, target_sec: f64) {
        let dur = *self.state.dur_handle.borrow();
        let target = if dur > 0.0 {
            target_sec.clamp(0.0, dur)
        } else {
            target_sec.max(0.0)
        };
        if let Some(ctl) = self.state.seek_handle.borrow().as_ref() {
            ctl.request(target);
            // 暂停中的解码线程要立刻醒来处理 seek
            self.state.paused.wake();
        }
    }

    pub(crate) fn set_volume(&mut self, level: u32) {
        self.state.volume.store(level.min(200), Ordering::Relaxed);
    }

    pub(crate) fn set_mute(&mut self, mute: bool) {
        self.state.mute.store(mute, Ordering::Relaxed);
    }

    // 供 IPC 状态回报读取：全部来自 UI 线程持有的 `PlayerState`，
    // 因此只能在 UI 线程调用（`PlayerHost` 的事件泵里）。
    pub(crate) fn runtime_snapshot(&self) -> PlayerSnapshot {
        let dur = *self.state.dur_handle.borrow();
        let time_pos = self
            .state
            .frame_store
            .borrow()
            .as_ref()
            .map_or(0.0, |f| f.pts_sec);
        PlayerSnapshot {
            paused: self.state.paused.is_paused(),
            time_pos,
            duration: dur,
            volume: self.state.volume.load(Ordering::Relaxed),
            mute: self.state.mute.load(Ordering::Relaxed),
            gl_ready: self.gl_ready,
        }
    }

    // 泵一轮事件；窗口可见时不额外等，不可见时短睡让出 CPU。
    //
    // 这里和主播放循环一样用非阻塞的 `pump_once`（app::check），不用
    // app.wait()：窗口被切到其他工作区时合成器停发 frame 回调，Wayland 下
    // 阻塞式 wait 会永久挂住，进程被判无响应 → Hyprland ANR 弹窗。
    // 调用方处在「等首个帧 / 等后台任务」这类循环里，每轮仍需检查 abort
    // 与核心事件；有帧时由解码线程的 wake() 投递事件，check() 立刻能取到。
    //
    // 窗口尚未显示（visible=false）时不该干等：短睡 10ms 轮询后台任务。
    fn wait_or_sleep(&self) -> bool {
        if self.abort.get() {
            return false;
        }
        if self.win.visible() {
            self.pump_once(Duration::ZERO)
        } else {
            self.pump_once(Duration::from_millis(10))
        }
    }

    // 处理一轮事件，绝不阻塞。返回 false 只表示应当退出事件循环。
    //
    // 不用 app.wait() / app.wait_for()：窗口被切到其他工作区时合成器停发
    // frame 回调，Wayland 后端下两者都会无限阻塞（实测 wait_for(0.1) 照样
    // 卡了 42 秒），进程随之被判无响应（Hyprland ANR 弹窗）。
    // app.check() 只处理已到达的事件、立即返回；没有事件时靠下面的短睡让出
    // CPU，帧事件仍由解码线程的 events.wake() 驱动，不依赖合成器。
    fn pump_once(&self, idle_nap: Duration) -> bool {
        app::check();
        if idle_nap.is_zero() {
            return !app::should_program_quit();
        }
        std::thread::sleep(idle_nap);
        !app::should_program_quit()
    }

    // 等待后台音频探测结果。探测与打开首个源并行，通常到这里已经完成；
    // 首次播放尚无窗口时短暂轮询，换源时则继续泵现有窗口事件。
    // 返回 false 表示窗口在等待期间被关闭。
    fn resolve_audio(&mut self) -> bool {
        if self.audio.is_some() {
            return true;
        }
        let Some(rx) = self.audio_rx.take() else {
            return true;
        };
        loop {
            match rx.try_recv() {
                Ok(audio) => {
                    self.audio = Some(audio);
                    log::debug!("audio output ready");
                    return true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    // 探测线程 panic：降级为无音频输出，视频照常播放（主时钟走墙钟）
                    warn!("audio detection thread failed; playing without audio output");
                    self.audio = Some(AudioOutput {
                        device: None,
                        sample_rate: 0,
                        channels: 0,
                        config: None,
                    });
                    return true;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if !self.wait_or_sleep() {
                        self.closed = true;
                        return false;
                    }
                }
            }
        }
    }

    // 在后台线程打开输入。窗口存在时泵 UI 事件；首次播放无窗口时轮询结果。
    // 打开/探测是阻塞 I/O，最长 20s。
    fn open_interactive(&mut self, source: &str) -> OpenOutcome {
        let (tx, rx) = mpsc::channel::<OpenResult>();
        let src = source.to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = cancel.clone();
        let handle = std::thread::spawn(move || {
            let res =
                open_input_with_cancel(&src, Some(cancel_thread)).map_err(|e| format!("{e:#}"));
            // UI 线程在打开期间关窗时 rx 被 drop、send 必失败：此时 res 里的
            // yt-dlp 子进程不能靠 drop 收尾（drop Child 不 kill 进程），
            // 会变成孤儿继续下载到完成；与预取线程（start_prefetch）同款显式回收
            if let Err(mpsc::SendError(Ok(mut opened))) = tx.send(res) {
                reap_child(&mut opened.child);
            }
            app::awake(); // 投递事件，让 UI 线程的 app::check() 立即处理
        });
        let outcome = loop {
            match rx.try_recv() {
                Ok(Ok(opened)) => break OpenOutcome::Opened(opened),
                Ok(Err(e)) => break OpenOutcome::Failed(e),
                Err(mpsc::TryRecvError::Disconnected) => {
                    break OpenOutcome::Failed("opening ended unexpectedly".into());
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if !self.wait_or_sleep() {
                        self.closed = true;
                        // 有窗口时关闭会主动打断 open_input，不必再等满 20s
                        cancel.store(true, Ordering::Relaxed);
                        break OpenOutcome::Closed;
                    }
                }
            }
        };
        self.collect_handle(Some(handle));
        outcome
    }

    // 在当前源播放期间提前打开下一个源。开工时刻见 prefetch_delay：
    // 只提前 10s，避免网络源/yt-dlp 在整个片长里挂着一个空闲连接。
    fn start_prefetch(&mut self, next: &str, dur: f64) {
        self.discard_prefetch();
        let Some(delay) = prefetch_delay(dur) else {
            return;
        };
        log::debug!("prefetching {} in {:.1}s", next, delay.as_secs_f64());
        let (tx, rx) = mpsc::channel::<OpenResult>();
        let source = next.to_string();
        let src = source.clone();
        let started = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let (started_thread, cancel_thread) = (started.clone(), cancel.clone());
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + delay;
            while Instant::now() < deadline {
                if cancel_thread.load(Ordering::Relaxed) {
                    return;
                }
                // 100ms 粒度轮询取消，最迟在源结束时立刻退出
                let nap = Duration::from_millis(100)
                    .min(deadline.saturating_duration_since(Instant::now()));
                std::thread::sleep(nap);
            }
            if cancel_thread.load(Ordering::Relaxed) {
                return;
            }
            started_thread.store(true, Ordering::Relaxed);
            // 开工后 cancel 仍要能打断阻塞 I/O：交给 FFmpeg 的中断回调轮询
            let res =
                open_input_with_cancel(&src, Some(cancel_thread)).map_err(|e| format!("{e:#}"));
            match tx.send(res) {
                // 投递事件，让 UI 线程的 app::check() 立即处理
                Ok(()) => app::awake(),
                // 主线程已经换源/关窗：没人要这个结果，yt-dlp 子进程必须显式回收
                Err(mpsc::SendError(res)) => {
                    if let Ok(mut opened) = res {
                        reap_child(&mut opened.child);
                    }
                }
            }
        });
        self.prefetch = Some(Prefetch {
            source,
            rx,
            started,
            cancel,
            handle: Some(handle),
        });
    }

    // 收下已结束的线程；仍在收尾的留到 finish() 做有界等待，避免切源卡顿
    fn collect_handle(&mut self, handle: Option<JoinHandle<()>>) {
        let Some(h) = handle else {
            return;
        };
        if h.is_finished() {
            let _ = h.join();
        } else {
            self.pending_handles.push(h);
        }
    }

    // 放弃预取：立即通知中断回调、回收已就绪结果里的子进程、留下线程句柄
    fn discard_prefetch(&mut self) {
        let Some(mut p) = self.prefetch.take() else {
            return;
        };
        p.cancel.store(true, Ordering::Relaxed);
        if let Ok(Ok(mut opened)) = p.rx.try_recv() {
            reap_child(&mut opened.child);
        }
        self.collect_handle(p.handle.take());
    }

    // 取走与 source 匹配的预取；不匹配（播放列表被改/顺序变化）则丢弃
    fn take_prefetch(&mut self, source: &str) -> Option<Prefetch> {
        if self.prefetch.as_ref().is_some_and(|p| p.source == source) {
            self.prefetch.take()
        } else {
            self.discard_prefetch();
            None
        }
    }

    // 使用预取结果：已就绪直接取；正在打开就等它（同样泵 UI 事件）；
    // 还停在"等临近结尾"的睡眠阶段（例如用户提前跳到片尾）则取消，
    // 按普通路径重新打开——此时总等待时间与不预取时相同
    fn await_prefetch(&mut self, p: Prefetch, source: &str) -> OpenOutcome {
        let Prefetch {
            rx,
            started,
            cancel,
            handle,
            ..
        } = p;
        self.collect_handle(handle);
        if !started.load(Ordering::Relaxed) {
            cancel.store(true, Ordering::Relaxed);
            return self.open_interactive(source);
        }
        loop {
            match rx.try_recv() {
                Ok(Ok(opened)) => {
                    log::debug!("using prefetched input for {}", source);
                    return OpenOutcome::Opened(opened);
                }
                // 预取在 10s 前失败了，用户此刻仍想播：重新试一次
                Ok(Err(e)) => {
                    warn!("Prefetch of {} failed: {}; opening now", source, e);
                    return self.open_interactive(source);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    return self.open_interactive(source);
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if !self.wait_or_sleep() {
                        self.closed = true;
                        // 线程还在打开：置取消并尽快退出；结果无人接收时
                        // 由线程自己回收 yt-dlp 子进程
                        cancel.store(true, Ordering::Relaxed);
                        return OpenOutcome::Closed;
                    }
                }
            }
        }
    }

    // 播放列表入口：逐个源推进，处理上一曲/下一曲/循环与失败跳过。
    pub fn run(&mut self, sources: &[String]) -> Result<()> {
        self.playlist.borrow_mut().set_playlist(sources.to_vec(), 0);
        let mut index = 0;
        while let Some(source) = sources.get(index) {
            let mode = self.loop_mode.get();
            let next = match mode {
                LoopMode::One => None,
                LoopMode::All => sources.get((index + 1) % sources.len()),
                LoopMode::Off => sources.get(index + 1),
            };
            // 左上角 OSD 与 Tab 叠层都从同一份列表状态更新
            self.playlist.borrow_mut().set_current(index);
            let outcome = self.play(source, next.map(String::as_str));
            // 用户按上一曲/下一曲时恢复播放：新源若继承暂停状态，
            // 首帧永远不会解码，窗口会停在 Loading。
            if matches!(outcome, Outcome::Next | Outcome::Prev) {
                self.state.paused.reset();
            }
            // 循环模式可能在播放期间被 L 键改过，按最新值决定去向
            match advance(index, sources.len(), self.loop_mode.get(), outcome) {
                Some(next_index) => index = next_index,
                None => break,
            }
        }
        self.finish()
    }

    // 播放一个源。打不开或没有视频流的源返回 Failed，由播放列表决定跳过。
    // next 是播放列表里的下一个源：本轮播放期间会提前打开它。
    fn play(&mut self, source: &str, next: Option<&str>) -> Outcome {
        *self.stats.borrow_mut() = None;
        self.load_subtitle(source);
        // 首次播放等到首帧后再显示窗口；已有窗口则显示 Loading 标题。
        self.show_loading(source);
        let opened = match self.take_prefetch(source) {
            Some(p) => self.await_prefetch(p, source),
            None => self.open_interactive(source),
        };
        let OpenedInput {
            ictx,
            mut child,
            watchdog,
            seekable,
        } = match opened {
            OpenOutcome::Opened(opened) => opened,
            OpenOutcome::Failed(reason) => {
                warn!("Cannot play {}: {}", source, reason);
                self.notify_error("SOURCE FAILED");
                return Outcome::Failed;
            }
            OpenOutcome::Closed => {
                self.closed = true;
                return Outcome::Quit;
            }
        };
        let info = match extract_streams(&ictx) {
            Ok(info) => info,
            Err(e) => {
                // 页面链接经 yt-dlp 打开但拿不到视频流时，必须回收子进程，
                // 否则会留下僵尸/继续下载的 yt-dlp
                reap_child(&mut child);
                warn!("Skipping {}: {}", source, e);
                return Outcome::Failed;
            }
        };
        // 音频探测与打开源并行，到这里通常已完成；未完成则泵事件等它。
        // 必须在这里（而不是 play 开头）等：先让 open_input 跑起来，两者重叠
        if !self.resolve_audio() {
            reap_child(&mut child);
            self.closed = true;
            return Outcome::Quit;
        }
        let win_size = calc_display_size(info.disp_w.max(1), info.disp_h.max(1));
        log::debug!(
            "source display={}x{} window={:?} screen={:?}",
            info.disp_w,
            info.disp_h,
            win_size,
            self.screen
        );
        let title_base = format!("AUV (A/V Sync Engine) - {}", source);
        let dur = duration_sec(&ictx);
        let Some(audio) = self.audio.as_ref() else {
            reap_child(&mut child);
            warn!("Skipping {}: audio output was not resolved", source);
            return Outcome::Failed;
        };
        let mut session = SourceSession::new(SessionInputs {
            ictx,
            ytdlp_child: child,
            watchdog,
            info,
            dur,
            paused: self.state.paused.clone(),
            volume: self.state.volume.clone(),
            mute: self.state.mute.clone(),
            audio,
            events: self.events.clone(),
            seekable,
        });
        session.start(&self.state);
        // 首帧也由前端事件循环驱动：收到首个 FrameReady 后才显示窗口。
        // 核心只产生帧事件；窗口未显示时 wait_or_sleep 走短轮询，全程不调
        // 阻塞式的 FLTK wait（原因见 wait_or_sleep 的注释）。
        loop {
            match session.poll() {
                FrameEvent::FrameReady => break,
                FrameEvent::End => {
                    session.shutdown();
                    warn!("Skipping {}: source ended before the first frame", source);
                    return Outcome::Failed;
                }
                FrameEvent::Disconnected => {
                    session.shutdown();
                    warn!("Skipping {}: video ended before the first frame", source);
                    return Outcome::Failed;
                }
                // Idle（以及未来新增、此处无需重绘的事件）：继续等前端事件
                _ => {
                    self.fire_tick();
                    if !self.wait_or_sleep() {
                        self.closed = true;
                        session.shutdown();
                        return Outcome::Quit;
                    }
                }
            }
        }
        if !self.show_or_resize(win_size, &title_base) {
            session.shutdown();
            warn!("Skipping {}: OpenGL setup failed", source);
            return Outcome::Failed;
        }
        self.played_any = true;
        // 首帧已经上屏，撤掉 Loading/Buffering 提示
        self.osd.borrow_mut().clear();
        // 窗口已建立、源已起播：HUD 从这里开始读取实时计数
        *self.stats.borrow_mut() = session.stats();
        // 源已经起播：若列表里还有下一个，按剩余时长安排预取
        if let Some(next) = next {
            self.start_prefetch(next, dur);
        }
        let outcome = self.pump_events(&mut session);
        session.shutdown();
        *self.stats.borrow_mut() = None;

        // 窗口已关闭则终止播放列表
        if !self.win.visible() {
            self.closed = true;
            return Outcome::Quit;
        }
        outcome
    }

    // 前端事件循环：泵事件 → 消费核心帧事件 → 请求重绘。
    // 核心只产生 FrameEvent，绝不调用 FLTK 的 wait/窗口/redraw。
    fn pump_events(&mut self, session: &mut SourceSession) -> Outcome {
        loop {
            // 非阻塞处理事件：窗口在后台工作区时合成器停发 frame 回调，
            // 阻塞式 wait 会永久挂住并触发 Hyprland 的 ANR 弹窗。
            // 有新帧时由解码线程的 wake() 投递事件，没有事件时短睡让出 CPU。
            if !self.pump_once(IDLE_NAP) {
                break;
            }
            // 每轮让宿主有机会回报进度（视频引擎用）
            self.fire_tick();
            // 宿主请求中止（daemon 已断开）：按关窗处理，别把片源播完再退
            if self.abort.get() {
                return Outcome::Quit;
            }
            // OSD 临时消息到点：暂停时没有新帧，也要重绘一次把它擦掉
            if self.osd.borrow_mut().take_expired() {
                self.win.redraw();
            }
            // 鼠标静止到点：隐藏光标（播放中每帧都会走到这里）
            self.cursor.borrow_mut().idle(&mut self.win);
            // 上一曲/下一曲：按键回调只写意图，这里统一关源
            if let Some(skip) = self.skip.take() {
                return match skip {
                    Skip::Next => Outcome::Next,
                    Skip::Prev => Outcome::Prev,
                };
            }
            let event = { session.poll() };
            match event {
                FrameEvent::FrameReady => self.win.redraw(),
                FrameEvent::End | FrameEvent::Disconnected => return Outcome::Ended,
                // Idle 及未来新增事件：不重绘
                _ => {}
            }
        }
        Outcome::Quit
    }

    // 全部源结束后调用：一个源都没播成功时返回错误（用户主动关闭不算失败）
    pub fn finish(&mut self) -> Result<()> {
        self.discard_prefetch();
        // 有界等待仍在收尾的后台线程：cancel 已经让 open_input 的中断回调返回，
        // 正常情况下几百 ms 内结束；超时就放行，绝不让关窗被 20s 阻塞 I/O 拖住。
        // 未 join 的线程在 send 失败分支里仍会 reap_child，不会留下 yt-dlp 孤儿。
        let deadline = Instant::now() + Duration::from_millis(500);
        for h in std::mem::take(&mut self.pending_handles) {
            while !h.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
        // 退出前释放 GL/EGL 资源：窗口还在、上下文仍能激活时做完整清理。
        // 用户已经关窗时窗口不再 shown()——FLTK 的 make_current() 对未显示的
        // 窗口会弹模态警告框（fl_alert）并直接终止进程，绝不能调
        if let Some(rs) = self.rs.take() {
            if self.win.shown() {
                self.win.make_current();
                rs.cleanup();
            } else {
                // 上下文已无法激活：只释放不依赖上下文的资源
                rs.release_without_context();
            }
        }
        // 播放结束/关闭引擎时显式关窗：合并后 daemon 不会随播放器退出，
        // 不能依赖进程结束来带走窗口。
        self.win.hide();
        if self.played_any || self.closed {
            Ok(())
        } else {
            Err(anyhow::anyhow!("No media source could be opened"))
        }
    }

    // 显示/调整播放窗口：首个源初始化 GL/回调；后续源分辨率变化时重建窗口。
    // 不能只 resize：Wayland/libdecor 下窗口 map 后再次 resize 往往不提交新的
    // xdg_toplevel 尺寸，表现为换源后窗口尺寸卡在上一源。重建窗口同时重建
    // GL 上下文与 RenderState，源切换本来就会清空帧，代价可接受。
    /// 返回 false 表示 GL 初始化失败，调用方必须跳过该源。
    fn show_or_resize(&mut self, (w, h): (u32, u32), title: &str) -> bool {
        let win_x = ((self.screen.0 as i32 - w as i32) / 2).max(0);
        let win_y = ((self.screen.1 as i32 - h as i32) / 2 - 20).max(0);
        // 只在视频分辨率变化时重建窗口
        let size_changed = self.requested_size != Some((w, h));
        self.requested_size = Some((w, h));
        if self.win.shown() && size_changed {
            let mut win = GlWindow::new(win_x, win_y, w as i32, h as i32, title);
            win.set_mode(fltk::enums::Mode::Opengl3);
            win.set_xclass("auv");
            // 尺寸不受限（见 main.rs 的同一处说明）：Wayland 下 FLTK 会把窗口
            // 尺寸作为 min/max 约束告诉合成器，固定尺寸的窗口无法被平铺
            win.size_range(1, 1, 0, 0);
            win.end();
            // 旧窗口的 GL 上下文即将销毁：先在它仍然有效时释放 GL/EGL 资源。
            // 顺序不能反——纹理先删（EGLImage 的存储还被引用），再销毁 EGLImage，
            // 最后才删窗口；上下文没了之后再调 GL/EGL 是未定义行为。
            // 窗口已被用户关掉时不能 make_current（FLTK 会弹模态警告框），
            // 只能释放不依赖上下文的资源
            if let Some(rs) = self.rs.take() {
                if self.win.shown() {
                    self.win.make_current();
                    rs.cleanup();
                } else {
                    rs.release_without_context();
                }
            }
            // 旧窗口必须显式删除：fltk-rs 的 Widget 句柄 drop 只是 Rust 侧
            // 释放，不会销毁原生窗口（否则换源后会留下一个旧尺寸的窗口）
            let old = std::mem::replace(&mut self.win, win);
            WidgetBase::delete(old);
            self.gl_ready = false;
        } else {
            // 同尺寸换源只改标题：已显示的窗口不要再 resize。Wayland 下
            // 平铺/全屏窗口被再次 resize 会退回视频原始尺寸（表现为闪一下
            // 或窗口突然变小）；初始窗口尚未显示时才需要按视频尺寸摆放。
            if !self.win.shown() {
                self.win.resize(win_x, win_y, w as i32, h as i32);
            }
            self.win.set_label(title);
        }

        // 换源/重建窗口后光标回到默认状态
        self.cursor.borrow_mut().reset(&mut self.win);
        if self.gl_ready {
            self.win.redraw();
            return true;
        }
        if !self.win.shown() {
            self.win.show();
        }
        let rs = match ui::setup_gl(
            &mut self.win,
            self.snap_request.clone(),
            self.events.clone(),
        ) {
            Ok(rs) => rs,
            Err(reason) => {
                // 没有可用的渲染状态：窗口保持可见但不再绘制，标题里写明原因，
                // 用户至少知道不是"卡住了"
                self.win
                    .set_label(&format!("AUV - OpenGL setup failed: {reason}"));
                self.win.redraw();
                self.gl_ready = false;
                return false;
            }
        };
        let rs = Rc::new(rs);
        self.rs = Some(rs.clone());
        ui::register_window_callbacks(
            &mut self.win,
            &self.app,
            &self.state,
            ui::CallbackHandles {
                osd: self.osd.clone(),
                subtitle: self.subtitle.clone(),
                cursor: self.cursor.clone(),
                skip: self.skip.clone(),
                loop_mode: self.loop_mode.clone(),
                stats: self.stats.clone(),
                hud: self.hud.clone(),
                playlist: self.playlist.clone(),
                snap_request: self.snap_request.clone(),
                render: rs,
            },
        );
        self.gl_ready = true;
        true
    }
}

// GL 初始化/回调之外的纯逻辑单测
#[cfg(test)]
mod tests {
    use super::{LoopMode, Outcome, advance, prefetch_delay};
    use std::time::Duration;

    // 预取只在临近结尾时开工：长片提前 10s，短片立即；时长未知（直播）不预取
    #[test]
    fn prefetch_delay_schedules_near_end_only() {
        assert_eq!(prefetch_delay(0.0), None);
        assert_eq!(prefetch_delay(-1.0), None);
        assert_eq!(prefetch_delay(4.0), Some(Duration::ZERO));
        assert_eq!(prefetch_delay(10.0), Some(Duration::ZERO));
        assert_eq!(prefetch_delay(60.0), Some(Duration::from_secs(50)));
        assert_eq!(prefetch_delay(3600.0), Some(Duration::from_secs(3590)));
    }

    #[test]
    fn loop_mode_cycles_off_all_one() {
        assert_eq!(LoopMode::Off.next(), LoopMode::All);
        assert_eq!(LoopMode::All.next(), LoopMode::One);
        assert_eq!(LoopMode::One.next(), LoopMode::Off);
    }

    #[test]
    fn playlist_advance_respects_loop_and_skip() {
        // 正常结束
        assert_eq!(advance(1, 3, LoopMode::Off, Outcome::Ended), Some(2));
        assert_eq!(advance(2, 3, LoopMode::Off, Outcome::Ended), None);
        assert_eq!(advance(2, 3, LoopMode::All, Outcome::Ended), Some(0));
        assert_eq!(advance(1, 3, LoopMode::One, Outcome::Ended), Some(1));
        // 坏源只前进一次，不参与循环
        assert_eq!(advance(0, 3, LoopMode::All, Outcome::Failed), Some(1));
        assert_eq!(advance(2, 3, LoopMode::All, Outcome::Failed), None);
        // 上一曲/下一曲
        assert_eq!(advance(1, 3, LoopMode::Off, Outcome::Next), Some(2));
        assert_eq!(advance(2, 3, LoopMode::Off, Outcome::Next), None);
        assert_eq!(advance(2, 3, LoopMode::All, Outcome::Next), Some(0));
        assert_eq!(advance(0, 3, LoopMode::Off, Outcome::Prev), Some(0));
        assert_eq!(advance(2, 3, LoopMode::Off, Outcome::Prev), Some(1));
        // 关闭窗口/空列表
        assert_eq!(advance(0, 3, LoopMode::All, Outcome::Quit), None);
        assert_eq!(advance(0, 0, LoopMode::All, Outcome::Ended), None);
    }
}
