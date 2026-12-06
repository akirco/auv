//! 通用文本纹理渲染：用 FLTK 离屏把多行文本排成 R8 覆盖率纹理，
//! 再以带底衬的四边形画到 GL。字幕与统计 HUD 共用这一层。
//!
//! 纹理里只存字形覆盖率（白字黑底）；绘制时用白色着色，底衬单独画一个
//! 半透明矩形，保证亮画面上也清晰。CJK 通过 fontconfig 暴露的字体族选择。

use std::{cell::RefCell, sync::OnceLock};

use fltk::{app, draw, enums::Font, prelude::*};

/// 文本块的放置方式与字号策略。
#[derive(Clone, Copy)]
pub(crate) struct Style {
    /// 字号 = 窗口高度 × font_ratio
    pub font_ratio: f32,
    /// 文本最大宽度 = 窗口宽度 × max_width
    pub max_width: f32,
    pub anchor: Anchor,
    /// 底衬 alpha；0 表示不画底衬
    pub background: f32,
    /// TopLeft 锚点距窗口边缘的比例（窗口高度的倍数）
    pub margin: f32,
    /// 文字颜色
    pub color: [f32; 4],
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Anchor {
    BottomCenter,
    TopLeft,
}

pub(crate) const SUBTITLE: Style = Style {
    font_ratio: 0.038,
    max_width: 0.9,
    anchor: Anchor::BottomCenter,
    background: 0.45,
    margin: 0.0,
    color: [1.0, 1.0, 1.0, 1.0],
};

pub(crate) const HUD: Style = Style {
    font_ratio: 0.018,
    max_width: 0.5,
    anchor: Anchor::TopLeft,
    background: 0.55,
    margin: 0.08,
    color: [1.0, 1.0, 1.0, 1.0],
};

pub(crate) const PLAYLIST: Style = Style {
    font_ratio: 0.021,
    max_width: 0.65,
    anchor: Anchor::TopLeft,
    background: 0.80,
    margin: 0.02,
    color: [0.78, 0.81, 0.88, 1.0],
};

// 当前播放条目的高亮层：同一布局，只画当前行，不再画底衬
pub(crate) const PLAYLIST_CURRENT: Style = Style {
    font_ratio: PLAYLIST.font_ratio,
    max_width: PLAYLIST.max_width,
    anchor: PLAYLIST.anchor,
    background: 0.0,
    margin: PLAYLIST.margin,
    color: [1.0, 0.82, 0.30, 1.0],
};

/// 文本渲染器；着色器失败时构造返回 None（调用方直接不画）。
pub(crate) struct Renderer {
    program: u32,
    vao: u32,
    vbo: u32,
    text_tex: u32,
    white_tex: u32,
    color_loc: i32,
    tex_loc: i32,
    cache: RefCell<Cache>,
}

#[derive(Default)]
struct Cache {
    lines: Vec<String>,
    win_w: i32,
    win_h: i32,
    font_ratio: f32,
    max_width: f32,
    highlight: Option<usize>,
    // 放置方式与底衬：顶点位置由它们与纹理尺寸共同决定，必须一起参与缓存键
    anchor: Option<Anchor>,
    margin: f32,
    background: f32,
    tex_w: i32,
    tex_h: i32,
    // 两个四边形的顶点：[底衬 6 顶点][文字 6 顶点]，每顶点 4 个 f32。
    // 只在缓存失效时重建并整体上传一次；每帧绘制直接按偏移画，不重传 VBO。
    verts: Vec<f32>,
    ready: bool,
}

impl Renderer {
    /// # Safety
    /// 调用线程必须持有有效的 OpenGL 上下文。
    pub(crate) unsafe fn new() -> Option<Self> {
        let program = unsafe {
            crate::render::build_program(
                include_str!("shaders/text.vert.glsl"),
                include_str!("shaders/text.frag.glsl"),
            )?
        };
        let (mut vao, mut vbo) = (0, 0);
        let mut textures = [0u32; 2];
        unsafe {
            gl::GenVertexArrays(1, &mut vao);
            gl::GenBuffers(1, &mut vbo);
            gl::BindVertexArray(vao);
            gl::BindBuffer(gl::ARRAY_BUFFER, vbo);
            gl::VertexAttribPointer(
                0,
                2,
                gl::FLOAT,
                gl::FALSE,
                4 * std::mem::size_of::<f32>() as i32,
                std::ptr::null(),
            );
            gl::EnableVertexAttribArray(0);
            gl::VertexAttribPointer(
                1,
                2,
                gl::FLOAT,
                gl::FALSE,
                4 * std::mem::size_of::<f32>() as i32,
                (2 * std::mem::size_of::<f32>()) as *const _,
            );
            gl::EnableVertexAttribArray(1);

            gl::GenTextures(2, textures.as_mut_ptr());
            for &tex in &textures {
                gl::BindTexture(gl::TEXTURE_2D, tex);
                gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::LINEAR as i32);
                gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::LINEAR as i32);
                gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE as i32);
                gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE as i32);
            }
            // 1×1 白纹理：给底衬矩形当“无纹理”使用，alpha 由 uColor 决定
            let white = [255u8];
            gl::BindTexture(gl::TEXTURE_2D, textures[1]);
            gl::PixelStorei(gl::UNPACK_ALIGNMENT, 1);
            gl::TexImage2D(
                gl::TEXTURE_2D,
                0,
                gl::R8 as i32,
                1,
                1,
                0,
                gl::RED,
                gl::UNSIGNED_BYTE,
                white.as_ptr() as *const _,
            );
        }
        Some(Self {
            program,
            vao,
            vbo,
            text_tex: textures[0],
            white_tex: textures[1],
            color_loc: unsafe { crate::render::uniform_loc(program, "uColor") },
            tex_loc: unsafe { crate::render::uniform_loc(program, "uTex") },
            cache: RefCell::new(Cache::default()),
        })
    }

    /// # Safety
    /// 调用线程必须持有创建本对象时的 OpenGL 上下文。
    pub(crate) unsafe fn draw(
        &self,
        win_w: i32,
        win_h: i32,
        lines: &[String],
        style: Style,
        highlight: Option<usize>,
    ) {
        if lines.is_empty() || win_w <= 0 || win_h <= 0 {
            return;
        }
        let mut cache = self.cache.borrow_mut();
        if cache.lines != lines
            || cache.win_w != win_w
            || cache.win_h != win_h
            || cache.font_ratio != style.font_ratio
            || cache.max_width != style.max_width
            || cache.highlight != highlight
            || cache.anchor != Some(style.anchor)
            || cache.margin != style.margin
            || cache.background != style.background
        {
            let Some((pixels, tex_w, tex_h)) = rasterize(lines, win_w, win_h, style, highlight)
            else {
                cache.ready = false;
                return;
            };
            unsafe {
                gl::BindTexture(gl::TEXTURE_2D, self.text_tex);
                gl::PixelStorei(gl::UNPACK_ALIGNMENT, 1);
                gl::TexImage2D(
                    gl::TEXTURE_2D,
                    0,
                    gl::R8 as i32,
                    tex_w,
                    tex_h,
                    0,
                    gl::RED,
                    gl::UNSIGNED_BYTE,
                    pixels.as_ptr() as *const _,
                );
            }
            cache.lines.clear();
            cache.lines.extend_from_slice(lines);
            cache.win_w = win_w;
            cache.win_h = win_h;
            cache.font_ratio = style.font_ratio;
            cache.max_width = style.max_width;
            cache.highlight = highlight;
            cache.anchor = Some(style.anchor);
            cache.margin = style.margin;
            cache.background = style.background;
            cache.tex_w = tex_w;
            cache.tex_h = tex_h;
            // 顶点与纹理一起重建：位置只取决于纹理尺寸、窗口尺寸与放置方式，
            // 缓存命中时两者都不变，因此不需要每帧重算或重传 VBO。
            let dest_w = tex_w.min(win_w);
            let dest_h = tex_h;
            let (x0, y0) = match style.anchor {
                Anchor::BottomCenter => {
                    let margin = (win_h / 16).max(12);
                    ((win_w - dest_w) / 2, (win_h - margin - dest_h).max(0))
                }
                Anchor::TopLeft => {
                    let margin = ((win_h as f32) * style.margin).round() as i32;
                    (margin, margin)
                }
            };
            let band = (dest_h / 8).max(4);
            cache.verts.clear();
            quad_vertices(
                &mut cache.verts,
                (x0 - band, y0 - band),
                (x0 + dest_w + band, y0 + dest_h + band),
                win_w,
                win_h,
            );
            quad_vertices(
                &mut cache.verts,
                (x0, y0),
                (x0 + dest_w, y0 + dest_h),
                win_w,
                win_h,
            );
            unsafe {
                gl::BindVertexArray(self.vao);
                gl::BindBuffer(gl::ARRAY_BUFFER, self.vbo);
                gl::BufferData(
                    gl::ARRAY_BUFFER,
                    (cache.verts.len() * std::mem::size_of::<f32>()) as isize,
                    cache.verts.as_ptr() as *const _,
                    gl::STATIC_DRAW,
                );
            }
            cache.ready = true;
        }
        if !cache.ready {
            return;
        }

        // 底衬与文字各 6 个顶点，在同一个 VBO 里按偏移画
        const QUAD_VERTS: i32 = 6;
        unsafe {
            gl::UseProgram(self.program);
            gl::BindVertexArray(self.vao);
            gl::BindBuffer(gl::ARRAY_BUFFER, self.vbo);
            gl::Enable(gl::BLEND);
            gl::BlendFunc(gl::SRC_ALPHA, gl::ONE_MINUS_SRC_ALPHA);
            gl::Uniform1i(self.tex_loc, 0);
            gl::ActiveTexture(gl::TEXTURE0);

            if style.background > 0.0 {
                gl::BindTexture(gl::TEXTURE_2D, self.white_tex);
                gl::Uniform4f(self.color_loc, 0.0, 0.0, 0.0, style.background);
                gl::DrawArrays(gl::TRIANGLES, 0, QUAD_VERTS);
            }

            gl::BindTexture(gl::TEXTURE_2D, self.text_tex);
            gl::Uniform4f(
                self.color_loc,
                style.color[0],
                style.color[1],
                style.color[2],
                style.color[3],
            );
            gl::DrawArrays(gl::TRIANGLES, QUAD_VERTS, QUAD_VERTS);

            gl::Disable(gl::BLEND);
        }
    }

    /// 删除 GL 对象；必须在上下文销毁前调用。
    pub(crate) fn cleanup(&self) {
        unsafe {
            gl::DeleteTextures(2, [self.text_tex, self.white_tex].as_ptr());
            gl::DeleteBuffers(1, &self.vbo);
            gl::DeleteVertexArrays(1, &self.vao);
            gl::DeleteProgram(self.program);
        }
    }
}

// 用 FLTK 离屏排版：先按宽度缩字号，仍放不下则按字符硬换行（CJK 友好）。
fn rasterize(
    lines: &[String],
    win_w: i32,
    win_h: i32,
    style: Style,
    highlight: Option<usize>,
) -> Option<(Vec<u8>, i32, i32)> {
    let font = text_font();
    let max_w = (win_w as f32 * style.max_width) as i32;
    let mut size = ((win_h as f32 * style.font_ratio).round() as i32).clamp(10, 96);
    loop {
        draw::set_font(font, size);
        let widest = lines
            .iter()
            .map(|line| draw::measure(line, false).0)
            .max()
            .unwrap_or(0);
        if widest <= max_w || size <= 10 {
            break;
        }
        size -= 1;
    }

    draw::set_font(font, size);
    let mut wrapped: Vec<String> = Vec::new();
    for line in lines {
        wrapped.extend(wrap_measured(line, max_w));
    }
    if wrapped.is_empty() {
        return None;
    }
    let line_h = size + size / 4;
    let pad = size / 4 + 4;
    let text_w = wrapped
        .iter()
        .map(|line| draw::measure(line, false).0)
        .max()
        .unwrap_or(0);
    let tex_w = (text_w + 2 * pad).max(1);
    let tex_h = (wrapped.len() as i32 * line_h + 2 * pad).max(1);

    let mut offscreen = draw::Offscreen::new(tex_w, tex_h)?;
    offscreen.begin();
    draw::set_color_rgb(0, 0, 0);
    draw::draw_rectf(0, 0, tex_w, tex_h);
    draw::set_font(font, size);
    for (i, line) in wrapped.iter().enumerate() {
        // 高亮层：只把目标行画白，其余行画黑（占位，不改变纹理尺寸/布局）
        let visible = highlight.is_none_or(|index| index == i);
        let value = if visible { 255 } else { 0 };
        draw::set_color_rgb(value, value, value);
        draw::draw_text(line, pad, pad + i as i32 * line_h + size);
    }
    offscreen.end();

    let image = draw::capture_offscreen(&mut offscreen, tex_w, tex_h).ok()?;
    let rgb = image.to_rgb_data();
    let pixels = rgb.chunks(3).map(|p| p[0].max(p[1]).max(p[2])).collect();
    Some((pixels, tex_w, tex_h))
}

// 超过宽度上限时按字符切行；对无空格的中文是正确做法，
// 对英文只在缩到最小字号后仍超宽时才会触发。
fn wrap_measured(line: &str, max_w: i32) -> Vec<String> {
    if draw::measure(line, false).0 <= max_w {
        return vec![line.to_string()];
    }
    let mut out = Vec::new();
    let mut current = String::new();
    for c in line.chars() {
        // 直接复用 current 作测宽缓冲：超宽时退回这个字符，避免逐字符整行克隆。
        current.push(c);
        if draw::measure(&current, false).0 > max_w && current.len() > c.len_utf8() {
            current.pop();
            out.push(std::mem::take(&mut current));
            current.push(c);
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

// 优先选 fontconfig 里的 CJK 字体，保证中文字幕不被画成方块
fn text_font() -> Font {
    static FONT: OnceLock<Font> = OnceLock::new();
    *FONT.get_or_init(|| {
        const CANDIDATES: [&str; 4] = [
            "Noto Sans CJK SC",
            "Noto Sans SC",
            "Source Han Sans SC",
            "WenQuanYi Micro Hei",
        ];
        let names = app::get_font_names();
        CANDIDATES
            .iter()
            .find(|name| names.iter().any(|n| n == *name))
            .map(|name| Font::by_name(name))
            .unwrap_or(Font::Helvetica)
    })
}

// 一个矩形 → 两个三角形，顶点布局 [x, y, u, v]；追加到 out 末尾
fn quad_vertices(
    out: &mut Vec<f32>,
    top_left: (i32, i32),
    bottom_right: (i32, i32),
    win_w: i32,
    win_h: i32,
) {
    let nx = |x: i32| x as f32 * 2.0 / win_w as f32 - 1.0;
    let ny = |y: i32| 1.0 - y as f32 * 2.0 / win_h as f32;
    let (l, t) = (nx(top_left.0), ny(top_left.1));
    let (r, b) = (nx(bottom_right.0), ny(bottom_right.1));
    out.extend_from_slice(&[
        l, t, 0.0, 0.0, //
        r, t, 1.0, 0.0, //
        l, b, 0.0, 1.0, //
        r, t, 1.0, 0.0, //
        r, b, 1.0, 1.0, //
        l, b, 0.0, 1.0,
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;

    // 文本矩形必须落在 NDC 内，且左上/右下的 uv 方向一致
    #[test]
    fn quad_vertices_are_in_ndc() {
        let mut v = Vec::new();
        quad_vertices(&mut v, (10, 20), (110, 80), 200, 100);
        assert_eq!(v.len(), 24);
        assert!(v.iter().all(|c| (-1.0..=1.0).contains(c)));
        let close = |a: f32, b: f32| (a - b).abs() < 1e-6;
        assert!(close(v[0], -0.9) && close(v[1], 0.6));
        assert!(close(v[4], 0.1) && close(v[5], 0.6));
        assert!(close(v[8], -0.9) && close(v[9], -0.6));
    }
}
