// bin target 只做入口转发，第三方依赖全部由 auv-fltk lib crate 使用；
// unused_crate_dependencies 是 crate 级 lint，无法收敛到更小作用域。
#![allow(unused_crate_dependencies)]

fn main() -> anyhow::Result<()> {
    auv_fltk::run()
}
