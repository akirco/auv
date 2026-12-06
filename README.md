# AUV

AUV（A/V Sync Engine）是一个使用 Rust 编写的轻量桌面媒体播放器，基于 FLTK + OpenGL 提供窗口和视频渲染，使用 FFmpeg 解码媒体，使用 CPAL 输出音频。

仓库是 Cargo workspace：`crates/auv-core` 是可复用的播放器核心，`crates/auv-ytdlp`（目录 `crates/ytdlp`）桥接 yt-dlp，`crates/fltk` 是默认前端，`crates/auv-capi` 是给 Electron / Tauri 用的嵌入式桥接层。从仓库根执行 `cargo run`、`cargo run -r` 或 `cargo run -r -- <URL>` 都默认启动 FLTK 播放器，可执行文件名始终是 `auv`。

**目前只有 OpenGL 渲染实现（在 `crates/fltk`），Vulkan 尚未实现**；`auv-core` 与 `auv-capi` 都不依赖 GUI、窗口系统或 GL 上下文。

## 功能

- 播放本地媒体文件和 HTTP/HTTPS 直链
- 支持通过 `yt-dlp` 播放 Bilibili、YouTube 等网站页面
- 支持一次传入多个媒体源，按命令行顺序连续播放（临近结尾时提前打开下一个源，缩短切源等待）
- 支持使用播放列表文件批量加载媒体源
- 独立的音频解码、视频解码和解复用线程
- 音视频时钟同步，视频帧使用有界通道传递，避免播放过程中无限积压
- 对常见平面 YUV 色度采样（4:1:0/4:1:1/4:2:0/4:2:2/4:4:0/4:4:4）自适应渲染；可直接上传的格式保留原采样，其他格式才转换
- 根据视频尺寸自动调整窗口并保持宽高比
- 音频输出不可用时自动回退为无音频时钟模式

## 运行环境

建议使用 Linux、Rust stable 和支持 OpenGL 3 的图形环境。

构建前需要安装以下系统依赖：

- Rust toolchain（`rust` 包含 `cargo`）
- FFmpeg 开发库（头文件和链接库）
- ALSA 开发库
- `pkgconf`（提供 `pkg-config` 命令）
- FLTK 构建所需的 C/C++ 编译工具和 CMake
- OpenGL/GLU/EGL 开发库（`libgl1-mesa-dev`、`libglu1-mesa-dev`、`libegl1-mesa-dev`，FLTK 的 Wayland 后端需要 `glu`）
- Cairo/Pango 开发库（`libcairo2-dev`、`libpango1.0-dev`，FLTK 的 Wayland 图形驱动需要）
- Wayland 开发库（项目启用了 FLTK 的 Wayland 支持）

在 Arch Linux 上可以安装：

```bash
sudo pacman -S --needed base-devel cmake pkgconf ffmpeg alsa-lib wayland rust
```

要播放网页链接，还需要安装 `yt-dlp`，并确保它位于 `PATH` 中：

```bash
sudo pacman -S --needed yt-dlp
```

也可以按照 Arch 软件包仓库或 `yt-dlp` 官方文档安装较新的版本。

## 构建

```bash
cargo build --release
```

生成的可执行文件位于 `target/release/auv`。workspace 的 `default-members` 指向 `crates/fltk`，所以根目录下不带 `-p` 的构建与运行都落在 FLTK 播放器上。

### Workspace 结构与依赖方向

```
crates/fltk       (auv-fltk)    ───────────────┐
crates/auv-capi   (auv-capi)    ───────────────┼──> crates/auv-core ──> crates/ytdlp
crates/auv-uniffi (auv-uniffi)  ──> auv-capi ──┘
```

依赖单向，禁止反向。`fltk` / `gl` / `libloading` 只允许出现在 `auv-fltk`；`auv-core`、`auv-capi`、`auv-uniffi` 都可以脱离 FLTK、显示服务器和 OpenGL 上下文单独编译并运行纯逻辑测试。`auv-fltk` 的 `-d`/`--idle` daemon **不依赖 `auv-capi`**：它在同一个进程里直接用 `auv-core` 解码/出音频，有显示环境时才创建窗口。`clap` / `serde` / `serde_json` 只出现在 `auv-fltk`（CLI 与 daemon 共用同一份 clap 命令定义），`auv-core` 与两个嵌入层不引入这些依赖。

| crate | 职责 |
| --- | --- |
| `auv-core` | 媒体打开、demux/解码、音频、时钟同步、seek/pause、看门狗、帧所有权、源级会话与帧事件 |
| `auv-ytdlp` | yt-dlp 子进程桥接（命令行/格式选择、stdout 管道、stderr 尾部、子进程回收） |
| `auv-fltk` | 窗口生命周期、事件循环、键盘交互、标题/OSD，以及当前唯一的 OpenGL 渲染实现（GL 上下文、PBO、EGLImage、GL readback、shader） |
| `auv-capi` | C ABI + 命令/属性/事件 + CPU 帧交付与可选 DMA-BUF fd 描述符，给 Electron / Tauri 宿主使用；不创建窗口也不创建 GPU 上下文 |
| `auv-uniffi` | 在 `auv-capi::Engine` 上叠一层 UniFFI facade，生成 Kotlin / Swift / Python 类型安全绑定；与 C ABI 并存 |

核心与前端之间只有两个窄接口：`auv_core::FrontendBridge`（前端注入唤醒回调、报告 DMA-BUF 能力）和 `auv_core::session::FrameEvent`（核心产生帧事件，前端自行驱动轮询并请求重绘）。核心不调用 FLTK 的 `wait` / `redraw`，也不持有 GL 资源；DMA-BUF 媒体帧/所有权由核心传递，但 EGLImage、GL 纹理、PBO、GL readback 全部留在 OpenGL 实现侧。

开发时可以直接运行：

```bash
cargo run -- path/to/video.mp4
```

`dev` profile 保留了 `opt-level = 1`（播放路径不至于慢到掩盖真实性能问题），
debuginfo 设为 `line-tables-only` 以缩短编译时间。

仓库自带的 `.cargo/config.toml` 已经为本机构建启用了 `target-cpu=native`
（YUV→RGB 标量循环、音频重采样可吃到 SIMD）。代价是产物绑定当前 CPU，无法跨机分发；
构建分发包时必须覆盖，例如：

```bash
cargo build --release --config 'build.rustflags=["-C","target-cpu=x86-64"]'
```

`.github/workflows/release.yml` 已按此方式覆盖，发布的二进制不会绑定构建机 CPU。

## 使用方法

播放一个或多个媒体源：

```bash
auv video.mp4 another.mkv
auv 'https://example.com/video.m3u8'
auv 'https://www.bilibili.com/video/...'
```

使用播放列表：

```bash
auv --playlist playlist.txt
```

播放列表每行一个文件路径或 URL。空行和以 `#` 开头的行会被忽略，也可以与普通参数混合使用：

```text
# morning playlist
/home/user/videos/intro.mp4
https://example.com/live.m3u8
```

完整命令格式（全链路 clap 子命令，形态与 pigma 一致）：

```text
auv [options] <file_or_url>...          窗口播放
auv -d [--socket <path>]                daemon（需要播放时才创建窗口）
auv status [--json] [-L|--list] [--socket <path>]  查询状态 / 列出播放列表
auv msg <ACTION> [VALUE] [--socket <path>]

  -h, --help                 显示帮助并退出
  -V, --version              打印版本并退出
  -p, --playlist <file>      从播放列表读取源（每行一个，忽略空行与 # 注释）
  --sub <file>               外挂字幕（SRT）；缺省时自动查找同目录同名文件
  -d, --daemon               daemon 模式，同时承担播放（--idle 是同义别名）
  --socket <path>            Unix socket 路径（--input-ipc-server 是同义别名；全局选项，前后都能写）
  --                         之后的参数一律视为文件名（允许文件名以 - 开头）

auv msg 的 ACTION 是 clap 子命令（auv msg --help 查看全部），参数由 clap 类型化校验：

  load <path>           加载并播放文件或 URL，替换当前源（loadfile / replace 也可）
  load --append <path>  追加到播放列表末尾，不打断当前播放（--insert-next 也可）
  play                  恢复播放（取消暂停）
  pause                 暂停
  toggle                切换暂停/播放（toggle-play / cycle-pause 也可）
  stop                  停止当前源（视频模式下等价于暂停），daemon 继续运行
  close                 关闭播放器窗口/引擎，daemon 继续运行（close-window 也可）
  quit                  关闭 daemon（连同播放引擎）
  seek <sec>            跳到秒数；+10 / -10 为相对跳转
  volume <0..200>       设置音量；+5 / -5 为相对调整
  mute on|off           静音开关（也接受 1/0/yes/no/true/false）
  playlist <ACTION>     播放列表增删改查，见下节（auv msg playlist --help）

日志分级：设置环境变量 RUST_LOG=error|warn|info|debug 控制输出（默认 info）。
```

## daemon（IPC）

`-d`（或 `--idle`）让 `auv` 作为 daemon 驻留：它持有播放列表、监听本地 socket，
并在**同一个进程**里直接解码、出音频、在需要时创建窗口。没有独立的播放器子进程：

- 有显示环境（`WAYLAND_DISPLAY` 或 `DISPLAY`）时，加载源后创建窗口显示画面；
- 无显示环境时只输出音频，不碰 FLTK / GL。

daemon 启动时不会凭空创建窗口；`close` 或播完最后一条后窗口/引擎关闭，daemon
与 socket 继续运行，下一次 `load` / `play` 再重建。`status` / `msg` 是 **clap
子命令**，各自作为一次性 IPC 客户端连到本地 Unix socket，不是要在 socket 上
手工敲的文本命令。

```bash
auv -d --socket /tmp/auv.sock &                 # 启动（进程保持前台，用 & 或 systemd 后台化）
auv -d --socket /tmp/auv.sock a.mp4 b.mkv &     # 也可以整份播放列表启动
auv status --socket /tmp/auv.sock               # 一行状态：state、进度、音量、列表位置、源
auv status --json --socket /tmp/auv.sock        # 结构化快照（含完整列表），便于脚本解析
auv status --list --socket /tmp/auv.sock        # 列出播放列表，> 标出当前项（-L 同义）
auv status --list --json --socket /tmp/auv.sock # 列表的 JSON 形式
auv msg load /x.mp4 --socket /tmp/auv.sock      # 替换当前源
auv msg pause --socket /tmp/auv.sock
auv msg seek +10 --socket /tmp/auv.sock
auv msg volume -5 --socket /tmp/auv.sock
auv msg close --socket /tmp/auv.sock            # 关窗口/引擎，daemon 继续
auv msg quit --socket /tmp/auv.sock             # 连 daemon 一起退出
```

不指定 `--socket` 时默认用 `$XDG_RUNTIME_DIR/auv.sock`，没有该环境变量则用
`/tmp/auv-<用户名>.sock`；启动后 socket 路径会打印到 stdout。`--socket` 是 clap
的 global 选项，写在动作前或后都行（`auv msg load /x.mp4 --socket /tmp/a.sock`）。

| 子命令 | 输出 / 行为 |
| --- | --- |
| `auv status` | 一行人读状态，例如 `idle  00:00/00:00  volume=100  mute=0  playlist=0/0  source=-` |
| `auv status --json` | `{"state":"idle",...,"source":"","playlist":[],"playlist_pos":0}`（完整列表在 `playlist`，当前 1-based 位置在 `playlist_pos`） |
| `auv status --list` | 每行一个源，`>` 标当前项；空列表打印 `(empty playlist)`（`pigma status -L` 同款） |
| `auv status --list --json` | `{"playlist":[...],"playlist_pos":N}` |
| `auv msg <ACTION>` | 成功静默退出（返回码 0）；被 daemon 拒绝时打印 `ERR` 原因并返回非零 |

### 播放列表

顶层只有 `status` / `msg` 两个子命令：播放列表的**信息**在 `auv status --list`，
**增删改查**都是 `auv msg playlist <ACTION>` 子命令（对标 pigma 的 `status -L` +
`msg <action>`）。`-p <file>` 里的条目和命令行位置参数会按给定顺序合成初始列表，
daemon 从第一条开始播；当前源自然播完后自动推进到下一条，到最后一条则停下（不循环）。

```bash
auv status --list --socket /tmp/auv.sock                      # 列表，当前项用 > 标出
auv msg playlist set a.mp4 "b c.mkv" d.mp4 --socket /tmp/auv.sock  # 替换整份并从第一条播
auv msg playlist add e.mp4 --socket /tmp/auv.sock             # 追加（append 也可）
auv msg load --append f.mp4 --socket /tmp/auv.sock            # 追加的另一种写法
auv msg playlist remove 1 f.mp4 --socket /tmp/auv.sock         # 按 1-based 位置或精确路径删除
auv msg playlist next / prev / go 3 --socket /tmp/auv.sock     # 跳转
auv msg playlist clear --socket /tmp/auv.sock                 # 清空并停止播放
```

| ACTION | 行为 |
| --- | --- |
| `set <path>...` | 替换整份列表并立即播第一条（`replace` 也可） |
| `add <path>...` | 追加到末尾，不打断当前播放；列表原本为空时直接开播（`append` 也可） |
| `remove <target>...` | 目标可以是 1-based 位置或精确路径，可一次给多个；删到当前项时接上后一条（没有则最后一条），删空则停止播放 |
| `clear` | 清空列表并卸载当前源 |
| `next` / `prev` | 下一条 / 上一条；已到边界时报错，不循环（`playlist-next` / `previous` 等别名可用） |
| `go <pos>` | 跳到 1-based 位置（`jump` 也可） |

`load <path>` 替换的是**当前条目**（列表为空时新建单元素列表），`load --append`
只追加不切歌。以 `-` 开头的路径用 `--` 分隔，例如
`auv msg playlist add -- -weird.mp4`；IPC wire 编码会自动补这个分隔符。

### wire 协议（供 socat 等自定义客户端）

请求是**一行一个 JSON 字符串数组**，内容就是 clap 的 argv；客户端和服务端共用
`crates/fltk/src/command.rs` 这一份 clap 定义，因此没有第二套手写命令语法。
用 JSON 数组传参是为了无损支持路径里的空格（不需要自己实现 shell 引号）。

```bash
printf '["status"]\n["msg","playlist","set","a.mp4","b.mkv"]\n["msg","playlist","next"]\n["msg","quit"]\n' | socat - UNIX-CONNECT:/tmp/auv.sock
```

- `["status"]` → `STATUS {json}` 或 `ERR <原因>`
- `["msg", <action>, ...]` → `OK` / `ERR <原因>`；`action` 与上面的 clap 子命令
  同名同别名，例如 `["msg","load","/tmp/a b.mp4"]`、`["msg","load","--append","c.mp4"]`、
  `["msg","playlist","set","a.mp4","b.mkv"]`、`["msg","playlist","remove","2"]`、
  `["msg","seek","+10"]`、`["msg","volume","-5"]`、`["msg","mute","on"]`
- `STATUS {json}` 里自带 `playlist` / `playlist_pos`，`auv status --list` 直接复用
  这条请求渲染，没有第二条 wire 请求
- `["msg","quit"]` 关闭 daemon 并回 `OK bye`；相对量由 daemon 用当前属性换算
- 空行是心跳，不产生回复；非法 argv 由 clap 报错并回一条压平成单行的 `ERR`
- daemon 主动广播 `EVENT ready` / `EVENT shutdown`；播放进度与列表变化请用
  `status` 按需查询

daemon 与播放引擎是同一个进程：命令经进程内通道直接交给引擎，状态由引擎写入
共享快照，不再有 `PLAYER hello` / `RELAY` / `PLAYER {json}` 这套回连协议。
socket 上只保留上面这些面向外部客户端的请求与回复。

`auv-capi` 的字符串命令（`auv_command(const char*)` / `command(String)`）是给
C / UniFFI 宿主用的 FFI 契约，与 CLI / daemon 无关；`auv -d` 不再使用
`auv-capi`，C ABI 仍由 `auv-capi` / `auv-uniffi` 单独提供。

注意事项：

- `-p` 与位置参数整份入列，当前源播完自动推进到最后一条后停下；**不做循环**
  （循环模式目前只在窗口前端有）。`--sub` 与 `-d` 不兼容，字幕属于窗口前端。
- 同一路径已有 daemon 在监听时会明确报占用；上次异常退出留下的死 socket 会在下次启动前自动清除，普通文件不会被误删。`auv msg quit` 正常退出会删除 socket 文件。
- 播放状态（`state` / 进度 / 音量 / 静音）由进程内引擎直接写入共享快照；
  引擎关闭或空闲时，`status` 回落到列表当前项与 `idle`。
- 播放中可即时 `pause` / `play` / `seek` / `volume` / `mute`：音频循环和视频
  事件泵都会在播放期间消费命令，`load` 会立刻中止当前源并切到下一条。
- 一条源播完且列表没有后续时，引擎（窗口）关闭，daemon 继续驻留；`msg close`
  同理，但保留列表与当前项，下一次 `load` / `play` 重建引擎。列表有多条时自动
  推进下一条；**打不开的源不推进**，位置停在原地。
- 命令 socket 权限为 `0600`，仅当前用户可连接。

## 字幕

当前支持**外挂 SRT**：

- 自动发现：`movie.mp4` 会查找 `movie.srt`、`movie.mp4.srt`，以及
  `movie.<语言>.srt`（`zh`/`chs`/`zh-Hans` 等中文变体优先，其次 `en`）
- 多个语言文件会全部载入；`V` 键在“关闭 → 第 1 轨 → 第 2 轨 → 关闭”之间循环，
  OSD 显示 `SUB 1/2` / `SUB OFF`
- 也可以显式指定：`auv --sub movie.zh.srt movie.mp4`
- 编码：UTF-8（含 BOM）、UTF-16（BOM）、GB18030/GBK
- 解析时去掉 `<i>`、`{\an8}` 等行内标签，支持 `\N` 换行
- 字幕按当前视频帧 pts 显示，seek/换源后立即切换；字体优先使用系统中文字体

尚未支持：内嵌字幕轨（从容器选流）、ASS/SSA 样式与特效。SRT 之外的格式会按
不加载处理，详细原因写入日志。

## 统计 HUD

按 `I` 开关，或启动时设置 `AUV_HUD=1`。HUD 默认关闭，显示在左上角
（播放列表位置的下方）：

- 分辨率、位深、色度布局、上屏路径（DMA-BUF / CPU PBO）
- decoded / displayed
- 迟到丢帧（DROP）与追帧次数（CATCH）
- 解码/读取错误数
- 音频 xrun / underrun
- 音频回调平均/最大耗时

内容按 4Hz 刷新，不会每帧重排文本。它只读现有的运行期计数器，不改变播放时序。

## 播放控制

| 按键 | 操作 |
| --- | --- |
| `Space` | 暂停或恢复播放 |
| `F` | 切换全屏 |
| `S` | 将当前帧保存为 PNG 截图（保存到当前工作目录，文件名 `auv_<时间戳>.<毫秒>.png`；编码在后台线程进行，不阻塞播放） |
| `←` / `→` | 后退 / 前进 10 秒 |
| `[` / `]` | 后退 / 前进 5 秒 |
| `Home` | 跳到开头 |
| `+` / `=` | 音量 +10%（上限 200%） |
| `-` / `_` | 音量 -10% |
| `M` | 切换静音 |
| `V` | 显示/切换字幕（关闭 → 第 1 轨 → 第 2 轨 → …） |
| `N` | 下一曲 |
| `P` | 上一曲（在第一个源上重播当前源） |
| `L` | 循环模式：关闭 → 列表循环 → 单曲循环 |
| `Tab` | 显示/隐藏播放列表叠层（当前项用金黄色标出） |
| `I` | 统计 HUD 开关（默认关闭；`AUV_HUD=1` 可启动时打开） |
| 鼠标左键 | 暂停或恢复播放 |
| 鼠标双击 | 切换全屏 |
| 鼠标滚轮 | 音量 ±5% |
| 关闭窗口 | 退出播放 |

进度显示：当前时间/总时长（mm:ss）以叠层显示在窗口右上角，每秒刷新；窗口标题只保留媒体名。播放列表多于一个源时，左上角显示当前位置（如 `2/5`），单源播放不显示；按 `Tab` 会在左上角调出完整列表叠层，当前播放的条目用金黄色标出，其余为灰色，只显示文件名，不提供编辑。暂停、音量、静音、seek、截图、全屏与加载失败会在画面底部给出短暂提示；鼠标静止 2 秒后光标自动隐藏，移动即恢复。seek 相关功能要求媒体源可定位（本地文件与多数可缓存网络流支持；纯直播流可能不可 seek）。

在 Hyprland 下，全屏切换通过 `hyprctl` 执行，因此需要确保 `hyprctl` 可用。

### 窗口尺寸与平铺

在 Wayland（Hyprland / Sway 等）下，窗口尺寸由**合成器**决定：AUV 不再把视频分辨率
作为窗口尺寸约束交给合成器（FLTK 默认会把窗口尺寸同时作为 min/max 上报，
固定尺寸的窗口合成器无法平铺），视频按比例居中显示，窗口四周留黑边。
因此可以直接用合成器规则控制窗口，例如：

```lua
hl.window_rule({
	name = "auv-video",
	match = { class = "^(auv)$" },
	tile = true,
	no_blur = true,
	opaque = true,
})
```

在 X11 下没有合成器接管尺寸，窗口仍按视频分辨率（不超过屏幕）创建。

## 网页链接

AUV 会先尝试让 FFmpeg 直接打开 HTTP/HTTPS 地址。直接打开失败后，会自动调用：

```text
yt-dlp -q --no-playlist -f 'bv*+ba/b' -S 'hdr:SDR' --merge-output-format mkv -o - <URL>
```

其中 `-f 'bv*+ba/b'` 表示"最佳视频流 + 最佳音频流，失败再退回最佳单文件"。
**这一步不能省**：yt-dlp 的默认格式选择对 DASH 分片站点（YouTube 等）会挑
"已合一的最佳单文件"而非最佳视频流，实测会把 4K 视频降级到 360p，
观感像是渲染发糊，实际是下载源被降级了。

`-S 'hdr:SDR'` 表示同分辨率下优先选 SDR 版本。AUV 的渲染管线是 SDR；选中
HDR10（PQ/BT.2020）源时若不处理，10bit→8bit 转换不会做 PQ→SDR 映射，画面会被
当成 SDR 解码，颜色与对比度会明显不对。YouTube/B 站的 HDR 视频一般同时提供
SDR 版本，优先 SDR 可保住 4K 且颜色正确（原生 SDR 通常也比 tone map 更准）。

B 站默认常选 **AV1**。老 Intel 核显（Gen9 及更早，如 UHD 620）没有 AV1
硬解，VAAPI 解码器会打开但首帧退回软解，日志显示
`hardware decode unavailable for this stream`，此时 `dmabuf=0`（没有零拷贝）。
可以用 `AUV_YTDLP_SORT` 覆盖默认排序，优先硬解友好的 HEVC/H.264：

```bash
AUV_YTDLP_SORT='hdr:SDR,codec:hevc,h264' auv 'https://www.bilibili.com/video/BV...'
```

支持 AV1 硬解的新显卡可以保持默认，或改成 `'hdr:SDR,codec:av1'`。

若某个视频**只有 HDR 版本**，AUV 会把 10bit 帧（YUV420P10LE）直接上传为
`GL_R16` 纹理，在片元着色器里完成 PQ/HDR10 或 HLG → 线性光 → BT.2020→BT.709
→ Hable tone map → gamma 的转换，CPU 不再跑 `zscale`/`tonemap` 滤镜图。
非 10bit 或 GPU 路径无法处理时会退回原来的 CPU `zscale` + `tonemap`（需要
FFmpeg 带 `zscale`/`tonemap`，缺失时退回普通转换并告警）。

调试/兜底可用 `AUV_CPU_TONEMAP=1` 强制走 CPU tone map；截图也使用同一套
CPU 公式，HDR 截图与画面观感一致（HLG 的 OOTF 使用了近似）。

因此网页链接播放依赖 `yt-dlp` 对对应站点的支持。需要登录、Cookie 或浏览器鉴权时，请在 `~/.config/yt-dlp/config` 中配置 `yt-dlp` 选项，例如 `--cookies` 或 `--cookies-from-browser`。

## 注意事项

- 项目当前要求输入源包含视频流；只有音频的文件会被跳过。
- 播放 HDR 源时，若为 PQ/HDR10 或 HLG，会优先在 GPU shader 里 tone map 成 SDR BT.709；设置 `AUV_CPU_TONEMAP=1` 可强制走 CPU 滤镜图。
- 音频默认重采样为立体声浮点格式，并输出到系统默认音频设备。
- 播放多个源时，窗口会根据当前媒体的分辨率重新调整大小。
- 网络流的可播放性和稳定性取决于 FFmpeg、网络环境以及 `yt-dlp` 对目标站点的支持。
- 打开媒体源有 20 秒超时（FFmpeg 的打开与探测是阻塞 I/O，网络不通时若无超时会一直挂死）。超时后该源被跳过，播放列表继续。
- 音频输出缓冲按设备支持范围放大到 2048 帧（≈43ms@48kHz），以减少偶发的 ALSA 下溢（`Audio Stream Error: ...I/O error`）；设备不支持时自动退而取上限或回退默认配置。音频输出仍偶发失效时，按设计降级为无声并用系统时钟同步，播放不中断。


## 嵌入式集成（Electron / Tauri）

`crates/auv-capi` 提供 libmpv 形态的最小闭环：一个不透明 handle、字符串命令、属性查询、事件队列和帧交付。它把 `auv-core` 的 `Rc<RefCell<..>>` 状态**整体关进一个专用播放器线程**，对外只暴露 `mpsc` 通道，因此 `Engine` 自身是 `Send + Sync`，核心一行都不用改，也不需要把状态换成 `Arc<Mutex<..>>`。解码线程的「有新帧」通过 `FrontendBridge::wake` 注入成同一个通道里的唤醒消息，播放器线程随即 `poll()`；既不用 FLTK 的 `app::wait`，也不用忙等。

视频帧有两条交付路径：默认走 CPU 平面（`auv_get_frame`），宿主自行上传 WebGL / WebGPU 纹理（Y/U/V 三张纹理，或 semi-planar 的 Y + UV 两张）；宿主显式调 `auv_enable_dmabuf` 后改用 DMA-BUF fd 描述符（`auv_get_dmabuf_frame`），VAAPI 硬解帧不再下载到内存，只把平面 fd 交给 Electron 主进程的 `sharedTexture.importSharedTexture`，由 Chromium GPU 进程自行导入。**两条路径都不向 `auv-core` 索要 GL 上下文**，嵌入层也不建 EGLImage / 纹理；目前 AUV 只有 OpenGL 渲染实现（在 `auv-fltk`），Vulkan 尚未实现。DMA-BUF 路径是实验性的，见下节。

构建动态库与 C 头文件：

```bash
cargo build --release -p auv-capi
# target/release/libauv_capi.so，头文件 crates/auv-capi/include/auv.h
```

### Electron（主进程，koffi）

```js
const koffi = require('koffi');
const lib = koffi.load('./libauv_capi.so');

koffi.struct('AuvEvent', { kind: 'int', time_pos: 'double', message: 'char[256]' });
koffi.struct('AuvFrame', {
  y: 'void *', u: 'void *', v: 'void *', uv: 'void *',
  y_len: 'uint64_t', u_len: 'uint64_t', v_len: 'uint64_t', uv_len: 'uint64_t',
  y_stride: 'int', u_stride: 'int', v_stride: 'int',
  width: 'int', height: 'int', disp_w: 'int', disp_h: 'int',
  bit_depth: 'int', semi_planar: 'int',
  color_space: 'int', color_range: 'int', transfer: 'int', primaries: 'int',
  pts_sec: 'double', frame_gen: 'uint64_t'
});

// DMA-BUF 描述符（字段顺序与 auv.h 一致，koffi 对 uint64_t 返回 BigInt）
koffi.struct('AuvDmabufPlane', {
  fd: 'int', offset: 'uint32_t', stride: 'uint32_t', size: 'uint64_t',
  modifier: 'uint64_t', fourcc: 'uint32_t', width: 'int', height: 'int'
});
koffi.struct('AuvDmabufFrame', {
  planes: 'AuvDmabufPlane[3]', plane_count: 'int', pixel_format: 'uint32_t',
  modifier: 'uint64_t', width: 'int', height: 'int', disp_w: 'int', disp_h: 'int',
  bit_depth: 'int', color_space: 'int', color_range: 'int', transfer: 'int',
  primaries: 'int', pts_sec: 'double', frame_gen: 'uint64_t', token: 'uint64_t'
});

const create = lib.func('void *auv_create()');
const command = lib.func('int auv_command(void *h, const char *cmd)');
const waitEvent = lib.func('AuvEvent auv_wait_event(void *h, int timeout_ms)');
const getFrame = lib.func('int auv_get_frame(void *h, AuvFrame *out)');
const release = lib.func('void auv_release_frame(void *h)');
const destroy = lib.func('void auv_destroy(void *h)');
const enableDmabuf = lib.func('int auv_enable_dmabuf(void *h)');
const disableDmabuf = lib.func('int auv_disable_dmabuf(void *h, const char *reason)');
const getDmabufFrame = lib.func('int auv_get_dmabuf_frame(void *h, AuvDmabufFrame *out)');
const releaseDmabufFrame = lib.func('void auv_release_dmabuf_frame(void *h, uint64_t token)');

const h = create();
command(h, 'loadfile /path/to/video.mp4');

// 渲染侧：收到 kind===2 (FRAME_READY) 后 getFrame + WebGL 上传，再 release
const timer = setInterval(() => {
  const ev = waitEvent(h, 0);
  if (ev.kind === 2) {
    // const frame = [..]; getFrame(h, frame); → texSubImage2D(...); release(h);
  } else if (ev.kind === 3 || ev.kind === 4) {
    clearInterval(timer);
  }
}, 16);

// 进程退出前 destroy(h)
```

### DMA-BUF fd 描述符（实验性，Linux + Electron 41+）

CPU 路径在 4K 下每帧要往返 GPU↔CPU 三次拷贝。Electron 40+ 提供实验性的
`sharedTexture.importSharedTexture`（NV12 导入需要 41+），可以把它变成
「VAAPI 硬解 → DRM_PRIME fd → Chromium GPU 进程」的零拷贝链路：

```js
// 主进程：确认能导入 fd 后开启，此后 FRAME_READY 改用 dmabuf getter
enableDmabuf(h);

// worker 收描述符 → 主进程组 textureInfo（只做 Electron 专属加工）
const d = /* koffi.decode(Buffer.alloc(koffi.sizeof('AuvDmabufFrame')), 'AuvDmabufFrame') */;
const textureInfo = {
  pixelFormat: d.pixel_format === DRM_FORMAT_P010 ? 'p010le' : 'nv12',
  codedSize: { width: d.width, height: d.height },
  timestamp: Math.round(d.pts_sec * 1e6),   // 微秒
  handle: { nativePixmap: {
    planes: d.planes.slice(0, d.plane_count).map(p => ({
      fd: Number(p.fd), stride: Number(p.stride),
      offset: Number(p.offset), size: Number(p.size),
    })),
    modifier: String(d.modifier),           // uint64 → 十进制字符串，别用 Number
    supportsZeroCopyWebGpuImport: true,
  } },
};
const imported = sharedTexture.importSharedTexture({
  textureInfo,
  allReferencesReleased: () => releaseDmabufFrame(h, d.token),
});
// 还需 renderer 侧 setSharedTextureReceiver + getVideoFrame()
```

关键契约：

- **默认关闭**。不调 `auv_enable_dmabuf` 时核心仍走 CPU 下载，行为与旧版完全一致。
- **fd 由 `token` 保活**。Chromium 的 `CloneHandleForIPC` 会自行 `dup()` 并接管，
  宿主**不得自己 dup/close**，但必须保证原始 fd 在 `allReferencesReleased`
  回调前保持打开 —— 回调里再调 `auv_release_dmabuf_frame(h, token)`。
  这与 CPU 帧的 `auv_release_frame` 是两套独立机制。
- **只支持 NV12 / P010 双平面**。三平面 planar YUV420、`DRM_FORMAT_MOD_INVALID`、
  两平面 modifier 不一致会被拒绝并返回 `AUV_ERR_DMABUF_UNSUPPORTED`(-8)，
  引擎同步 `disable_dmabuf` 永久退回 CPU 下载。无 DMA-BUF 帧返回
  `AUV_ERR_NO_DMABUF_FRAME`(-7)，宿主应继续用 `auv_get_frame`。
- **Electron 侧数值加工全在 JS**：modifier 十进制字符串、pixelFormat 映射、
  timestamp 微秒、`planes[].size` 的单对象约束调整都放宿主侧，
  Chromium 校验规则若变化只改前端、无需重编 Rust。
- 该 API 是实验性的，Linux 无官方 CI 覆盖；headless Ozone 不产生 dma-buf。
  实测不通时按降级路径处理：导入抛错就 `disableDmabuf(h, reason)`，
  下一帧自动回到 CPU 路径。

### 架构：AUV 必须独立进程（已实测）

capi **不能**跑在 Electron 进程内。Electron 以 `RTLD_GLOBAL` 加载自带的
`libffmpeg.so`，并持有自己的 libpipewire / libva；capi 又链接系统版本。实测：

- 直接加载 capi：`avformat_open_input` 被插入到 Chromium 裁剪版 FFmpeg → 本地文件 `cannot open`；
- 用 `RTLD_DEEPBIND` 加载：FFmpeg 恢复，但 capi 的 libpipewire / libva 变成独立实例，
  在 `pw_context_new` / `vaInitialize` 处 SIGSEGV。

正确的架构是 **AUV 跑在独立进程**（普通 Node + capi，或 Rust 二进制），解码出
DMA-BUF 后通过 **Unix socket + `SCM_RIGHTS`** 把平面 fd 传给 Electron 主进程，
主进程再 `importSharedTexture`。这与 mpv / CEF 的做法一致，也彻底避开了库冲突。

**该链路已在本机（Intel VAAPI + Wayland + Electron 45.2.3）实测打通**，含连续播放：

```
sender:   sent 90 frames, 30.2 fps                                # AUV 进程连续发帧
main:     imported 90 frames, 0 failed                            # 每帧 importSharedTexture
renderer: RENDER 1/30/60/90  1280x720 fmt=NV12 ts=0/967/1967/2967ms  # WebGL 逐帧绘制
```

传输用 `SOCK_SEQPACKET`（一消息一帧，fd 与元数据精确对齐）。

完整可跑的示例见 `examples/electron/zerocopy/`（含 N-API 的 fd 传递 addon 源码）；
CPU 帧播放示例见 `examples/electron/`，可直接 `node main.js <file>`。

> 注意：`VideoFrame` 只能在 renderer 里创建，主进程 `getVideoFrame()` 会报
> "cannot be created at current process"；要显示需在 renderer 注册
> `setSharedTextureReceiver`，主进程 `sendSharedTexture` 后再 `getVideoFrame`。

### Tauri（Rust 后端直接依赖 rlib）

```toml
[dependencies]
auv-capi = { path = "../crates/auv-capi" }
```

```rust
use std::sync::Arc;
use auv_capi::{Client, EventKind};

// setup 里把事件泵接到 WebView；Client 无需任何显示服务器或 GL 上下文
let client = Arc::new(Client::new());
app.manage(client.clone());
let handle = app.handle().clone();
let pump = client.clone();
std::thread::spawn(move || loop {
    let ev = pump.wait_event(None);
    let done = matches!(ev.kind, EventKind::End | EventKind::Error);
    let _ = handle.emit("auv-event", ev.kind as i32);
    if done { break; }
});

#[tauri::command]
fn auv_load(client: tauri::State<'_, Arc<Client>>, url: String) -> Result<(), String> {
    client.load(&url).map_err(|e| format!("{e:?}"))
}
```

Rust 宿主可以直接用 `client.frame() -> Option<Arc<FrameData>>`，不需要碰 C ABI 的裸指针。

命令：`loadfile <path>`、`stop`、`quit`、`set pause 0|1`、`cycle pause`、`seek <seconds>`、`set volume <0..200>`、`set mute 0|1`；属性：`time-pos`、`duration`、`volume`、`pause`、`mute`。命令异步投递，结果通过事件观察；属性同步查询（最长 1 秒）。`auv_get_frame` 返回的指针由 handle 保活，直到 `auv_release_frame` 或下一次取帧；`auv_get_dmabuf_frame` 返回的 fd 由描述符里的 `token` 保活，须在 `allReferencesReleased` 后调 `auv_release_dmabuf_frame(h, token)`，两套机制互不相关。

### 嵌入式交付路径的性能基准

`crates/auv-capi/benches/frame_pipeline.rs` 用合成帧量化 CPU 侧成本（不读媒体文件）：

```bash
cargo bench -p auv-capi --bench frame_pipeline
```

本机数据（Intel i5-10210U，release/LTO，合成帧；未计 GL 上传、驱动与 IPC 传输）：

| 阶段 | 1080p YUV420 | 4K YUV420 | 4K P010 |
|---|---|---|---|
| `copy_frame`（当前：每帧新建 Vec） | 0.33 ms | 1.44 ms | 2.44 ms |
| 池化复用（仅 memcpy） | 0.32 ms | 1.45 ms | 2.49 ms |
| PBO 式连续暂存 | 0.32 ms | 1.64 ms | 3.01 ms |
| mpsc + Arc 事件跳 | — | 0.00006 ms | — |
| 整帧 JSON 序列化 | 20.2 ms | — | 168.8 ms |

解读：

- 1080p60 的帧预算约 16.7 ms，引擎拷贝占 2%；池化复用几乎没有收益，成本由内存带宽决定，不在分配器。
- 4K60 预算同样是 16.7 ms，单次拷贝已占 8.6%（YUV420）/14.6%（P010）。宿主侧每多一次全帧拷贝就接近翻倍，这就是「原生渲染面 / 共享内存」和「逐帧 IPC」的分水岭。
- 事件跳只有约 62 ns，可忽略；真正贵的是数据搬运。
- 把原始平面塞进 JSON IPC，1080p 单帧已超过 16.7 ms，4K P010 达到 169 ms（约 6 fps）。Electron/Tauri 不要逐帧 `emit` 大数组，应使用共享内存、自定义协议或原生渲染。
- 本基准只覆盖 CPU 内存与序列化；GL 纹理上传、Electron 进程间传输、WebView 合成器成本依平台而变，需在目标机器另测。

### UniFFI facade（Kotlin / Swift / Python）

`crates/auv-uniffi` 给移动端和脚本宿主提供类型安全绑定。它**不复制播放逻辑**：导出的 `AuvPlayer` 只是把 `auv-capi::Engine` 的 command / get_property / wait_event / frame 换成 UniFFI 认识的类型，错误映射成目标语言的异常，对象生命周期由 UniFFI 的 `Arc` 管理。`auv-capi` 的 C 符号、`auv.h` 和 `auv-core` 都保持原样，两条路径可以并存。

```bash
cargo build --release -p auv-uniffi
# target/release/libauv_uniffi.so

# proc-macro 模式：从 cdylib 读取元数据，不需要 UDL / build.rs
# cli feature 只服务 bindgen 二进制，普通 cdylib 构建不会引入 clap
cargo run -p auv-uniffi --features cli --bin uniffi-bindgen -- generate \
  target/debug/libauv_uniffi.so \
  --language python --out-dir crates/auv-uniffi/bindings/python --no-format
# kotlin / swift 同理；仓库已附带三份生成好的绑定
```

绑定在 `crates/auv-uniffi/bindings/{python,kotlin,swift}/`。Python 侧：

```python
import auv_uniffi

player = auv_uniffi.AuvPlayer()
player.load("/path/to/video.mp4")

while True:
    event = player.wait_event(16)          # None 无限等待，0 立即返回
    if event.kind == auv_uniffi.AuvEventKind.FRAME_READY:
        frame = player.frame()             # AuvFrame：y / u / v / uv 四个 bytes 平面
        # 把三个平面上传成纹理（semi_planar 时用 y + uv 两张）
    elif event.kind in (auv_uniffi.AuvEventKind.END, auv_uniffi.AuvEventKind.ERROR):
        break
```

Kotlin / Swift 的 API 形状一致，`PlayerError` 会变成对应语言的异常。**Electron / Node 不走这条路**：UniFFI 官方只完整支持 Kotlin / Swift / Python，Node 绑定仍是第三方 WIP，且 `ffmpeg-next` / `cpal` 无法编译到 WASM；Electron 请继续用上面的 C ABI。

两条路径的取舍：C ABI 是公开稳定的契约、帧指针零额外拷贝，但要手工维护头文件与生命周期；UniFFI 自动生成绑定和异常映射，但 `Vec<u8>` 经 RustBuffer 序列化会**多一次整帧拷贝**（4K 每帧约十余 MB），且生成的绑定必须与 `uniffi` crate 版本配套，升级时要重新生成。两者都不创建 GPU 上下文，**目前 AUV 只有 OpenGL 渲染实现，Vulkan 尚未实现**。

### 当前限制

- **不是完整 SDK**：这是可运行的最小闭环，没有 libmpv 的属性观察、播放列表、轨道切换、字幕、脚本钩子或 `mpv_render_context` 式的「宿主提供 GPU 上下文」接口。
- **默认 CPU 帧交付有一次整帧拷贝**，4K 下每帧约十余 MB。DMA-BUF fd 零拷贝需要 Electron 41+ 的实验性 `sharedTexture` API（Linux 无官方 CI 覆盖），见上节；不可用时自动退回 CPU 路径。
- **音频仍由 `cpal` 直连系统默认设备**，宿主不能替换成 Web Audio；`auv-core` 的 `SessionInputs` 目前把 `AudioOutput` 写死了。
- **仍有少量进程级全局状态**在核心里（截图任务标志、日志初始化、一次性日志标志），一个进程里创建多个播放器实例时它们会共享；`FrontendBridge` 的 DMA-BUF 能力标志已经是实例级的了。
- 打包分发需要一并带上 FFmpeg 的 `libav*` 与音频后端（ALSA / PipeWire）动态库；`auv-capi` 本身不链接 FLTK / GL。
- 音频设备在首次 `loadfile` 时才探测，创建播放器不会触碰系统音频；无音频设备的环境里 `cpal` 仍会向 stderr 打印 ALSA 告警，播放按核心既有逻辑降级为无音频时钟模式。
- **UniFFI 路线不是给 Electron / Node 用的**：官方绑定只覆盖 Kotlin / Swift / Python（Ruby 随包但不再加新特性），`libauv_uniffi.so` 的 `uniffi_*` 符号属于内部实现、不承诺稳定，宿主必须加载同版本生成的绑定。
- **生成的绑定与 `uniffi` 版本绑定**：升级 UniFFI 时要重新生成 `bindings/`，并把新的 `.so` 与绑定一起分发；帧还会多一次 RustBuffer 序列化拷贝，高帧率高分辨率下请优先用 C ABI。

## 开发与测试

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
```

因为 workspace 设置了 `default-members`，不带 `--workspace` 的 clippy / test 只会检查 FLTK 前端，CI 里必须显式加 `--workspace`。

`auv-core` 的纯逻辑测试在 `crates/auv-core/tests/`，FLTK 二进制的 `--help` / `--version` 冒烟测试在 `crates/fltk/tests/`，嵌入式 C ABI 的生命周期与协议测试在 `crates/auv-capi/tests/`，UniFFI 边界的类型转换与命令语义测试在 `crates/auv-uniffi/tests/`。CI 配置见 `.github/workflows/ci.yml`（Ubuntu + FFmpeg/ALSA/PipeWire/Wayland 依赖），其中会额外验证 C ABI 导出符号和三种语言的绑定可重新生成。
