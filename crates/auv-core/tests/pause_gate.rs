// 集成测试是独立 crate，只依赖 auv-core；package 的第三方依赖由库 crate 使用。
// unused_crate_dependencies 是 crate 级 lint，无法收敛到更小作用域。
#![allow(unused_crate_dependencies)]

use auv_core::pause::PauseGate;

#[test]
fn toggle_reset_and_interrupt() {
    let gate = PauseGate::new();
    assert!(!gate.is_paused());
    assert!(gate.toggle());
    assert!(gate.is_paused());

    // 暂停中 interrupted 立即返回 true，不必等到恢复
    assert!(gate.wait_while_paused(|| true));

    gate.reset();
    assert!(!gate.is_paused());
    assert!(!gate.wait_while_paused(|| true));
}

#[test]
fn wake_interrupts_a_blocked_waiter() {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::Duration,
    };

    let gate = Arc::new(PauseGate::new());
    assert!(gate.toggle()); // 进入暂停
    let interrupted = Arc::new(AtomicBool::new(false));
    let (g, flag) = (gate.clone(), interrupted.clone());
    let waiter = thread::spawn(move || g.wait_while_paused(|| flag.load(Ordering::Relaxed)));

    // 让等待线程先进入 condvar，再置中断条件并 wake：验证 wake 能把
    // "持锁检查 interrupted" 提前，而不是等满轮询间隔
    thread::sleep(Duration::from_millis(20));
    interrupted.store(true, Ordering::Relaxed);
    gate.wake();
    assert!(
        waiter.join().unwrap(),
        "wake 后等待线程应立刻看到 interrupted 并返回"
    );
    assert!(gate.is_paused(), "wake 不改变暂停状态本身");
}
