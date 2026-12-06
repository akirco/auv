//! 进程级初始化：全局 logger 与统一的 panic 钩子。
//! 由二进制入口在启动最早期调用；放在库里也让 `env_logger` 的依赖归属明确。

/// 初始化日志分级（`RUST_LOG=error|warn|info|debug`，默认 info）。
/// main/worker 线程共用同一 logger。
pub fn init() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    // 统一的 panic 钩子：线程 panic 不再让进程裸崩溃（已去 panic=abort），
    // 打印现场与 backtrace 提示，便于定位工作线程问题
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        eprintln!("[auv panic] thread '{name}': {info}");
        if std::env::var("RUST_BACKTRACE")
            .map(|v| v != "0")
            .unwrap_or(false)
        {
            let bt = std::backtrace::Backtrace::capture();
            eprintln!("backtrace:\n{bt}");
        } else {
            eprintln!("(set RUST_BACKTRACE=1 for a backtrace)");
        }
    }));
}
