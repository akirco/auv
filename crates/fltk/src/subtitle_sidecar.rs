//! 同目录外挂字幕发现。
//!
//! 只做本地文件：URL / yt-dlp 管道没有可靠的 sidecar 概念。匹配规则：
//! 1. `<stem>.srt`（最常用）
//! 2. `<file>.srt`（`movie.mp4.srt`）
//! 3. `<stem>.<tag>.srt`（多语言），按中文优先、英文次之排序。
//!
//! 返回全部候选而不是单个文件：`V` 键可以在多语言字幕之间循环。

use std::{
    fs,
    path::{Path, PathBuf},
};

/// 为媒体源查找同目录 SRT 列表；源不是本地文件时返回空。
pub(crate) fn find_sidecars(source: &str) -> Vec<PathBuf> {
    let path = Path::new(source);
    if !path.is_file() {
        return Vec::new();
    }
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Vec::new();
    };
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let Some(filename) = path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };

    let mut found = Vec::new();
    let exact = parent.join(format!("{stem}.srt"));
    if exact.is_file() {
        found.push(exact);
    }
    let dotted = parent.join(format!("{filename}.srt"));
    if dotted.is_file() && !found.contains(&dotted) {
        found.push(dotted);
    }

    // 多语言变体：<stem>.<tag>.srt
    let mut variants: Vec<(u8, String, PathBuf)> = Vec::new();
    let Ok(entries) = fs::read_dir(parent) else {
        return found;
    };
    for entry in entries.flatten() {
        let candidate = entry.path();
        if !candidate.is_file() || found.contains(&candidate) {
            continue;
        }
        let Some(name) = candidate.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = name
            .strip_prefix(stem)
            .and_then(|rest| rest.strip_prefix('.'))
        else {
            continue;
        };
        let Some(tag) = rest.strip_suffix(".srt") else {
            continue;
        };
        if tag.is_empty() || tag.starts_with('.') {
            continue;
        }
        variants.push((language_rank(tag), name.to_string(), candidate));
    }
    variants.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    found.extend(variants.into_iter().map(|(_, _, path)| path));
    found
}

// 中文变体优先；未知语言排在最后，同档按文件名排序保证确定性
fn language_rank(tag: &str) -> u8 {
    match tag.to_ascii_lowercase().as_str() {
        "zh" | "chs" | "chi" | "zh-cn" | "zh-hans" | "zh-hant" | "zh-sg" | "cht" => 0,
        "en" | "eng" => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let dir = std::env::temp_dir().join(format!("auv_sidecar_{}_{stamp}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lists_variants_with_chinese_first() {
        let dir = temp_dir();
        let video = dir.join("movie.mp4");
        fs::write(&video, b"").unwrap();
        fs::write(dir.join("movie.en.srt"), b"").unwrap();
        fs::write(dir.join("movie.zh.srt"), b"").unwrap();

        let found = find_sidecars(video.to_str().unwrap());
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].file_name().unwrap(), "movie.zh.srt");
        assert_eq!(found[1].file_name().unwrap(), "movie.en.srt");

        fs::write(dir.join("movie.srt"), b"").unwrap();
        let found = find_sidecars(video.to_str().unwrap());
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].file_name().unwrap(), "movie.srt");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ignores_lookalike_names_and_urls() {
        let dir = temp_dir();
        let video = dir.join("movie.mp4");
        fs::write(&video, b"").unwrap();
        fs::write(dir.join("movie2.srt"), b"").unwrap();
        fs::write(dir.join("other.en.srt"), b"").unwrap();

        assert!(find_sidecars(video.to_str().unwrap()).is_empty());
        assert!(find_sidecars("https://example.com/movie.mp4").is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ranks_known_languages() {
        assert!(language_rank("zh-Hans") < language_rank("en"));
        assert!(language_rank("en") < language_rank("de"));
    }
}
