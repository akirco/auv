# AGENTS.md — cli 子模块边界

对标 pigma 的 `src/cli`：clap 定义、子命令分发与 IPC 客户端，不放播放逻辑。
动作语法定义在根级 `crate::command`，CLI 与 daemon 服务端共用同一份 clap 定义。

- 顶层**只有 `status` 与 `msg` 两个子命令**（对标 pigma 的 `cli/defs.rs`）。
  播放列表的**信息**归 `auv status --list`（`-L`，列队列时用 `>` 标当前项），
  **增删改查**归 `auv msg playlist <ACTION>` 子命令。
  **禁止再建顶层 `playlist` 子命令，也不要在 `msg` 下加 `show`**。
- `defs.rs`：clap `Cli` / `Command` 与窗口播放请求；只做解析，不校验数值/开关
  （`Number` / `Switch` 的 clap 解析器负责）。`--socket` 是 global 选项；
  `-p/--playlist` 是播放列表**文件**选项，与上面的子命令动作不是一回事。
- `run.rs`：`parse_args` / `run_cli` 分发；`-d` → `daemon`，无子命令 → 返回 `PlayRequest` 给 `app`。
- `status.rs`、`msg.rs`：两个子命令各自的 IPC 客户端，把 typed 请求编码成一行
  JSON argv 后通过 `crate::ipc::round_trip` 收发；不拼播放器命令字符串。
  `status::fetch` 产出完整 `StatusSnapshot`（含 `playlist` / `playlist_pos`），
  状态行、`--json` 与 `--list` 三种渲染都复用这一条请求，不新增 wire 格式。
- `AGENTS.md`：本文件，记录边界。

## 约定

- 新增动作：只改 `crate::command::PlayerCommand`（或 `PlaylistCommand`）加一个 clap
  变体，再在 `daemon/control.rs` 补映射；CLI 侧不需要改解析代码。
- 新增顶层子命令：`defs.rs` 加变体 → `run.rs` 加分发 → 独立执行模块，不改既有分支。
  但播放列表相关动作一律走 `auv msg playlist`，不走这条路。
- 相对量（`seek +10` / `volume -5`）由 daemon 换算，CLI 不预读状态、不维护第二套播放状态。
- 多值参数（`playlist set/add/remove`）不设 `allow_hyphen_values`，否则会吞掉后面的
  global `--socket`；以 `-` 开头的路径用 `--` 分隔，wire 编码由 `command.rs` 自动补。
- `cli` → `command` / `ipc` / `daemon` / `app`；反向依赖禁止。
- socket 路径集中在 `crate::ipc::client`，CLI 只传 `--socket` 覆盖值。
