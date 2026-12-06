# AGENTS.md — engine 子模块边界

进程内播放引擎：daemon 直接持有解码、音频与窗口，不再有独立的播放器进程，
也没有 `--as-player` / `RELAY` / `PLAYER` 回连协议。

- `engine.rs`：模块声明、共享的 `Applied` / `PlayEnd` 语义、`run` 再导出。
- `driver.rs`：唯一驱动循环。空闲时从 `mpsc<PlayerCommand>` 取命令，播放时
  由音频循环 / 视频 tick 消费；负责按 `has_display()` 选择引擎、关闭后重建、
  推进播放列表，以及把状态写回 `daemon::state::Shared`。
- `audio.rs`：无显示环境的纯音频引擎（`auv-core` + cpal），禁止创建 FLTK
  `App` / 窗口 / GL 上下文。
- `video.rs`：复用前台 `Player`（FLTK + OpenGL）的视频引擎，只在有显示环境时使用。
- `command.rs`：`PlayerCommand` → `EngineCmd` 的折叠（相对量用引擎实时快照换算），
  不解析任何手写命令字符串；语法定义在 `crate::command`。

## 约定

- 进程入口只有 `driver::run`。新增驱动路径时加 `run_<x>` / `drive_<x>`，
  由 `run` 按条件选择，不改既有分支。
- 两条引擎共享 `Applied` / `PlayEnd` 与 `EngineCmd::from_player`；`Engine`
  枚举（`snapshot` / `apply` / `play_source` / `finished` / `shutdown`）就是
  公共接口。新增第三条引擎时实现同一组方法，不要再定义一套结束状态。
- 状态统一走 `Shared::publish` / `publish_finished`，不要在这里持有 socket。
- 视频引擎播放中消费 daemon 命令的唯一钩子是 `Player::set_tick`（在事件泵里
  执行）；`load` 通过它置换源请求并 `abort` 当前源，`close` 置关闭标志。
- 「播完」必须调用 `Shared::publish_finished` 并让 `advance_finished` 推进列表；
  失败源或用户关窗不推进。
- 引擎与 daemon 同生共死：`quit` 通过 `Shared::request_stop` 退出整个进程；
  `close` 只丢弃引擎实例，daemon 继续服务。
- 本模块 → `crate::command` / `crate::daemon::state` / `crate::player`；
  反向依赖禁止（daemon 只通过 `engine::run` 进入）。
