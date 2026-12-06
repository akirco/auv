//! OSD 文本叠层：5×7 点阵字体 + 带底衬的状态提示。
//!
//! 只使用纯色 shader，和视频渲染共用当前 GL 上下文。字体刻意保持小巧：
//! 只覆盖播放器自身产生的 ASCII 状态文本（时间、音量、暂停、seek 等），
//! 不承担字幕或国际化排版——那些需要真正的字体栅格化，另作一层。
//!
//! 与 `render.rs` 的分工：本模块只管“在窗口上画几行短文本”，
//! 不知道帧、PBO、DMA-BUF 或播放状态。

use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

use crate::font::{ADVANCE, GLYPH_H, GLYPH_W, glyph};

/// 临时状态提示的显示时长。到点后由绘制回调清掉（UI 线程的 timeout 会
/// 触发一次重绘，暂停时也能消失）。
pub const MESSAGE_SECS: f64 = 1.6;

/// 前端持有的 OSD 临时消息。时间进度仍由核心的 `state.overlay` 提供。
pub struct State {
    message: Option<(String, Instant)>,
}

impl State {
    pub fn new() -> Self {
        Self { message: None }
    }

    /// 显示一条短暂状态提示；后到的消息覆盖前一条。
    pub fn show(&mut self, text: impl Into<String>) {
        self.show_for(text, MESSAGE_SECS);
    }

    /// 打开/缓冲阶段的长提示：直到首帧到达时由调用方 clear。
    pub fn show_loading(&mut self, text: impl Into<String>) {
        self.show_for(text, 20.0);
    }

    /// 失败提示：比普通操作反馈留得久一些，方便看清。
    pub fn show_error(&mut self, text: impl Into<String>) {
        self.show_for(text, 5.0);
    }

    fn show_for(&mut self, text: impl Into<String>, secs: f64) {
        self.message = Some((text.into(), Instant::now() + Duration::from_secs_f64(secs)));
    }

    /// 取当前消息；已过期则返回 None 并清空。
    pub fn message(&mut self) -> Option<&str> {
        self.take_expired();
        self.message.as_ref().map(|(text, _)| text.as_str())
    }

    /// 清掉已过期的消息；返回是否发生了清除（调用方据此决定重绘）。
    pub fn take_expired(&mut self) -> bool {
        let expired = self
            .message
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() >= *until);
        if expired {
            self.message = None;
        }
        expired
    }

    pub fn clear(&mut self) {
        self.message = None;
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

// 已上传到 VBO 的顶点：文本或窗口尺寸变化时才重建
struct Cache {
    time: String,
    message: String,
    playlist: String,
    w: i32,
    h: i32,
    playlist_verts: i32,
    time_verts: i32,
    message_verts: i32,
}

/// OSD 的 GL 资源。着色器编译失败时构造返回 None，视频照常播放。
pub struct Renderer {
    program: u32,
    vao: u32,
    vbo: u32,
    color_loc: i32,
    cache: RefCell<Cache>,
}

impl Renderer {
    /// # Safety
    /// 调用线程必须持有有效的 OpenGL 上下文。
    pub unsafe fn new() -> Option<Self> {
        let program = unsafe {
            crate::render::build_program(
                include_str!("shaders/overlay.vert.glsl"),
                include_str!("shaders/overlay.frag.glsl"),
            )?
        };
        let mut vao = 0;
        let mut vbo = 0;
        unsafe {
            gl::UseProgram(program);
            gl::GenVertexArrays(1, &mut vao);
            gl::GenBuffers(1, &mut vbo);
            gl::BindVertexArray(vao);
            gl::BindBuffer(gl::ARRAY_BUFFER, vbo);
            gl::VertexAttribPointer(
                0,
                2,
                gl::FLOAT,
                gl::FALSE,
                2 * std::mem::size_of::<f32>() as i32,
                std::ptr::null(),
            );
            gl::EnableVertexAttribArray(0);
        }
        Some(Self {
            program,
            vao,
            vbo,
            color_loc: unsafe { crate::render::uniform_loc(program, "uColor") },
            cache: RefCell::new(Cache {
                time: String::new(),
                message: String::new(),
                playlist: String::new(),
                w: 0,
                h: 0,
                playlist_verts: 0,
                time_verts: 0,
                message_verts: 0,
            }),
        })
    }

    /// 在窗口上绘制播放列表位置（左上）、时间（右上）和临时消息（底部）。
    ///
    /// # Safety
    /// 调用线程必须持有创建本对象时的 OpenGL 上下文。
    pub unsafe fn draw(
        &self,
        win_w: i32,
        win_h: i32,
        time: &str,
        message: Option<&str>,
        playlist: Option<&str>,
    ) {
        let message = message.unwrap_or("");
        let playlist = playlist.unwrap_or("");
        if time.is_empty() && message.is_empty() && playlist.is_empty() {
            return;
        }
        let mut cache = self.cache.borrow_mut();
        if cache.time != time
            || cache.message != message
            || cache.playlist != playlist
            || cache.w != win_w
            || cache.h != win_h
        {
            // 每个字符最多 3×5 个点亮像素，每像素 6 顶点、每顶点 2 个 f32；
            // 每块再加 6 顶点的背景矩形（3 块最坏情况）。
            const F32_PER_CHAR: usize = 3 * 5 * 6 * 2;
            let chars = time.chars().count() + message.chars().count() + playlist.chars().count();
            let mut verts = Vec::with_capacity(chars * F32_PER_CHAR + 3 * 12);

            // 列表位置：左上角，字号略小于时间，播放列表只有一个源时不显示
            let playlist_verts = if playlist.is_empty() {
                0
            } else {
                playlist_block(&mut verts, playlist, win_w, win_h)
            };

            // 时间：保持原来的 3×5 点阵与右上角布局，不抢画面
            let time_verts = if time.is_empty() {
                0
            } else {
                time_block(&mut verts, time, win_w, win_h)
            };

            // 消息：与时间同一字体，底部居中
            let message_verts = if message.is_empty() {
                0
            } else {
                message_block(&mut verts, message, win_w, win_h)
            };

            unsafe {
                gl::BindVertexArray(self.vao);
                gl::BindBuffer(gl::ARRAY_BUFFER, self.vbo);
                gl::BufferData(
                    gl::ARRAY_BUFFER,
                    (verts.len() * std::mem::size_of::<f32>()) as isize,
                    verts.as_ptr() as *const _,
                    gl::STREAM_DRAW,
                );
            }
            cache.time.clear();
            cache.time.push_str(time);
            cache.message.clear();
            cache.message.push_str(message);
            cache.playlist.clear();
            cache.playlist.push_str(playlist);
            cache.w = win_w;
            cache.h = win_h;
            cache.playlist_verts = playlist_verts;
            cache.time_verts = time_verts;
            cache.message_verts = message_verts;
        }

        unsafe {
            gl::UseProgram(self.program);
            gl::BindVertexArray(self.vao);
            gl::Enable(gl::BLEND);
            gl::BlendFunc(gl::SRC_ALPHA, gl::ONE_MINUS_SRC_ALPHA);

            // 每块顶点布局：[背景 6 顶点][点阵矩形]
            let mut base = 0;
            let blocks = [cache.playlist_verts, cache.time_verts, cache.message_verts];
            for verts in blocks {
                if verts <= 0 {
                    continue;
                }
                gl::Uniform4f(self.color_loc, 0.0, 0.0, 0.0, 0.55);
                gl::DrawArrays(gl::TRIANGLES, base, 6);
                gl::Uniform4f(self.color_loc, 1.0, 1.0, 1.0, 0.95);
                gl::DrawArrays(gl::TRIANGLES, base + 6, verts - 6);
                base += verts;
            }
            gl::Disable(gl::BLEND);
        }
    }

    /// 删除 GL 对象；必须在上下文销毁前、且只调用一次。
    pub fn cleanup(&self) {
        unsafe {
            gl::DeleteBuffers(1, &self.vbo);
            gl::DeleteVertexArrays(1, &self.vao);
            gl::DeleteProgram(self.program);
        }
    }
}

// 按高度给出字号，并在文本过宽时压到窗口内
fn fit_scale(text: &str, win_w: i32, by_height: i32, min: i32, max: i32, fill: f32) -> i32 {
    let by_height = by_height.clamp(min, max);
    if text.is_empty() {
        return by_height;
    }
    let glyphs = (text_width(text, 1) as f32).max(1.0);
    let by_width = ((win_w as f32 * fill) / glyphs) as i32;
    by_height.min(by_width.max(min))
}

// 时间文本宽度（点阵单位换函数）
fn text_width(text: &str, scale: i32) -> i32 {
    let chars = text.chars().count() as i32;
    (chars * ADVANCE - 1).max(1) * scale
}

// 通用文本块：背景 + 每个点亮像素的矩形（各 6 顶点）。
// 返回顶点数；坐标为 NDC，像素坐标系 y 向下。
fn block(
    v: &mut Vec<f32>,
    text: &str,
    scale: i32,
    x0: i32,
    y0: i32,
    win_w: i32,
    win_h: i32,
) -> i32 {
    let before = v.len();
    let pad = 2 * scale;
    let width = text_width(text, scale);
    rect(
        v,
        x0 - pad,
        y0 - pad,
        x0 + width + pad,
        y0 + GLYPH_H * scale + pad,
        win_w,
        win_h,
    );
    for (i, c) in text.chars().flat_map(char::to_uppercase).enumerate() {
        let Some(g) = glyph(c) else { continue };
        let gx = x0 + i as i32 * ADVANCE * scale;
        for (row, bits) in g.iter().enumerate() {
            for col in 0..GLYPH_W {
                if *bits & (1 << (GLYPH_W - 1 - col)) != 0 {
                    let px = gx + col * scale;
                    let py = y0 + row as i32 * scale;
                    rect(v, px, py, px + scale, py + scale, win_w, win_h);
                }
            }
        }
    }
    (v.len() - before) as i32 / 2
}

// 右上角时间：沿用原来的字号规则（1080p 下字形约 25px 高）
fn time_block(v: &mut Vec<f32>, text: &str, win_w: i32, win_h: i32) -> i32 {
    let chars = text.chars().count() as i32;
    let s = ((win_h as f32 / 200.0).round() as i32).clamp(2, 8);
    let s = s.min((win_w / (4 * chars + 1)).max(1));
    let margin = 3 * s;
    let width = text_width(text, s);
    let x0 = win_w - margin - width;
    block(v, text, s, x0, margin, win_w, win_h)
}

// 左上角播放列表位置（如 "2/5"）：字号比时间略小，避免和画面内容抢注意力
fn playlist_block(v: &mut Vec<f32>, text: &str, win_w: i32, win_h: i32) -> i32 {
    let chars = text.chars().count() as i32;
    let s = ((win_h as f32 / 240.0).round() as i32).clamp(2, 6);
    let s = s.min((win_w / (4 * chars + 1)).max(1));
    let margin = 3 * s;
    block(v, text, s, margin, margin, win_w, win_h)
}

// 底部居中的状态提示：与时间同一字体和字号规则，按窗口宽度适配
fn message_block(v: &mut Vec<f32>, text: &str, win_w: i32, win_h: i32) -> i32 {
    let s = fit_scale(text, win_w, win_h / 200, 2, 8, 0.9);
    let width = text_width(text, s);
    let height = GLYPH_H * s + 4 * s;
    let x0 = ((win_w - width) / 2).max(0);
    let y0 = (win_h - 3 * s - height).max(0);
    block(v, text, s, x0, y0, win_w, win_h)
}

// 像素矩形（左上原点、y 向下）→ NDC 两个三角形
fn rect(v: &mut Vec<f32>, x0: i32, y0: i32, x1: i32, y1: i32, w: i32, h: i32) {
    let nx = |x: i32| x as f32 * 2.0 / w as f32 - 1.0;
    let ny = |y: i32| 1.0 - y as f32 * 2.0 / h as f32;
    let (l, r, t, b) = (nx(x0), nx(x1), ny(y0), ny(y1));
    v.extend_from_slice(&[l, t, r, t, l, b, r, t, r, b, l, b]);
}

#[cfg(test)]
mod tests {
    use super::*;

    // 背景在前、字形在后，且所有顶点落在 NDC 内。窗口小于 ~320px 时
    // 文本会被裁剪（字号有下限），不在这条断言的覆盖范围内。
    #[test]
    fn text_vertices_stay_in_ndc() {
        for (w, h) in [(320, 240), (640, 360), (1920, 1080), (3840, 2160)] {
            let mut v = Vec::new();
            let text = "SEEK 01:23 / 02:00";
            let scale = fit_scale(text, w, h / 200, 2, 8, 0.9);
            let count = block(&mut v, text, scale, 3 * scale, 3 * scale, w, h);
            assert!(count > 6, "{w}x{h}");
            assert_eq!(count as usize * 2, v.len());
            assert!(v.iter().all(|c| (-1.0..=1.0).contains(c)), "{w}x{h}");
            // 前 6 个顶点是底衬
            let (l, t, r, b) = (v[0], v[1], v[2], v[5]);
            assert!(l < r && b < t, "背景矩形方向: {w}x{h}");
        }
    }

    // 时间沿用原来的 3×5 点阵："1" 亮 8 个点 → 6 + 8×6 = 54 顶点
    #[test]
    fn time_block_matches_the_old_layout() {
        let mut v = Vec::new();
        assert_eq!(time_block(&mut v, "1", 100, 100), 54);
        // 空格只占位，不产生点阵矩形
        assert_eq!(time_block(&mut Vec::new(), " ", 100, 100), 6);
        for (w, h) in [(320, 240), (1920, 1080), (3840, 2160)] {
            let mut v = Vec::new();
            time_block(&mut v, "12:34 / 56:78", w, h);
            assert!(v.iter().all(|c| (-1.0..=1.0).contains(c)), "{w}x{h}");
        }
    }

    // 左上角列表位置必须落在 NDC 内
    #[test]
    fn playlist_block_stays_in_ndc() {
        for (w, h) in [(320, 240), (1920, 1080), (3840, 2160)] {
            let mut v = Vec::new();
            assert!(playlist_block(&mut v, "12/99", w, h) > 6);
            assert!(v.iter().all(|c| (-1.0..=1.0).contains(c)), "{w}x{h}");
        }
    }

    // 长文本按宽度缩小字号，保持整块 OSD 在窗口内
    #[test]
    fn long_text_scales_down_to_fit() {
        let scale = fit_scale("VOLUME 200%", 320, 4, 2, 8, 0.9);
        assert!(text_width("VOLUME 200%", scale) <= 320);
    }

    #[test]
    fn message_expires_after_its_deadline() {
        let mut state = State::new();
        state.show("PAUSED");
        assert_eq!(state.message(), Some("PAUSED"));
        // 直接写内部截止时间，避免测试真的睡 1.6s
        state.message.as_mut().unwrap().1 = Instant::now() - Duration::from_millis(1);
        assert_eq!(state.message(), None);
    }
}
