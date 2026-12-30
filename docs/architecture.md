# RustDeskLocal 架构设计

本文档描述 RustDeskLocal（0.1.0）的整体结构、协议格式、线程模型与安全边界，供维护与二次开发参考。使用说明见根目录 [`README.md`](../README.md)。

## 1. 目标与边界

**目标**：在同一个本地局域网内，用两台 Windows 电脑互相远程查看并操作桌面；单文件、免安装、免服务器、免账号，交互体验参考 RustDesk（设备码 + 一次性/固定密码 + 设备列表 + 会话视图）。

**明确的非目标（本期不做）**：公网穿透 / 中继服务器 / 打洞、账号体系与权限分级、非 Windows 平台的真实采集、注入与音频、隐私屏在锁屏/安全桌面等系统安全桌面下的强制遮蔽、音频输出设备选择与录制音频（RustDesk 无对应现成实现，按用户确认不做）、文件分块级校验与全球 Seed 发现服务器。
**本期已实现（相对初版的扩展）**：可设置的帧级链路加密（ChaCha20-Poly1305）、多显示器采集与切换、隐私屏全屏多显示器遮罩 + 可选低级键鼠钩子锁定、剪贴板文本/图片/文件双向同步、目录递归上传与远端文件/剪贴板文件双向下载、断点续传与取消、会话内画质/帧率/缩放微调与自适应、Unicode/输入法文本直传、Win/Meta 键转发与粘滞、仿 RustDesk 侧边栏/收藏/最近连接、系统托盘、开机自启与防火墙一键放行、Windows 后台服务与安全桌面控制、**远程音频（WASAPI 默认系统声音环回，可选音频输入设备/麦克风 + Opus）**、**切换控制端（Switch Sides）**、**视频 QoS（自适应帧率/码率）**、**多格式视频编解码（硬件 H.264/H.265 + 软件 VP8/VP9/AV1）**、**会话录制（主控端 MJPEG AVI + 被控端传入会话自动录制）**、**远程终端（ConPTY/管道交互 shell、持久会话重连、Windows 登录用户 token helper、桌面端 vt100 终端界面）**。

**设计原则**

1. 跨 crate 共享的一切逻辑（帧格式、消息结构、鉴权、地址判断、JPEG 编码、平台抽象）只实现一次，放在被依赖的底层 crate。
2. 业务逻辑与操作系统 API 解耦：`restdesk-platform` 用 trait 抽象屏幕/输入/剪贴板，`restdesk-host` 通过 `HostBackend` 可注入测试替身，保证核心逻辑可在无桌面会话下自动化测试。
3. 网络边界收口在协议层与传输层：长度上限、类型校验、LAN 地址校验都在公共 crate 完成。
4. 线程之间只通过消息通道或加锁的小状态对象交互，不在锁内做阻塞 IO 或屏幕采集。

## 2. Crate 分层

```text
                ┌──────────────────────────────┐
                │        restdesk-app          │  桌面程序 RustDeskLocal.exe
                │  GUI(eframe/egui) · 配置 · 日志 · 自检 │
                └───────┬──────────┬───────────┘
                        │          │
            ┌───────────▼──┐   ┌───▼──────────────┐
            │ restdesk-host│   │  restdesk-client │
            │ 被控端服务    │   │  主控端会话       │
            └──┬────────┬──┘   └───┬──────────┬───┘
               │        │          │          │
   ┌───────────▼──┐ ┌───▼──────────▼───┐  ┌───▼────────────┐
   │restdesk-     │ │ restdesk-transport│  │restdesk-platform│
   │platform      │ │ Conn · discovery  │  │ 屏幕/输入/剪贴板  │
   └──────────────┘ └───┬───────────────┘  └────────────────┘
                        │
                ┌───────▼────────┐
                │restdesk-protocol│  纯逻辑：帧、消息、鉴权、设备码、地址判断
                └────────────────┘
```

| crate | 职责 | 关键公开项 |
| --- | --- | --- |
| `restdesk-protocol` | 纯逻辑协议，无 IO | `FrameKind`（1..=51，含 `TerminalAction=50`/`TerminalResponse=51`）、`encode_frame/decode_frame`、`FrameDecoder`、`InputEvent`、`AuthFail`、`PrivacyMsg`、`FileOffer/FileAccept/FileDone/FileResult`、`encode_file_chunk/decode_file_chunk`、`AudioFormatMsg/AudioControlMsg`、`VoiceCallRequestMsg/VoiceCallResponseMsg`、终端消息类型与 `compress_terminal_data/decompress_terminal_data`、`compute_hmac_hex`、`generate_device_id`、`is_lan_ip`、`DEFAULT_CONTROL_PORT`、`DEFAULT_DISCOVERY_PORT` |
| `restdesk-transport` | TCP 分帧连接与 UDP 发现 | `Conn`、`read_frame_from/write_frame_to`、`start_discovery`、`DiscoveryHandle`（`query/add_target/set_busy/set_paused/stop`）、`DeviceBook`、`DeviceEntry`、`local_ipv4_addresses`、`broadcast_addrs` |
| `restdesk-platform` | 平台能力 trait 与 Windows 实现 | `ScreenSource`、`InputSink`、`ClipboardAccess`（文本 + `CF_HDROP` 文件列表）、`PrivacyShield`、`AudioCapture`、`AudioSink`、`WhiteboardHandle`/`WhiteboardSink`/`WhiteboardPainter`（显示我的光标白板）、`TerminalManager`/持久终端服务注册表（`acquire_terminal_service`/`finish_terminal_service`/`release_terminal_service`）、Windows helper（`terminal_helper::run_terminal_helper`、`current_logon_user_token`、`launch_helper`）、`create_screen_source`、`create_input_sink`、`create_clipboard`、`create_privacy_shield`、`create_whiteboard`、`create_system_audio_capture`、`create_default_audio_input_capture`、`create_default_audio_sink`、`AudioResampler`/`AudioResamplerConfig`（照搬 RustDesk `audio_resampler.rs`）、`rechannel`、`select_opus_sample_rate`、共享音频模块 `audio_codec`（`AudioEncoder`、`AudioPlayback`、`AudioPlayer`、`VoiceCaptureHandle`）、`KeyCode` 映射、`enable_dpi_awareness`、`hostname`、`default_receive_dir`、`default_recording_dir`、`service_recording_dir` |
| `restdesk-recording` | 主控端/被控端共用的会话录制实现 | `RecordingDirection::{Outgoing, Incoming}`、`RecorderSwitch`（`new/start/stop/is_recording/write_frame/write_frame_data`）、`MjpegAviWriter`、`RecordingSummary`、`recording_file_name_for`、`recording_file_name`、`RECORDING_EXTENSION` |
| `restdesk-host` | 被控端 | `HostService`（`start/stop/state/local_addr`）、`HostConfig`（含 `receive_dir`、`auto_record_incoming`、`recording_dir`）、`HostState`（含 `receive_dir/last_received_file/record_received_file/auto_record_incoming/recording_dir`、语音通话 `begin_voice_call/pending_voice_call/respond_voice_call/take_voice_call_decision/is_voice_call_active/stop_voice_call`）、`AuthGuard`、`SessionGuard`、`handle_connection`、`encode_jpeg`、`audio_loop`（语音通话时切换默认麦克风）、`FileReceiver`、`port_forward::PortForwardMux`（端口转发多路复用与窗口流控）、`sanitize_file_name`、`unique_path`、`SystemBackend`、`testing::*` 替身 |
| `restdesk-client` | 主控端 | `ClientSession`（`connect/send_input/send_clipboard/send_quality/send_privacy/send_files/send_audio_control/start_voice_call/stop_voice_call/is_voice_call_active/start_recording/stop_recording/send_terminal_open/send_terminal_data/send_terminal_resize/send_terminal_close/close`）、`ConnectOptions`（含 `terminal_service_id`/`terminal_persistent`）、`ClientEvent`（含 `Privacy/FileTransfer/AudioFormat/AudioFrame/VoiceCallResponse/VoiceCallEnded/Terminal`）、`FileTransferUpdate`、共享 `AudioPlayer`/`AudioPlayback`/`VoiceCaptureHandle`、`ConnectError`；录制相关类型由 `restdesk-recording` 重导出（`RecordingSummary`、`MjpegAviWriter` 等） |
| `restdesk-app` | 桌面程序 | `RustDeskLocalApp`、`SessionView`、`AppConfig`（含 `discovery_enabled`）、`FileLogger`、`run_selftest`、`parse_args`、`validate_target_not_self`、`file_dialog::pick_files`、`ui::theme` |

依赖方向严格单向（上层依赖下层），不存在循环依赖。`restdesk-recording` 仅依赖 `restdesk-protocol`/`restdesk-platform`，由 `restdesk-host` 与 `restdesk-client` 共用，避免两端重复实现 MJPEG AVI 写入与录制线程。

## 3. 线上协议

### 3.1 帧格式

所有 TCP 控制连接上的数据都按同一格式分帧：

```text
+----------------------+------------+---------------------+
| u32 大端 长度(=1+N)  | u8 帧类型  | N 字节负载 (payload) |
+----------------------+------------+---------------------+
```

- 长度字段包含 1 字节帧类型，不含自身 4 字节；
- 单帧上限 `MAX_FRAME_LEN = 16 MiB`，长度为 0 或超过上限立即报错并断开，防止恶意长度耗尽内存；
- 除 `VideoFrame`、`FileChunk`、`ClipboardChunk`、`PortForwardData`、`AudioFrame` 等二进制负载帧外，所有控制消息负载均为 protobuf 二进制（`restdesk-protocol` 内部 `wire` 模块定义私有 protobuf 结构并实现 `WireMessage`，领域消息结构体保持不变，由映射层显式处理字段标签、枚举编号与默认值）；线协议仅支持 protobuf，不包含 JSON 编解码。本地配置、后台服务 IPC、诊断包与更新清单仍使用 JSON，不属于远程会话线协议；
- `FileChunk` 负载为二进制：`id(4,BE) + 数据(最多 MAX_FILE_CHUNK_DATA = 256 KiB)`，发送端每块 64 KiB；`AudioFrame` 负载为原始 Opus 包，单包上限 `MAX_AUDIO_FRAME_DATA = 16 KiB`。
- `FrameDecoder` 支持流式拆包，`Conn` 在其上提供阻塞读写。

> 下表“负载”列中的 `{...}` 仅表示 protobuf 消息的字段名与结构，并非 JSON 文本；控制消息的二进制字段编号与类型见 `crates/restdesk-protocol/src/wire.rs`。

### 3.2 帧类型

| 值 | 名称 | 方向 | 负载 |
| --- | --- | --- | --- |
| 1 | `Challenge` | 被控端 → 主控端 | `{protocol, device_id, hostname, nonce, encryption}` |
| 2 | `Auth` | 主控端 → 被控端 | `{client_name, hmac, want_control, client_nonce, encryption}` |
| 3 | `AuthResult` | 被控端 → 主控端 | `{ok, reason?, info?, encryption}`，成功时 `info` 含分辨率/fps/质量/显示器列表；`reason` 可为 `encryption_mismatch` |
| 4 | `VideoFrame` | 被控端 → 主控端 | 二进制 13 字节帧头：`seq(4,BE) + ts_ms(4,BE) + width(2,BE) + height(2,BE) + codec(1)`，后接压缩数据：JPEG，或 H.264/H.265 Annex B，或 VP8/VP9/AV1 原始压缩帧 |
| 5 | `Input` | 主控端 → 被控端 | `InputEvent`：`mouse_move` / `mouse_button` / `mouse_wheel` / `key` / `text`（Unicode 字符串）/ `modifiers{ctrl,shift,alt,meta}` |
| 7 | `Ping` | 主控端 → 被控端 | `{ts_ms}` |
| 8 | `Pong` | 被控端 → 主控端 | `{ts_ms, host_ts_ms}` |
| 9 | `Bye` | 双向 | `{reason}` |
| 10 | `Quality` | 主控端 → 被控端 | `{fps, quality, scale}`，动态调整帧率、JPEG 质量与采集后缩放比例（25%-100%） |
| 11 | `Privacy` | 双向 | `{enabled, lock_input?, mode?}`；主控端请求开关与是否锁定本机键鼠，被控端回发实际状态与说明 |
| 12 | `FileOffer` | 主控端 → 被控端 | `{id, name, size, to_clipboard, relative_path?, is_dir?, fingerprint?}` |
| 13 | `FileAccept` | 被控端 → 主控端 | `{id, accepted, reason?, offset?}`，`offset` 支持断点续传续写 |
| 14 | `FileChunk` | 双向 | 二进制：`id(4,BE) + data`（上传/下载共用） |
| 15 | `FileDone` | 双向 | `{id}`，声明该文件数据发完 |
| 16 | `FileResult` | 被控端 → 主控端 | `{id, ok, path?, reason?}`，文件写入结果/失败原因 |
| 17 | `ClipboardFiles` | 主控端 → 被控端 | 空负载；通知被控端把刚接收完成的全部文件写入其系统剪贴板（`CF_HDROP`） |
| 18 | `Display` | 双向 | 主控端请求切换显示器序号 `{index}`；被控端回发该显示器 `DisplayInfo` |
| 20 | `FileCancel` | 双向 | `{id}`，取消上传或下载 |
| 21 | `FilePull` | 主控端 → 被控端 | `{batch, index, path?, to_clipboard}`，按远端剪贴板批次项（文件或目录）或绝对路径请求下载（普通文件可带本地 `.part` 偏移） |
| 22 | `DownloadStart` | 被控端 → 主控端 | `{id, ok, size?, name?, offset?, relative_path?, is_dir?, reason?}`，目录条目仅返回 `ok=true,is_dir=true`，普通文件随后以 `FileChunk`/`FileDone` 推送 |
| 23 | `ClipboardRemoteFiles` | 被控端 → 主控端 | `{batch, files:[{name,size,is_dir?}]}`，远端剪贴板文件/目录批次列表（含空目录，目录排在子项之前） |
| 44 | `ClipboardChunk` | 双向 | 二进制：`id(4,BE) + seq(4,BE) + total(4,BE) + data`；超过单帧阈值的 `MultiClipboards` 负载拆分为最大 1 MiB 分块，接收端按序重组（总上限 64 MiB、最多 64 块） |
| 33 | `AudioFormat` | 被控端 → 主控端 | `{sample_rate, channels}`，声明后续音频帧的 Opus 采样率（8/12/16/24/48 kHz）与声道数（1/2） |
| 34 | `AudioFrame` | 被控端 → 主控端 | 二进制 Opus 包（单包上限 `MAX_AUDIO_FRAME_DATA = 16 KiB`），10 ms 一帧 |
| 35 | `AudioControl` | 主控端 → 被控端 | `{enabled}`，对应 RustDesk 的 `disable-audio` 开关，实时启停采集 |
| 40 | `VoiceCallRequest` | 双向 | `VoiceCallRequestMsg{is_connect, req_timestamp}`：主控端发起/挂断语音通话（参照 RustDesk `VoiceCallRequest`） |
| 41 | `VoiceCallResponse` | 被控端 → 主控端 | `VoiceCallResponseMsg{accepted, req_timestamp, ack_timestamp}`：被控端接听/拒绝应答（参照 RustDesk `VoiceCallResponse`） |
| 36 | `SwitchSides` | 主控端 → 被控端 | `SwitchSidesMsg{uuid, control_port}`，请求切换控制端；被控端登记反向回连目标（TCP 来源 IP + `control_port`）后结束当前会话 |
| 37 | `SwitchBack` | 被控端 → 主控端 | 空负载，仅允许通过切换建立的会话发送，请求对端切回控制端 |
| 38 | `TestDelay` | 双向 | `TestDelayMsg{time, from_client, last_delay, target_bitrate}`，被控端每秒发送延迟探针，主控端原样回显用于视频 QoS 测量队列延迟 |
| 39 | `SessionOption` | 主控端 → 被控端 | `SessionOptionMsg{lock_after_session_end?}`，会话选项更新（对应 RustDesk `lock-after-session-end`），可随会话中途切换 |

| 48 | `VideoCodecRequest` | 主控端 → 被控端 | 空负载；主控端非 JPEG 解码失败时请求被控端后续统一回退 JPEG（被控端置 `force_jpeg` 并永久回退 JPEG） |
| 49 | `VideoCodecUpdate` | 主控端 → 被控端 | protobuf `VideoCodecUpdateMsg`（`repeated uint32 codecs = 1`）；会话内更新视频编码候选优先级（参照 RustDesk 的 `codec-preference` 即时切换），被控端立即重建编码器继续推流；空列表请求 JPEG；列表非法或超过 6 项拒绝 |
| 50 | `TerminalAction` | 主控端 → 被控端 | protobuf `TerminalActionMsg`：`Open{terminal_id, rows, cols}` / `Data{terminal_id, data, compressed}` / `Resize{terminal_id, rows, cols}` / `Close{terminal_id}`；仅 `ConnType::Terminal` 会话接受 |
| 51 | `TerminalResponse` | 被控端 → 主控端 | protobuf `TerminalResponseMsg`：`Opened{terminal_id, success, pid, message, service_id, persistent_sessions, replay_terminal_output, exit_code}` / `Data{terminal_id, data, compressed}` / `Closed{terminal_id, exit_code}` / `Error{terminal_id, message}`；输出超过 512 字节时 zlib 压缩 |

| 52 | `PortForwardChannel` | 双向 | protobuf `PortForwardChannel` 单帧 oneof（字段编号与 RustDesk 一致：`open=1/opened=2/data=3/close=4/window_update=5`）；同一会话多路复用多条端口转发通道，带 64 KiB 初始窗口、256 KiB 通道窗口、最小帧记账 64 字节、128 KiB 归还阈值与 128 KiB 帧长上限（`MAX_PACKET`） |

> 编号 6/19/24 为已移除的旧单格式剪贴板帧（`Clipboard`/`ClipboardImage`/`ClipboardRich`），不再分配，收到按未知帧类型拒绝；剪贴板统一使用 `MultiClipboards=47`（小负载单帧，大负载经 `ClipboardChunk` 分块）。旧端口转发帧 28..31 已删除并同样按未知帧类型拒绝，端口转发统一使用 `PortForwardChannel=52`。其余帧（文件管理器 25/26、聊天 27、系统动作 32、切换控制端 36/37、延迟探针 38、会话选项 39、语音通话 40/41、远端光标 42/43、显示器列表 45、权限实时推送 46、多格式剪贴板 47 等）见 `restdesk_protocol::frame::FrameKind`，本表仅展开主要帧与音频/切换/探针帧。

协议版本 `PROTOCOL_VERSION = 1`，握手时不一致以 `protocol_mismatch` 拒绝。

### 3.2.1 加密协商与帧级加密

- 加密模式 `EncryptionMode`：`Off`（明文）、`Preferred`（默认，双方任一支持即启用）、`Required`（强制）。协商规则：任一方 `Required` 且另一方 `Off` 时拒绝连接（`AuthFail::EncryptionMismatch`）；其余组合中只要双方都不是 `Off` 即启用加密。
- 密钥派生（参照 RustDesk 临时密钥交换 + 签名身份）：每次连接双方各自生成临时 X25519 密钥对；`Challenge` 下发被控端临时 X25519 公钥与长期 Ed25519 身份公钥，主控端在 `AuthRequest.video_codecs` 之外携带自己的临时 X25519 公钥；认证通过后，被控端用长期 Ed25519 私钥签名完整握手 transcript（域前缀 `restdesk-local-handshake-v1`，绑定双方设备码/临时公钥/nonce/加密模式/权限等握手参数），随 `AuthResult` 返回签名与自身临时公钥；双方以 X25519 共享密钥（全零低阶公钥结果直接拒绝）与 transcript 摘要为输入，HKDF-SHA256（info=`"restdesk-e2e-pfs-v1"`）派生 64 字节方向分离会话子密钥：前 32 字节为主控→被控密钥，后 32 字节为被控→主控密钥。即使访问密码日后泄露或历史抓包被保存，也无法解密过去会话（前向保密）。
- 身份固定（TOFU）：主控端验证 `AuthResult` 的 Ed25519 签名后，按被控端设备码在本地配置保存长期身份公钥；后续连接若公钥变化直接拒绝连接并提示身份不匹配。WebRTC/DTLS 路径不存在，不使用 X.509 证书；首次连接无带外指纹比对，与 RustDesk `signed_id` 信任模型一致。
- 帧格式在启用加密后为：`u32 密文长度 | u8 帧类型（AAD） | ChaCha20-Poly1305 密文+16 字节标签`；nonce 为 `4 字节 0 + u64 大端计数器`，收发方向各自独立计数。`AuthResult` 本身仍以明文发送，之后双方启用对应方向的加解密。
- 协商失败、强制加密但对方关闭、缺少 `client_nonce` 时均明确拒绝并记录日志。

### 3.3 认证握手

```text
主控端                                       被控端
  │ ── TCP connect (仅私有网段地址) ──────────▶ │
  │ ◀──────────── Challenge{nonce, encryption, approval_mode} ─────────── │  nonce = 16 字节随机数的十六进制
  │ 校验 protocol 与加密协商，生成随机 client_nonce         │
  │ hmac = HMAC-SHA256(password, nonce)                     │  approval_mode=Click 时两边统一用空口令
  │ ───────────── Auth{client_name, hmac, client_nonce, encryption} ────▶ │  依次校验：LAN 来源
  │                                             │  → IP 黑白名单 → 锁定 → 暂停 → 密码 → 加密协商 → 是否占用
  │                                             │  → 点击同意审批（等待期间 60 秒超时）
  │ ◀──────────── AuthResult{ok, info, encryption, permissions} ─────── │  失败返回 AuthFail
  │ ═════ 后续帧使用 ChaCha20-Poly1305 帧级加密（若协商启用） ═════ │
  │ ◀════ 持续推流 VideoFrame + Pong ══════════ │
  │ ════════ Input / Clipboard / Ping / Bye ══▶ │
```

- 密码本身不在网络上传输；每次连接 nonce 不同，重放旧的 `Auth` 帧无效。
- `client_nonce` 必须随机且非空，与 `nonce` 一起参与会话密钥派生，保证每次会话密钥独立。
- 密码模式：被控端区分「一次性密码」（6/8/10 位数字，成功建立会话后自动轮换）与「永久密码」（6-64 字符）；验证方式 `VerificationMethod` 为 `OneTime / Permanent / Both`。`Both` 时按实际命中的口令派生会话密钥。审批方式 `ApprovalMode` 为 `Password / Click / Both`；`Click/Both` 需要被控端操作者在本机界面接受，`Click` 模式客户端以空口令计算 HMAC 与派生会话密钥。`AuthResult.permissions` 告知主控端本次会话被授予的权限；旧报文缺省为全部允许。
- 失败原因 `AuthFail`：`BadPassword / Busy / Paused / NotLan / ProtocolMismatch / NotAllowed / ApprovalDenied / ApprovalTimeout / Internal`，主控端用 `zh_message()` 显示中文说明。
- IP 过滤：`restdesk_protocol::netfilter` 支持 IPv4/IPv6 单地址、CIDR、IPv4 通配符（`192.168.1.*`）；黑名单优先，白名单为空不限制，非法规则在校验/保存配置时丢弃或报错。

### 3.4 局域网地址判断

`restdesk_protocol::is_lan_ip` 允许：

- IPv4：`127.0.0.0/8`、`10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`、`169.254.0.0/16`
- IPv6：`::1`、`fe80::/10`、`fc00::/7`，以及 IPv4 映射地址按内嵌 IPv4 判断

其余地址（公网、组播、未指定地址、CGNAT `100.64.0.0/10` 等）在握手阶段被拒绝并返回 `NotLan`。该限制由**被控端**强制执行；主控端 `parse_target` 只校验 IPv4 格式与端口合法性（支持 `localhost` 供自检/测试使用），但在 GUI 提交连接前会经 `validate_target_not_self` 拒绝回环地址、未指定地址与本机任一网卡 IPv4（禁止本机连本机）；单播发现目标同样校验。

### 3.5 设备发现

- 单实例“单 socket 收发一体”：绑定 `0.0.0.0:21117/udp`（可由配置修改），同一端口既发公告又收公告；
- 每 2 秒向所有广播地址（各网卡子网广播 + `255.255.255.255`）发送 `Announce` protobuf 报文（字段：`magic="RESTDESK-LAN/1"`, `device_id`, `hostname`, `port`, `version`, `busy`, `paused`）；
- 收到其他实例的 `Announce` 后按设备码写入 `DeviceBook`（记录来源 IP，不含自己）；超过 6 秒未更新视为离线；
- 收到 `Query` 时立即向来源单播回复自己的 `Announce`；`DiscoveryHandle::query()` 用于「刷新」按钮，`add_target(addr)` 用于单播发现目标（跨网段或广播被拦截场景）；
- 收到 `toggle busy/paused` 等状态变化通过 `set_busy/set_paused` 实时反映到下一条公告；
- 报文为 protobuf 二进制（`DiscoveryPacket{announce=1, query=2}`），解析失败、端口越界或魔数不匹配直接丢弃。

## 4. 被控端（restdesk-host）

### 4.1 组成

- `HostService::start(HostConfig, Arc<dyn HostBackend>)` 绑定 TCP 监听（`control_port=0` 时由系统分配，便于测试），启动 accept 线程；
- 每个连接：先做握手（超时 6 秒）与鉴权，通过后 `SessionGuard` 占位（同一时间仅一个活动会话），随后调用 `handle_connection` 进入会话循环；
- `HostState`（`Arc` 共享）保存一次性密码、永久密码、fps/quality、暂停标志、验证/审批方式、默认权限、IP 规则、待审批请求、当前活动主控端、累计会话数、`AuthGuard`；当前会话权限以 `Arc<RwLock<Permissions>>` 实时共享，GUI 每帧读取以刷新「本机」页状态；
- `HostConfig::password` 表示永久密码（默认空）；一次性密码初始由 `HostService::start` 生成后交由 `HostState::set_one_time_password_len` 维护，长度只允许 6/8/10；
- 审批采用 `ApprovalWait`（token + 条件变量）实现：`begin_approval` 登记请求，`pending_approval` 供界面展示，`respond_approval` 提交接受/拒绝，60 秒超时返回 `ApprovalTimeout`；同一时间仅允许一个待审批请求。
- 会话中按权限拦截：键鼠输入直接丢弃；剪贴板文本/图片/文件忽略；文件上传/下载回复明确拒绝原因；隐私屏开启请求被忽略并回报未开启；音频采集线程在权限关闭或主控端关闭「声音」时暂停发送并释放采集器。被控端可在本机界面实时切换当前会话权限。

### 4.2 AuthGuard 限速

按来源 IP 记录失败时间戳：`AUTH_FAILURE_WINDOW = 120s` 内的失败次数达到 `MAX_AUTH_FAILURES = 5` 后锁定该 IP `AUTH_LOCK_DURATION = 60s`；成功认证清零。锁定中的连接不消耗密码校验，直接返回 `BadPassword`（避免通过不同错误暴露锁定状态）。

### 4.3 会话循环（session.rs）

单连接内三个职责在同一个连接线程 + 一个读线程中协作：

- **推流**：按 `fps` 节拍采集主屏 → 编码 → 发送 `VideoFrame`。会话协商出 H.264/HEVC 时使用 Media Foundation 硬件编码器，协商出 VP8/VP9 时使用 libvpx 软件编码器，协商出 AV1 时使用 libaom 软件编码器；回退路径用 `jpeg-encoder` 按当前 `quality` 编码 JPEG。软件编码器实时模式 CBR、关闭周期性关键帧、首帧与切换显示器强制关键帧、I420 与 RGB 按 BT.601 limited range 互转，主控端按帧头 codec 解码并回填 RGB。Windows 上采集源默认优先使用 DXGI 桌面复制（`windows_dxgi.rs`：按显示器矩形匹配 `DXGI_OUTPUT_DESC`，在该适配器上创建 D3D11 设备与 `IDXGIOutputDuplication`，每帧 `CopyResource` 到 CPU 可读暂存纹理后按 `RowPitch` 转换 BGRA→RGB24）；设置关闭「使用 DirectX 捕获屏幕」、初始化/采集失败、显示器旋转、输出非 BGRA8、输入桌面切换、`DXGI_ERROR_ACCESS_LOST` 或设备丢失时当前采集源自动降级为 GDI `BitBlt` 到 32 位 DIB。桌面静止无新帧时 DXGI 采集源复用缓存帧并真实拷贝到调用方缓冲（兼容多显示器共享 scratch），首次连续超时才回退 GDI。采集源在会话开始与切换显示器时依据 `HostState::screen_capture_options()`（来自配置 `dxgi_capture`，默认开启，可热更新）创建。若与上一帧内容哈希相同（`content_hash`：8 字节分块 FNV-1a，全部字节参与，仅分块以降低 1080p 帧开销）则跳过编码与发送并等待一个帧间隔，显著降低静态桌面下的 CPU 与带宽；内容变化时立即出帧，帧间隔扣除本帧处理耗时。
- **视频 QoS（`video_qos.rs`）**：对照 RustDesk `src/server/video_qos.rs` 移植。会话推流线程每秒发送 `TestDelay` 探针（携带最近延迟与当前码率），主控端读线程原样回显，被控端按“发送到收到回显”的耗时（含排在视频帧之后的队列延迟）调用 `user_network_delay`；探针超过 2 秒未回时每秒调用 `user_delay_response_elapsed` 按秒减半帧率（下限 5 fps 且不超过自定义上限）。`RttCalculator` 以 20 样本窗口维护路径基线 RTT（只缓慢上升）；帧率从 `INIT_FPS=15` 起按回包延迟加速/恢复/降帧，确认拥塞（连续三次坏回包或超时刹车）才降帧；码率比例 `ratio` 按 `BR_BEST=1.5 / BR_BALANCED=0.67 / BR_SPEED=0.5` 三档映射，确认拥塞时按延迟严重程度下调（0.95/0.9/0.85/0.8/0.7/0.5），每 3 秒按动态画面与延迟上调、每次最多约 +150 kbps，并受 `min_ratio`（高分辨率保留约 1 Mbps）与 3 秒冷却约束。主控端 `Quality` 消息经 `StreamControl` 同步到 QoS 的 `user_custom_fps` 与 `user_custom_quality`；编码器目标码率参照 RustDesk `codec.rs`/`hwcodec.rs` 计算：H.264/H.265 为 `base_bitrate × ratio`（低码率区间 H.264 使用 2 倍、H.265 使用 1.5 倍，高码率区间倍率逐渐回落），VP8/VP9/AV1 为 `base_bitrate × ratio`（与 RustDesk 软件编码路径一致）；创建时硬件编码器写入 `MF_MT_AVG_BITRATE` 并尝试经 `ICodecAPI::SetValue(CODECAPI_AVEncCommonMeanBitRate)` 设置，libvpx/libaom 写入初始码率与量化范围；运行中 QoS 比例变化时按当前分辨率与比例重新计算并调用编码器 `set_bitrate` 动态调整（硬件走 `ICodecAPI`，libvpx/libaom 走 `reconfigure`，驱动/编码器不支持时告警一次并保持初始码率，不中断编码）；JPEG 回退路径把 `ratio` 映射为 JPEG 质量系数 `base_quality × ratio / 目标档位比例`（只降不升、夹紧 10..95），按 JPEG 质量映射三档画质（≤60 流畅、≤82 均衡、>82 高清）；ABR 开关来自 `HostState::adaptive_bitrate()`（配置 `adaptive_bitrate` 默认 `true`，对之后打开的会话生效），关闭时比例保持用户设定值、帧率仍按延迟自适应。推流线程每秒在硬件编码器活跃时把编码器目标码率写入 `store_bitrate`（创建与比例变化时更新），JPEG 回退时以实际发送字节数估算码率写入，并以编码帧数驱动 `update_display_data` 的动态画面判定。
- **读线程**（当前连接线程）：持续读取主控端发来的 `Input / Clipboard / Ping / TestDelay / Quality / Privacy / FileOffer / FileChunk / FileDone / ClipboardFiles / AudioControl / SessionOption / Bye` 帧并分发：输入事件交给 `InputSink`（Windows `SendInput`），剪贴板写入 `ClipboardAccess`（文本调用 `set_text` 并记录为「最近同步内容」，`ClipboardFiles` 调用 `take_clipboard_files()` 后 `set_files` 写入 `CF_HDROP` 并清空「最近同步内容」，避免文件列表被当作文本回发），`Privacy` 调用当前会话的 `PrivacyShield::set_enabled` 并回发实际状态，文件相关帧交给 `FileReceiver`，`AudioControl` 更新主控端音频开关，`SessionOption` 更新会话选项目标值（目前为会话结束后锁定），`Ping` 回 `Pong`，`TestDelay` 回显并计算 QoS 延迟（`from_client=true` 的探针原样回显，`false` 的回显关闭未决探针并调用 `user_network_delay`），`Quality` 更新 `StreamControl`（夹紧 1..=60 fps、10..=95 质量、25..=100 缩放并由推流线程同步给 QoS），`Bye` 结束会话。
- **远程音频线程**：认证成功且 `backend.supports_audio()` 时启动 `restdesk-host-audio` 线程，持有 `Arc<dyn HostBackend>`、`Arc<HostState>`、写端、停止标志、当前会话权限句柄与主控端音频开关；每轮读取 `HostState::audio_input()`，变化时释放旧采集并按新输入设备重建后先发 `AudioFormat`；按 §4.7 独立采集、编码并发送。会话结束时与推流/剪贴板线程一起回收。
- **隐私屏与文件接收生命周期**：会话循环开始前由 `backend.create_privacy()` 创建遮罩、`FileReceiver::new(state.receive_dir())` 创建文件接收器；循环结束后统一调用 `privacy.set_enabled(false)` 并 `drop(privacy)` 撤下遮罩、`file_rx.abort()` 清理未完成的 `.part` 临时文件。`FileChunk` 写入失败时仅在「此前确实处于接收状态」才回发失败 `FileResult`，避免已中止后的残余块刷屏。
- **剪贴板线程**：每 300 ms 轮询被控端剪贴板 `sequence_number`，序列号变化且内容不同于「最近同步内容」时发送 `Clipboard` 给主控端（连接建立时以当前剪贴板内容为基准，避免一连上就推送旧内容）。
- 写端由 `Mutex` 保护，推流线程、剪贴板线程与读线程（Pong）共用；写失败或对端断开时记录原因并结束会话，`SessionGuard` 析构时释放占位。
- 超时：握手读超时 6 s；会话读超时（空闲超时）20 s，主控端每 2 s 的 `Ping` 会持续刷新；写超时 15 s。

### 4.4 JPEG 编码

`encode_jpeg(rgb-or-bgra buffer, width, height, quality)` 集中在 `restdesk-host::encode`，被被控端与 `restdesk-app` 的解码自检/测试共用同一套参数约定。

### 4.5 隐私屏（restdesk-platform::privacy）

- `PrivacyShield` trait：`set_enabled(bool)` / `is_enabled()` / `input_locked()`，以及模式能力 `set_options(enabled, &PrivacyOptions)`、`planned_magnifier_capture(PrivacyMode)`（开启前预判是否会走放大镜采集）与 `uses_magnifier_capture()`（当前是否依赖放大镜采集）；`create_privacy_shield()` 在 Windows 返回 `WindowsPrivacyShield`，非 Windows 返回 `Unsupported("隐私屏")`；`list_privacy_modes()` 返回 `Auto`、`ExcludeFromCapture`、`Magnifier`、`VirtualDisplay`。
- 实现方式（对照 RustDesk 的 Windows 隐私屏顺序）：独立线程注册窗口类 `RestDeskPrivacyOverlay`，创建 `WS_POPUP | WS_VISIBLE`、扩展样式 `WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` 的全屏黑色分层穿透窗口，`SetLayeredWindowAttributes(0, 255, LWA_ALPHA)`。
  - `Auto`（默认）：通过 `RtlGetVersion` 预判系统版本，Windows 10 2004（build 19041）及以上先走抓屏排除——每个遮罩窗口调用 `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)`，任一窗口失败则整体回滚并尝试放大镜降级；旧系统或抓屏排除失败时自动切换到 `Magnifier`；放大镜仍不可用（或失败）且系统为 Windows 10 2004+ 并已安装或随程序提供 `usbmmidd_v2` 驱动时，最后降级到虚拟显示隐私屏。
  - `ExcludeFromCapture`：强制抓屏排除，不支持时返回中文错误。
  - `Magnifier`：不设置窗口显示亲和性，改由 `crates/restdesk-platform/src/windows_mag.rs` 的放大镜采集源（独立工作线程创建 `Magnifier` 控件窗口，`MagSetImageScalingCallback` 取 32bpp RGBA 帧并转 RGB24，`MagSetWindowFilterList(MW_FILTERMODE_EXCLUDE)` 按窗口类与标题把全部 `RestDeskPrivacyOverlay` 遮罩窗口排除在采集结果之外；窗口重建后按最新 HWND 刷新过滤列表；`MagInitialize/MagUninitialize` 进程级引用计数）。
  - `VirtualDisplay`：由 `crates/restdesk-platform/src/virtual_display.rs` 管理 Amyuni `usbmmidd_v2` 驱动（可执行文件旁 `usbmmidd_v2/` 驱动包检测、`deviceinstaller64.exe` 自动安装、SetupAPI 枚举设备接口 GUID `{b5ffd75f-da40-4353-8ff8-b6daf6f1d8ca}` 并通过 `DeviceIoControl(2307084)` 插入/拔出、最多 4 块、期望数量丢失后的 `recover_virtual_displays()` 自动恢复）；进入虚拟显示隐私屏时如无活动虚拟屏先插入一块，枚举保存物理/虚拟显示模式，把虚拟屏可支持的最接近目标且不低于 1920x1080 的模式设为主屏并将物理显示器移到 `(10000,10000)` 且宽高置零，再 `ChangeDisplaySettingsExW(CDS_RESET)` 提交；退出时按快照恢复所有物理/虚拟显示器的模式与主屏标记、提交变更并拔出本会话插入的虚拟屏（`Drop` 兜底恢复）。该路线不创建遮罩窗口，桌面位于虚拟显示器上；被控端通过 `DisplayList` 热插拔刷新把采集源切到虚拟主屏，并支持可选键鼠锁定钩子。
  - 被控端在开启隐私屏前用 `planned_magnifier_capture` 先把 `ScreenSlot` 采集源切到放大镜（`ScreenCaptureOptions.magnifier_privacy=true`，经 `HostBackend::create_screen_for_with_options` / `create_all_screens_with_options` 透传到单屏与全部显示器合并视图），再创建遮罩，避免遮罩已出现但采集尚未切换时泄漏画面；关闭隐私屏、开启失败回滚、切换显示器、被控端本机 `Ctrl+P` 解除后，由读循环与推流线程（每 200 ms 对账 `uses_magnifier_capture()` 与 `ScreenSlot.magnifier`）以及隐私监视线程显式 `set_enabled(false)` 恢复普通 DXGI/GDI 采集与虚拟显示拓扑。`RecordingPrivacy` 以 `PrivacyMode::Magnifier` 模拟放大镜模式供回环集成测试断言采集源切换，并覆盖 `PrivacyMode::VirtualDisplay` 请求透传与锁定状态。
- 实测验证：普通置顶黑窗与仅 `WS_EX_LAYERED` 黑窗都会被 GDI 抓屏抓到；带 `WDA_EXCLUDEFROMCAPTURE` 的窗口被抓屏完全排除且叠加 `WS_EX_TRANSPARENT` 后本地鼠标可穿透；忽略测试 `真实放大镜采集一帧`、`真实放大镜采集排除隐私遮罩窗口` 已在本机交互式桌面通过，确认放大镜采集可抓到 RGBA 画面且遮罩窗口被过滤、不会返回整帧黑色。
- `show/hide` 幂等，`Drop` 时自动隐藏；窗口线程内处理 `WM_ERASEBKGND`（返回 1 防闪烁）、`WM_PAINT`（黑底 + 标题/副标题文字）、`WM_CLOSE`、`WM_DESTROY`（`PostQuitMessage`）。

### 4.6 文件接收（restdesk-host::file_rx）

- `FileReceiver{dir, incoming: Option<Incoming>, clipboard_pending: Vec<PathBuf>, last_finished: Option<String>}`：
  - `offer(id, name, size, to_clipboard)`：`sanitize_file_name` 清理文件名（去路径分隔符、替换非法字符与控制字符、去末尾点与空格、Windows 保留设备名后加 `_`、截断至 120 字符）；`unique_path` 生成不冲突的保存路径（`名称 (1).ext`）；若已有未完成文件或 `id` 重复则拒绝；创建 `<最终路径>.part` 临时文件并记录。
  - `write_chunk(id, data)`：校验当前正在接收的 `id` 与累计大小不超过 `size`（防止被控端磁盘被恶意写爆），顺序写入 `.part`。
  - `finish(id)`：校验已写字节数等于声明大小，`rename` 为最终路径，记录 `last_finished`，若 `to_clipboard` 则加入 `clipboard_pending` 并在下一个 `ClipboardFiles` 时由 `take_clipboard_files()` 一次性取出。
  - `abort()` / `Drop`：删除未完成的 `.part` 文件；任何失败（超限、写入错误）都会中止并清理，由调用方回发失败 `FileResult`。
- `HostState::record_received_file(path)` 记录最近一次成功接收的文件路径供「本机」页展示。

### 4.7 远程音频（`restdesk-host::audio`、`restdesk-platform::audio/windows_audio`）

参照 RustDesk 的 `audio_service`（Windows 默认用 cpal 对默认输出设备调用 `build_input_stream` 开启 WASAPI 环回）与 `audio-input` 选项实现：`audio-input` 为空时采集系统声音环回，非空时按设备名精确匹配音频输入设备（麦克风等），未匹配时记录告警并回退默认输入设备：

- **平台抽象**：`AudioCapture`（`format()` / `recv_timeout(Duration)`，按 10 ms 一块返回交错 PCM 采样）、`AudioSink`（`format()` / `write()` / `clear()` / `buffered_samples()`）、`SyntheticAudioCapture`（测试用 440 Hz 正弦、48 kHz 立体声）、`MemoryAudioSink`。Windows 实现 `windows_audio.rs`：`list_audio_input_devices()` 枚举输入设备名称（过滤空名、去重保序）；`create_audio_capture_for(input)` 空名称走默认输出设备 + `default_output_config` 的 WASAPI 环回，非空名称在 `input_devices()` 中按名称匹配后使用 `default_input_config`，两者共用 `create_capture_from_supported` 的采样格式匹配与采集队列；环回/输入流支持 F32/F64/I16/U16/I32/U32/I8/U8/I64/U64 采样格式，采集队列上限 200 块；播放用默认输出流，内部 `VecDeque` 缓冲上限 3000 ms。非 Windows 返回 `Unsupported`。
- **格式映射**：与 RustDesk 一致，`select_opus_sample_rate` 按采集采样率映射为 `<12000→8000、<16000→12000、<24000→16000、<48000→24000、≥48000→48000`（44.1 kHz 映射为 24 kHz）；声道 `>1` 映射为立体声，否则单声道。`SUPPORTED_AUDIO_SAMPLE_RATES = [8000, 12000, 16000, 24000, 48000]`，`AudioFormatMsg::is_supported()` 校验采样率与 1/2 声道。
- **编码与分帧**：`AudioEncoder` 用 `opus-pure` 的 `OpusEncoder`（`RestrictedLowDelay`，默认 64 kbps），把采集数据经 `rechannel`（1↔2 声道，多声道偶/奇下混）与 `AudioResampler`（照搬 RustDesk `src/audio_resampler.rs` 的流式线性插值实现，跨块保留插值余量并保持块边界连续）转换后攒成 10 ms 帧（每秒 100 包）编码；单包不超过 16 KiB。编码前先下发 `AudioFormat`。
- **静音门限**：连续约 800 个全零包（约 8 秒）后暂停编码，检测到非零立即恢复并重发 `AudioFormat`，降低静音时带宽。
- **线程与开关**：`audio_loop` 每 50 ms 轮询，每轮读取 `HostState::audio_input()`，若运行中的采集器输入设备名与当前配置不一致则释放采集器并按新设备重建（对应 RustDesk 修改音频输入后重启音频服务的效果），重建后先发 `AudioFormat`；仅当 `permissions[PermissionKind::Audio] && controller_audio_on` 时采集，暂停时释放采集器，恢复时重建并先发 `AudioFormat`。`apply_audio_control` 解析 `AudioControlMsg{enabled}` 更新开关。采集不可用时每 2 秒重试并每 30 秒限频记录日志，不影响视频会话；发送失败退出线程。`HostBackend` 默认 `supports_audio() = false`、`create_audio_capture()` 返回 `Unsupported("系统音频采集")`、`create_audio_capture_for()` 默认委托 `create_audio_capture()`、`create_voice_audio_capture()` 默认调用 `restdesk_platform::create_default_audio_input_capture()`，`SystemBackend` 转发真实实现，`TestBackend` 通过 `with_audio()` 注入合成采集并用 `audio_inputs()` 记录每次请求的设备名（语音通话记录为 `<voice>`），`ServiceBackend` 显式转发到 `SystemBackend`。
- **语音通话（Voice Call）**：参照 RustDesk，协议新增 `VoiceCallRequest=40` 与 `VoiceCallResponse=41`。主控端工具条「语音通话」调用 `ClientSession::start_voice_call()` 发送 `VoiceCallRequest{is_connect:true, req_timestamp}`；被控端读线程登记 `HostState::begin_voice_call(req_timestamp)`，本机页显示接听/拒绝卡片，应答线程轮询 `take_voice_call_decision()` 回发 `VoiceCallResponseMsg{accepted, req_timestamp, ack_timestamp}`；接受后 `HostState::is_voice_call_active()` 为真，`audio_loop` 释放原音频源并改用 `HostBackend::create_voice_audio_capture()` 采集默认麦克风，通过同一会话的 `AudioFormat/AudioFrame` 发给主控端，同时被控端读线程把主控端发来的 `AudioFormat/AudioFrame` 交给 `restdesk_platform::AudioPlayer` 播放；主控端收到 `VoiceCallResponse{accepted:true}` 后启动共享 `VoiceCaptureHandle` 采集默认麦克风双向发送并播放被控端音频；任一端挂断发送 `VoiceCallRequest{is_connect:false}` 并停止本地麦克风，被控端 `stop_voice_call()` 退出通话状态、恢复原音频输入源。共享 Opus 编码/解码/播放与语音采集实现集中在 `restdesk-platform::audio_codec`，供被控端与主控端复用。

### 4.8 切换控制端（`restdesk-host::switch`、`session.rs`）

参照 RustDesk 的 Switch Sides 机制，按无中转服务器的局域网场景裁剪：

- **一次性 UUID**：`restdesk_protocol::generate_switch_uuid()` 生成 32 位小写十六进制 UUID，`SWITCH_UUID_TTL = 10s`。被控端 `HostState::switch`（`SwitchRegistry`）保存单条期望（对端设备码 + UUID + 过期时间）与单条待回连任务；`register_switch_expect(peer_device_id, uuid)` 登记期望，`consume_switch_expect(peer_device_id, uuid)` 一次性消费并校验对端设备码。
- **被控端发起切换**：会话读线程收到 `FrameKind::SwitchSides` 后解析 `SwitchSidesMsg{uuid, control_port}`，校验合法后以 `SocketAddr::new(peer.ip(), control_port)` 调用 `state.set_switch_outbound(SwitchOutboundRequest{uuid, target_addr, peer_device_id, peer_name})`，以「切换控制端」原因结束当前会话；`SwitchBack` 帧仅允许 `from_switch` 会话的专属写线程发送（`HostState::send_switch_back`，否则返回错误），发送后由客户端一次性消费。
- **免密回连认证**：`AuthRequest` 新增可选 `switch_uuid` 字段。收到非空 `switch_uuid` 时，被控端先校验 UUID 格式并 `consume_switch_expect(req.client_device_id, uuid)`，失败返回 `AuthFail::SwitchRejected`；通过后跳过限速锁定、暂停、密码校验、2FA 与点击审批，仍执行 IP 黑白名单、加密协商（含 `client_nonce` 要求）与单会话互斥。`session_secret` 改用该一次性 UUID 参与挑战-响应校验与本次会话密钥派生，会话标记 `ActiveClient::from_switch = true`。
- **主控端发回连**：`ConnectOptions.switch_uuid` 非空时校验 UUID 格式，以 UUID 作为登录口令构造 `AuthRequest`（不延长审批等待超时），不发送点击审批等待；`ClientSession::send_switch_sides(uuid, control_port)` 发送 `SwitchSides` 帧；`ClientSession::is_switch_back_allowed()` 初始仅对切换会话为真，读线程收到 `SwitchBack` 时一次性 `swap(false)` 后发出 `ClientEvent::SwitchBack`，重复帧忽略。
- **桌面端编排**：主控端「操作」→「切换控制端…」确认后，`app/connect.rs::request_switch_sides_for` 在本机被控端登记期望、发送 `SwitchSides` 并关闭对应会话标签（其它会话标签不受影响）；被控端快照 `pending_switch`（来自 `take_switch_outbound()` 一次性取出，服务模式经 `HostCommand::RegisterSwitchExpect`/`SendSwitchBack` 与 `HostSnapshot.pending_switch` 透传）由 `app/host_link.rs::start_switch_connect` 启动后台线程反向连接原主控端并自动打开新的会话标签。某个标签收到 `ClientEvent::SwitchBack` 时仅对该标签自动再次发起切换；两个方向的回连都依赖本机被控端处于运行状态。

### 4.9 远程终端（`restdesk-protocol`、`restdesk-platform::terminal/terminal_helper`、`session.rs`）

参照 RustDesk `src/server/terminal_service.rs`、`terminal_helper.rs` 实现：

- **连接与权限隔离**：`AuthRequest.conn_type=Terminal` 认证时校验 `Permissions.terminal`（否则返回 `AuthFail::TerminalNotAllowed`）；终端会话仅保留 `terminal` 权限（键鼠/剪贴板/音频/录制/文件全部置 false），不创建屏幕或摄像头采集、不启动推流与音频管线，只接受 `Ping/Bye/TerminalAction` 帧。
- **平台会话**：`restdesk-platform::terminal` 沿用 RustDesk `OutputBuffer`、UTF-8 跨块累加器与 `get_default_shell`/`utf8_shell_args`，优先 `portable-pty` ConPTY，失败时回退标准管道 shell；`TerminalManager` 负责打开/输入/尺寸/关闭与 10 ms 输出泵，输出超过 512 字节 zlib 压缩，解压上限 1 MiB。
- **持久终端服务**：进程级 `TERMINAL_SERVICES` 注册表按 `service_id` 保留 PTY/shell（最多 100 个，非持久或空持久服务分别 1 小时/2 小时空闲清理）；`AuthRequest.terminal_service_id` 复用已有服务，首次打开/断线恢复时若 `needs_session_sync` 为真则恢复最小 ID 的会话并标记 `replay_terminal_output`，重放最近 8 KiB 输出（`prepare_reconnect`），客户端读线程把 `TerminalOpened.service_id` 写回 `ClientSession::terminal_service_id()`。关闭权限时 `release_terminal_service` 立即销毁；会话结束按 `terminal_persistent` 决定 `finish_terminal_service` 保留或清理，并主动向主控端推送 `TerminalResponse::Error`。
- **Windows 登录用户 helper**：后台服务 worker 以 SYSTEM 运行在活动会话时，`WTSQueryUserToken + DuplicateTokenEx` 取得登录用户主令牌，创建仅 SYSTEM 与该用户可访问的受限 DACL 命名管道（SDDL `D:P(A;;GA;;;SY)(A;;GA;;;<用户SID>)`），经 `CreateProcessAsUserW` 以 `CREATE_NO_WINDOW` 拉起 `RustDeskLocal.exe --terminal-helper <输入管道> <输出管道> <rows> <cols> <terminal_id>`；helper 用 5 字节帧头（1 字节类型 + 4 字节小端长度）接收 `DATA(1)`/`RESIZE(2)`，输出直接写原始字节流，优先 ConPTY、失败回退管道 shell。普通桌面进程无法取得 SYSTEM 用户令牌时直接在当前进程创建本地终端，与 RustDesk `user_token.is_none()` 分支一致。父进程关闭会话时 `TerminateProcess` 结束 helper；helper 内 shell 退出后最多等待输出泵 300 ms 即退出，避免子进程继承句柄造成阻塞。
- **主控端与桌面端**：`ClientSession` 提供 `ClientEvent::Terminal` 事件与 `send_terminal_open/data/resize/close`；桌面端 `SessionView` 在 `ConnType::Terminal` 分支显示独立多标签终端界面（`ui/session_view/terminal.rs`：`vt100 0.18` 解析、ANSI 256 色/样式/光标渲染、完整按键映射、尺寸变化同步、权限收回提示；参照 RustDesk 终端标签支持「+ 新建终端」、标签切换与关闭、按终端编号隔离屏幕/输入/焦点、打开前输入暂存并在 `Opened` 后发送、`Closed` 自动关闭标签、持久模式下关闭最后一个标签保留远端会话，并消费 `persistent_sessions` 自动为其余会话建标签并发送原编号恢复），连接对话框提供「远程终端」与默认开启的「断线后保留终端会话」，并新增 `AppConfig.terminal_services`（地址 → service_id）在会话期间自动保存，重连同一地址时自动携带上次编号恢复原 shell。服务模式 IPC `ActiveClientView.terminal` 与 `PermissionIpc::Terminal` 透传终端活动状态与权限实时开关。

## 5. 主控端（restdesk-client）

- `ClientSession::connect(ConnectOptions)`：TCP 连接（默认超时 5 秒）→ 读 `Challenge` → 计算 HMAC 发送 `Auth` → 读 `AuthResult`；失败映射为 `ConnectError::{Io, Timeout, Auth, Protocol}`，`zh_message()` 输出面向用户的中文提示；
- 连接成功后拆分读写端：调用线程持有写端（`send_input/send_clipboard/send_quality/send_privacy/send_files` 加锁写帧），后台线程 `reader_loop` 读帧并通过 `mpsc::channel` 发出 `ClientEvent`；
- `ClientEvent::{Frame(OwnedVideoFrame), Clipboard(String), Latency(u32), Privacy(bool), PrivacyState(PrivacyState), FileTransfer(FileTransferUpdate), AudioFormat{sample_rate, channels}, AudioFrame(Vec<u8>), VoiceCallResponse{accepted, req_timestamp}, VoiceCallEnded, Disconnected(String)}`（另有文本聊天、显示器、端口转发、系统动作等事件）；
- **远程音频与语音通话**：reader_loop 收到 `AudioFormat` 校验 `is_supported()` 后转发事件，收到 `AudioFrame` 忽略空包或超过 `MAX_AUDIO_FRAME_DATA` 的包，否则转发；接收端关闭时退出。`send_audio_control(enabled)` 发送 `AudioControl{enabled}`。`AudioPlayback::set_format` 按格式创建 `opus-pure` `OpusDecoder`，按本机输出设备格式准备 `AudioResampler` 与 `rechannel`；`handle_frame` 解码后重采样/声道转换并写入 `AudioSink`，非法包限频记录日志且不崩溃，格式切换时清空旧缓冲；打不开输出设备时只告警并静默降级。`AudioPlayer` 在独立线程（`restdesk-audio-playback`）处理 `Format/Frame/Clear/Stop` 命令，Drop 时停止线程，不阻塞 GUI/读线程；实现位于 `restdesk-platform::audio_codec` 并被主控端/被控端共用。`start_voice_call()` 发送语音通话请求，收到 `VoiceCallResponse` 后接受则调用共享 `VoiceCaptureHandle` 采集默认麦克风发送 `AudioFormat/AudioFrame` 并发送 `ClientEvent::VoiceCallResponse`，拒绝或收到挂断时停止麦克风并发送 `VoiceCallEnded`；`stop_voice_call()` 停止本机采集并发送挂断请求。
- **每显示器独立窗口**：参照 RustDesk 的“在独立窗口中显示每个显示器”实现；被控端每个连接仍为单会话模型，同一会话的独立窗口共享同一合并采集流（不是多个并发远端连接），因此各窗口看到的是同一时刻的合并画面裁剪，录制/截图内容仍来自整幅合并画面；关闭全部独立窗口或禁用选项会切回主显示器。多会话标签下每个会话的独立显示器窗口以 `instance_id` 区分视口并可同时显示（即使对应标签处于后台），销毁标签时统一关闭。独立窗口的鼠标、键盘状态、F11/Esc 全屏与点击聚焦已通过纯函数与事件流代码覆盖，但尚未在双显示器真机上进行独立窗口 GUI 与非 100% 缩放传输的端到端人工走查。

- **切换控制端**：`ConnectOptions.switch_uuid` 非空即免密回连模式，登录口令与挑战响应用该 UUID；`send_switch_sides(uuid, port)` 发送 `SwitchSides`；`ClientEvent::SwitchBack` 表示对端请求切回，`is_switch_back_allowed()` 对切换会话初始为 `true`，收到一帧 `SwitchBack` 后置 `false`。
- **会话录制（`restdesk-recording`，主控端 `recording.rs` 重导出）**：参照 RustDesk 在视频处理流程用 `Recorder` 保存编码帧的做法，本项目把 JPEG 帧封装为 MJPEG AVI。公共 crate 提供 `RecorderSwitch`、`MjpegAviWriter`、`RecordingSummary` 与 `RecordingDirection::{Outgoing, Incoming}`：`Outgoing` 生成 `outgoing_<设备码>_...`（主控端录制远端画面），`Incoming` 生成 `incoming_<设备码>_...`（被控端自动录制传入会话）。`ClientSession::start_recording()` 校验认证下发的 `Permissions.recording` 后在 `<用户目录>/Videos/RustDeskLocal` 启动后台录制线程（桌面端通过 `SessionView::new(..., recording_dir)` 传入配置解析后的目录并调用 `start_recording_in`，测试亦可用 `start_recording_in(dir)` 指定目录）；读线程对每帧先调用 `RecorderSwitch::write_frame` 投递到通道再交给界面，不阻塞收包。`MjpegAviWriter` 按 RIFF/AVI 写出 `hdrl(avih + strl(strh MJPG + strf BITMAPINFOHEADER))` 与 `movi(00dc 块)`，`finish` 时补齐 `idx1` 索引（偏移相对 `movi` 四字符码，首块偏移 4）、回填 RIFF/LIST 大小、总帧数、最大帧长，并按帧时间戳跨度计算平均帧间隔（`avih.dwMicroSecPerFrame`、`strh.dwScale/dwRate`）。文件名遵循 RustDesk 的 `<outgoing|incoming>_<设备码>_<本地时间戳>_display<序号>_mjpeg.avi`（全部显示器为 `display_all`，非法字符替换为 `_`，同毫秒冲突追加 `_2` 等序号）。每次打开文件在首帧到达时才创建，未收到画面即停止不产生空文件；参照 RustDesk `record.rs` 的 `MIN_SECS = 1`（公开常量 `MIN_RECORDING_SECS`），写入器从首帧创建时刻计时，收尾时不足 1 秒的录像文件（含快速切换显示器/分辨率产生的短分段）会被删除且不加入 `RecordingSummary.files`，界面提示「录像不足 1 秒，未保存」；切换显示器（含 `Display` 事件）、分辨率变化、时间戳回退（对应 RustDesk `check_pts`）或达到 AVI 4 GiB 上限时自动收尾当前文件并另起一个；非法 JPEG 帧与写入错误记入 `RecordingSummary.errors` 并跳过，不中断后续帧；停止录制、`close()`、断线或会话对象析构都会等待后台线程收尾，日志记录保存路径。桌面端设置页「录制」的「自动录制传出会话」（配置 `auto_record_outgoing`，默认关闭）在连接成功创建会话视图后调用 `SessionView::auto_start_recording()`，仅当认证下发的 `Permissions.recording` 为真时自动开始录制，与 RustDesk 传出会话自动录制受录制权限约束的行为一致。
- **被控端自动录制传入会话（`restdesk-host::session` + `restdesk-recording`）**：对应 RustDesk 服务端 `allow-auto-record-incoming`。`HostConfig.auto_record_incoming`（默认关闭）与 `HostConfig.recording_dir` 经 `HostService::start` 写入 `HostState`，设置页「自动录制传入会话」保存后经 `apply_live_settings` 热更新，对之后打开的会话生效。会话认证完成后若开关为真，被控端按 `state.recording_dir()` 与自身 `state.device_id` 启动 `RecorderSwitch::start(..., RecordingDirection::Incoming)`；推流线程在画面变化并编码出 JPEG 后、发送 `VideoFrame` 前调用 `write_frame_data(ts_ms, enc_w, enc_h, slot_display, &jpeg)` 落盘，`ScreenSlot.display_index` 随单屏/全部显示器切换同步更新；会话收尾在推流线程 join 后调用 `stop()` 写出索引并记录保存文件数与错误。该录制由被控端本机设置决定，不依赖主控端 `Permissions.recording`。本地模式目录取 `AppConfig.recording_dir` 解析后的目录（空值回退 `Videos\RustDeskLocal`，对应 RustDesk `video-save-directory`），保存设置时经 `HostState::set_recording_dir` 热更新，对之后打开的会话生效；后台服务 worker 读取配置 `service_recording_dir` 经 `AppConfig::service_recording_directory()` 解析（对应 RustDesk `windows-service-video-save-directory`：裁剪首尾空白后仅接受绝对路径，空值或非法路径回退 `service_recording_dir()` 即 `%ProgramData%\RustDeskLocal\recording`），不被桌面端用户目录设置覆盖。设置页「录制」参照 RustDesk `desktop_setting_page.dart::record()`：安装服务时展示「传入：」服务目录与「传出：」用户目录，未安装时展示「目录：」用户路径；存在的目录以链接展示，点击经 `system_integration::open_folder` 打开资源管理器；用户目录与（安装服务时的）服务目录均提供「更改」按钮，经公共辅助 `file_dialog::pick_directory(title, initial_dir)` 选择目录后立即保存（`set_recording_dir_now` 写入配置、更新内存配置并热更新本地被控端 `HostState`；`set_service_recording_dir_now` 写入共享配置并调用 `host_reload_config` 使 worker 重新加载配置、热更新 `HostState::set_recording_dir`），对之后打开的会话生效。
- **心跳**：`PING_INTERVAL = 2s` 未收到任何数据即发送 `Ping`，收到 `Pong` 计算 RTT 并发 `Latency`；`HEARTBEAT_TIMEOUT = 12s` 未收到被控端任何数据（帧/Pong/剪贴板/文件回复）判定断线并发 `Disconnected`；
- **隐私屏**：`send_privacy(enabled)` 发送 `Privacy` 帧；reader 线程收到被控端回发的 `Privacy` 后发出 `ClientEvent::Privacy(actual)`。
- **文件发送**：
  - `send_files(&self, paths, to_clipboard) -> Result<Vec<u32>, String>`：先校验全部路径存在且为普通文件（任何一项不合法整批拒绝，不启动线程）；为每个文件登记 `next_file_id`（从 1 开始）与回复等待通道 `file_waiters: HashMap<u32, Sender<FileReply>>`；启动 `restdesk-client-file` 后台线程运行 `file_send_loop`，立即返回传输编号列表。
  - `send_one_file`：发 `FileOffer`（进度 0）→ 等待 `FileAccept`（30 s 超时）→ 按 `FILE_CHUNK_SIZE = 64 KiB` 分块发 `FileChunk`（每 `FILE_PROGRESS_STEP = 256 KiB` 上报一次 `FileTransferUpdate::progress`）→ 发 `FileDone` → 等待 `FileResult`（120 s 超时）→ 发出成功/失败事件。`FileReply::{Accept, Result}` 由 reader_loop 收到 `FileAccept/FileResult` 后经 `dispatch_file_reply` 分发到对应等待通道。
  - `file_send_loop` 顺序发送所有文件；全部成功且 `to_clipboard = true` 时发送空负载 `ClipboardFiles` 帧，被控端把文件列表写入其剪贴板。`close()` 清空等待表，发送线程在等待回复超时或通道关闭后自然退出。
- `close()` 幂等，发送 `Bye` 并停止读线程。

## 6. 桌面程序（restdesk-app）

### 6.1 模块划分

| 模块 | 职责 |
| --- | --- |
| `main.rs` | 命令行解析（`Cli::{Gui, Service, ServiceWorker, InstallService, UninstallService, ServiceStatus, SelfTest, ExportDiagnostics, Version, Help, Error}`）、`--terminal-helper` 终端 helper 入口（不启动 GUI，由服务 worker 以登录用户令牌拉起）、DPI 感知、日志初始化、`eframe::run_native` 启动 1120×760（最小 960×640）窗口；发布版通过 `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` 使用 GUI 子系统不弹控制台，`attach_parent_console()` 在命令行启动时附加父控制台并绑定 `CONOUT$/CONIN$` 标准句柄，自检报告同时写入 `<输出目录>\selftest-report.txt` |
| `config.rs` | `AppConfig{device_id, control_port, discovery_port, discovery_enabled, fixed_password_protected, one_time_password_len, verification_method, approval_mode, host_permissions, ip_whitelist, ip_blacklist, fps, quality, dxgi_capture, adaptive_bitrate, audio_input, auto_record_outgoing, auto_record_incoming, ...}`，`%APPDATA%\restdesk-local\config.json` 读写、字段修复（`sanitize`）与首次生成；永久密码经 `infra/secret.rs` 使用同目录同名 `config.key` 经 ChaCha20-Poly1305 加密为 `aeadv1:<nonce_hex>:<ciphertext_hex>`，仅接受该跨平台密文格式，非密文或无法解密时清空字段并告警；缺少 `discovery_enabled` 时为 `true`，缺少 `dxgi_capture` 或 `adaptive_bitrate` 时为 `true`，缺少 `audio_input` 时为空（系统声音环回），缺少 `auto_record_outgoing`/`auto_record_incoming` 时为 `false`，缺少权限字段时默认全部允许；`audio_input` 保留原样不裁剪（需与系统设备名精确匹配），超长（>256 字符）时清空；`resolve_config_target` 决定本地/服务模式配置路径与作用域；`terminal_services` 保存主控端按被控端地址映射的远程终端持久服务编号（断线重连恢复 shell）；`keyboard_shortcuts` 为远程会话快捷键配置（`enabled` / `pass_through` / 可选 `bindings`，损坏时仅该字段回退默认值，不影响其余配置） |
| `shortcuts.rs` | 远程会话键盘快捷键纯逻辑：`ShortcutConfig`（`bindings` 缺失表示首次启用时播种默认绑定，显式空数组表示用户清空后不再播种）、23 个本项目已实现动作的 id/中文名与分组、RustDesk 一致的默认 `Ctrl+Alt+Shift` 绑定（Del/Enter/←/→/P/M/S/C）、egui 物理键到 RustDesk 风格键名映射、修饰键规范化、组合键格式化、冲突查询/替换/清除/恢复默认，以及匹配规则（需启用且未透传、非空修饰键、键名与修饰键集合完全一致；未知动作 id 的绑定同样命中并由会话层吞掉按键） |
| `infra/secret.rs` | 跨平台 ChaCha20-Poly1305 加密永久密码、TOTP 密钥与受信任设备令牌，密钥保存在与配置文件同目录同名的 `.key` 文件（如 `config.json` 对应 `config.key`），密文格式 `aeadv1:<nonce_hex>:<ciphertext_hex>`；不依赖任何平台加密 API，仅接受 `aeadv1:` 密文；密钥文件缺失、损坏或密文被篡改时解密返回失败，配置加载清空对应字段并记录告警；Windows 下依赖配置目录 ACL 保护密钥文件，Unix 下密钥文件权限设为 `0600` |
| `infra/service/` | 后台服务与本地 IPC：`win.rs`（SCM 安装/卸载/状态、活动会话 worker 拉起、命名管道、`SendSAS`、远程锁定/重启）、`daemon.rs`（LocalSystem 服务主循环与 worker 看护）、`worker.rs`（活动会话 SYSTEM worker 被控端与发现、`HostCommand` 处理含 `RespondVoiceCall`/`RegisterSwitchExpect`/`SendSwitchBack`，`ServiceBackend` 将 `supports_audio`/`create_audio_capture`/`create_audio_capture_for` 转发到 `SystemBackend`，并将带 `ScreenCaptureOptions` 的采集源创建转发到 `SystemBackend`）、`client.rs`（桌面端短连接管道客户端，`PermissionKind::{Audio,Recording}` 映射 `PermissionIpc::{Audio,Recording}`，提供 `respond_voice_call`/`register_switch_expect`/`send_switch_back`）、`ipc.rs`（长度前缀 JSON 帧、命令/回复、`HostSnapshot` 含 `ActiveClientView.from_switch`、`pending_voice_call`、`voice_call_active` 与一次性 `pending_switch`）、`mod.rs`（统一快照构建、配置热更新——含 `auto_record_incoming`、`local_recording_dir(cfg)` 按配置解析用户录像目录——与公共服务函数）、`file_dialog.rs`（`pick_directory(title, initial_dir)` 供发送文件夹与录像目录共用，`system_integration::open_folder` 打开目录） |
| `app/host_link.rs` | 本地/服务模式统一被控端访问层：快照刷新（服务模式 IPC `poll` / 本地模式内存构建）、聊天/受信任设备/待回连切换一次性事件消费（`pending_switch` 启动后台反向回连并自动打开会话）、服务安装/卸载提权编排与模式切换、被控端命令（刷新密码/暂停/审批/权限/聊天/重载配置/发现刷新与添加目标/登记切换期望/切回控制端） |
| `app/connect.rs` | 连接流程与切换控制端编排：`request_switch_sides_for` 登记一次性 UUID、发送 `SwitchSides` 并按会话标签关闭对应远程会话；`poll_switch_connect` 消费反向回连结果并追加新会话标签；连接成功及反向回连两条路径都按新会话标签创建视图，并在配置开启 `auto_record_outgoing` 且授予录制权限时调用 `SessionView::auto_start_recording()` 自动开始本地录制 |
| `app/tabs.rs` | 多会话标签页状态与界面：`SessionTab`（唯一 id + `SessionView`）、标签标题生成 `tab_label`（设备码为主、`@hostname` 追加，参照 RustDesk）、过长截断 `truncate_tab_label`、关闭活动标签后焦点转移 `active_after_close`（优先右侧再左侧，关闭非活动标签保持不变，清空回主页）；标签栏绘制（主页 / 各会话标签 + `×` / `+` 新建连接）、新建/切换/关闭标签与会话实例销毁编排（销毁前释放键鼠并退出全屏） |
| `infra/logger.rs` | 自实现 `log::Log` 的文件日志器：UTC 时间戳、模块路径、2 MiB 轮转、最多 2 份历史备份 |
| `infra/diagnostics.rs` | 脱敏诊断包：`export_diagnostics_zip` 收集脱敏配置摘要（功能开关、枚举与计数，不含密码/密钥/路径/IP 规则/设备列表）、`summary.json`、每目录最多 3 个脱敏 `.log`/`.log.N` 文件与 `manifest.json`，用自实现 STORE ZIP 写入（UTF-8 文件名、CRC32）；`sanitize_log_text` 替换设备码、主机名、`C:\Users\<名>`/`/Users/<名>` 用户名、IPv4 与方括号 IPv6 |
| `session/manager.rs` | `DecodedFrame`、`decode_jpeg_frame`、`FramePipeline`：有界通道（容量 2）+ 独立解码线程，解码「最新帧覆盖旧帧」语义，解码完成请求重绘 |
| `infra/keymap_egui.rs` | egui 按键/鼠标按键 → 协议 `KeyCode` / `MouseButton` 映射 |
| `infra/file_dialog.rs` | Windows 多选文件对话框 `pick_files()`（`GetOpenFileNameW` + `OFN_ALLOWMULTISELECT|OFN_EXPLORER|OFN_FILEMUSTEXIST|OFN_PATHMUSTEXIST|OFN_NOCHANGEDIR|OFN_HIDEREADONLY`，32K 宽字符缓冲）；解析逻辑为纯函数 `parse_open_file_buffer`，非 Windows 返回空；另提供 `pick_save_png` / `pick_save_zip` 另存为对话框与扩展名规范化函数 |
| `selftest.rs` | 自检：`SystemBackend` + 端口 0 的 `HostService` + `127.0.0.1` 回环 `ClientSession`，收帧解码并保存前 3 帧，不注入输入、不发剪贴板 |
| `ui/theme.rs` | 深色主题配色、中文字体加载（msyh/simhei/simsun/Noto/文泉驿/PingFang 依次探测，找不到时仍可运行）、卡片/按钮等公共样式函数 |
| `ui/session_view/mod.rs` | 会话视图结构（含唯一 `instance_id`、模态窗口输入屏蔽 `input_blocked`、连接时快照的 `ShortcutConfig`、已触发快捷键物理键集合与修饰键抑制标记）、坐标映射/签名/显示器标签等辅助函数、画质预设、统计、核心轮询 `poll(ctx, active)`（所有标签持续消费画面/音频/聊天等事件，仅活动标签参与本机剪贴板双向同步与写入；含音频格式/音频帧/`VoiceCallResponse`/`VoiceCallEnded`/`SwitchBack` 事件接入与断开时停止播放器）、离开活动标签时释放输入与全屏 `deactivate_ui`、远程音频开关 `toggle_audio`、语音通话开关 `toggle_voice_call` 与会话录制开关 `toggle_recording`（使用创建时传入的配置录像目录）、自动开始录制 `auto_start_recording`；`SessionAction::SwitchSides` 交由主应用编排切换控制端；画面渲染、文件管理器、文件传输、剪贴板同步与聊天/端口转发等按职责拆分为同目录子模块 |
| `ui/session_view/shortcuts.rs` | 远程会话快捷键动作执行：命中后记录已触发物理键、释放远端按键/鼠标/修饰键并抑制组合键修饰状态残留，再按动作分发到系统动作、切换控制端/重启确认、录制、截图、显示器循环切换、光标/静音/会话结束后锁定、画质预设、键盘模式、只读、聊天/语音通话与全屏；`next_display_index` 纯函数负责在真实显示器间循环并跳过“全部显示器” |
| `ui/session_view/view.rs` | 远程会话界面渲染 `show`：画面、工具栏（第一行「录制」按钮：录制中红色显示并切换为停止，未获录制权限时置灰并给出悬浮提示；第二行「声音」开关同理）、输入转发、修饰键与只读/隐私屏等交互；按需拦截已绑定快捷键（无画面焦点也响应，吞掉其重复/抬起与同帧文本事件），并绘制远端光标叠加层与“显示远端光标/显示我的光标”开关（后者经 `send_show_my_cursor` 发送会话选项，由被控端白板覆盖层显示） |
| `ui/session_view/file_manager.rs`、`file_manager_ui.rs` | 远程文件管理器状态操作（列目录、新建/删除/重命名、上传下载）与本地/远端双栏窗口 |
| `ui/session_view/file_transfer.rs`、`clipboard.rs`、`controls.rs` | 文件发送/下载与截图保存、剪贴板双向同步、聊天/端口转发/显示器/画质/隐私屏/全屏与键鼠释放控制；快捷键动作共用的画质预设、只读、会话结束后锁定、键盘模式、聊天与本机光标开关方法，以及修饰键抑制期间的同步保护 |
| `ui/session_view/individual.rs` | 每显示器独立窗口：显示器下拉框复选框、合并画面裁剪、独立子视口绘制与关闭回收；视口 id 由会话 `instance_id` + 显示器序号隔离，多会话标签可同时各自打开独立显示器窗口，主应用为非活动会话持续绘制独立窗口并在销毁标签时统一关闭 |
| `app/mod.rs`、`util.rs`、`lifecycle.rs`、`connect.rs`、`pages_local.rs`、`pages_settings.rs`、`pages_shortcuts.rs`、`tabs.rs` | `RustDeskLocalApp` 入口与多会话标签状态（`sessions`/`active_session`/`next_session_id`）、顶部标签栏与主页切换、纯函数辅助（`parse_target`/`parse_rule_text`/`validate_target_not_self` 等）、被控端与发现服务生命周期/更新/托盘设置、全部会话标签统一轮询与断线/切回处理、后台连接与对话框、本机与设备/收藏/最近页面、设置页（含快捷键启用/透传卡片）与快捷键配置子页（分组绑定列表、录制/冲突替换对话框、恢复默认确认） |

### 6.2 线程模型

```text
GUI 主线程（eframe/egui 事件循环）
  ├─ 读 HostState（本机页状态、busy/paused 同步给发现服务）
  ├─ 读 DeviceBook（设备列表）
  ├─ tick(): 收取连接线程结果 → 遍历全部会话标签 SessionView.poll(ctx, active)
  │      ├─ 从 ClientEvent 通道取事件（帧 → FramePipeline.submit；Clipboard；Privacy；FileTransfer；AudioFormat → 创建/切换解码器；AudioFrame → AudioPlayer；Latency；Disconnected → 停止播放器）
  │      ├─ take_latest() → TextureHandle::set 更新画面纹理
  │      └─ 活动标签每 400ms 检查本机剪贴板 sequence_number 变化 → 先 get_files()（非空且签名变化 → send_files(to_clipboard=true)），否则 get_text() → send_clipboard；后台标签只跟随序列号不发送/不覆盖本机剪贴板
  │      └─ take_error()/take_switch_back() 按会话标签分别移除或发起切回；活动标签移除后按右侧→左侧→主页转移焦点
  │
  ├─ 连接线程 restdesk-app-connect：ClientSession::connect（阻塞握手），结果经 mpsc 回传 GUI
  │     └─ 成功后启动 ClientSession 内部读线程
  ├─ 主控端音频播放线程 restdesk-client-audio：AudioPlayer，Opus 解码 → 重采样/声道转换 → 默认输出设备
  ├─ 文件发送线程 restdesk-client-file（每个 send_files 调用一个）：分块发送并等待 FileAccept/FileResult
  ├─ 解码线程 restdesk-app-decode：FramePipeline，JPEG → ColorImage（最新帧优先）
  ├─ 被控端 accept 线程 + 每会话推流/读线程（restdesk-host）
  │     └─ 被控端会话内：音频编码线程 restdesk-host-audio（WASAPI 环回采集 → Opus）、隐私屏遮罩线程（restdesk-platform）、FileReceiver（复用会话读线程）
  ├─ 发现线程（restdesk-transport discovery，单 socket 收发；关闭自动发现时停止并丢弃句柄）
  └─ 后台服务模式（安装服务后替代本地被控端线程）：
        SCM 服务进程（会话 0，LocalSystem）── 看护 worker、处理 SendSAS 管道
          └─ worker 进程（活动控制台会话，SYSTEM）── HostService、发现线程、控制管道
                └─ 桌面端 GUI 每 200ms 经 HOST_CONTROL_PIPE 发送 HostCommand/Poll 并获取 HostSnapshot
```

### 6.3 会话视图关键逻辑（ui/session_view/）

- **坐标映射**：`fit_rect` 按远端宽高比在中央画布内等比缩放居中；`map_pos_to_remote` 把窗口像素坐标映射到远端像素，发送前 `clamp_remote_pos` 夹紧到 `[0, w-1] × [0, h-1]`。
- **输入**：鼠标移动发 `MouseMove`；按键按下/抬起维护 `held_buttons` 集合，避免重复按下与漏抬起；抬起时用夹紧后的坐标；滚轮根据 `MouseWheelUnit::{Line,Point,Page}` 换算为 WHEEL_DELTA 的倍数（`wheel_to_delta`）。
- **键盘与文本直传**：`pressed_keys` 保证每个按键成对按下/抬起（重复触发 `repeat` 跳过）；`F11` 仅本地切换全屏（全屏时 `Esc` 退出全屏），不转发；`SuperLeft/SuperRight` 映射为 `MetaLeft/MetaRight` 物理转发，另有「Win 键」粘滞按钮；修饰键通过 `InputEvent::Modifiers{ctrl,shift,alt,meta}` 权威同步（`meta` 取粘滞状态），窗口失焦时 `release_all` 释放所有已按键、鼠标按钮并重置修饰键。「文本直传」开启且未按 Ctrl/Alt/Meta（且未粘滞 Win）时，可打印字符跳过物理按键、由 egui `Event::Text` 以 `InputEvent::Text` 直传，支持中文与输入法文本；导航键/编辑键/功能键仍走按键事件。
- **多显示器与画质**：工具条显示器下拉框在普通模式下调用 `send_display` 切换单个显示器或“全部显示器”，收到 `ClientEvent::Display` 后清空旧纹理等待新显示器首帧；画质预设/微调通过 `send_quality(fps, quality, scale)` 下发；自适应码率由被控端视频 QoS 执行，会话工具条不再保留旧的客户端自适应开关，设置页「自适应码率」对应配置 `adaptive_bitrate`。**每显示器独立窗口（参照 RustDesk `Show displays as individual windows`）**：多显示器会话在显示器下拉框旁提供「在独立窗口中显示每个显示器」复选框，状态持久化为 `AppConfig.displays_as_individual_windows`；开启后从下拉框选择单个显示器时不会切换主窗口画面，而是在 eframe 即时子视口（`Context::show_viewport_immediate`，按显示器序号稳定生成视口 ID）中打开对应显示器独立窗口，并确保被控端切到 `ALL_DISPLAYS_INDEX` 合并采集流。主窗口与各独立窗口共用同一会话纹理，按 `DisplayInfo` 在合并画面中的裁剪区域（`display_crop_in_merged`：虚拟桌面原点差与求交）计算归一化 UV 与远端坐标偏移（`map_pos_to_view`/`clamp_pos_to_view`，同时修正缩放传输时的输入坐标比例），独立绘制并各自处理鼠标、滚轮、键盘与文本输入；输入窗口归属 `input_owner`、每窗口按键集合与最近鼠标坐标按 `window_key` 隔离，焦点窗口切换或独立窗口关闭/禁用时统一释放远端按键避免卡键。F11/Esc 只切换所属窗口全屏状态（`detached_fullscreen`）；关闭最后一个独立窗口或取消勾选时若主窗口仍为合并流则切回 `main_display`，会话结束（`Drop`）时关闭全部独立窗口。
- **剪贴板（双向，统一 MultiClipboards）**：默认开启，文件/目录列表走独立通道（优先级最高），其余全部可用格式（文本/RTF/HTML/图片/SVG/Excel XML）打包为一条 `MultiClipboards`。本机剪贴板序列号变化时：文件/目录列表经 `send_files(files, true)` 上传并登记 `last_synced_files` 签名（仅顶层条目写入被控端剪贴板）；否则读取全部格式并通过 `send_multi_clipboards` 发送，超过单帧阈值时经 `write_clipboard_payload` 拆分为 `ClipboardChunk` 分块连续写入，接收端由 `ClipboardChunkReassembler` 重组后解析 `MultiClipboardsMsg`。收到远端 `MultiClipboards` 或重组后的 `ClipboardChunk` 时写入本机并记录序列号与多格式签名抑制回环；收到 `ClipboardRemoteFiles` 保存文件/目录条目列表，用户可单个下载或全部下载到接收目录：批量下载先按顶层名称生成统一的冲突避让映射（同时避让磁盘与同批预留名），保留目录结构与空目录，全部结束后只把全部子项成功且实际存在的顶层根路径通过 `set_files` 写入本机剪贴板。旧单格式帧与事件分支已彻底移除。
- **文件传输与展示**：工具栏「发送文件 / 发送目录」分别调用 `pick_files`/`pick_folder`，也支持把文件与目录拖入窗口；`transfers` 按编号合并上传/下载进度，显示方向箭头、进度条、「取消」按钮与最终保存路径/失败原因，结束 8 秒后移除；支持远端绝对路径下载与断点续传。
- **隐私屏与提示**：勾选「隐私屏」与「锁定被控端键鼠」发送 `send_privacy(enabled, lock_input, PrivacyMode::Auto)`；以 `ClientEvent::PrivacyState`（含 `input_locked` 与 `message`）为准确认状态并提示，`ClientEvent::Privacy(bool)` 作为兼容回退。`notice` 在工具条显示 4 秒短暂提示。
- **界面与系统集成**：左侧边栏导航（本机 / 局域网设备 / 收藏 / 最近连接 / 设置）；收藏与最近连接持久化到配置；`infra/system_integration.rs` 通过 `tray-icon` 提供托盘图标与菜单回调（回调写通道并 `request_repaint` 唤醒隐藏窗口），通过 `winreg` 写当前用户 Run 项实现开机自启，通过隐藏窗口方式调用 `netsh` 一键添加防火墙规则。
- **系统动作**：工具条「操作」菜单发送 `SystemActionMsg`（`CtrlAltDel` / `Lock` / `Restart`），`Restart` 需二次确认；被控端要求 `KeyboardMouse` 权限，完成后回发 `SystemActionMsg{ok,error}` 并以工具条提示显示结果。
- **切换控制端**：工具条「操作」→「切换控制端…」弹出一次确认（“确认将本机桌面共享给对端？”），确认后返回 `SessionAction::SwitchSides`；`SessionView::poll` 收到 `ClientEvent::SwitchBack` 只置一次性标志，由主循环对该会话标签调用 `request_switch_sides_for(ctx, id, true)` 自动切回并关闭该标签。本机页对 `from_switch` 活跃会话显示紫色「切回控制端」按钮，调用 `host_send_switch_back` 下发 `SwitchBack`。
- **远程音频开关**：`SessionView` 持有 `AudioPlayer` 与 `audio_enabled/audio_allowed` 状态；`audio_allowed` 来自会话权限中的 `audio`。工具条「声音」默认开启，点击调用 `toggle_audio` 发送 `send_audio_control`：关闭时清空播放缓冲，被控端未授予权限时开关置灰；`AudioFormat` 到达即设置播放格式，`AudioFrame` 仅在开启且允许时交给播放器，断开会话时停止播放器。
- **远程终端界面（参照 RustDesk 远程终端）**：`ConnType::Terminal` 会话不构造显示器/音频/录制/剪贴板，视图分流到 `show_terminal`（`ui/session_view/terminal.rs`）：`vt100::Parser` 解析 ANSI 输出，按样式分段绘制 16 色/256 色/反色/粗体/下划线/光标，支持 Enter/Backspace/Tab/Esc/方向键（application cursor 模式）/Home/End/PageUp/PageDown/Delete/Insert/F1-F12/Ctrl+字母控制码输入，点击聚焦并在尺寸变化时发送 `send_terminal_resize`；工具条显示终端编号、加密状态与设备码，提供关闭/重新打开终端及断开会话。会话事件 `TerminalOpened/Data/Closed/Error` 分别更新终端编号/尺寸、写入解析器、清理活动终端与错误提示；权限实时收回时清空终端并提示，`PermissionsChanged`/IPC `PermissionIpc::Terminal` 同步本机页权限开关。桌面端按 `ClientSession::remote_addr()` 将会话分配的 `terminal_service_id` 自动持久化到 `AppConfig.terminal_services`，下次连接同一地址时自动携带；连接对话框「远程终端」旁可勾选「断线后保留终端会话」（默认开启）。
- **统计与重绘**：`SessionStats` 每满 1 秒结算一次 fps 与 kbps；延迟来自 `ClientEvent::Latency`；会话期间 `request_repaint_after(200ms)`，主界面 `request_repaint_after(300ms)` 以便隐藏到托盘时仍能同步后台状态与托盘事件。

### 6.4 后台服务模式（Windows）

参照 RustDesk 的常驻服务架构，把「高权限特权动作」与「会话内桌面能力」解耦：

1. **服务进程**（`--service`，由 SCM 以 LocalSystem 启动，会话 0）：`daemon.rs` 运行 `StartServiceCtrlDispatcherW`，主循环轮询 `WTSGetActiveConsoleSessionId`；发现活动会话变化或 worker 退出时，复制 `winlogon.exe` 令牌并通过 `CreateProcessAsUserW` 在活动会话拉起 `--service-worker --token <hex>`；停止时通过命名管道下发 `Stop`，超时 3 秒强制结束。
2. **worker 进程**（运行在活动控制台会话，SYSTEM 令牌）：启动控制管道服务线程、与本地模式相同的 `HostService` 与局域网发现，使用 `%ProgramData%\RustDeskLocal\config.json`（敏感字段由同目录 `config.key` 跨平台加密）、`%PUBLIC%\Downloads\RustDeskLocal` 接收目录与默认 `%ProgramData%\RustDeskLocal\recording` 录像目录（可通过配置 `service_recording_dir` 指定绝对路径并在 `ReloadConfig` 时热更新）；`ServiceBackend` 把音频能力查询、系统声音与可选输入设备的采集创建（`create_audio_capture_for`）转发给 `SystemBackend`，因此服务模式下会话同样支持系统声音/音频输入设备远程播放；远程终端在 worker 中通过 `WTSQueryUserToken` 取得当前会话登录用户主令牌，经 `CreateProcessAsUserW` 拉起同 exe 的 `--terminal-helper` 进程并以受限命名管道通信（详见 §4.9），避免直接在 SYSTEM 令牌下运行用户 shell/TUI；控制端口被占用导致启动失败时每 2 秒重试，直到绑定成功。
3. **安全管道与身份校验**：服务/worker 管道 SDDL 仅允许 SYSTEM 与 Administrators；worker 握手需携带一次性令牌，服务校验管道客户端 PID、会话、可执行文件镜像路径与令牌；桌面端控制管道允许已登录用户读写，但 worker 仅接受同会话、同一可执行文件镜像的客户端。
4. **桌面端接入**：`ServiceHostClient` 以短连接发送 `HostCommand`（`Poll`/`RefreshPassword`/`SetPaused`/`RespondApproval`/`SetActivePermission`/`SendChat`/`ReloadConfig`/`Discover*`/`RegisterSwitchExpect`/`SendSwitchBack`）并读取 `HostReply`；`HostSnapshot` 统一承载文本型本机页、设备页、审批、活跃会话（含 `from_switch`）、待回连切换（`pending_switch`，一次性取出）、聊天、受信任设备等状态。安装/卸载通过 `ShellExecuteExW(runas)` 提权执行，安装前先停止本地被控端与发现以让出端口，失败时恢复本地模式。
5. **安全桌面与 Ctrl+Alt+Del**：`restdesk-platform::windows` 在采集与输入注入前调用 `OpenInputDesktop`/`SetThreadDesktop` 跟随当前输入桌面，线程桌面变化后重新绑定屏幕 DC；`SendSAS(FALSE)` 由会话 0 的服务调用，临时把 `SoftwareSASGeneration` 设为 1 并在调用后恢复原值。

### 6.5 自检（`--selftest`）

`run_selftest(out_dir)` 用真实 `SystemBackend` 启动被控端（端口 0），再用默认 `Preferred` 加密策略的 `ClientSession` 连 `127.0.0.1`，6 秒内最多收 5 帧，逐帧 `decode_jpeg_frame` 校验并保存前 3 帧为 `selftest-frame-0N.jpg`，返回 `SelfTestReport`（屏幕尺寸、收到帧数/字节数、解码成功/失败数、是否加密、显示器数量、耗时）。它覆盖「真实截屏 → JPEG 编码 → 加密 TCP 传输 → 解码」全链路，不需要用户交互；若收不到帧会附带被控端已发出的帧数便于诊断。**必须在已解锁的可见桌面会话中运行**：锁屏或某些远程桌面断开状态下 GDI `BitBlt` 会失败（采集失败日志为“BitBlt 抓屏失败”），此时自检会明确失败并写出报告，而非伪造成功。命令行入口 `run_selftest_cli` 在打印结果的同时把同样的内容写入 `<out_dir>/selftest-report.txt`。

### 6.6 脱敏诊断包（`--export-diagnostics` 与设置页导出）

`infra/diagnostics.rs` 的 `export_diagnostics_zip` 接收当前配置、配置路径与输出 ZIP：桌面端与后台服务日志目录分别读取至多 3 个 `.log` / `.log.N` 文件，`sanitize_log_text` 将设备码、主机名、Windows/Unix 用户目录用户名、IPv4 与方括号 IPv6 替换为占位符；`config.redacted.json` 仅输出功能开关、枚举与数量统计，不含密码、TOTP 密钥、受信任令牌、音频设备名、录像目录、收藏/最近连接与 IP 规则内容；`summary.json` 记录版本、OS、架构、日志清单与说明；`manifest.json` 列出包内文件。ZIP 由模块内 `write_zip_store` 以 STORE（不压缩）方式写入并标注 UTF-8 文件名，不新增第三方压缩依赖。GUI 入口位于设置页「文件位置」卡片的「导出诊断包…」按钮（`pick_save_zip`，使用当前 `cfg` 与 `cfg_path`）；CLI 入口按 `resolve_config_target` 读取本地或服务配置。该功能是项目自身的排障加固，并非 RustDesk 既有模块。

## 7. 安全边界与威胁模型

| 风险 | 现状与缓解 |
| --- | --- |
| 公网主机连接 | 被控端在建立连接后按来源 IP 过滤，只允许私有/链路本地/回环地址，其余返回 `NotLan` 并断开。 |
| 密码窃听/重放 | 挑战响应：密码不传输，nonce 每次随机；旧响应无法重放。 |
| 暴力破解 | 单 IP 5 次/120 秒失败后锁定 60 秒。 |
| 会话被窃听/篡改 | 默认启用 ChaCha20-Poly1305 帧级 AEAD（每连接临时 X25519 密钥交换实现前向保密，HKDF-SHA256 派生方向分离双向子密钥，帧类型作为 AAD，独立 nonce 计数器），可设置为关闭或强制；强制与关闭冲突时拒绝连接。被控端长期 Ed25519 身份签名完整握手 transcript，主控端按设备码 TOFU 固定公钥，指纹变化拒绝连接；握手帧本身为明文（不含密码），首次连接无带外指纹校验。选择“关闭”时仍为明文，仅适用于可信隔离网络。 |
| 多主控端抢占 | `SessionGuard` 单会话互斥，后来的连接收到 `Busy`。 |
| 本机自连/误填本机地址 | GUI 提交前 `validate_target_not_self` 拒绝回环、未指定与本机网卡 IPv4；单播发现目标同样校验。 |
| 恶意文件名/相对路径/超大文件写爆磁盘 | `sanitize_file_name` / `sanitize_relative_path` 去除路径穿越、替换非法字符、限制深度 32 与单名 120 字符；`FileReceiver` 校验声明大小、累计写入不超过 `size`、`.part` 临时文件写完再重命名；支持 `.part` + 元数据指纹续传（校验指纹与长度），取消/异常中止保留可续传部分。 |
| 隐私屏被截屏抓到 | 每显示器置顶遮罩优先设置 `WDA_EXCLUDEFROMCAPTURE`；抓屏排除不可用时按 RustDesk 顺序降级为放大镜（Magnification API）采集并通过 `MagSetWindowFilterList` 排除全部遮罩窗口，仍不可用时降级为虚拟显示驱动隐私屏（停用物理显示器并切到虚拟主屏，关闭时恢复拓扑）（`Auto` 自动选择，`ExcludeFromCapture`/`Magnifier`/`VirtualDisplay` 可强制）；可选锁定本机键鼠：低级键鼠钩子拦截本地输入，通过 `dwExtraInfo = 0x5244534B` 放行远程注入事件，被控端 `Ctrl+P` 可强制解除。仍不防御物理摄像头、`Ctrl+Alt+Del` 安全序列等系统级绕过。 |
| 非本机会话文件写入目标 | 仅已通过密码认证的单一主控端可在会话中触发文件接收；上传只能写到 `receive_dir` 下经清洗的相对路径；远端文件下载只能读取被控端剪贴板批次登记的文件或主控端显式输入的路径（已认证会话）。 |
| 恶意超长帧/畸形帧 | 协议层限制 16 MiB、校验长度/类型/负载结构（已移除的旧剪贴板帧 6/19/24 按未知类型拒绝）；`MultiClipboards` 校验条目格式、数量、单条与总大小及压缩解压上限；非法帧断开连接。 |
| 本地配置泄露 | 永久密码、TOTP 密钥、被控端长期 Ed25519 身份私钥与受信任设备令牌使用同目录 `config.key` 经 ChaCha20-Poly1305 加密后保存（`aeadv1:<nonce_hex>:<ciphertext_hex>`），配置不含明文，仅接受 `aeadv1:` 密文；默认一次性密码不落盘。单独拷贝配置文件无法解密，但同时获取 `config.key` 或拥有数据目录读取权限时可解密，需依赖目录 ACL 保护；该方案不依赖平台 API，属于本项目安全加固，不宣称是 RustDesk 原生实现。 |
| 诊断包泄露敏感信息 | 诊断包主动导出时仅写入功能开关与计数；日志先经设备码、主机名、用户目录用户名、IPv4/IPv6 脱敏；不复制 `config.json`、`config.key`、IP 黑白名单、收藏/最近连接与设备令牌。仍可能保留应用模块名与错误文本，分享前应自行复核。 |
| 更新包被篡改或伪造 | Release 附带独立的 `rustdesklocal-update.json` 与 `.sig`，客户端使用内嵌 Ed25519 公钥先验签再解析元数据，校验 schema、应用/包标识、版本、Release 标签、下载 URL、制品文件名、大小与 SHA256 均与当前标签一致，下载后再次校验实际大小与 SHA256；未提供或签名无效的更新元数据一律拒绝，不依赖未签名的 `.sha256` 旁路文件。 |
| 后台服务权限滥用 | 服务仅通过仅允许 SYSTEM/Administrators 的管道接收 worker 握手与 `SendSAS` 请求，校验一次性令牌、客户端 PID、会话与可执行文件路径；桌面端控制管道要求同会话且同一可执行文件镜像；服务共享配置文件 ACL 仅授权安装用户修改、其它普通用户只读；`SoftwareSASGeneration` 在 `SendSAS` 调用后恢复原值。 |
| 未授权访问 | 支持验证方式（仅随机 / 仅永久 / 两者均可）、审批方式（仅密码 / 密码+点击 / 仅点击）、IP 黑白名单；被拒绝/超时的审批返回明确 `AuthFail`。 |
| 会话能力越权 | 键鼠、剪贴板、文件传输、隐私屏、远程音频、会话录制、查看摄像头七项权限默认值由被控端配置决定，建立会话时随 `AuthResult` 下发；被控端对键鼠/剪贴板/文件/隐私屏/音频在会话中实时收回/恢复并立即生效；会话录制权限除建立时下发外，被控端会话中切换权限会通过 `PermissionInfo` 帧（`FrameKind::PermissionInfo=46`）实时通知主控端，主控端收到 `recording=false` 立即停止已开启的录制并同步界面开关；查看摄像头会话只授予 `Permissions.camera` 与原有 `recording`，被控端拒绝为其开启其它权限并忽略输入/剪贴板/文件/隐私屏/聊天等帧；独立文件传输会话仅保留 `Permissions.file_transfer`，不创建屏幕采集源、不推流，拒绝键鼠/剪贴板/隐私屏/聊天/语音等帧与权限开启；被控端「自动录制传入会话」由被控端本机设置决定，只写入被控端本机录像目录。 |
| 远程音频越权/静默采集 | 被控端音频线程仅当「远程音频」权限开启且主控端未关闭「声音」时才采集，权限关闭立即释放采集器并停止发送；默认只采集系统输出环回，选择输入设备时仅由被控端本机设置页决定，主控端无法远程切换音频输入设备；`AudioFormat` 仅接受支持的采样率/声道，`AudioControl` 只能在已认证且已授权的会话内启停；音频帧受同一帧级 AEAD 加密保护，畸形 `AudioFrame` 被主控端忽略并限频记录日志。 |
| 切换控制端免密越权 | 免密回连仅接受 10 秒内、一次性、与 `AuthRequest.client_device_id` 绑定的 32 位十六进制 UUID，校验失败返回 `SwitchRejected`；切换会话仍执行 IP 黑白名单、单会话互斥、身份固定与加密协商（一次性 UUID 作为共享密钥参与临时 X25519 会话密钥派生）；`SwitchSides` 携带的控制端口只与 TCP 对端来源 IP 组合，不能指向第三方主机；`SwitchBack` 仅允许 `from_switch` 会话发送且主控端一次性消费。 |
| 输入注入滥用 | 仅在一次已通过密码认证的会话中注入；文本直传经 `KEYEVENTF_UNICODE` 注入；主控端失焦自动释放按键与修饰键，避免残留按下状态。 |
| 恶意剪贴板文件列表/分块 | 被控端收集远端剪贴板文件与目录最多 2000 条、保留最多 8 个批次；主控端下载时文件名经 `unique_path` 避让；`ClipboardChunk` 单块不超过 1 MiB、总大小不超过 64 MiB、最多 64 块，长度/序号非法或乱序时丢弃当前重组状态并记日志。 |

## 8. 已知限制与后续规划

- **P0 进展（对照 RustDesk 清单）**：Windows 后台服务与锁屏/登录/UAC 安全桌面控制已实现（本地服务 + 活动会话 SYSTEM worker + 命名管道 IPC + `SendSAS`，支持远程 `Ctrl+Alt+Del`/锁定/重启），服务安装、启动、重启时 worker 优雅重建与卸载已实机验证；锁屏/登录/UAC 安全桌面与远程快捷动作需在真实锁屏/UAC 场景人工复验。2FA 已实现 TOTP 动态验证码（`restdesk_protocol::totp`，RFC 6238，Base32 密钥使用跨平台 AEAD 加密保存；主控端缺少验证码时返回 `TotpRequired` 并在连接对话框追加输入框）与受信任设备（通过 2FA 且勾选「记住此设备（30 天）」后颁发 `TrustGrant`，被控端仅保存令牌 SHA-256 摘要，主控端令牌表经跨平台 AEAD 加密保存；设置页支持查看与移除受信任设备）。**远程音频**已实现：Windows WASAPI 默认系统声音环回，或按设置页「音频输入」选择输入设备（麦克风等，设备名精确匹配，未匹配时告警并回退默认输入设备）→ Opus（10 ms 帧、静音门限约 8 秒）→ 主控端 Opus 解码并重采样到本机默认输出设备；主控端播放已照搬 RustDesk `audio_playback.rs` / `audio_playback_recovery.rs` 的 5 ms 欠载与清空跳变线性淡变去点击，以及输出流错误（过滤 `SetThreadPriority failed: ` 非致命警告）或新输出流 5 秒未收到回调时按 1 秒重试间隔重建当前默认输出流并重置重采样器；修改音频输入后音频线程释放旧采集并按新设备重建，重新下发 `AudioFormat`，对当前与后续会话生效；接入被控端六项权限（含服务模式 `ServiceBackend` 转发）与主控端工具条「声音」开关；本机真实音频设备环回/输出冒烟与真实 `SystemBackend` 端到端音频冒烟已手动通过。**切换控制端（Switch Sides）**已实现：一次性 UUID + 10 秒 TTL、被控端免密回连认证、`SwitchSides`/`SwitchBack` 帧、主控端自动回连与切回、本机页紫色「切回控制端」按钮以及服务模式 IPC/快照透传；回环端到端集成测试覆盖免密回连、伪造/重放拒绝、一次性 `SwitchBack` 与二次切换，桌面端集成测试覆盖服务模式 `HostService.register_switch_expect` → `HostSnapshot.pending_switch`/`take_switch_outbound` 反向回连参数构造、免密回连、身份固定表复用与切回联动。**尚未实现**：非 Windows 平台不支持，真实麦克风采集音质、设备热插拔、跨两台电脑听感、锁屏/服务模式音频与 GUI 开关交互仍待人工复验；音频输出设备选择与录制音频经核实 RustDesk 无对应现成实现，按用户确认不做。语音通话已参照 RustDesk 实现主控端发起、被控端接听/拒绝、双方默认麦克风 Opus 双向传输与本地播放、挂断恢复原音频源，并由回环集成测试覆盖接听/拒绝/挂断与音频源切换，但两台真机 GUI 交互与实时听感尚未人工走查；切换控制端两台真机 GUI 交互与真实 Windows SCM 服务安装下的回连联动仍待人工走查。
- **P1 / P2 进展**：**DXGI 桌面复制采集**已实现（`crates/restdesk-platform/src/windows_dxgi.rs`，设置页「使用 DirectX 捕获屏幕」对应配置 `dxgi_capture`，默认开启；按显示器匹配输出、暂存纹理、无新帧复用缓存、旋转/HDR/失联/桌面切换/设备丢失自动回退 GDI，`ScreenCaptureOptions` 经 `HostBackend` 与 `HostState` 透传到会话创建/切换显示器处，本地与服务模式均可热更新）。**视频 QoS（自适应码率）**已实现（`crates/restdesk-host/src/video_qos.rs` 对照 RustDesk `video_qos.rs` 移植延迟基线、启动加速、拥塞确认、超时刹车、动态画面判定与恢复保护；协议新增 `TestDelay=38` 探针帧，主控端读线程原样回显，被控端推流线程每秒发送并在回显时调用 `user_network_delay`、未回时调用 `user_delay_response_elapsed`；`Quality` 映射为 `user_custom_fps` 与按 JPEG 质量分档的 `user_custom_quality`，码率比例映射为 JPEG 质量缩放；设置页「自适应码率」对应配置 `adaptive_bitrate` 默认开启并通过 `HostState` 透传到会话，会话工具条旧客户端自适应已移除）。键盘模式已实现（`KeyboardMode`：`Map` 1:1 传输/扫描码注入、`Translate` 翻译模式/Unicode 字符直传、`Legacy` 传统模式/虚拟键码注入），并补充 AltGr（`InputEvent::Modifiers.alt_right` → 被控端 `AltRight`/`VK_RMENU`）、ISO/ABNT 额外 OEM 键（`IntlBackslash`/`OemAx`/`Oem8`/`AbntC1`/`AbntC2`）与 18 个多媒体/浏览器/启动键的协议键码、Windows 虚拟键码及扩展键标记（桌面端聚焦会话时以 `GetAsyncKeyState` 轮询 egui 未暴露的扩展键转发）；阻止本机输入已由隐私屏锁定键鼠实现。P1 已完成「全部显示器合并视图」「剪贴板 HTML/RTF/SVG/Excel XML」「独立远程文件管理器（本地/远端双栏）」，并参照 RustDesk 实现了「流内文字聊天」（`Chat=27` 帧、`ChatMsg` 去空白与 4000 字符上限、双向消息窗口）、「只读模式」（主控端停止发送键鼠/文本并释放已按键，仍保留画面/剪贴板/文件/聊天）、「会话结束后锁定」（`SessionOption=39` 帧、`SessionOptionMsg.lock_after_session_end`，主控端工具条开关在只读模式下不可用并临时关闭；被控端关闭隐私屏后在仍具备「键盘/鼠标控制」权限且非切换控制端时调用 `SystemActionKind::Lock` 锁定桌面）、「会话期间保持屏幕常亮」、「自动更新」（`restdesk-update` + `infra/updater.rs`：GitHub Releases API 解析、版本比较、WinHTTP 下载、签名更新元数据 `rustdesklocal-update.json`/`.sig` 的 Ed25519 验签、按签名元数据校验大小与 SHA256、替换当前 exe 并重启；CI release 附带 zip/exe 与对应 `.sha256`，最后上传签名与更新元数据）与「本地端口转发」（`PortForwardChannel=52` 单帧多路复用，沿用 RustDesk 的 open/opened/data/close/window_update oneof 字段编号与窗口流控：初始窗口 64 KiB、通道窗口 256 KiB、最小帧记账 64 字节、128 KiB 归还阈值、最多 256 通道、端口转发帧最大 128 KiB；主控端 `PortForwardClient` 共享会话连接并管理多通道，桌面端 `PortForwardBinding` 仅监听 `127.0.0.1` 并在写入本地 socket 后归还窗口额度，被控端 `PortForwardMux` 每通道独立线程连接目标；被控端仍限制只允许连接私有/回环目标，`Permissions.tunnel` / `PermissionKind::Tunnel`（enable-tunnel，默认开启）在每次 `open` 时实时校验，会话中关闭只拒绝新通道、已建立通道继续转发；旧端口转发帧 28..31 与旧消息结构已删除并拒绝；目前复用桌面会话连接，未实现 RustDesk 新版的独立 `ConnType::PortForward` 登录目标绑定），以及「会话录制」（公共 crate `restdesk-recording`：主控端工具条「录制」开关、`Permissions.recording` 权限与设置/本机页选项、设置页「录制」的「自动录制传出会话」与「自动录制传入会话」及录像目录展示/打开/更改用户目录、被控端推流线程按设置自动录制传入会话到本机录像目录并写 `incoming_` 前缀 MJPEG AVI、后台线程写盘、停录/断线自动收尾，详见 §5）。**隐私屏 Magnifier 兼容降级**已参照 RustDesk 实现（`windows_mag.rs` 放大镜采集源 + `MagSetWindowFilterList` 排除遮罩，`Auto` 旧系统/抓屏排除失败自动降级，`ExcludeFromCapture`/`Magnifier` 模式，被控端采集源随隐私状态切换并在关闭/本机 Ctrl+P 后恢复普通采集，真实交互桌面忽略测试已验证可抓帧与排除遮罩）；**虚拟显示隐私屏降级**已参照 RustDesk 实现（`virtual_display.rs` 管理 Amyuni `usbmmidd_v2` 驱动与显示拓扑切换/恢复，`Auto` 在前两种不可用时降级，`VirtualDisplay` 可强制，正式包随附驱动并通过 SHA256 校验下载）。（后台服务模式传入录像目录自定义、会话结束后锁定被控端与 Voice Call/语音通话已实现；音频输出设备选择与录制音频经核实 RustDesk 无对应现成功能，按用户确认不做；多语言、网络唤醒、打印机、Linux 场景按用户要求不做。）**摄像头（View Camera）**已参照 RustDesk 实现（协议连接类型与摄像头权限、Media Foundation 枚举采集与跨距处理、被控端受限摄像头会话与摄像头切换、主控端连接类型与输入/剪贴板禁用、桌面端专用精简界面与后台服务 IPC 透传，详见上文）。**每显示器独立窗口**已参照 RustDesk 实现（`ui/session_view/individual.rs`，显示器下拉框复选框 + eframe 即时子视口裁剪合并画面 + 每窗口独立输入状态）。**键盘快捷键**已参照 RustDesk 实现（设置页「键盘快捷键」卡片提供「启用远程会话键盘快捷键」「透传给被控端」与「配置快捷键…」入口；独立子页按分组列出本项目已实现动作，支持录制组合键、冲突替换、清除与恢复默认确认；配置持久化在 `keyboard_shortcuts`，会话建立时快照并在键盘事件入口按 RustDesk 规则匹配、吞键、释放远端按键与修饰键；动作覆盖显示器切换、发送 Ctrl+Alt+Del、锁定/重启远端、切换控制端、录制、截图、远端/本机光标、静音、会话结束后锁定、画质预设、键盘模式、只读、聊天、语音通话与全屏）。**硬件视频编解码**已实现（`crates/restdesk-platform/src/video_codec.rs` + `windows_video.rs`，直接使用 Windows Media Foundation 枚举 `MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SYNCMFT` 的同步硬件 MFT，不引入 FFmpeg/hwcodec；支持 H.264/H.265 编码与解码，按本机实际能力探测，对应 RustDesk 启用 `hwcodec`/`vram` 后的 GPU 探测与回退语义）。协议新增 `VideoCodecKind`（Jpeg=0/H264=1/Hevc=2/Vp8=3/Vp9=4/Av1=5），`AuthRequest.video_codecs` 携带主控端可解码能力列表，`AuthResult.video_codec` 返回协商结果；视频帧头扩为 13 字节并携带逐帧 codec，`VideoFrameData.data` 承载 JPEG、Annex B（H.264/H.265）或 VP8/VP9/AV1 原始压缩帧，`OwnedVideoFrame` 在非 JPEG 解码帧上由主控端回填解码后的 `rgb`。被控端推流线程按协商结果创建/复用硬件或软件编码器（按偶数对齐尺寸与分辨率重建、目标码率按统一公式计算、显示器切换强制关键帧），创建或编码失败自动永久回退 JPEG、编码空包不推进去重哈希等待下帧重试；Windows Media Foundation 硬件编码器（`MfEncoder`）通过 `ICodecAPI` 的 `CODECAPI_AVEncVideoForceKeyFrame`（文档规定 `VT_UI4`，编码器输出关键帧后自动复位）在首帧/切换显示器/分辨率变化时强制 IDR，并在创建时设置 `CODECAPI_AVLowLatencyMode`、`CODECAPI_AVEncCommonLowLatency` 与 `CODECAPI_AVEncMPVDefaultBPictureCount=0` 关闭 B 帧启动缓冲，`ProcessInput` 返回 `NOTACCEPTING` 时保留已取出的待发送输出不再丢弃；本机实测 HEVC 硬件编码器首个输出由输入第 4 帧提前到第 1 帧（输入帧序号 0），平台单测覆盖强制关键帧 NAL 验证；主控端读线程懒创建/按编码或分辨率重建解码器，拒绝未协商 codec 帧，首次解码失败发送 `VideoCodecRequest=48` 帧请求被控端统一回退 JPEG；JPEG 始终允许作为回退。主控端 `ConnectOptions` 默认关闭视频编解码协商（`video_codecs_enabled=false`）以保持测试确定性，另含 `hardware_codec_enabled`（默认 `true`）与 `video_codec_preference`（`VideoCodecPreference`，默认 Auto）；产品连接路径（`app/connect.rs`、`app/host_link.rs`、`selftest.rs`）显式 `.with_video_codecs(true)`，设置页「视频编解码」提供编解码器偏好下拉框（对应 RustDesk `codec-preference`：自动 / H.265 / H.264 / AV1 / VP9 / VP8）与「启用硬件编解码（H.264/H.265）」复选项（对应 RustDesk `enable-hwcodec`），持久化为 `video_codec_preference`（serde 值 auto/h265/h264/av1/vp9/vp8）与 `hardware_codec`，桌面端普通连接与切换控制端回连均读取当前设置，设置修改对之后打开的会话生效；远程会话工具条另提供「编码」下拉框（对应 RustDesk header 的 `codec-preference` 菜单）与「硬件」复选框（对应 RustDesk `enable-hwcodec` 的会话内热切换），通过 `VideoCodecUpdate=49` 帧向被控端发送新的候选编码列表并即时生效（关闭硬件后仅通告软件 AV1/VP9/VP8，重新开启后按当前偏好优先硬件 H.264/H.265；被控端 `StreamControl` 保存候选列表与更新代数，推流线程检测到目标编码变化后重建编码器、重置去重哈希并强制关键帧，无需断开重连；创建/编码失败的格式在收到新的偏好请求前不会每帧反复重试；主控端运行时在切换过渡期同时接受旧生效编码、新候选列表与 JPEG，收到新编码或 JPEG 帧后更新当前生效编码并向界面推送 `ClientEvent::VideoCodecChanged`；偏好变更成功后同步持久化配置）。`preferred_video_codecs` 生成候选顺序：自动且硬件开启为 `[Hevc, H264, Av1, Vp9, Vp8]`（与 RustDesk 自动顺序 H265 > H264 > AV1 > VP9 > VP8 一致），自动且硬件关闭为 `[Av1, Vp9, Vp8]`；指定 H.264/H.265 且硬件开启时优先该硬件格式再按自动软件顺序回退，硬件关闭时回退自动软件顺序；指定 AV1/VP9/VP8 时只请求该软件格式；随后仅过滤本机实际可解码能力写入 `AuthRequest.video_codecs`。会话视图与截图支持直接消费硬件或软件解码后的 RGB 帧（最新帧为 RGB 时按需转 JPEG 供截图缓存），录制仅在开启录制时把非 JPEG 帧的 RGB 按需转码为 JPEG 后写入 MJPEG AVI；摄像头会话复用同一套推流编码与主控端解码路径。本机实测 Media Foundation 硬件编码支持 `[H264, Hevc]`、硬件解码支持 `[H264]`；平台单测覆盖硬件编解码器探测、可用设备上的 160x120 合成帧编码→解码 RGB 往返与 640x480 编解码器创建，主控端×被控端回环集成测试覆盖自动顺序共同格式解码帧、关闭硬件后软件编码解码帧、指定 VP8 偏好解码帧与自动回退 JPEG 分支；不同 GPU/驱动组合与真机画面效果仍待人工复验。**软件视频编解码（VP8/VP9/AV1）**已参照 RustDesk 实现（核实 RustDesk `libs/scrap/src/common/codec.rs` 默认 `vp8:true`、`av1:!disable_av1()` 并具备 `ability_vp8/ability_vp9/ability_av1`，`vpxcodec.rs` 使用 libvpx、`aom.rs` 使用 libaom，自动选择顺序 H265 > H264 > AV1 > VP9 > VP8）：`crates/restdesk-platform/src/windows_software_video.rs` 使用 `shiguredo_libvpx`（仓库本地修补版 `vendor/shiguredo_libvpx` 修复 `lag_in_frames=None` 未写回 `g_lag_in_frames` 导致 VP9 首帧延迟约 25 帧的问题）与 `shiguredo_aom`（libaom 3.15.1）实现 VP8/VP9/AV1 实时编码器与解码器；VP8/VP9 使用 I420、Realtime deadline、CBR、`error_resilient`、关闭前瞻缓冲、VP9 按宽度自适应 tile 列数与按分辨率选择 `cpu_used`，AV1 使用 Realtime、CBR、Screen tune、`lag=0`、按分辨率选择 `cpu_used` 与线程数；编码器 `set_bitrate` 经 `reconfigure` 动态调整码率，解码器将 I420 解码为 RGB 并拒绝高色深/非 I420 输出。平台层 `video_codec.rs` 扩展 `VideoCodec::{Vp8,Vp9,Av1}`（编号与协议 `VideoCodecKind` 一致），新增 `software_bitrate_kbps`/`codec_bitrate_kbps` 统一硬件与软件码率公式，公开 `create_video_encoder`/`create_video_decoder`/`supported_video_encode_codecs`/`supported_video_decode_codecs` 按格式分派到 Media Foundation 或软件编解码器；被控端按主控端能力偏好列表与自身可编码能力选择共同格式（无共同格式回退 JPEG），推流线程与动态码率、显示器切换强制关键帧、失败回退 JPEG 全部复用统一管线；桌面端自检与 codec 名称展示已补齐 VP8/VP9/AV1，摄像头会话复用同一管线。平台层不再有此前列出的硬件编解码缺失项；经核对 RustDesk `libs/scrap/src/common/hwcodec.rs` 的硬件编解码映射仅包含 H.264/H.265，VP8/VP9/AV1 在 RustDesk 中同样是 libvpx/libaom 软件编解码，因此本项目硬件 H.264/H.265 + 软件 VP8/VP9/AV1 与 RustDesk 的编解码格式覆盖范围一致，不存在尚未实现的 VP8/VP9/AV1 硬件加速。**多会话标签页**已参照 RustDesk 实现（`app/tabs.rs` + `RustDeskLocalApp.sessions/active_session`：主页 + 多个远程会话标签、`+` 新建连接、点击标签切换、`×` 关闭并优先切到右侧/左侧标签；全部标签持续轮询会话事件/画面/录制，仅活动标签参与本机剪贴板双向同步；切换与关闭前释放输入抓取并退出全屏；模态新建连接对话框打开时暂停所有会话键鼠转发；独立显示器窗口按 `instance_id` 隔离并支持非活动会话窗口继续显示；启动/关闭/断线与切回控制端均按标签编排）。
- **隐私屏实现深度**：已实现 RustDesk 的 Windows 抓屏排除 + Magnifier 降级 + 虚拟显示驱动隐私屏三种方式（多屏置顶遮罩 + 可选低级键鼠钩子 + 放大镜采集过滤遮罩窗口 + 虚拟显示器替换物理显示器）。虚拟显示路线复用 `restdesk-platform::virtual_display`（参照 RustDesk Amyuni `usbmmidd_v2`：可执行文件旁驱动包检测、`deviceinstaller64.exe` 自动安装、设备接口 GUID `{b5ffd75f-da40-4353-8ff8-b6daf6f1d8ca}` + `DeviceIoControl(2307084)` 插入/拔出、进程内期望数量记录及 `recover_virtual_displays()` 掉线自动恢复、最多 4 块），由 `VirtualDisplayPrivacySession` 完成显示拓扑切换（虚拟屏设为主屏、物理屏移至 `(10000,10000)` 并宽高置零、提交后失效恢复快照、关闭/析构时恢复主屏与坐标并拔出本次插入的虚拟屏）；`Auto` 按抓屏排除 → 放大镜 → 虚拟显示顺序降级，`VirtualDisplay` 可强制指定。锁屏/安全桌面等系统限制场景无法完全遮蔽；键鼠锁定无法拦截 `Ctrl+Alt+Del`，且自动化测试不适合开启 `lock_input=true`；真实 `usbmmidd_v2` 驱动安装、虚拟屏插入/拔出、多显卡/DPI/休眠唤醒下的拓扑切换与恢复、以及跨机隐私屏+键鼠锁定联动尚未人工走查。
- **传输加密边界**：帧级加密已覆盖全部业务帧，握手阶段 `Challenge`/`Auth`/`AuthResult` 仍为明文（密码仍走挑战-响应，不泄露密码）；参照 RustDesk 已实现每连接临时 X25519 密钥交换（前向保密）、被控端 Ed25519 长期身份对完整握手 transcript 签名校验、主控端按设备码固定长期身份公钥（TOFU，指纹变化拒绝连接）与绑定 transcript 的方向分离收发子密钥（HKDF-SHA256），对应 RustDesk 的 `box_::gen_keypair` + `signed_id` 身份校验模型；WebRTC 路径不存在（纯局域网 TCP），不使用 X.509 证书；首次连接属于信任首次使用，无带外指纹比对，与 RustDesk 的 `signed_id` 信任边界一致。被控端长期身份私钥与密码一样使用跨平台 AEAD 加密落盘，不依赖 DPAPI。
- **文件传输**：已支持目录递归、断点续传（文件级 `.part` 指纹）、取消、双向与剪贴板文件/目录拉取；剪贴板批次中的目录条目会在主控端重建（含空目录）并保留相对路径，按路径直接下载仍仅接受普通文件；未做分块级哈希校验与多文件并发压缩。已核实 RustDesk 的文件传输同样不是分块哈希校验：其 `FileTransferBlock` 按 128 KiB 分块并带 `compressed` 标志对单块做压缩，续传/覆盖判断使用 `FileTransferDigest { last_modified, file_size, is_resume }`（大小 + 修改时间），未见分块级密码学摘要校验或显式的多文件并发压缩。独立远程文件管理器已实现本地/远端双栏窗口（`DirRequest`/`DirResponse` 帧，支持主目录/列目录/新建目录/删除/重命名、隐藏文件过滤、下载选中文件或目录到左栏当前本地目录并保留结构、上传选中本地条目/文件对话框/文件夹对话框到当前远端目录；`FileOffer.dest_dir` 指定上传目标目录，受文件传输权限约束，被控端要求绝对路径并拒绝覆盖已有目标与删除根目录）。
- **多显示器与采集**：支持枚举全部显示器并切换；`DisplayMsg.index = ALL_DISPLAYS_INDEX (u32::MAX)` 请求“全部显示器”合并视图，`HostBackend::create_all_screens_with_options` 用 `CompositeScreenSource` 按虚拟桌面坐标拼接各显示器采集源（空隙填黑、支持负坐标），输入视口同步设为合并后的虚拟桌面边界。各显示器采集源默认优先 DXGI 桌面复制，失败自动回退 GDI `BitBlt`；旋转显示器不做 D3D11 VideoProcessor 旋转，直接使用 GDI，非 BGRA8/HDR 浮点输出也回退 GDI。本地模式下锁屏/断开 RDP 等不可见桌面会失败，安装后台服务后 worker 以 SYSTEM 运行并跟随当前输入桌面，可采集锁屏/登录/UAC 安全桌面（需实机复验）；**已支持动态热插拔自动刷新显示器/摄像头列表**（`FrameKind::DisplayList=45` / `DisplayListMsg`：被控端 `stream_loop` 外的 `display_list_loop` 每 1 秒枚举并与共享 `Arc<Mutex<Vec<DisplayInfo>>>` 比较，变化时更新列表并推送；读循环对同序号几何/原点/名称变化重建采集源、合并视图按需重建；主控端发出 `ClientEvent::DisplayList`，读循环在当前显示器消失时自动请求主显示器和几何变化项，桌面端更新下拉框与合并项并刷新画面）。
- **查看摄像头（View Camera）**：参照 RustDesk 的 `ConnType::VIEW_CAMERA` 实现。协议层新增 `ConnType::{Desktop, ViewCamera}`（`AuthRequest.conn_type` / `SessionInfo.conn_type` 以 protobuf 枚举编号传输）、`Permissions.camera`（默认开启）与 `PermissionKind::Camera`，认证失败新增 `AuthFail::CameraNotAllowed` / `CameraUnavailable`。平台层 `camera.rs` 提供 `CameraInfo`、`list_cameras()` 与 `create_camera_source(index)`；Windows 实现 `windows_camera.rs` 用 Media Foundation `MFEnumDeviceSources` 枚举设备、`MFCreateSourceReaderFromMediaSource` 开启 `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING` 输出 RGB32，查询原生分辨率并尝试设置 `MF_MT_FRAME_SIZE`，按 `MF_MT_DEFAULT_STRIDE` 处理负跨距（自下而上翻转），在独立工作线程持有 COM 对象并通过通道返回复用 `ScreenFrame`。被控端认证到摄像头连接时先校验摄像头权限，再检查 `list_cameras()`，无摄像头返回 `CameraUnavailable`；会话权限收窄为仅摄像头（保留原录制权限），采集分支按第一台摄像头创建源并沿用 JPEG 推流；读循环在摄像头会话只接受 `Ping`、`TestDelay`、`Quality`、`Display`、`Bye`，其中 `Display` 用新摄像头源替换当前源并更新显示列表，其余帧忽略；隐私屏与桌面输入不参与。主控端 `ConnectOptions.conn_type` 指定连接类型，`send_input`/`send_clipboard` 对摄像头会话直接报错并跳过剪贴板同步，认证超时放宽到 15 秒。桌面端连接对话框增加「查看摄像头」复选框，会话视图进入只读精简界面（摄像头切换、分辨率/帧率/码率/延迟、断开、全屏、截图、录制），不发送键鼠/文本输入、不启用音频与剪贴板；后台服务 IPC 与权限快照透传 `view_camera` 与 `PermissionIpc::Camera`，本机页活跃会话仅显示摄像头状态与「会话录制」权限。

- **独立文件传输连接（File Transfer）**：参照 RustDesk 的 `ConnType::FILE_TRANSFER` 连接类型。协议层 `ConnType::FileTransfer` 与认证失败 `AuthFail::FileTransferNotAllowed`（中文文案「被控端未允许文件传输」）。被控端在认证阶段识别文件传输连接，未授予 `Permissions.file_transfer` 时直接拒绝；成功后把会话权限收窄为仅 `file_transfer=true`，使用 `FileTransferStubScreen` 占位采集源避免枚举/创建真实屏幕，`displays` 为空且不启动推流、剪贴板、隐私屏、聊天、切回、语音与传入录制线程；读循环仅放行 `Ping`、`DirRequest`、`FileOffer`、`FileChunk`、`FileDone`、`FileCancel`、`FilePull` 等文件传输帧，其余帧忽略；活跃会话标记 `file_transfer`，动态权限切换仅允许调整 `PermissionKind::FileTransfer`，不能借此开启键鼠、剪贴板等桌面权限。主控端 `ClientSession::is_file_transfer()` 判定此类会话，`send_input`/`send_clipboard`/`send_clipboard_rich`/`send_clipboard_image` 直接拒绝并提示文件传输会话不可用；连接对话框「传输文件」与「查看摄像头」复选框互斥；桌面端会话视图进入独立文件传输界面（`ui/session_view/file_transfer_ui.rs`），显示主机名/设备码/加密状态、断开连接与传输进度，并自动打开复用现有实现的文件管理器窗口；后台服务 IPC 快照新增 `file_transfer` 字段，本机页仅显示「文件传输」权限、加密状态与「正在传输文件」状态。
- **剪贴板**：统一走 `MultiClipboards`（`FrameKind::MultiClipboards=47` + `MultiClipboardsMsg`），一次携带多条 `ClipboardEntry`（Text/RTF/HTML/SVG/Excel XML/ImageRgba/ImagePng），Windows 下同批写入 `HTML Format`/`Rich Text Format`/`image/svg+xml`+`SVG Image`/`XML Spreadsheet`/`CF_UNICODETEXT`/DIB+PNG（读取时解析 `CF_HTML` 偏移提取片段并兼容 UTF-16LE BOM），图片支持 PNG/CF_DIB，文件/目录列表走 `CF_HDROP` 与独立批次通道；主控端/被控端均只处理 `MultiClipboards`（及重组后的分块）与 `ClipboardRemoteFiles`，旧 `Clipboard`/`ClipboardRich`/`ClipboardImage` 帧、消息结构、图片负载编解码与单格式分块类型已全部删除。大体积负载（protobuf 负载超过单帧 16 MiB 减去 1 KiB 安全余量）由 `restdesk_protocol::clipboard` 拆分为 `ClipboardChunk` 分块（12 字节头 `id+seq+total`、单块 1 MiB、最多 64 块、总上限 64 MiB，非法/乱序分块记日志并重置重组状态而不影响会话），小负载直接走 `MultiClipboards` 单帧；单条原始负载总上限与条目数上限校验，解压后总大小超限拒绝。目录级文件剪贴板：主控端上传目录时仅顶层目录/文件携带 `to_clipboard=true`，被控端剪贴板只登记顶层根；被控端复制目录时批次列表包含目录条目（`is_dir=true`，含空目录）与相对路径，主控端批量下载按顶层统一避让映射保留目录结构，完成后只把成功下载的顶层根写入本机剪贴板。桌面端剪贴板签名覆盖全部格式避免回声。
- **输入与键位**：Unicode/输入法文本直传与 Win/Meta 粘滞已实现；`AltGr`（`InputEvent::Modifiers.alt_right` → `VK_RMENU`）与 OEM/ABNT、多媒体/浏览器/启动键已补齐协议键码并由桌面端轮询转发；扩展键轮询可能同时触发本机系统媒体动作，跨机实际效果尚未人工确认；自编译版本在部分 Windows 环境可能拦截系统级 Win 组合键，故同时提供粘滞按钮。
- **系统集成**：托盘/开机自启/防火墙一键放行仅 Windows；托盘创建失败时关闭窗口直接退出；一键防火墙规则需要管理员权限。
- **被控端停止**：`HostService::stop` 不主动踢出活动会话；应用退出时统一断开。
- **切换控制端**：回连使用一次性 UUID（10 秒 TTL，绑定对端设备码）且以 UUID 作为会话密钥派生口令，回连目标只允许 TCP 来源 IP + 请求携带端口；免密跳过密码/2FA/点击审批，但仍受 IP 规则、单会话互斥、身份固定与加密协商约束；`SwitchBack` 仅允许 `from_switch` 会话发送且主控端只消费一次。无中转服务器，未实现 RustDesk 的 `SwitchSidesResponse` 登录报文与 incoming-only 模式适配；回环集成测试覆盖免密回连、伪造/重放拒绝、一次性 `SwitchBack` 与二次切换，桌面端集成测试覆盖服务模式 `HostService.register_switch_expect` 登记回连任务 → `HostSnapshot.pending_switch` 快照与 `take_switch_outbound` 一次性消费 → 桌面端构造 `--connect --switch_uuid` 回连参数并沿用身份固定表完成免密回连与切回；两台真机 GUI 确认框/自动回连/切回按钮及真实 SCM 服务安装下的联动尚未人工走查。
- **非 Windows 平台**：仅占位实现（采集/输入/隐私屏/托盘/自启不可用），用于保证代码可编译与核心逻辑可测试。
- **远程音频与语音通话**：支持 Windows 默认系统声音环回与按设备名选择音频输入设备（麦克风等，列表来自 CPAL 输入设备枚举，过滤空名并去重；保存设置后立即重建采集并重发 `AudioFormat`，对当前会话与后续会话生效；设备不存在时告警并回退默认输入设备），主控端仅默认输出设备播放；参照 RustDesk 实现 Voice Call 双向语音通话（`VoiceCallRequest`/`VoiceCallResponse`，工具条发起、被控端本机页接听/拒绝、双方默认麦克风 Opus 双向采集与 `AudioPlayer` 本地播放、挂断恢复原音频源，回环集成测试覆盖）；音频输出设备枚举选择与录制音频经核实 RustDesk 无对应现成实现，按用户确认不做；Opus 默认 64 kbps、10 ms 帧；主控端输出缓冲上限 3 秒，无设备或设备被策略禁止时静默降级并在被控端每 2 秒重试（日志每 30 秒限频）；主控端播放参照 RustDesk `src/client/audio_playback.rs` 的 `AudioPlaybackRecovery` 对欠载（队列无数据）与显式清空/格式跳变做 5 ms 线性淡出淡入去点击，Windows 输出回调按声道整帧消费并按恢复状态平滑写入；参照 `src/client/audio_playback_recovery.rs` 的 `PlaybackRecovery`，播放线程每 1 秒超时唤醒检查 WASAPI 流错误（过滤 `SetThreadPriority failed: ` 非致命优先级警告，其余视为失效）、新建流 5 秒内无设备回调的超时与启动失败，均按 1 秒重试间隔释放旧流并在当前默认输出设备上重建输出流、重新配置重采样器。非 Windows 平台 `supports_audio()` 为 false。实际麦克风采集音质、双向通话听感、设备热插拔与服务模式输入设备采集尚未真机复验。
- **显示我的光标（白板覆盖层）**：参照 RustDesk `src/whiteboard/*` 实现；主控端用 `SessionOptionMsg.show_my_cursor` 开关，白板客户端将鼠标移动每 4 次发送一次、300ms 定时补发最后一次待发移动，左键点击先补发待发移动再在最新位置触发 500ms 涟漪；被控端 `HostBackend::create_whiteboard` 创建平台覆盖层（Windows 为置顶、透明、点击穿透、跳过任务栏的分层窗口，覆盖全部显示器的虚拟桌面；绘制使用 `tiny-skia`、`ttf-parser`、`fontdb`，箭头多边形、涟漪半径/透明度与名称白底文字照搬 RustDesk `whiteboard/windows.rs`、`win_linux.rs`、`server.rs`），颜色由 `str2color` 按主控端设备标识生成，文字取主控端设备名；关闭选项或会话结束时清空并退出覆盖层；原自制 `InputEvent::PeerCursor` 画面帧叠加实现及协议字段已删除，不保留旧协议兼容。回环集成测试覆盖只读模式下开关、移动节流、点击涟漪与关闭清理；真实可见桌面的窗口覆盖层效果尚未人工走查。
- **视频 QoS（自适应码率）**：单会话单观看者，完整移植 RustDesk `video_qos.rs` 的延迟基线、启动加速、拥塞确认、超时刹车、动态画面判定与恢复保护规则（含 21 项对照单测）；硬件编码器按 RustDesk `base_bitrate` × `ratio` 计算目标码率、软件 VP8/VP9/AV1 编码器按 `base_bitrate × ratio` 计算目标码率，并在比例变化时通过编码器 `set_bitrate`（硬件 `ICodecAPI`、libvpx/libaom `reconfigure`）动态调整，JPEG 回退路径仍将 `ratio` 映射为质量缩放而非码率控制；经核对 RustDesk 当前 master 仅在服务端 `video_qos.rs` 保留 `AutoAdjustFps` 处理分支（注释说明为兼容预留），客户端未发送该消息，本项目同样只保留模块接口不接入协议；`adaptive_bitrate` 开关在会话建立时读取，修改设置对之后打开的会话生效；延迟探针与视频帧共用 TCP 连接，未在真实弱网/拥塞链路及多种 GPU 驱动上验证主观画质、动态码率效果与延迟表现。
- **会话录制**：公共实现位于 `restdesk-recording`，主控端（`outgoing_`）与被控端传入自动录制（`incoming_`）均保存为 MJPEG AVI，不含音频；文件名 `<incoming|outgoing>_<设备码>_<时间戳>_display<序号>...` 规则参照 RustDesk，本项目封装仍为 MJPEG AVI（非 WebM/MP4）：JPEG 回退路径直接写入，硬件 H.264/H.265 与软件 VP8/VP9/AV1 帧在录制开启时由 RGB 按需转为 JPEG 再写入（未录制不转码）；参照 RustDesk 的 `MIN_SECS = 1`，收尾时不足 1 秒的录像自动删除（未收到画面不创建文件），被删除的短片段不计入保存列表与时长；设置页「录制」支持「自动录制传入会话」与「自动录制传出会话」（均默认关闭；传入由被控端按本机设置录制到其录像目录，服务模式默认写入 `%ProgramData%\RustDeskLocal\recording`、可经配置 `service_recording_dir` 或设置页「更改」自定义为绝对路径并热更新，不依赖主控端录制权限；传出连接成功后在本机录制，受录制权限约束），并参照 RustDesk 展示传入/传出目录、支持点击打开存在目录与「更改」用户与服务录像目录（配置 `recording_dir` / `service_recording_dir`，选定即保存，对之后开始的会话生效）；会话录制权限除认证时随 `AuthResult` 下发外，被控端会话中关闭「会话录制」会发送 `PermissionInfo` 帧携带最新权限位（含 `Permissions.recording=false`），主控端读线程收到后立即调用会话停止录制并广播权限变化事件，桌面端同步置灰录制按钮并提示「被控端已收回会话录制权限，录制已停止」；被控端关闭录制权限不影响被控端本机按设置进行的 incoming 自动录制（由 `permission_monitor_loop` 监听权限并推送 `PermissionInfo`，与 RustDesk `SwitchPermission("recording", false)` → `PermissionInfo` → `update_record_state()` 行为一致）；设置页/本机页权限列表与 IPC 已接入「会话录制」；AVI 结构、索引与拆分逻辑、非 JPEG 帧转码、传入/传出自动录制与权限实时收回均由单元/集成测试校验，自动录制 GUI 流程与两台真机跨机传入录制尚未人工走查，尚未用第三方播放器人工复验长录像与 4 GiB 自动拆分。
- **自动化与实机验证缺口**：release `--selftest` 已在本机可见桌面通过（真实截屏、加密回环，协商为 H.264 硬件编码，5 帧全部经硬件解码且帧解码校验成功），跨机流程仍待真机复验；硬件与软件编解码已由平台单测（Media Foundation H.264/H.265 硬件编码器/解码器探测、160x120 合成帧编码→解码 RGB 往返、640x480 编解码器创建与无硬件优雅回退；libvpx/libaom 软件 VP8/VP9/AV1 往返、I420/RGB 互转、动态码率与错误格式拒绝）、协议协商单测、主控端编解码偏好/硬件开关单测、主控端软件帧解码单测、被控端协商单测、录制 RGB 帧转码单测与主控端×被控端回环集成测试（自动顺序共同格式视频解码帧、关闭硬件后软件编码解码帧、指定 VP8 偏好解码帧、关闭协商自动回退 JPEG）覆盖，本机实测硬件编码支持 `[H264, Hevc]`、硬件解码支持 `[H264]`；不同 GPU/驱动组合、真实跨机硬件画面与回退路径仍需真机复验；多会话标签页的纯逻辑（标签标题、截断、关闭后焦点转移）由单测覆盖，真实多会话切换/关闭/新建连接 GUI 交互待两台真机走查；DXGI 桌面复制在当前自动化环境 `DuplicateOutput` 返回拒绝访问（`0x80070005`），已验证「优先 DXGI → 自动回退 GDI」可正常抓帧，真实 DXGI 采集路径需在普通物理桌面环境手动执行 ignored 冒烟测试 `真实_dxgi_采集一帧并复用缓存` 复验；受“禁止本机连本机”约束，真实跨机 GUI 会话（多显示器切换、隐私屏+键鼠锁定、双向剪贴板图片/文件、Unicode 文本直传、Win 键粘滞、托盘唤醒、开机自启与防火墙规则）尚未在两台真实电脑上手工验证；切换控制端由回环集成测试与桌面端服务模式反向回连/联动集成测试覆盖，两台真机 GUI 确认框/自动回连/切回按钮及真实 SCM 服务安装下的联动尚未人工走查。远程音频方面，本机真实音频设备环回采集/默认输出测试与真实 `SystemBackend` 音频端到端冒烟测试已手动通过，音频输入设备列表与热切换重建由单测/回环集成测试覆盖，但真实麦克风采集、设备热插拔、跨两台电脑的听感/延迟、锁屏或服务模式下的音频行为、GUI「音频输入」下拉框、「声音」开关与「远程音频」权限复选框的界面交互尚未人工走查；「自动录制传出会话」设置项、连接后自动开始录制以及设置页录像目录展示/打开/更改（含服务录像目录自定义与 worker 热更新）仅经单测与源码核对验证，尚未真机 GUI 走查；查看摄像头已由协议/平台单测与两条回环集成测试覆盖（仅授予摄像头权限、摄像头切换、拒绝输入/剪贴板、未授权与无摄像头失败原因），真实 USB/内置摄像头枚举、分辨率设置失败回退、桌面端专用界面与服务模式摄像头采集尚未真机走查。

## 9. 测试策略

| 层级 | 内容 | 数量（当前） |
| --- | --- | --- |
| 协议单测 | 分帧/拆包、上限与畸形帧、控制消息 protobuf 线格式与二进制负载往返（含显式字段标签字节断言、缺省字段默认值、非法/截断 protobuf 与越界枚举拒绝、`InputEvent` oneof）、HMAC 向量、加密协商与 HKDF 密钥派生、临时 X25519 密钥交换/弱公钥拒绝、Ed25519 握手签名校验与身份固定（TOFU）、审批/验证/权限（含 `Permissions.audio`/`Permissions.recording`/`Permissions.camera` 与 `PermissionKind::Audio`/`PermissionKind::Recording`/`PermissionKind::Camera`）、IP 规则、合并显示器边界、文件管理器请求响应报文、聊天消息校验、TOTP 标准向量与时间漂移校验、端口转发报文编码、受信任设备授权报文、系统动作报文、音频格式校验（`AudioFormatMsg` 采样率/声道）与 `AudioControlMsg` 往返、`VoiceCallRequestMsg`/`VoiceCallResponseMsg` 往返、`SessionOptionMsg` 会话选项往返与可选字段缺省语义、切换控制端一次性 UUID 生成/校验与 `SwitchSidesMsg`/`AuthRequest.switch_uuid` 往返、`TestDelayMsg` 延迟探针往返、文件名与相对路径清洗、设备码派生与 LAN 地址判断、摄像头连接类型/权限/失败原因与 `SessionInfo.conn_type` 往返、远端光标 `CursorPosition`/`CursorData` 帧与报文往返/尺寸热点与 RGBA 长度校验/越界拒绝、大剪贴板分块编码/完整重组/单帧阈值/总大小与块数超限/乱序缺块与非法分块头拒绝、`DisplayList`/隐私屏 `VirtualDisplay` 模式报文往返、`PermissionInfo` 实时权限推送、`MultiClipboards` 多格式报文校验（含压缩与解压上限）、已移除旧剪贴板帧编号 6/19/24 被拒绝、`VideoCodecKind` 协商字段（H264/Hevc/Vp8/Vp9/Av1 及非法编号拒绝）、软件视频编码编号与名称稳定性、`VideoCodecPreference` 选项顺序与名称稳定性、13 字节视频帧头（含逐帧 codec）与 `VideoCodecRequest` 帧往返、`VideoCodecUpdateMsg` 会话内切换候选列表往返/过滤/非法值拒绝、`FileTransferDigest` 压缩分块与续传元数据、远程终端 `TerminalActionMsg`/`TerminalResponseMsg` 往返与 zlib 压缩解压上限、`AuthRequest.terminal_service_id`/`terminal_persistent` 与 `ConnType::Terminal` 权限校验、`PortForwardChannel` 单帧 oneof 字段编号与旧帧 28..31 拒绝、`tunnel` 权限位编解码与默认值、`RecvWindow`/`SendCredit` 窗口记账与阻塞唤醒 | 88 |
| 传输单测 | `Conn` 读写与超时、端口转发帧 128 KiB 上限在分配负载前拦截、帧级 `FrameCipher` AEAD 加解密与篡改检测、发现报文 protobuf 往返/非法报文与魔数过滤、`DeviceBook` 去重与超时、主动查询回复、单播目标 | 25 |
| 平台单测 | 键码映射（含 AltGr/OEM/多媒体扩展键）、Unicode 文本注入与修饰键/坐标归一化、多显示器枚举与按序号采集、合成/合并屏幕源、BGRA 带行跨距转换、DXGI 显示器矩形匹配与旋转判断、记录型输入、内存剪贴板（文本/富文本/图片/文件互斥，SVG 与 Excel XML 扩展、MultiClipboards 多格式同时读写）、真实剪贴板 CF_HDROP 与图片/HTML/RTF/SVG/Excel XML 读写、`CF_HTML` 头偏移、隐私屏（含 Auto 降级顺序与虚拟显示隐私屏模式列表/分辨率选择）、输入桌面切换与桌面名、系统辅助与默认接收目录、默认录像目录（`Videos/RustDeskLocal`）与服务模式录像目录（`ProgramData\RustDeskLocal\recording`）及本地时间戳格式、服务接收目录、音频采样率/声道映射、`rechannel` 下混、照搬 RustDesk `audio_resampler.rs` 的 `AudioResampler`/`FixedFrameAudioResampler`（跨块连续、降采样、固定帧切包、非法配置拒绝）、白板节流状态机（移动每 4 次发送、300ms 补发、点击先补发再 500ms 涟漪、Clear/Exit）、白板绘制（`argb_to_rgba`、涟漪范围、光标像素与 Clear、点击动画标记）、合成采集与内存输出、音频输入设备枚举（无空项且不重复）、共享音频编解码与播放线程（同格式解码、重采样声道转换、非法包/不支持格式、格式切换清缓冲、线程启停与语音采集、欠载与清空跳变 5 ms 淡变去点击、输出流错误过滤与回调超时自动重建默认输出流）、放大镜采集支持探测、放大镜模式隐私屏开关与标记、放大镜像素格式过滤、摄像头帧跨距转换（正跨距与自下而上跨距）、远端光标形状内容 id 与尺寸校验、Windows 光标位图（彩色透明/无 alpha 回退 mask/单色 AND+XOR）转 RGBA 与 1px 描边换算、虚拟显示驱动包路径检测/状态查询/模式选择、Media Foundation 硬件编解码探测与合成帧编码→解码 RGB 往返（H.264/H.265 硬件编码器与解码器按本机能力创建或优雅回退）、软件 VP8/VP9/AV1 编解码往返与动态码率（含 I420/RGB 互转、首帧关键帧、动态改码率后帧间编解码、解码器拒绝空帧/错误格式/非 I420 输出）、硬件与软件编解码基础码率/比例公式（1080p 均衡比例 H264=2778/HEVC=2083/软件=1389）、编解码编号与能力列表顺序、硬件编码器分辨率基准码率与画质比例映射、硬件编码器运行时 `set_bitrate` 调整验证（无硬件环境跳过）、HEVC 硬件编码器强制关键帧（首帧与后续强制请求输出关键帧 NAL 类型校验，无 HEVC 硬件编码器时跳过）、远程终端管理器（ConPTY/管道回退、输入输出泵、尺寸调整、持久终端服务复用与重放最近输出、多终端会话列表与逐个恢复、清理与 ID 唯一性）、Windows helper 帧编解码格式（另含 6 项 ignored 冒烟测试：1 项真实音频设备环回/输出、2 项真实交互桌面 DXGI/GDI 抓帧、2 项真实交互桌面放大镜抓帧与隐私遮罩排除、1 项真实当前光标位置与形状采集） | 103（+6 ignored） |
| 被控端单测 | `AuthGuard` 限速、`HostState` 双密码/验证方式/审批/默认权限/IP 规则/加密模式/占位/隐私标志/受信任设备校验与过期清理、DXGI 采集开关状态与 `ScreenCaptureOptions` 透传到单屏/全屏创建、`SessionGuard`、`SwitchRegistry`（按对端设备码一次性消费、过期与清理、发起切换校验）、`encode_jpeg` 与 `downscale_rgb`、`FileReceiver`、目录操作（列目录排序与隐藏项、新建校验、递归删除、根目录与相对路径防护、权限拒绝响应）、测试替身后端双显示器/摄像头/隐私/系统动作/音频记录（记录每次采集请求的输入设备名、区分屏幕与摄像头创建计数）、`HostState` 自适应码率开关与 `HostConfig`/`HostState` 透传、`HostConfig.audio_input` 在启动时应用且 `HostState` 可热更新音频输入设备、`HostState` 语音通话请求/接听/拒绝/挂断状态切换、`HostConfig.auto_record_incoming`/`recording_dir` 在启动时应用且 `HostState` 可热更新开关与目录（空目录回退默认）、`Permissions.recording` 默认开启与权限读写、视频编码协商（主控端能力偏好/空列表/无共同格式回退 JPEG、H264/Hevc/Vp8/Vp9/Av1 与软件格式优先顺序）、`StreamControl` 会话内视频编码偏好更新（候选切换、回退状态清除、空列表 JPEG）、完整会话流程、视频 QoS（延迟基线、启动加速、抖动确认、超时刹车、恢复保护、静态/动态比例恢复、多观看者独立确认、JPEG 质量缩放边界共 21 项对照测试）、`str2color` 光标颜色哈希与 RustDesk 一致、端口转发多路复用（非局域网目标拒绝、多通道复用回显、权限拒绝新通道、接收窗口违规立即移除并关闭该通道）、端口转发窗口流控与权限实时校验 | 92 |
| 录制单测 | MJPEG AVI 头部/帧块/索引、单帧默认间隔与空写入器、非法帧与时间戳回退拒绝、`outgoing_<设备码>_<时间戳>_display<序号>_mjpeg.avi` 与 `incoming_<设备码>_...` 文件名及非法字符清洗、切换显示器/分辨率变化/时间戳回退自动拆分文件、未收到画面停止不留空文件、不足 1 秒录像收尾自动删除且不记入保存列表、不可写目录报错、被控端方向原始 JPEG 帧写入生成 incoming 文件、硬件帧 RGB 按需转码 JPEG 写入 | 10 |
| 主控端单测 + 集成 | `ConnectError` 文案、`FileTransferUpdate`、文件回复等待表分发、端口转发多路复用客户端单测（通道状态机、窗口更新）、软件视频 VP8/VP9/AV1 帧经主控端解码回填 RGB、编解码器偏好与硬件开关决定候选与通告顺序（自动 H.265 > H.264 > AV1 > VP9 > VP8、关闭硬件回退软件、指定硬件偏好回退软件、指定软件格式、过滤本机能力、默认 ConnectOptions）、会话内视频编码切换运行时（过渡期保留旧编码、收到新编码后收窄候选、JPEG 回退、未启用协商仅接受 JPEG）；集成：连接/认证失败、双重认证验证码校验与受信任设备免验证码/错误令牌拒绝、审批接受/拒绝/密码+审批、一次性密码轮换、验证方式、权限拦截与实时切换、IP 黑名单、加密模式冲突与强制加密、前向保密与 Ed25519 身份固定（首次连接固定公钥、指纹变化拒绝、切换回连沿用身份固定表）、合并显示器切换、富文本剪贴板双向与 MultiClipboards 多格式同时复制、文件管理器列目录/新建/删除/重命名/上传到指定目录与权限限制、文字聊天双向与空消息校验、系统快捷动作权限与结果回传、端口转发回显与非局域网目标拒绝、多通道端口转发 1 MiB 窗口流控与隧道权限实时收回（已建立通道继续转发、新通道被拒绝）、旧端口转发帧 28..31 拒绝、回环完整流程、隐私屏+锁定回退、隐私屏 Magnifier 兼容模式先切放大镜采集再开关遮罩并在关闭后恢复普通采集、隐私屏 VirtualDisplay 模式请求透传并开启锁定、显示器热插拔推送列表并在当前显示器移除后自动回退主显示器、只读会话仍可显示我的光标白板且不注入输入（被控端记录白板光标与点击事件、关闭时清空且无按键注入）、目录递归发送、128 KiB 分块压缩续传、取消、剪贴板图片双向、远端剪贴板文件拉取与按路径下载、远程音频采集发送与开关/权限控制及音频输入设备热切换（重建采集并重新下发 `AudioFormat`）、未授予音频权限不发送、语音通话请求拒绝/接听/挂断与音频源切换为默认麦克风、切换控制端免密回连/伪造与重放拒绝/一次性 `SwitchBack`/二次切换、会话录制写 AVI/重复开关报错/断开自动收尾/未授予录制权限拒绝、被控端实时收回录制权限时主控端立即停止录制并更新权限快照、被控端开启传入自动录制生成 `incoming_` 录像且不依赖主控端录制权限/默认关闭不产生录像、会话结束后锁定选项在断开时按键鼠权限与中途开关状态决定是否锁定被控端、查看摄像头会话仅授予摄像头权限并可切换摄像头且拒绝输入/动态权限改动、查看摄像头在未授权或无摄像头时返回明确原因、独立文件传输连接仅开放文件权限/不创建屏幕采集源/不推流/拒绝输入与剪贴板/支持目录浏览与上传下载/实时收回权限且未授权返回明确原因、远端光标位置/可见性与形状按变化增量同步（首次发全量、位置变化只发位置、隐藏不携形状、形状变化发新 id、稳定后不重复发送）及文件传输/摄像头会话不发光标帧、发送目录到被控端剪贴板仅顶层目录条目、被控端剪贴板目录递归拉取（含空目录/顶层重名映射/按路径下载目录拒绝）、大文本与大富文本剪贴板分块双向同步、视频编解码协商优先首选共同格式并收到解码 RGB 帧（按自动顺序 H.265/H.264/AV1/VP9/VP8 过滤本机能力，软件格式始终可用时必有共同格式；无可用时验证自动回退 JPEG 分支）、关闭视频编码协商时始终回退 JPEG、关闭硬件编解码时协商软件 AV1/VP9/VP8 并收到解码帧、指定 VP8 偏好时协商 VP8 并收到解码帧、会话内切换视频编解码器（同一连接从 VP8 切换到 VP9，不重连、收到 `VideoCodecChanged` 与 VP9 解码 RGB 帧，未启用编解码协商的会话拒绝切换请求）、会话内热切换硬件编解码开关（同一连接关闭硬件从 H.264 切到软件 AV1/VP9/VP8，再开启切回硬件并收到解码 RGB 帧；无硬件时优雅跳过）、远程终端连接与权限隔离（仅终端权限、拒绝屏幕/输入/剪贴板/文件、权限实时收回立即销毁 shell）、持久远程终端断线重连恢复同一会话并重放输出（另含 1 项真实 `SystemBackend` 音频端到端 ignored 冒烟测试，已手动通过） | 16 + 73（+1 ignored） |
| 桌面程序单测 | 参数解析（含后台服务参数）、配置读写与跨平台密文/密钥文件缺失与篡改校验/不同密钥隔离/拒绝旧版明文字段、被控端 Ed25519 身份私钥加密持久化与首次生成稳定、`dxgi_capture` 与 `adaptive_bitrate` 默认开启/旧配置兼容/持久化与映射到 `HostConfig`、热更新到 `HostState`、`audio_input`（默认空/保留原样不裁剪/超长清空/持久化/映射到 `HostConfig` 与热更新到 `HostState`）与 `auto_record_outgoing`（默认关闭/持久化）与 `auto_record_incoming`（默认关闭/旧配置兼容/持久化/映射到 `HostConfig` 的开关与录像目录/热更新到 `HostState`）与 `recording_dir`（默认空/旧配置兼容/持久化/裁剪空白/空值回退默认目录/本地录像目录映射）与服务 `service_recording_dir`（默认空/旧配置兼容/持久化/裁剪空白/仅绝对路径生效、空值与相对路径回退默认服务目录/映射到 worker）、服务 IPC 帧编解码与快照/回复往返、服务模式切换控制端反向回连与桌面端联动（`register_switch_expect` → `pending_switch` 快照/一次性 `take_switch_outbound` → `--connect --switch_uuid` 回连参数与身份固定表复用）、IP 规则文本解析、日志轮转、键码映射、键盘快捷键（默认绑定与首次启用播种/显式清空不再播种、匹配要求启用且未透传/非空修饰键/键名与修饰键集合完全一致、未知动作匹配、修饰键规范化与显示顺序、录制键名映射与不支持按键判定、冲突替换/清除/恢复默认、JSON 往返与损坏回退、动作分组完整性、显示器循环切换）、帧解码与会话视图纯函数（JPEG 解码与硬件 RGB 帧直接构造 `ColorImage`、RGB 帧按需转 JPEG 供截图缓存、坐标/滚轮/修饰键/画质预设/显示器标签含全部显示器/多格式与文件签名/远程文件管理器状态过滤与重置/本地目录列表排序与隐藏过滤/统计、独立窗口裁剪与带偏移坐标映射）、目标地址解析、禁连本机、文件对话框缓冲解析、防火墙命令、系统集成与托盘图标、时间格式化、自动更新（Release 资产检查、版本比较、签名更新元数据解析与验签、下载内容大小与摘要校验）、远端截图保存 PNG 与最新帧缓存、截图路径扩展名规范、会话录制按钮状态与 IPC 录制权限枚举序列化映射、远端光标在单屏/负坐标裁剪/全屏合并视图下的原点、缩放与热点换算及越界/隐藏/零尺寸不绘制、多会话标签（标签标题 `@hostname` 追加规则、截断与关闭后右侧优先/左侧其次/清空回主页）、远端剪贴板批量下载顶层目录映射（同时避让磁盘已有目录与同批预留名称）、脱敏诊断包（配置摘要/日志脱敏、ZIP 结构与敏感字段排除、CRC32 标准向量、`--export-diagnostics` 参数解析、`zip` 扩展名规范化、`video_codec_preference` 与 `hardware_codec` 默认值/旧配置兼容/持久化与全部偏好序列化往返）、远程终端桌面端（多标签新建/切换/关闭、打开前输入暂存、`persistent_sessions` 自动补建恢复标签、终端编号定位输出与退出、持久模式最后标签保留规则、会话视图终端渲染/按键映射/权限收回清理、会话终端 service_id 自动保存与重连携带、连接对话框默认保留终端会话选项、`--terminal-helper` 参数入口） | 121 |
| 更新验签单测 | Ed25519 签名元数据往返与制品选择、篡改/错误公钥拒绝、签名格式与非规范 Base64 拒绝、版本/标签不匹配与密钥标识不一致、摘要/大小/URL/文件名/选择器唯一性校验、Release 标签与 RFC 3339 时间校验、本地制品集合校验、种子与签名工具流程 | 10 |
| 实机 | 全工作区 538 项自动化测试通过、另 7 项 ignored 冒烟测试（2 项真实音频设备已手动通过、2 项 DXGI/GDI 真实抓帧中回退 GDI 路径已手动通过、2 项放大镜真实抓帧与隐私遮罩排除已手动通过、1 项真实光标采集已手动通过，真实 DXGI 路径待普通物理桌面复验）；本机实测 Media Foundation 硬件编码支持 `[H264, Hevc]`、硬件解码支持 `[H264]`，平台单测覆盖可用设备上的合成帧往返，软件 VP8/VP9/AV1 编解码往返与动态码率由平台单测、协议/主控端单测、被控端协商单测与主控端×被控端回环集成测试覆盖；release 构建 PE subsystem=2；GUI 冒烟（侧边栏/本机/设备/收藏/最近/设置/连接对话框/设置持久化）截图验证；后台服务安装/启动/会话 0 服务 + 会话 1 worker/端口监听/重启时 worker 优雅重建/卸载均已实机验证；`--selftest` 已在本机可见桌面通过（真实截屏、加密回环，协商为 H.264 硬件编码，5 帧全部经硬件解码且帧解码校验成功），锁屏/UAC 安全桌面与 Ctrl+Alt+Del 需在真实锁屏/UAC 场景复验；远程音频与语音通话需跨机听感/延迟、锁屏与服务模式及 GUI 交互人工复验；切换控制端需两台真机 GUI 与真实 SCM 服务安装下的回连联动人工复验；视频 QoS 需真实弱网/拥塞链路验证；会话录制需两台真机及第三方播放器复验；硬件编解码需不同 GPU/驱动组合与两台真机画质/延迟复验；音频输入设备选择与自动录制传出/传入会话需真机 GUI 复验，跨机传入录制需两台真机复验；快捷键配置页与远程会话快捷键触发需 GUI 交互人工复验；远程终端桌面端 vt100 界面、连接对话框断线保留开关与 Windows 登录用户 helper 的 SYSTEM 服务模式路径尚未人工走查 | 手工 |

合计 **538 项通过的自动化测试**（协议 88、传输 25、平台 103（+6 ignored）、被控端 92、主控端 89（16 单测 + 73 集成，另 +1 ignored）、录制 10、更新验签 10、桌面端 121），另含 7 项需真实设备/交互桌面的 ignored 手动冒烟测试（2 项音频、2 项 DXGI/GDI 真实抓屏、2 项放大镜真实抓帧与隐私遮罩排除、1 项真实光标采集）；`cargo test --workspace --offline` 全部通过（包括真实剪贴板读写用例），无桌面剪贴板同步干扰的 CI 运行器亦可全绿。Windows 本机通过 `.cargo/config.toml` 的 `target.'cfg(windows)'.runner` 调用 `scripts/test-runner.ps1`，把 Cargo 生成的哈希名测试包复制为 `target/test-bin/<稳定名称>.exe` 后执行，避免每次重建都因新文件名触发防火墙弹窗。

## 10. 持续集成与发布

- 工作流：`.github/workflows/ci.yml`，触发条件为 `main` 分支 push、`v*` 标签 push、Pull Request 与手动触发；同一 ref 的旧任务自动取消。
- 步骤：`windows-latest` 上安装稳定版 Rust 工具链（带 Cargo 缓存，工具链需支持 edition 2024/依赖要求，建议 1.93+）、运行 `cargo fmt --all -- --check` 与 `cargo test --workspace --locked`、`cargo build --release -p restdesk-app --locked`（首次构建 `shiguredo_libvpx`/`shiguredo_aom` 时由构建脚本下载预编译静态库并缓存，需要访问 GitHub Releases）；非 PR 构建下载并校验 SHA256 固定的 `usbmmidd_v2.zip`；由 `scripts/package.ps1` 将 `RustDeskLocal.exe`、`README.md`、`LICENSE`、离线安装/卸载脚本（`scripts/offline/install.ps1` → `install.ps1`、`scripts/offline/uninstall.ps1` → `uninstall.ps1`）以及 `usbmmidd_v2/`（含 `License.txt`）打包为 `RustDeskLocal-<版本>-windows-x64.zip`（离线完整包），并生成 zip 与裸 exe 的 SHA256 校验文件。
- 签名与发布：普通 push `main` 的 CI（fmt / test / release build / package / artifact）以及 `scripts/release.ps1` 使用 GitHub 内置 `github.token`，不需要额外 Secret。推送 `v*` 标签时，若配置了 Secret `RUSTDESK_UPDATE_ED25519_SEED`，`scripts/sign-update.ps1` 从该 Secret 读取 32 字节 Ed25519 种子，先校验派生公钥与 `restdesk-update` 内嵌的 `TRUSTED_UPDATE_PUBLIC_KEY` 一致，再生成并自验 `dist/rustdesklocal-update.json`（含 zip 与 exe 的大小、SHA256、固定下载地址）及 `.sig`；`scripts/release.ps1` 先调用 `gh release create` 创建 Release（若不存在）并上传 zip/exe 与 `.sha256`，随后上传 `.sig`，最后上传 `rustdesklocal-update.json` 供客户端发现更新；已发布更新元数据的 Release 不允许覆盖，修正产物必须使用新 tag。若未配置该 Secret，tag 工作流会跳过签名步骤并以 `-SkipUpdateMetadata` 调用 `scripts/release.ps1`，仍正常创建 Release 并发布离线完整包与校验文件，只是不上传更新元数据（客户端不会自动发现该版本，需手动下载安装）。普通提交的版本号使用 `dev-<短提交>`，仅上传 artifact 不创建 Release。更新签名种子不得提交仓库（本地 `.update-key/` 与 `*.seed*` 已忽略）。