// 集成测试是独立 crate；package 的第三方依赖由库 crate 使用，
// unused_crate_dependencies 是 crate 级 lint，无法收敛到更小作用域。
#![allow(unused_crate_dependencies)]

use auv_ytdlp::{command_args, command_args_with_format, default_sort, format_expr};

// 格式选择是 yt-dlp 桥接最容易静默退化的部分：必须锁定 -f/-S/mkv/-o -。
#[test]
fn command_uses_best_video_audio_and_prefers_sdr() {
    let args = command_args("https://example.com/watch?v=1", "hdr:SDR");
    assert_eq!(
        args,
        vec![
            "-q",
            "--no-playlist",
            "-f",
            "bv*+ba/b",
            "-S",
            "hdr:SDR",
            "--merge-output-format",
            "mkv",
            "-o",
            "-",
            "https://example.com/watch?v=1",
        ]
    );
    // 默认排序不能被悄悄改掉（HDR10 被当 SDR 解码会明显偏色）
    assert_eq!(default_sort(), "hdr:SDR");
}

// AUV_YTDLP_SORT 的覆盖值按原样传给 -S，不做二次解析
#[test]
fn custom_sort_is_passed_through() {
    let args = command_args_with_format("page", "hdr:SDR,codec:hevc,h264", "bv*+ba/b");
    assert_eq!(args[4], "-S");
    assert_eq!(args[5], "hdr:SDR,codec:hevc,h264");
    assert_eq!(args.last().map(String::as_str), Some("page"));
}

// 没有需要排除的编码时，格式表达式必须与改进前完全一致
#[test]
fn no_exclusions_keeps_the_original_format() {
    assert_eq!(format_expr(&[]), "bv*+ba/b");
    let args = command_args("x", "hdr:SDR");
    assert_eq!(args, command_args_with_format("x", "hdr:SDR", "bv*+ba/b"));
}

// 排除走 -f 过滤器而不是 -S：后者会让编码优先级压过分辨率
// （实测 `-S codec:h264` 从 4K 直接掉到 1080p）
#[test]
fn exclusions_are_format_filters() {
    assert_eq!(format_expr(&["av01"]), "bv*[vcodec!^=av01]+ba/b");
    assert_eq!(
        format_expr(&["av01", "vp9"]),
        "bv*[vcodec!^=av01][vcodec!^=vp9]+ba/b"
    );
    // 末尾必须保留 /b 兜底：站点只提供被排除的编码时仍要能播
    assert!(format_expr(&["av01"]).ends_with("+ba/b"));
}

// 排除列表必须落在 -f 的参数位上，不能跑到 -S 或其它选项后面
#[test]
fn spawn_excluding_puts_filters_in_the_format_slot() {
    let args =
        command_args_with_format("https://example.com/v", "hdr:SDR", &format_expr(&["av01"]));
    assert_eq!(args[2], "-f");
    assert_eq!(args[3], "bv*[vcodec!^=av01]+ba/b");
    assert_eq!(args[4], "-S");
    assert_eq!(args[5], "hdr:SDR");
}
