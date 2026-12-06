// 集成测试是独立 crate，只依赖 auv-core；package 的第三方依赖由库 crate 使用。
// unused_crate_dependencies 是 crate 级 lint，无法收敛到更小作用域。
#![allow(unused_crate_dependencies)]

use auv_core::format_time;

#[test]
fn format_time_is_mm_ss_and_clamps_negative() {
    assert_eq!(format_time(0.0), "00:00");
    assert_eq!(format_time(5.9), "00:05");
    assert_eq!(format_time(65.0), "01:05");
    assert_eq!(format_time(3600.0), "60:00");
    assert_eq!(format_time(-3.0), "00:00");
}
