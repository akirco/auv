# AGENTS.md — daemon 子模块边界

daemon 是**进程内引擎 + 控制 socket**：主线程跑播放（`crate::engine`），
socket 线程服务 `status` / `msg` 客户端。没有独立播放器子进程，也没有
`--as-player` / `RELAY` / `PLAYER` 协议。CLI 子命令客户端在 `crate::cli` /
`crate::ipc::client`。顶层只有 `status` / `msg` 两个子命令；播放列表信息走
`status --list`，改动走 `auv msg playlist`。

- `daemon.rs` 只做 `mod` 声明与 `pub(crate) use`；实现全在叶子文件。
- `config.rs`：`DaemonOptions`（socket 路径 + 初始播放列表），由 `cli/run.rs` 组装。
- `playlist.rs`：列表条目与 1-based 位置的纯数据结构，返回 `Transition`
  （`Load` / `Stop` / `None`）；删除当前项后的重定位、边界检查都在这里。
- `control.rs`：动作 → 列表变更的纯映射（只有 `playlist_change_edit`）。
- `ipc.rs`：Unix socket 绑定、陈旧 socket 清理、客户端广播表；不认识播放命令。
- `state.rs`：`Shared`（列表 + 最近快照 + 停止标志）与 `PlayerReport`，
  `publish` / `publish_finished` / `advance_finished` 都收敛在这里。
- `server.rs`：accept 循环、请求分发、列表编辑，以及把 `Transition` 投递到
  引擎通道；`run` 还负责在 socket 线程与主线程引擎之间收尾。
- 请求语法（clap `PlayerCommand` / `IpcRequest` 与 JSON argv 编解码）在
  `crate::command`；状态模型与 `OK` / `ERR` / `EVENT` / `STATUS` 行在
  `crate::ipc::protocol`。本目录不保留任何手写命令字符串解析。
- 模块整体 `pub(crate)`；外部只经 `auv -d` / `auv status` / `auv msg` 进入。

## 约定

- socket 线程（`server::serve`）不得创建 FLTK `App` / 窗口 / GL 上下文，也不得
  调用 `fltk::app::wait()`；引擎在主线程，有显示走视频、无显示走纯音频。
- daemon 不再依赖 `auv-capi`；控制命令是 typed `PlayerCommand`，经
  `Shared::cmd_tx` 直接交给引擎。命令队列有界（`try_send`），满时回
  `ERR` 而不是阻塞或无限堆积。不要在 daemon 里重新实现命令语义。
- 状态由引擎 `Shared::publish` 写入；超过 3 秒没有更新视为 `stalled`。
  引擎关闭/空闲时 `status` 回落到列表当前项与 `idle`。
- 播放列表播到最后一条即停止，**不循环**；循环模式只在窗口前端存在。
- socket 默认路径集中在 `crate::ipc::client`，不要在两处各算一遍。
- 平台边界：Unix domain socket 只在 Unix 可用；项目其余部分（Wayland / PipeWire）同样以 Linux 为目标。
