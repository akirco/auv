// UI 侧模块：FLTK 窗口/GL 初始化、绘制与按键回调、窗口尺寸换算。
// 跨源共享的播放状态在 auv-core::state；OpenGL 渲染调用在 render.rs。
use auv_core::{
    PauseGate, SourceStats, events::FrontendBridge, format_time, screenshot, state::PlayerState,
};
use cpal::{Stream, traits::StreamTrait};
use fltk::{app, prelude::*, window::GlWindow};
use log::{error, info};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    egl,
    hud::Hud,
    osd,
    player::{LoopMode, Skip},
    playlist_osd::PlaylistOverlay,
    render::{self, draw_frame},
    subtitle,
};

// 鼠标静止多久后隐藏光标（全屏观看时尤其需要）
const IDLE_HIDE: Duration = Duration::from_secs(2);

/// 光标自动隐藏状态。鼠标移动恢复光标，静止后由事件循环里的 `idle` 隐藏。
pub struct CursorState {
    last_motion: Instant,
    hidden: bool,
    // 已安排一次到点唤醒，避免鼠标移动时每帧都注册 timeout
    pending: bool,
}

impl CursorState {
    pub fn new() -> Self {
        Self {
            last_motion: Instant::now(),
            hidden: false,
            pending: false,
        }
    }

    // 记录活动；返回 true 表示调用方应安排一次到点唤醒
    fn moved(&mut self, w: &mut GlWindow) -> bool {
        self.last_motion = Instant::now();
        if self.hidden {
            w.set_cursor(fltk::enums::Cursor::Arrow);
            self.hidden = false;
        }
        if self.pending {
            false
        } else {
            self.pending = true;
            true
        }
    }

    // 事件循环每次唤醒时检查；到点则隐藏光标
    pub fn idle(&mut self, w: &mut GlWindow) {
        if !self.hidden && self.last_motion.elapsed() >= IDLE_HIDE {
            w.set_cursor(fltk::enums::Cursor::None);
            self.hidden = true;
        }
    }

    pub fn reset(&mut self, w: &mut GlWindow) {
        self.hidden = false;
        self.pending = false;
        self.last_motion = Instant::now();
        w.set_cursor(fltk::enums::Cursor::Arrow);
    }
}

impl Default for CursorState {
    fn default() -> Self {
        Self::new()
    }
}

// 双击状态：第一次 Press 置 pressed，第二次 Press（clicks>0）置 suppress
#[derive(Default)]
struct ClickState {
    pressed: bool,
    suppress: bool,
}

// 记录鼠标/键盘活动；首次进入待隐藏周期时安排一次到点唤醒。
// timeout 只持有 Rc 状态，不持有窗口句柄（换源会销毁旧窗口）。
fn schedule_cursor(cursor: Rc<RefCell<CursorState>>, w: &mut GlWindow) {
    if cursor.borrow_mut().moved(w) {
        let _ = app::add_timeout3(IDLE_HIDE.as_secs_f64(), move |_| {
            cursor.borrow_mut().pending = false;
            app::awake();
        });
    }
}

// 暂停/播放：状态变更与通知在 PauseGate 内同一临界区完成，再驱动设备流
fn toggle_pause(paused: &PauseGate, stream: &Rc<RefCell<Option<Stream>>>) -> bool {
    let paused_now = paused.toggle();
    if let Some(s) = stream.borrow().as_ref() {
        let _ = if paused_now { s.pause() } else { s.play() };
    }
    paused_now
}

// 全屏切换；Hyprland 下 FLTK 的 Wayland 全屏不生效，改走 hyprctl
fn toggle_fullscreen(w: &mut GlWindow, state: &mut bool) -> bool {
    *state = !*state;
    if is_hyprland() {
        hyprctl_toggle_fullscreen();
    } else {
        w.fullscreen(*state);
    }
    *state
}

// 初始化 GL 上下文并构建渲染状态（首个源显示窗口后调用一次）。
// 失败时返回 Err(原因)：着色器编译/链接失败时继续绘制只会得到一块黑屏，
// 调用方应明确报错，而不是让用户对着黑窗猜。
pub fn setup_gl(
    win: &mut GlWindow,
    snap_request: Arc<AtomicBool>,
    bridge: Arc<FrontendBridge>,
) -> Result<render::RenderState, &'static str> {
    // 窗口没显示时不能 make_current：FLTK 会弹模态警告框（fl_alert）并
    // 直接终止进程。用户刚关窗的场景必须挡住这一步
    if !win.shown() {
        error!("OpenGL setup skipped: window is not shown");
        return Err("window was closed");
    }
    win.make_current();
    gl::load_with(|s| win.get_proc_address(s) as *const _);
    let has_egl = unsafe { egl::is_egl_context() };
    let rs = unsafe { render::setup_opengl(snap_request, bridge) };
    match rs {
        Some(rs) => {
            // 呈现节奏：X11/GLX 下锁定显示器刷新率，避免无谓的满速 present。
            //
            // Wayland（EGL）下必须关掉 vsync（interval=0）：eglSwapBuffers 在等
            // 合成器释放 buffer，而窗口不在当前工作区时合成器**永不释放**，swap
            // 会永久阻塞。实测（Intel UHD/Mesa）：view 切到别的 workspace 后
            //   interval=1 → 3/3 次冻结，主线程 6s 内 CPU 零增长、wchan=poll
            //   interval=0 → 0/3 次冻结，播放与事件循环全程正常
            // 帧率本来就由音视频时钟（PTS）节流，不依赖 vsync 限速，因此关掉
            // 它不影响播放节奏，只消除「后台工作区 → ANR 弹窗」的死锁。
            //
            // 判据必须是「是否 EGL 上下文」而不是 DMA-BUF 能不能导入：后者在
            // AUV_DMABUF=0 或驱动不支持导入时为假，会错误地退回 vsync=1
            // （实测该场景 3/3 冻结复现）。
            win.set_swap_interval(if has_egl { 0 } else { 1 });
            Ok(rs)
        }
        None => {
            error!("OpenGL setup failed: shader compilation/linking error");
            Err("shader compilation/linking failed")
        }
    }
}

// 注册窗口回调时一次性传入的全部前端句柄。成组传递，避免参数列表
// 随 OSD/字幕/光标功能继续膨胀，也让“前端状态”与 PlayerState 区分开。
pub(crate) struct CallbackHandles {
    pub(crate) osd: Rc<RefCell<osd::State>>,
    pub(crate) subtitle: Rc<RefCell<subtitle::Subtitles>>,
    pub(crate) cursor: Rc<RefCell<CursorState>>,
    pub(crate) skip: Rc<Cell<Option<Skip>>>,
    pub(crate) loop_mode: Rc<Cell<LoopMode>>,
    pub(crate) stats: Rc<RefCell<Option<Arc<SourceStats>>>>,
    pub(crate) hud: Rc<RefCell<Hud>>,
    pub(crate) playlist: Rc<RefCell<PlaylistOverlay>>,
    pub(crate) snap_request: Arc<AtomicBool>,
    pub(crate) render: Rc<render::RenderState>,
}

// 注册绘制与按键回调（窗口首次显示时调用一次）。
// 回调闭包只从 PlayerState clone 句柄，生命周期内复用同一批状态。
pub(crate) fn register_window_callbacks(
    win: &mut GlWindow,
    app_handle: &fltk::app::App,
    state: &PlayerState,
    handles: CallbackHandles,
) {
    let CallbackHandles {
        osd: osd_state,
        subtitle: subtitle_state,
        cursor: cursor_state,
        skip: skip_state,
        loop_mode: loop_state,
        stats: stats_state,
        hud: hud_state,
        playlist: playlist_state,
        snap_request,
        render: rs,
    } = handles;
    let draw_store = state.frame_store.clone();
    let overlay_draw = state.overlay.clone();
    let osd_draw = osd_state.clone();
    let subtitle_keys = subtitle_state.clone();
    let subtitle_draw = subtitle_state;
    let skip_keys = skip_state;
    let loop_keys = loop_state;
    let stats_draw = stats_state;
    let hud_keys = hud_state.clone();
    let hud_draw = hud_state;
    let playlist_keys = playlist_state.clone();
    let playlist_draw = playlist_state;
    // rs 在本函数内只被绘制回调持有，直接 move，不必 clone Rc
    let rs_draw = rs;
    win.draw(move |w| {
        let frame_guard = draw_store.borrow();
        if let Some(frame) = frame_guard.as_ref() {
            draw_frame(w, &rs_draw, frame);
            // 字幕在视频之后、OSD 之前；按当前帧 pts 从时间轴取
            if let Some(track) = subtitle_draw.borrow().active()
                && let Some(lines) = track.text_at(frame.pts_sec)
            {
                render::draw_subtitles(w, &rs_draw, lines);
            }
            // 统计 HUD：默认关闭，I 键打开；文本按 4Hz 刷新。
            // 播放列表叠层打开时先隐藏 HUD，避免两块左上角叠在一起。
            let playlist_open = playlist_draw.borrow().visible();
            let mut hud = hud_draw.borrow_mut();
            if hud.visible() && !playlist_open {
                let stats = stats_draw.borrow();
                hud.refresh(stats.as_deref(), frame);
                render::draw_hud(w, &rs_draw, hud.lines());
            }
            // 时间叠在视频右上角（窗口标题只留媒体名），临时状态在底部
            let mut playlist = playlist_draw.borrow_mut();
            let playlist_open = playlist.visible();
            if playlist_open {
                let (lines, highlight) = playlist.draw_data();
                render::draw_playlist(w, &rs_draw, lines, highlight);
            }
            // 位置文本由 overlay 自己缓存（label 只在 current/条目数变化时重建）
            let label = if playlist_open {
                None
            } else {
                playlist.label()
            };
            let mut osd = osd_draw.borrow_mut();
            let message = osd.message();
            render::draw_overlay(w, &rs_draw, &overlay_draw.borrow(), message, label);
        }
    });

    let paused_keys = state.paused.clone();
    let stream_handle_keys = state.stream_handle.clone();
    let frame_store_keys = state.frame_store.clone();
    let seek_keys = state.seek_handle.clone();
    let dur_keys = state.dur_handle.clone();
    let volume_keys = state.volume.clone();
    let mute_keys = state.mute.clone();
    let snap_request_keys = snap_request;
    let osd_keys = osd_state;
    let cursor_keys = cursor_state;
    // 双击的第一次 Press 不应在 Release 时触发暂停；用 suppress 标记吞掉
    let mut fullscreen = false;
    let mut click = ClickState::default();
    // FLTK 1.4+ 在 Fl::handle_ 里把 FL_CLOSE 直接转成窗口回调
    // （do_callback(FL_REASON_CLOSED)），不再经过 Widget::handle，
    // 所以在 win.handle() 里永远收不到 Close。
    //
    // 另外 fltk-rs 的 App::quit() 只是把窗口 hide 掉，并不设置 FLTK 的
    // 退出标志；播放循环检查的是 should_program_quit()，必须显式置位，
    // 否则窗口没了、音频还在放、进程也不退出。
    let app_close = *app_handle;
    win.set_callback(move |_| {
        fltk::app::program_should_quit(true);
        app_close.quit();
    });
    win.handle(move |w, ev| {
        // 鼠标活动：恢复光标并重新计时；不消费事件，交给 FLTK 默认处理
        if ev == fltk::enums::Event::Move
            || ev == fltk::enums::Event::Enter
            || ev == fltk::enums::Event::Drag
        {
            schedule_cursor(cursor_keys.clone(), w);
            return false;
        }
        if ev == fltk::enums::Event::MouseWheel {
            schedule_cursor(cursor_keys.clone(), w);
            let wheel = app::event_dy();
            if wheel == app::MouseWheel::Up || wheel == app::MouseWheel::Down {
                let v = volume_keys.load(Ordering::Relaxed);
                let v = if wheel == app::MouseWheel::Up {
                    (v + 5).min(200)
                } else {
                    v.saturating_sub(5)
                };
                volume_keys.store(v, Ordering::Relaxed);
                flash(&osd_keys, format!("VOLUME {v}%"));
            }
            return true;
        }
        if ev == fltk::enums::Event::Push {
            schedule_cursor(cursor_keys.clone(), w);
            if app::event_button() != 1 {
                return false;
            }
            // 单击暂停、双击全屏。双击的第一下也会先收到 Press，
            // 用 suppress 让它的 Release 不再切换暂停
            if app::event_clicks() {
                click.suppress = true;
                let on = toggle_fullscreen(w, &mut fullscreen);
                flash(&osd_keys, if on { "FULLSCREEN" } else { "WINDOWED" });
            } else {
                click.pressed = true;
            }
            return true;
        }
        if ev == fltk::enums::Event::Released {
            let toggle = click.pressed && !click.suppress;
            click = ClickState::default();
            if toggle {
                let paused_now = toggle_pause(&paused_keys, &stream_handle_keys);
                flash(&osd_keys, if paused_now { "PAUSED" } else { "PLAYING" });
            }
            return true;
        }
        if ev == fltk::enums::Event::KeyDown {
            schedule_cursor(cursor_keys.clone(), w);
            let key = app::event_key();
            if key == fltk::enums::Key::from_char(' ') {
                let paused_now = toggle_pause(&paused_keys, &stream_handle_keys);
                flash(&osd_keys, if paused_now { "PAUSED" } else { "PLAYING" });
            } else if key == fltk::enums::Key::from_char('f')
                || key == fltk::enums::Key::from_char('F')
            {
                let on = toggle_fullscreen(w, &mut fullscreen);
                flash(&osd_keys, if on { "FULLSCREEN" } else { "WINDOWED" });
            } else if key == fltk::enums::Key::from_char('s')
                || key == fltk::enums::Key::from_char('S')
            {
                // 把当前显示的帧交给后台线程转 RGB 并编码 PNG：
                // 转换与压缩是 O(像素数) 的 CPU 工作，在 UI 线程做会冻结窗口。
                // DMA-BUF 零拷贝帧没有 CPU 平面，改为请求渲染端用 glReadPixels
                // 在下次绘制后读回视频区域；CPU 帧仍走原来的全分辨率快照。
                if let Some(frame) = frame_store_keys.borrow().as_ref() {
                    if screenshot::busy() {
                        info!("Screenshot still in progress, ignoring request");
                        flash(&osd_keys, "SCREENSHOT BUSY");
                    } else if frame.is_dmabuf() {
                        snap_request_keys.store(true, Ordering::Relaxed);
                        w.redraw();
                        info!("Screenshot: capturing DMA-BUF frame via GL readback");
                        flash(&osd_keys, "SCREENSHOT");
                    } else {
                        screenshot::spawn_save(|| frame.snapshot());
                        flash(&osd_keys, "SCREENSHOT");
                    }
                } else {
                    flash(&osd_keys, "NO FRAME");
                }
            } else if key == fltk::enums::Key::Left
                || key == fltk::enums::Key::Right
                || key == fltk::enums::Key::from_char('[')
                || key == fltk::enums::Key::from_char(']')
                || key == fltk::enums::Key::Home
            {
                // 相对/绝对 seek：←/→ 退进 10s，[ / ] 退进 5s，Home 回到开头。
                // 当前位置取当前显示帧的 pts；总时长未知时只保证不为负
                let ctl = seek_keys.borrow().clone();
                if let Some(ctl) = ctl {
                    // 不可 seek 的源（yt-dlp 管道）：定位必然失败，直接忽略，
                    // 避免无谓的解码器复位（会丢掉参考帧导致画面损坏）
                    if !ctl.seekable() {
                        info!("Seek ignored: this source is not seekable");
                        flash(&osd_keys, "SEEK UNAVAILABLE");
                        return true;
                    }
                    let cur = frame_store_keys
                        .borrow()
                        .as_ref()
                        .map_or(0.0, |f| f.pts_sec);
                    let delta = if key == fltk::enums::Key::Left {
                        -10.0
                    } else if key == fltk::enums::Key::Right {
                        10.0
                    } else if key == fltk::enums::Key::from_char('[') {
                        -5.0
                    } else if key == fltk::enums::Key::from_char(']') {
                        5.0
                    } else {
                        f64::NEG_INFINITY // Home：跳到开头
                    };
                    let mut target = if delta == f64::NEG_INFINITY {
                        0.0
                    } else {
                        cur + delta
                    };
                    let dur = *dur_keys.borrow();
                    target = if dur > 0.0 {
                        target.clamp(0.0, dur)
                    } else {
                        target.max(0.0)
                    };
                    ctl.request(target);
                    // 唤醒暂停中阻塞在条件变量上的解码线程，让它们立即处理 seek
                    paused_keys.wake();
                    flash(&osd_keys, format!("SEEK {}", format_time(target)));
                }
            } else if key == fltk::enums::Key::from_char('+')
                || key == fltk::enums::Key::from_char('=')
            {
                // 音量 +10%（上限 200%）。只有 UI 线程会写 volume，直接
                // load/store 即可；不用 RMW，避开 MSRV 与 fetch_update 弃用问题。
                let v = volume_keys.load(Ordering::Relaxed);
                volume_keys.store((v + 10).min(200), Ordering::Relaxed);
                let v = volume_keys.load(Ordering::Relaxed);
                info!("Volume: {}%", v);
                flash(&osd_keys, format!("VOLUME {v}%"));
            } else if key == fltk::enums::Key::from_char('-')
                || key == fltk::enums::Key::from_char('_')
            {
                // 音量 -10%（下限 0%）
                let v = volume_keys.load(Ordering::Relaxed);
                volume_keys.store(v.saturating_sub(10), Ordering::Relaxed);
                let v = volume_keys.load(Ordering::Relaxed);
                info!("Volume: {}%", v);
                flash(&osd_keys, format!("VOLUME {v}%"));
            } else if key == fltk::enums::Key::from_char('m')
                || key == fltk::enums::Key::from_char('M')
            {
                let was_muted = mute_keys.fetch_xor(true, Ordering::Relaxed);
                info!("Mute: {}", if was_muted { "OFF" } else { "ON" });
                flash(&osd_keys, if was_muted { "MUTE OFF" } else { "MUTE ON" });
            } else if key == fltk::enums::Key::from_char('v')
                || key == fltk::enums::Key::from_char('V')
            {
                match subtitle_keys.borrow_mut().cycle() {
                    Some(status) => flash(&osd_keys, status),
                    None => flash(&osd_keys, "NO SUBTITLE"),
                }
                // 暂停时也要立刻擦掉/换上字幕
                w.redraw();
            } else if key == fltk::enums::Key::from_char('n')
                || key == fltk::enums::Key::from_char('N')
            {
                skip_keys.set(Some(Skip::Next));
                flash(&osd_keys, "NEXT");
            } else if key == fltk::enums::Key::from_char('p')
                || key == fltk::enums::Key::from_char('P')
            {
                skip_keys.set(Some(Skip::Prev));
                flash(&osd_keys, "PREV");
            } else if key == fltk::enums::Key::from_char('l')
                || key == fltk::enums::Key::from_char('L')
            {
                let mode = loop_keys.get().next();
                loop_keys.set(mode);
                flash(&osd_keys, mode.label());
            } else if key == fltk::enums::Key::from_char('i')
                || key == fltk::enums::Key::from_char('I')
            {
                let visible = hud_keys.borrow_mut().toggle();
                flash(&osd_keys, if visible { "HUD ON" } else { "HUD OFF" });
                w.redraw();
            } else if key == fltk::enums::Key::Tab {
                playlist_keys.borrow_mut().toggle();
                w.redraw();
            }
            // 按键已消费：返回 false 会让 FLTK 继续交给默认处理（空格尤其
            // 容易触发默认 widget 行为）
            return true;
        }
        false
    });
}

// 显示一条短暂状态提示，并安排一次唤醒：消息过期后即使暂停（没有新帧）
// 也会被清掉。timeout 不持有窗口句柄——换源会销毁旧窗口；它只唤醒事件
// 循环，由 Player 对当前窗口重绘。
fn flash(osd: &Rc<RefCell<osd::State>>, text: impl Into<String>) {
    osd.borrow_mut().show(text);
    let _ = app::add_timeout3(osd::MESSAGE_SECS, |_| app::awake());
}

// 按视频显示尺寸与屏幕大小计算窗口尺寸（首帧前确定一次）
pub fn calc_display_size(video_w: u32, video_h: u32) -> (u32, u32) {
    let (screen_w, screen_h) = app::screen_size();
    let max_w = screen_w as u32 - 40;
    let max_h = screen_h as u32 - 100;
    let video_ratio = video_w as f64 / video_h as f64;
    let screen_ratio = max_w as f64 / max_h as f64;
    if video_w > max_w || video_h > max_h {
        if video_ratio > screen_ratio {
            (max_w, (max_w as f64 / video_ratio).round() as u32)
        } else {
            ((max_h as f64 * video_ratio).round() as u32, max_h)
        }
    } else {
        (video_w, video_h)
    }
}

pub fn is_hyprland() -> bool {
    std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok()
}

pub fn hyprctl_toggle_fullscreen() {
    // FLTK 的 Wayland 全屏在 Hyprland 下不生效，改由 Hyprland 自身的 IPC 切换。
    // 优先 Lua 语法，失败则回退到经典语法。
    let lua_ok = hyprctl_ok(&["dispatch", "hl.dsp.window.fullscreen(0)"]);
    if !lua_ok {
        let _ = hyprctl_ok(&["dispatch", "fullscreen", "0"]);
    }
}

fn hyprctl_ok(args: &[&str]) -> bool {
    std::process::Command::new("hyprctl")
        .args(args)
        .output()
        .map(|o| {
            let out = format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
            out.contains("ok") && !out.contains("error")
        })
        .unwrap_or(false)
}
