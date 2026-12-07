# AUV

AUV（A/V Sync Engine）是一个使用 Rust 编写的轻量桌面媒体播放器，基于 FLTK + OpenGL 提供窗口和视频渲染，使用 FFmpeg 解码媒体，使用 CPAL 输出音频。

仓库是 Cargo workspace：`crates/auv-core` 是可复用的播放器核心，`crates/auv-ytdlp`（目录 `crates/ytdlp`）桥接 yt-dlp，`crates/fltk` 是默认前端。从仓库根执行 `cargo run`、`cargo run -r` 或 `cargo run -r -- <URL>` 都默认启动 FLTK 播放器，可执行文件名始终是 `auv`。

**目前只有 OpenGL 渲染实现（在 `crates/fltk`），Vulkan 尚未实现**；`auv-core` 不依赖 GUI、窗口系统或 GL 上下文。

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

目前只在 Linux 上验证过。daemon（`-d` / `status` / `msg`）在 Unix（Linux/macOS）上用 Unix domain socket，在 Windows 上用命名管道（默认 `\\.\pipe\auv`，`--socket` 分别接受 socket 路径或管道名）。平台相关代码集中在 `#[cfg(unix)]` / `#[cfg(windows)]`；硬件解码按平台筛选（Linux：VAAPI / CUDA，Windows：CUDA，其它平台回退软件解码）。

构建前需要安装以下系统依赖：

- Rust toolchain（`rust` 包含 `cargo`，需要 1.88 或更新）
- C/C++ 编译工具链与 CMake（FLTK 从源码构建）
- `pkgconf`（提供 `pkg-config`，供 CMake 和 Rust 的 `-sys` crate 探测）
- FFmpeg 开发库（`libavcodec` / `libavformat` / `libavutil` / `libavfilter` / `libswscale` / `libswresample`）
- ALSA 开发库（cpal 的 Linux 后端）
- PipeWire 开发库（默认 feature `pipewire` 会用到；`--no-default-features` 可关闭）
- Clang / libclang（`pipewire-sys`、`libspa-sys` 用 bindgen 生成绑定）
- OpenGL / EGL / GLU 开发库（FLTK 的 Wayland 后端强制要求 `wayland-egl`、`egl`、`gl`、`glu`）
- Wayland、wayland-protocols、libxkbcommon（项目启用了 FLTK 的 Wayland 支持）
- X11 开发头（FLTK 默认构建 Wayland+X11 混合后端，需要 X11、Xft、Xinerama、Xcursor、Xfixes、Xrender、Xrandr）
- Cairo / Pango（FLTK 的 pango/cairo 文本渲染）
- D-Bus（Wayland 光标主题检测，可选）

在 Arch Linux 上可以安装：

```bash
sudo pacman -S --needed \
  base-devel cmake pkgconf rust \
  ffmpeg alsa-lib clang pipewire \
  wayland wayland-protocols libxkbcommon \
  mesa glu \
  libx11 libxft libxinerama libxcursor libxfixes libxrender libxrandr \
  cairo pango dbus
```

Arch 不区分运行时包和开发包，头文件与 `.pc` 都在上面这些包里。不需要 PipeWire 时可以用 `cargo build --no-default-features`，并省掉 `pipewire` / `clang` 两个包。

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
crates/fltk (auv-fltk) ──> crates/auv-core ──> crates/ytdlp
```

依赖单向，禁止反向。`fltk` / `gl` / `libloading` 只允许出现在 `auv-fltk`；`auv-core` 可以脱离 FLTK、显示服务器和 OpenGL 上下文单独编译并运行纯逻辑测试。`auv-fltk` 的 `-d`/`--idle` daemon 在同一个进程里直接用 `auv-core` 解码/出音频，有显示环境时才创建窗口。`clap` / `serde` / `serde_json` 只出现在 `auv-fltk`（CLI 与 daemon 共用同一份 clap 命令定义），`auv-core` 不引入这些依赖。

| crate | 职责 |
| --- | --- |
| `auv-core` | 媒体打开、demux/解码、音频、时钟同步、seek/pause、看门狗、帧所有权、源级会话与帧事件 |
| `auv-ytdlp` | yt-dlp 子进程桥接（命令行/格式选择、stdout 管道、stderr 尾部、子进程回收） |
| `auv-fltk` | 窗口生命周期、事件循环、键盘交互、标题/OSD，以及当前唯一的 OpenGL 渲染实现（GL 上下文、PBO、EGLImage、GL readback、shader） |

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

要把二进制拷贝到其它机器运行时必须这样覆盖，否则产物只适用于当前 CPU。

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

## 开发与测试

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
```

因为 workspace 设置了 `default-members`，不带 `--workspace` 的 clippy / test 只会检查 FLTK 前端，CI 里必须显式加 `--workspace`。

`auv-core` 的纯逻辑测试在 `crates/auv-core/tests/`，FLTK 二进制的 `--help` / `--version` 冒烟测试在 `crates/fltk/tests/`。CI 配置见 `.github/workflows/ci.yml`（Ubuntu + FFmpeg/ALSA/PipeWire/Wayland 依赖），只覆盖仓库内的三个 crate。
