//! SRT 解析与时间轴查询。
//!
//! 只做纯文本处理：不依赖 FFmpeg、FLTK 或窗口。渲染在 `subtitle_render`，
//! 同名文件发现在 `subtitle_sidecar`。解析器对坏块采取"跳过"策略，
//! 不让一条格式错误拖垮整份字幕。

use std::{borrow::Cow, fs, io, path::Path};

/// 一条字幕：起止时间（秒）与显示行。
#[derive(Debug, Clone, PartialEq)]
struct Cue {
    pub start: f64,
    pub end: f64,
    pub lines: Vec<String>,
}

/// 整份字幕，按开始时间升序。
#[derive(Debug, Clone, Default)]
pub(crate) struct Track {
    cues: Vec<Cue>,
}

impl Track {
    /// 读取并解析 SRT。编码依次尝试 UTF-8 / UTF-16 BOM / GB18030。
    pub(crate) fn load(path: &Path) -> io::Result<Self> {
        let bytes = fs::read(path)?;
        Ok(Self::parse(&decode(&bytes)))
    }

    /// 解析 SRT 文本；无法识别的块会被跳过。
    pub(crate) fn parse(text: &str) -> Self {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        // 单遍归一化换行；没有 `\r` 时保持借用，避免整份文件白拷一次。
        let normalized: Cow<'_, str> = if text.contains('\r') {
            let mut out = String::with_capacity(text.len());
            let mut chars = text.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\r' {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    out.push('\n');
                } else {
                    out.push(c);
                }
            }
            Cow::Owned(out)
        } else {
            Cow::Borrowed(text)
        };
        let mut cues = Vec::new();
        for block in normalized.split("\n\n") {
            let block = block.trim();
            if block.is_empty() {
                continue;
            }
            let mut lines = block.lines();
            let Some((start, end)) = lines.find_map(parse_timing) else {
                continue;
            };
            if end <= start {
                continue;
            }
            let body: Vec<String> = lines.flat_map(clean_line).collect();
            if body.is_empty() {
                continue;
            }
            cues.push(Cue {
                start,
                end,
                lines: body,
            });
        }
        cues.sort_by(|a, b| a.start.total_cmp(&b.start));
        Self { cues }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.cues.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.cues.len()
    }

    /// 返回时间点 `t` 生效的字幕行。开始时间含、结束时间不含；
    /// 少量重叠时向前回看几条，避免选中的短 cue 已结束而长 cue 仍在显示。
    pub(crate) fn text_at(&self, t: f64) -> Option<&[String]> {
        let idx = self.cues.partition_point(|c| c.start <= t);
        self.cues[..idx]
            .iter()
            .rev()
            .take(8)
            .find(|c| c.end > t)
            .map(|c| c.lines.as_slice())
    }
}

/// 当前源已加载的字幕集合与选择状态。
///
/// 外挂字幕可能同时有多个语言文件；`V` 键在“关闭 → 1 → 2 → … → 关闭”
/// 之间循环。内嵌字幕轨接入后可以直接复用这个结构。
#[derive(Default)]
pub(crate) struct Subtitles {
    tracks: Vec<Track>,
    current: Option<usize>,
}

impl Subtitles {
    pub(crate) fn new(tracks: Vec<Track>) -> Self {
        let current = if tracks.is_empty() { None } else { Some(0) };
        Self { tracks, current }
    }

    pub(crate) fn active(&self) -> Option<&Track> {
        self.current.and_then(|index| self.tracks.get(index))
    }

    /// 循环切换；返回给 OSD 的短提示。没有任何字幕轨时返回 None。
    pub(crate) fn cycle(&mut self) -> Option<String> {
        if self.tracks.is_empty() {
            return None;
        }
        self.current = match self.current {
            Some(index) if index + 1 < self.tracks.len() => Some(index + 1),
            Some(_) => None,
            None => Some(0),
        };
        Some(match self.current {
            Some(index) => format!("SUB {}/{}", index + 1, self.tracks.len()),
            None => "SUB OFF".to_string(),
        })
    }
}

// `00:01:02,345 --> 00:01:04,000`；允许 '.' 毫秒分隔与行尾位置参数
fn parse_timing(line: &str) -> Option<(f64, f64)> {
    let (left, right) = line.split_once("-->")?;
    Some((parse_time(left)?, parse_time(right)?))
}

fn parse_time(input: &str) -> Option<f64> {
    // 右半部分可能带 `position:...` 等附加字段，只取第一个 token
    let token = input.split_whitespace().next()?;
    let fields: Vec<&str> = token.split(':').collect();
    let (hours, minutes, rest) = match fields.as_slice() {
        [h, m, rest] => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?, *rest),
        [m, rest] => (0, m.parse::<u32>().ok()?, *rest),
        _ => return None,
    };
    let (secs, millis) = rest.split_once([',', '.'])?;
    let seconds = secs.parse::<u32>().ok()?;
    let mut frac = millis.trim().to_string();
    if frac.len() > 3 {
        frac.truncate(3);
    }
    while frac.len() < 3 {
        frac.push('0');
    }
    let millis = frac.parse::<u32>().ok()?;
    Some(hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds as f64 + millis as f64 / 1000.0)
}

// 去掉 SRT 里常见的 HTML 标签（<i>）与 ASS 覆盖标签（{\an8}），
// 并把 `\N` 换行标记变成真正的换行，再按行拆分。
fn clean_line(line: &str) -> Vec<String> {
    let mut out = String::with_capacity(line.len());
    let mut in_angle = false;
    let mut in_brace = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '<' if !in_brace => in_angle = true,
            '>' if in_angle => in_angle = false,
            '{' if !in_angle => in_brace = true,
            '}' if in_brace => in_brace = false,
            '\\' if !in_angle && !in_brace => match chars.next() {
                Some('N' | 'n') => out.push('\n'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            },
            _ if !in_angle && !in_brace => out.push(c),
            _ => {}
        }
    }
    out.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

// 字幕文件常见的三种编码：UTF-8（含 BOM）、UTF-16（BOM）、GB18030。
// 非 UTF-8 时按 GB18030 解码，兼容 GBK/GB2312 的中文字幕。
fn decode(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return encoding_rs::UTF_16LE.decode(rest).0.into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return encoding_rs::UTF_16BE.decode(rest).0.into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => encoding_rs::GB18030.decode(bytes).0.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
1
00:00:01,000 --> 00:00:03,500
Hello

2
00:00:04,000 --> 00:00:06,000
Second line
<i>styled</i> text
";

    #[test]
    fn parses_blocks_and_looks_up_by_time() {
        let track = Track::parse(SAMPLE);
        assert_eq!(track.len(), 2);
        assert_eq!(track.text_at(0.5), None);
        assert_eq!(track.text_at(1.0).unwrap(), ["Hello"]);
        assert_eq!(track.text_at(3.499).unwrap(), ["Hello"]);
        assert_eq!(track.text_at(3.5), None);
        assert_eq!(track.text_at(4.2).unwrap(), ["Second line", "styled text"]);
        assert_eq!(track.text_at(6.0), None);
    }

    #[test]
    fn tolerates_crlf_dots_and_ass_newlines() {
        let text = "1\r\n00:00:01.250 --> 00:00:02.000\r\n{\\an8}first\\Nsecond\r\n";
        let track = Track::parse(text);
        assert_eq!(track.len(), 1);
        assert_eq!(track.text_at(1.5).unwrap(), ["first", "second"]);
    }

    #[test]
    fn skips_malformed_blocks_without_losing_good_ones() {
        let text = "\
1
not a timing line
ignored

2
00:00:02,000 --> 00:00:01,000
backwards

3
00:00:03,000 --> 00:00:04,000
kept
";
        let track = Track::parse(text);
        assert_eq!(track.len(), 1);
        assert_eq!(track.text_at(3.5).unwrap(), ["kept"]);
    }

    #[test]
    fn overlaps_fall_back_to_the_still_active_earlier_cue() {
        let text = "\
1
00:00:00,000 --> 00:00:10,000
long

2
00:00:01,000 --> 00:00:02,000
short
";
        let track = Track::parse(text);
        assert_eq!(track.text_at(1.5).unwrap(), ["short"]);
        assert_eq!(track.text_at(3.0).unwrap(), ["long"]);
    }

    #[test]
    fn decodes_utf8_bom_and_gb18030() {
        let bom = [0xEF, 0xBB, 0xBF];
        let mut utf8 = bom.to_vec();
        utf8.extend_from_slice("你好".as_bytes());
        assert_eq!(decode(&utf8), "你好");

        // “中文” 的 GB18030 编码；UTF-8 解码必然失败，应走 GB18030 分支
        let gb = [0xD6, 0xD0, 0xCE, 0xC4];
        assert_eq!(decode(&gb), "中文");
    }

    #[test]
    fn subtitle_selection_cycles_through_tracks_and_off() {
        let zh = Track::parse("1\n00:00:00,000 --> 00:00:01,000\n中文\n");
        let en = Track::parse("1\n00:00:00,000 --> 00:00:01,000\nEnglish\n");
        let mut subs = Subtitles::new(vec![zh, en]);
        assert!(subs.active().is_some());
        assert_eq!(subs.cycle().as_deref(), Some("SUB 2/2"));
        assert_eq!(subs.cycle().as_deref(), Some("SUB OFF"));
        assert!(subs.active().is_none());
        assert_eq!(subs.cycle().as_deref(), Some("SUB 1/2"));

        let mut empty = Subtitles::new(Vec::new());
        assert!(empty.cycle().is_none());
    }
}
