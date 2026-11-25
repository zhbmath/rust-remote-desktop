# Rust Remote Desktop

一个面向**局域网低延迟**的远程桌面服务端：Rust 编写，GPU 采集 + 硬件 H.264 编码 + WebRTC 传输，
浏览器直接打开即用，无需安装客户端。

- **单文件部署**：前端页面在编译期通过 `include_str!` 内嵌进二进制，发布时只需要一个可执行文件。
- **GPU 全链路**：DXGI Desktop Duplication 采集 → ffmpeg 硬件编码（QSV / NVENC / AMF / VAAPI / VideoToolbox）→ WebRTC 推流。
- **双向音频**：服务端系统声音推给浏览器；浏览器麦克风回传到服务端本机播放。
- **完整远控**：鼠标、滚轮、键盘、剪贴板双向同步，数据走 WebRTC DataChannel。

> **平台支持**：目前**仅 Windows** 经过完整验证并提供构建产物（CI 也只构建 Windows）；Linux / macOS 分支保留代码但未经验证，不提供构建产物。
>
> 本项目定位是「自家局域网 / 可信网络内的低延迟远程桌面」，不是公网穿透方案。
> 当前构建 **不提供 TLS**（见[已知限制](#8-已知限制与未实现项)），请勿直接暴露到公网。

---

## 目录

1. [项目简介与特性](#1-项目简介与特性)
2. [架构与实现思路](#2-架构与实现思路)
3. [参数说明](#3-参数说明)
4. [编译构建](#4-编译构建)
5. [使用方法](#5-使用方法)
6. [配置为后台服务](#6-配置为后台服务)
7. [已知限制与未实现项](#7-已知限制与未实现项)
8. [目录结构](#8-目录结构)
9. [许可证](#9-许可证)

---

## 1. 项目简介与特性

### 1.1 关键设计

| 环节 | 实现 |
| --- | --- |
| 屏幕采集 | Windows：DXGI Desktop Duplication（逐适配器/输出尝试，失败自动换下一个）；Linux：PipeWire Portal + DMA-BUF 零拷贝，回退 X11（XComposite + XGetImage）；macOS：CoreGraphics（未验证） |
| 视频编码 | 外部 `ffmpeg` 子进程，`rawvideo(bgra)` 经 stdin 喂入，输出 Annex-B H.264 到 stdout；编码器优先硬件，失败自动回退到 `libx264` |
| 传输 | `webrtc` crate（webrtc-rs），H.264 `TrackLocalStaticSample`；SDP 交换走普通 HTTP `POST /webrtc/offer` |
| 输入 | 浏览器 → DataChannel（label `input`，有序）→ JSON 消息 → `enigo` 注入 |
| 剪贴板 | 双向、后台常开，无 UI 开关；文本帧走同一个 DataChannel，服务端 500 ms 轮询本机剪贴板并做回声抑制 |
| 音频（下行） | Windows WASAPI loopback（Linux PulseAudio / macOS AVFoundation）→ ffmpeg → OGG/Opus → WebRTC 音轨 |
| 音频（上行） | 浏览器麦克风 → WebRTC 音轨 → 服务端 Opus 解码 → `cpal` 48 kHz 立体声播放（200 ms 环形缓冲） |

### 1.2 特性清单

- 硬件编码自动探测：真实编码一帧来验证编码器可用（不是只读 `ffmpeg -encoders` 列表），成功结果按用户缓存，跳过约 700 ms 的重复探测。
- 固定 60 fps 节拍：静态画面也按 60 Hz 重发最新帧，避免浏览器抖动缓冲被「一阵一阵」的到达节奏撑大。
- 首帧加速：HTTP 服务在编码器预热前就开始监听，页面加载与 SDP 交换和 QSV 初始化并行；服务端缓存 SPS/PPS/IDR，新客户端立刻拿到关键帧。
- 多显示器：`GET /displays` 枚举、`GET /select-display` 切换（均受密码保护）。
- 剪贴板双向同步：`copy` 事件 + 聚焦时 1.2 s 轮询 + `paste` 回退，写入失败时 `writeText` → `execCommand` 兜底。
- 自适应重连：DataChannel/ICE 断开后自动重连，密码用 `sessionStorage` 记住。
- 密码鉴权：常数时间比较，避免通过响应时间泄露密码前缀；未设置密码则完全放行。
- 多客户端：最多 8 路并发观看，超出直接拒绝（防止未鉴权连接耗尽套接字/内存）。
- 诊断开关：分段延迟统计（P50/P95）、时间码烧录、浏览器端 `?debug=1` 日志面板。

---

## 2. 架构与实现思路

### 2.1 模块划分

| 模块 | 职责 |
| --- | --- |
| `src/capture/` | 平台采集抽象 `Capture`；`windows.rs`（DXGI）、`linux.rs`（X11）、`pipewire.rs`（DMA-BUF）、`macos.rs`（CoreGraphics） |
| `src/ffmpeg_encoder.rs` | 编码器枚举/探测/回退、ffmpeg 子进程管理、Annex-B NALU 拆包 |
| `src/webrtc_server.rs` | HTTP 路由、SDP 交换、PeerConnection/轨道、NAL 扇出、剪贴板、麦克风下行、`/displays` |
| `src/input/` | DataChannel 消息解析与坐标映射、平台输入注入（`enigo`） |
| `src/protocol.rs` | 客户端消息协议（`mouse_move` / `mouse_click` / `mouse_scroll` / `key` / `resize` / `clipboard`） |
| `src/audio_capture.rs` | 系统音频采集（WASAPI loopback / PulseAudio / AVFoundation）→ ffmpeg → OGG/Opus 解析 |
| `src/audio_playback.rs` | 麦克风上行音频在本机播放（`cpal` + 无锁环形缓冲） |
| `src/opus_decoder.rs` | 浏览器麦克风 Opus 帧解码 |
| `src/latency.rs` | 可选的分段延迟埋点与时间码绘制（`RD_LATENCY` / `RD_TIMECODE`） |
| `src/config.rs` | TOML 配置加载、STUN 可达性预筛 |
| `src/web_assets.rs` | 内嵌前端页面（`include_str!("../static/index.html")`） |
| `static/index.html` | 全部前端逻辑：播放、输入、工具栏、连接质量面板、剪贴板 |

### 2.2 视频数据流

```
采集线程 (DXGI / PipeWire / X11)
   └─ Frame{ BGRA, Arc<Vec<u8>> } ──sync_channel(2)──▶
60 Hz 节拍线程（丢弃积压，只保留最新帧；静屏时重发上一帧）
   └─▶ ffmpeg stdin (rawvideo bgra, wallclock PTS)
          └─▶ H.264 (qsv/nvenc/amf/vaapi/vt/libx264) ──Annex-B──▶ stdout
                 └─▶ NALU 拆包 ──tokio broadcast──▶ 每个客户端独立 mpsc(120)
                        └─▶ 组帧 + 缓存 SPS/PPS/IDR ──▶ TrackLocalStaticSample.write_sample()
                                                              └─▶ DTLS/SRTP ──▶ 浏览器 <video>
```

1. **采集**：DXGI 只在画面变化时产出帧，因此天然是「突发式」的。
2. **节拍**：中间层把到达节奏规整成 60 Hz 固定网格，画面不变时重发上一帧（时间戳按当前墙钟重写）。
3. **编码**：固定 GOP=60、无 B 帧、baseline profile，硬件编码器按单 slice 输出（软件 x264 可能是多 slice，组帧逻辑会等齐一片画面）。
4. **扇出**：每个客户端有独立的 120 槽 NALU 队列；队列溢出时置位 `needs_keyframe`，丢弃到下一个 IDR 为止，保证解码器不会拿到半个帧。
5. **首帧**：`handle_offer` 在有 SPS 时最多等 1000 ms 拿缓存 IDR；拿到后先建立 DTLS/SRTP，**传输就绪后才注入** SPS/PPS/IDR。

### 2.3 音频与输入

- **系统声音（下行）**：ffmpeg 从 WASAPI loopback（Linux 走 PulseAudio monitor，macOS 走 AVFoundation）读 PCM，编成 OGG/Opus，服务端解析出 Opus packet 后按音轨广播。与视频共用同一个 `stream_id`，浏览器才能把它们放进同一个 `MediaStream` 自动播放。
- **麦克风（上行）**：浏览器 `replaceTrack()` 复用已协商的 audio transceiver（不用 `addTrack`，否则要重新协商）；服务端解码 Opus 后写入 `cpal` 输出流的环形缓冲，在本机扬声器播放。服务端不打开任何本地采集设备，所以「没有麦克风」不会导致启动失败。
- **输入 / 剪贴板**：DataChannel 有序可靠传输。剪贴板写入远端后，服务端会记录最近一次内容（`clipboard_last`）用于回声抑制，避免两端来回弹。

### 2.4 关键取舍

| 取舍 | 原因 |
| --- | --- |
| 60 Hz 固定节拍重发最新帧 | DXGI 空闲时不出帧，Chrome 的抖动估计器会把播放缓冲撑大（实测 `jitterBufferDelay` 空闲 221 ms、滚动时 490 ms，这是 0.5–1 s 端到端延迟的主要来源）。规整到达节奏后缓冲回到最小值。 |
| `-use_wallclock_as_timestamps 1` + `-fps_mode cfr` | 不用墙钟时间戳时，ffmpeg 按帧计数在 `-r 60` 上推 PTS，实际帧率不足 60 时输出时间轴会持续落后于真实时间，延迟单调增长。 |
| RTP 样本时长取**真实墙钟差值**（夹在 0.5 ms–250 ms） | 固定写 `1/60 s` 会让 RTP 时钟走得比墙钟慢，浏览器播放点持续后移（曾被误判为「局域网卡顿」）。 |
| `-thread_queue_size 1` | 1080p BGRA 一帧 8.3 MB，ffmpeg 默认队列 8 帧 ≈ 133 ms 额外延迟。 |
| 启动顺序：先起 HTTP，再建编码器 | QSV 会话创建较慢，页面加载和 SDP 交换可以和它并行，减少黑屏时间。 |
| 缓存 IDR 而不是等下一个 GOP | GOP=60 意味着最多等 1 秒；新客户端直接拿缓存关键帧，首帧几乎立即出现。 |
| DTLS 完成后才注入关键帧 | `ice_connection_state == Connected` 不够，此时 SRTP 密钥可能还没装好，早期 RTP 包被静默丢弃，表现为左上角一条花屏（后续 P 帧还会继续参考它）。 |
| 编码器「真实编码一帧」探测 + 结果缓存 | `h264_qsv` 经常出现在编码器列表里但驱动/GPU 打不开，只有真编码才暴露；探测约 700 ms，缓存后第二次启动直接跳过。 |
| 默认不配 STUN | 局域网只需要 host candidate；连不上的公网 STUN 会让 ICE gathering 卡到超时，客户端看到的是长时间黑屏。配置里填了 STUN 也会先做 DNS 可达性预筛。 |
| GOP 兜底代替 RTCP PLI | 当前未实现 PLI 处理，丢包后最坏等一个 GOP（1 s）恢复，换来实现简单、无额外 RTCP 状态机。 |
| 多客户端上限 8 | 每路客户端都要一份编码扇出、DTLS 连接和 120 槽队列，上限用于兜住资源。 |

---

## 3. 参数说明

### 3.1 命令行参数（与 `remote-desktop --help` 一致）

| 参数 | 含义 | 默认值 |
| --- | --- | --- |
| `-p, --port <PORT>` | HTTP / WebRTC 信令监听端口 | `8000` |
| `--password <PW>` | 连接密码；设置后 `POST /webrtc/offer`、`/displays`、`/select-display` 均需校验 | 不设置（无鉴权） |
| `--hw <ENCODER>` | 指定 H.264 编码器，见下表 | `qsv` |
| `--capture <METHOD>` | 采集方式，**仅 Linux**：`auto` / `pipewire`(`pw`) / `x11` / `x11-root` | `auto` |
| `--audio` | 开启系统声音采集 | 开启（为默认值，显式写一遍用于覆盖配置文件） |
| `--no-audio` | 关闭系统声音采集 | — |
| `--mic` | 接受浏览器麦克风回传 | 开启 |
| `--no-mic` | 拒绝浏览器麦克风回传 | — |
| `--log <PATH>` | 额外把日志追加写入文件（控制台输出保留）；支持 `--log=<PATH>` | `<exe 所在目录>/remote-desktop-log.txt` |
| `--loglevel <LEVEL>` | 日志级别：`info` / `debug`；`debug` 输出输入事件、帧、队列、信令等详细日志；支持 `--loglevel=<LEVEL>` | `info` |
| `-h, --help` | 打印帮助并退出 | — |

默认日志路径跟随**可执行文件所在目录**，不是进程当前工作目录。文件以追加（append）模式写入，与控制台**同时**输出，`RUST_LOG` 同时作用于两者；若文件无法创建（权限不足、目录不存在），会打印警告并仅保留控制台日志，不会静默丢弃。

日志级别只有一个来源生效，优先级为 **`RUST_LOG`（环境变量）> `--loglevel` > `info`**：两者同时设置且不同时，`RUST_LOG` 生效并在 stderr 打印一条提示。启动时会打印 `[log] level=debug (source: --loglevel)` 之类的一行，便于确认最终级别来源。

`--hw` 取值与回退链：

| 取值 | 对应 ffmpeg 编码器 | 说明 |
| --- | --- | --- |
| `auto` | — | 依次探测全部可用编码器，最后落到 `libx264` |
| `qsv` | `h264_qsv` | Intel QuickSync（默认值） |
| `nvenc` | `h264_nvenc` | NVIDIA GPU + 驱动 |
| `amf` | `h264_amf` | AMD，仅 Windows |
| `vaapi` | `h264_vaapi` | Intel/AMD，Linux |
| `videotoolbox` / `vt` | `h264_videotoolbox` | Apple，macOS |
| `x264` | `libx264` | 软件编码兜底 |

指定的编码器初始化失败时**不会中止启动**：打印 WARN，自动探测下一个可用编码器，最终兜底 `libx264`。
`--password ""` 等同于不设置密码；命令行参数的优先级高于配置文件。

### 3.2 环境变量

| 变量 | 默认值 | 是否仅诊断用 | 作用 |
| --- | --- | --- | --- |
| `RUST_LOG` | `info` | 否 | 日志级别（`error` / `warn` / `info` / `debug` / `trace`），支持 `RUST_LOG=webrtc=debug` 这类 env-filter 语法；**同时设置时优先于 `--loglevel`** |
| `RD_LATENCY` | 关闭 | **仅诊断** | 设为 `1` 打开分段延迟埋点，每 5 s 打印各段 P50/P95/Max |
| `RD_TIMECODE` | 关闭 | **仅诊断** | 设为 `1` 在画面左上角烧录 16 bit 时间码（黑白方块），配合浏览器 `?debug=1` 看玻璃到玻璃延迟；同时会强制打开延迟统计 |
| `RD_PACE` | `60` | 否（性能调参） | 节拍线程的目标帧率；`0` 关闭节拍，退回阻塞式读取（画面静止时不再重发） |
| `RD_GATHER_WAIT_MS` | `300` | 否（连通性调参） | 生成 answer 前等待 ICE gathering 的上限；`0` 立即返回，只用当前已知的 host 候选 |
| `RD_IDR_WAIT_MS` | `1000` | 否（首帧调参） | 新客户端等缓存 IDR 的上限；`0` 不等待 |
| `RD_TQS` | `1` | **仅诊断** | 覆盖 ffmpeg `-thread_queue_size`，用于 A/B 测延迟 |
| `RD_BUF` | `1M` | **仅诊断** | 覆盖 ffmpeg `-bufsize`，用于 A/B 测码率控制窗口 |

> 说明：`RD_PACE` 与 `RD_IDR_WAIT_MS` 是代码里真实生效的变量，但没有写进 `--help` 文本，因此只在本表列出。

### 3.3 配置文件

| 平台 | 路径 |
| --- | --- |
| Windows | `%APPDATA%\remote-desktop\config.toml` |
| Linux | `~/.config/remote-desktop/config.toml` |
| macOS | `~/Library/Application Support/remote-desktop/config.toml` |

可用键：`port`、`password`、`hw_encoder`、`audio`、`mic`、`capture_method`、`ice_servers`（数组，元素含 `urls` / `username` / `credential`）。
命令行参数覆盖配置文件。示例：

```toml
port = 8000
password = "你的密码"
hw_encoder = "nvenc"
audio = true
mic = true

# 可选：需要跨网段时再填 STUN/TURN；局域网留空即可
# [[ice_servers]]
# urls = ["stun:stun.example.com:3478"]
```

`tls`、`tls_cert`、`tls_key` 会被解析以保持兼容，但**未实现**：置为 `true` 只会打印一条警告，监听仍是明文。

---

## 4. 编译构建

### 4.1 环境要求

| 项 | 要求 |
| --- | --- |
| Rust | stable，**≥ 1.87**（代码使用了 `u64::is_multiple_of`）；本项目在 `rustc 1.96.0` 上验证 |
| 目标平台 | Windows x86_64（主验证平台）、Linux x86_64、macOS（分支未验证） |
| 外部依赖 | **`ffmpeg` 必须在 `PATH` 中**（不随二进制打包），编码与音频采集都靠它 |
| Windows 工具链 | MSVC（`x86_64-pc-windows-msvc`，需 VS Build Tools）或 MinGW-w64（`x86_64-pc-windows-gnu`） |
| Linux 额外依赖 | `libxdo3`、`libxcb1`、`libx11-6`；PipeWire 采集还需 `pipewire`、`xdg-desktop-portal` 及一个 portal 后端 |
| macOS 额外依赖 | 系统框架（CoreGraphics / CoreFoundation / AVFoundation），无第三方包 |

安装 ffmpeg：

```powershell
winget install Gyan.FFmpeg          # Windows
```

```bash
sudo apt install ffmpeg             # Debian/Ubuntu
brew install ffmpeg                 # macOS
```

### 4.2 构建

```bash
cargo build --release
```

产物：

- Windows：`target\release\remote-desktop.exe`
- Linux / macOS：`target/release/remote-desktop`

仓库里的 `.cargo/config.toml` 做了两件事：

1. 国内网络使用 `rsproxy.cn` 稀疏索引镜像（不需要可自行删除 `[source]` 段）；
2. 给 `x86_64-pc-windows-msvc` / `x86_64-pc-windows-gnu` 加 `-C target-feature=+crt-static`，静态链接 CRT，产物只依赖 Windows 自带 DLL，不需要 `VCRUNTIME140.dll` / `api-ms-win-crt-*.dll`。

MinGW 静态构建示例：

```powershell
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu
```

### 4.3 离线构建

首次联网拉取依赖后，后续可在离线环境构建：

```bash
cargo fetch                       # 联网时执行一次，填充 Cargo 缓存
cargo build --release --offline
```

`Cargo.lock` 已提交，锁定依赖版本。注意 `ffmpeg` 是运行期子进程，不属于 cargo 依赖，离线机器上仍需单独准备。

### 4.4 辅助脚本

`build.ps1`（Windows PowerShell）与 `build.sh`（bash/WSL）封装了常用命令，例如：

```powershell
.\build.ps1 -Platform windows -BuildType release
```

### 4.5 CI 构建与 Releases

仓库配置了 GitHub Actions（[.github/workflows/release.yml](.github/workflows/release.yml)），在 GitHub 托管的 Windows runner 上编译 `remote-desktop.exe`，打成 zip 后发布到 Releases，无需本机编译环境。

触发方式：

| 触发 | 结果 |
| --- | --- |
| 推送 `v*` tag | 创建**正式** Release，tag 即所推 tag |
| Actions 页面手动 `Run workflow` | 创建**预发布** Release，tag 形如 `nightly-<短哈希>-<运行号>` |

打 tag 出正式版：

```bash
git tag v0.1.0
git push origin v0.1.0
```

Release 附件：

- `remote-desktop-windows-x86_64.zip`：压缩包内只有一个 `remote-desktop.exe`（Windows x86_64，按 `.cargo/config.toml` 静态链接 CRT，不需要 `VCRUNTIME140.dll` / `api-ms-win-crt-*.dll`）。以 zip 形式发布是为了避免部分系统/浏览器直接下载裸 `.exe` 时弹警告或拦截。
- `remote-desktop-windows-x86_64.zip.sha256`：格式为 `<sha256>  remote-desktop-windows-x86_64.zip`，校验的是 **zip 本身**（不是解压后的 exe）；Linux/macOS/Git Bash 可 `sha256sum -c remote-desktop-windows-x86_64.zip.sha256`，Windows 可 `Get-FileHash .\remote-desktop-windows-x86_64.zip -Algorithm SHA256` 对照
- Release 说明中同样写明该 zip 的 SHA-256、zip 字节数以及包内 exe 的字节数

说明：

- CI 不修改 `.cargo/config.toml`，`+crt-static`、crates 镜像与 `Cargo.toml` 的 release profile（LTO、strip、panic=abort）原样生效；构建命令就是 `cargo build --release --locked`，与本地一致。
- 本机工具链是 `x86_64-pc-windows-gnu`（MinGW），CI 使用 runner 默认的 `x86_64-pc-windows-msvc`：两者静态 CRT 与 profile 相同，但不是同一个编译器。需要与本机完全一致时，请在本机执行 `cargo build --release --target x86_64-pc-windows-msvc`。
- runner 没有 GPU、也没有交互式桌面会话，CI **只证明编译通过**，不会做采集/编码/WebRTC 的端到端验证；产物在目标机器上运行仍需安装 `ffmpeg`、具备可用显卡驱动与已登录的桌面会话。

---

## 5. 使用方法

### 5.1 启动

```powershell
.\remote-desktop.exe
```

或带参数：

```powershell
.\remote-desktop.exe --port 8000 --hw nvenc --password 你的密码
```

启动后会打印实际使用的平台、监听地址、编码器、音频/麦克风状态与是否需要密码。

### 5.2 浏览器访问

在同一局域网的机器上用 Chrome / Edge 打开：

```
http://192.168.x.x:8000
```

（`192.168.x.x` 换成启动日志里打印的地址；`localhost:8000` 也可以自测。）

### 5.3 密码与鉴权

- 服务端未设置 `--password` 时，任何能访问到端口的人都可以直接连接。
- 设置密码后，前端在收到 **HTTP 401** 时弹窗要求输入密码，成功后在当前标签页的 `sessionStorage` 中记住（刷新不用重输，关闭标签页即失效）。
- 密码比较使用常数时间实现；密码错误只会返回鉴权失败，不区分「用户不存在」等状态。
- `/displays`、`/select-display` 同样要求密码，避免未鉴权者枚举/切换显示器。

### 5.4 多客户端

最多 **8** 路并发观看。超出的连接会在 SDP 交换阶段被拒绝（提示 `too many viewers`），需要等已有客户端断开。
麦克风回传是**独占**的：同一时刻只允许一个客户端使用麦克风。

### 5.5 音频与麦克风开关

| 方式 | 作用 |
| --- | --- |
| `--audio` / `--no-audio` | 服务端是否采集系统声音 |
| `--mic` / `--no-mic` | 服务端是否接受浏览器麦克风 |
| 工具栏喇叭按钮 / `M` 键 | 浏览器端静音/取消静音（系统声音） |
| 工具栏麦克风按钮 / `N` 键 | 浏览器端开/关麦克风回传 |

麦克风回传的方向是「浏览器 → 服务端本机播放」，用途是让远端的人听到现场声音，而不是服务端采集声音推给浏览器。

### 5.6 常见问题

**Q：页面能打开，但画面黑屏 / 一直转圈？**
先看服务端日志有没有 `DuplicateOutput failed`（Windows）：远程会话没有 GPU 重定向、安全软件拦截截屏、或当前没有活动的桌面会话都会导致 DXGI 采集失败。Linux 上检查 PipeWire / portal 是否在运行，或改用 `--capture x11`。

**Q：`http://192.168.x.x:8000` 下麦克风按钮点了没反应？**
这是**浏览器安全上下文限制**，不是代码 bug：明文 HTTP（非 `localhost` / `127.0.0.1`）不属于 secure context，`navigator.mediaDevices` 为 `undefined`，`getUserMedia` 根本不可用，浏览器也不会弹权限框。要么用 `https://`（本项目暂未内置 TLS，需要反向代理），要么在服务端本机用 `http://localhost:8000` 访问。

**Q：剪贴板只有「从本机复制到远端」生效，远端复制回不来？**
同一个原因：`navigator.clipboard.readText()` 在非安全上下文不可用。页面已做降级——聚焦时用 `paste` 事件读取用户粘贴的内容，因此「远端 → 本机」在明文 HTTP 下需要用户按一次 `Ctrl+V` 才会同步。要完全自动，同样需要 HTTPS 或 `localhost`。

**Q：Windows 服务方式启动后没有画面？**
Windows 服务运行在 Session 0，默认拿不到交互式桌面，DXGI 采集会失败。请改用「登录时触发的计划任务」或 NSSM 的交互式桌面选项，见下一节。

**Q：延迟偏大怎么排查？**
用 `RD_LATENCY=1` 看分段统计，用 `RD_TIMECODE=1`（配合 URL 加 `?debug=1`）看玻璃到玻璃延迟；`RD_PACE=0` 可对比「不重发静止帧」的影响。浏览器端连接质量面板会显示 FPS/RTT、分辨率、编解码耗时、音频与传输状态。

---

## 6. 配置为后台服务

> 前提：Windows 上「屏幕采集」必须有交互式桌面会话。**服务（Session 0）方式默认采不到画面**，所以推荐用「登录时触发的计划任务」。

### 6.1 Windows（推荐：计划任务，登录时自启）

1. 准备目录，例如 `C:\rd`，把 `remote-desktop.exe` 放进去（前端已内嵌，不需要 `static\`）。
2. 以管理员身份注册计划任务（`run_rd.bat` 负责切工作目录并把输出重定向到日志）：

```bat
@echo off
cd /d C:\rd
"C:\rd\remote-desktop.exe" --port 8000 --password 你的密码 >> C:\rd\service.log 2>&1
```

```powershell
schtasks /Create /TN "RemoteDesktop" /SC ONLOGON /RL HIGHEST /TR "C:\rd\run_rd.bat" /F
schtasks /Run /TN "RemoteDesktop"
```

- **工作目录**：日志与相对路径都依赖 `cd /d C:\rd`，不要省略。
- **日志重定向**：`>> C:\rd\service.log 2>&1` 追加写；建议配合定期归档，避免无限增长。
- **开机自启**：`/SC ONLOGON` 登录即启动；需要「无人登录也运行」时改用 NSSM（见下），但要接受 Session 0 无法采集屏幕的限制。
- **停止与残留进程**：正常停止（任务管理器结束进程树 / `taskkill /T /PID <pid>`）时，关闭 stdin 会让 ffmpeg 正常退出；如果直接强杀 `remote-desktop.exe`，子进程 `ffmpeg.exe` **可能残留**。停止脚本建议先尝试优雅停止，再清理：

```powershell
taskkill /IM remote-desktop.exe /T          # /T 连子进程一起结束
# 兜底：确认没有遗留的 ffmpeg 子进程
Get-Process ffmpeg -ErrorAction SilentlyContinue | Where-Object { $_.Path -like '*ffmpeg*' } | Stop-Process -Force
```

（最后一行请只在确认这些 ffmpeg 是本项目拉起的时候执行，避免误杀其它程序的 ffmpeg。）

### 6.2 Windows（NSSM，可配交互式桌面）

```powershell
nssm install RemoteDesktop C:\rd\remote-desktop.exe "--port 8000 --password 你的密码"
nssm set RemoteDesktop AppDirectory C:\rd
nssm set RemoteDesktop DisplayName "Rust Remote Desktop"
nssm set RemoteDesktop Start SERVICE_AUTO_START
nssm set RemoteDesktop AppStdout C:\rd\service.log
nssm set RemoteDesktop AppStderr C:\rd\error.log
nssm start RemoteDesktop
```

NSSM 停止服务时会先发控制台 Ctrl+C，再终止整棵进程树，ffmpeg 子进程不会被留在后台。
若需要采集交互式桌面，还要在服务属性里勾选「允许服务与桌面交互」（Windows 10/11 上并不总是可靠，仍建议用计划任务）。

### 6.3 Windows（`sc.exe`，仅作参考）

```powershell
sc create RemoteDesktop binPath= "C:\rd\remote-desktop.exe --port 8000" start= auto DisplayName= "Rust Remote Desktop"
sc description RemoteDesktop "GPU H.264 WebRTC remote desktop server"
sc failure RemoteDesktop reset= 86400 actions= restart/5000/restart/10000/restart/30000
sc start RemoteDesktop
```

同样受 Session 0 限制；且 `sc stop` 对控制台程序是强制结束，**不会**触发优雅关闭，停止后请检查 `ffmpeg.exe` 是否残留。

### 6.4 Linux（systemd）

当前代码支持 Linux（PipeWire / X11 采集），可按下面的 unit 配置（需自行确认显示服务已就绪）：

```ini
[Unit]
Description=Rust Remote Desktop (GPU H.264 + WebRTC)
After=network.target display-manager.service
Wants=display-manager.service

[Service]
Type=simple
ExecStart=/usr/local/bin/remote-desktop --port 8000 --hw auto
Environment=DISPLAY=:0
Restart=on-failure
RestartSec=5
User=你的用户名
WorkingDirectory=/usr/local/bin
# 服务停止时结束整个进程组，避免 ffmpeg 残留
KillMode=control-group
TimeoutStopSec=10

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now remote-desktop
journalctl -u remote-desktop -f
```

> Linux 分支的采集代码尚未在真实桌面环境做过完整回归验证，请把它当作「可编译、逻辑完整」而非「已验证」。

---

## 7. 已知限制与未实现项

| 项 | 现状 |
| --- | --- |
| TLS / HTTPS | `tls`、`tls_cert`、`tls_key` 仅解析不生效，监听始终是明文 HTTP/WebRTC；需要 HTTPS 请在前面挂反向代理 |
| RTCP PLI / FIR | 未实现。丢包后靠 GOP=60（最多约 1 s）自动恢复，客户端不会主动请求关键帧 |
| 纯 IPv6 局域网 | 只依赖 host 候选，纯 IPv6 环境（无 IPv4 候选）可能拿不到可用候选 |
| macOS | `capture/macos.rs`、输入与音频分支未在 macOS 上编译/真机验证 |
| Linux | PipeWire / X11 分支已实现但未做真机回归；Wayland 下依赖 portal 授权 |
| 多显示器 | 支持枚举与切换，但切换分辨率变化时会重建编码器，期间有短暂黑屏 |
| 浏览器支持 | 只在 Chrome / Edge（Chromium）上验证；Safari / Firefox 未测 |
| 安全上下文 | 明文 HTTP 下麦克风与剪贴板读方向受浏览器限制（见 5.6） |
| Windows 服务 | Session 0 无法采集交互式桌面，需用计划任务或交互式桌面方案 |

---

## 8. 目录结构

```
rust-remote-desktop/
├── Cargo.toml                  # crate 定义与 release 体积优化配置
├── Cargo.lock                  # 锁定依赖版本（已提交）
├── .cargo/
│   └── config.toml             # crates 镜像 + 静态 CRT 链接
├── build.ps1 / build.sh        # 跨平台构建辅助脚本
├── README.md
├── src/
│   ├── main.rs                 # 参数解析、启动编排、节拍线程、优雅退出
│   ├── web_assets.rs           # 内嵌前端页面
│   ├── webrtc_server.rs        # HTTP 路由、SDP、轨道、扇出、剪贴板、麦克风
│   ├── ffmpeg_encoder.rs       # 编码器探测/回退、ffmpeg 子进程、NALU 拆包
│   ├── capture/
│   │   ├── mod.rs              # Capture trait 与 Frame
│   │   ├── windows.rs          # DXGI Desktop Duplication
│   │   ├── linux.rs            # X11（XComposite + XGetImage）
│   │   ├── pipewire.rs         # PipeWire Portal + DMA-BUF
│   │   └── macos.rs            # CoreGraphics
│   ├── input/
│   │   ├── mod.rs              # 消息分发与坐标映射
│   │   ├── windows.rs / linux.rs / macos.rs
│   ├── protocol.rs             # 客户端 → 服务端消息定义
│   ├── audio_capture.rs        # 系统音频 → OGG/Opus
│   ├── audio_playback.rs       # 麦克风回传本机播放
│   ├── opus_decoder.rs         # 麦克风 Opus 解码
│   ├── latency.rs              # 延迟埋点与时间码
│   └── config.rs               # 配置文件与 STUN 预筛
└── static/
    └── index.html              # 前端（构建期内嵌）
```

---

## 9. 许可证

本项目采用 [MIT License](LICENSE) 发布，Copyright (c) 2026 zhbmath。

你可以自由使用、修改、分发和商用，只需在副本中保留版权声明与许可声明；软件按「原样」提供，不附带任何明示或暗示的担保。

---

## 致谢

依赖 [webrtc-rs](https://github.com/webrtc-rs/webrtc)、[warp](https://github.com/seanmonstar/warp)、[tokio](https://tokio.rs/)、[enigo](https://github.com/enigo-rs/enigo)、[arboard](https://github.com/1Password/arboard)、[cpal](https://github.com/RustAudio/cpal) 等开源项目；编码与音频采集由 [FFmpeg](https://ffmpeg.org/) 提供。

---

License: [MIT](LICENSE) © 2026 zhbmath

