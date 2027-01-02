# RustDeskLocal · 局域网远程桌面

RustDeskLocal 是一个**仅供本地局域网使用**的远程桌面软件，界面与功能参考 RustDesk：被控端显示 9 位设备码与访问密码（随机密码或自定义密码），主控端在同一网段内自动发现设备或手动输入 `IP:端口`，输入密码后即可查看并操作对端桌面。

单个可执行文件（Windows 桌面 GUI），启动即同时具备**被控端**与**主控端**能力，**不需要中转节点、打洞服务器、账号或外网连接**。所有连接受「仅私有网段」策略约束，并**禁止本机连接本机**（回环地址与本机网卡地址都会被拦截）。

> 当前版本：0.1.0，仅支持 Windows 10/11（x64）；隐私屏优先使用 Windows 10 2004 及以上的抓屏排除，旧系统或不支持时自动降级为放大镜（Magnification API）采集，仍不可用时再降级为虚拟显示驱动隐私屏（需要 Windows 10 2004 及以上并随包提供或系统已安装虚拟显示驱动）。

---

## 功能一览

### 连接与安全

- **局域网发现（可开关）**：UDP 广播自动发现在线设备（约 2 秒一次公告，6 秒无公告判离线），可在侧边栏「局域网设备」页勾选/取消「启用局域网自动发现」即时启停并持久化；关闭后仍可手动输入 IP 连接。支持「刷新」与手动添加单播发现目标。
- **密码验证模式**：支持**随机一次性密码**（长度可选 6 / 8 / 10 位，参照 RustDesk 默认使用不含易混淆字符 0/1/l/o 的小写字母与数字；设置页可勾选「数字一次性密码」对应 `allow-numeric-one-time-password`，开启后仅使用 0-9 数字；可一键刷新；参照 RustDesk 临时密码语义，在手动刷新或重启前保持有效，不因成功登录轮换，便于端口转发多映射等建立多条独立登录会话）与**自定义永久密码**（6-64 字符，使用同目录 `config.key` 经 ChaCha20-Poly1305 加密保存，不落盘明文）；验证方式可选「仅随机密码 / 仅永久密码 / 两者均可」，挑战-响应 HMAC-SHA256，密码不在网络上明文传输。
- **连接审批**：可选「仅密码验证 / 密码 + 本机点击同意 / 仅点击同意」。选择点击同意时，被控端本机界面会弹出待审批卡片（显示来源 IP 与主控端名称，60 秒超时），被控端操作者可接受或拒绝；拒绝、超时都会向主控端返回明确原因。
- **会话权限控制**：可分别开关「键鼠控制 / 剪贴板 / 文件传输 / 隐私屏 / 远程音频 / 会话录制 / 查看摄像头 / 远程终端 / 端口转发 / 阻止用户输入」，既可作为新连接的默认权限，也可在已建立的会话中由被控端切换；键鼠、剪贴板、文件、隐私屏、远程音频与会话录制的切换均立即生效（参照 RustDesk 的 `PermissionInfo` 推送：会话中收回「键鼠控制」权限时被控端立即补发已按下按键与鼠标键的抬起事件，并周期清理超过 360 秒的粘键，避免远端卡键；文件传输会话中收回「文件传输」权限时主控端主动断开连接；会话中收回「会话录制」权限时主控端立即停止已开启的录制并同步按钮状态；收回「阻止用户输入」或「键鼠控制」权限时会自动恢复被控端本机输入并回执），查看摄像头会话中仅允许切换「会话录制」权限。
- **IP 白名单 / 黑名单**：支持单个 IPv4/IPv6 地址、CIDR（如 `192.168.2.0/24`、`fd00::/8`）与 IPv4 通配符（如 `192.168.1.*`），黑名单优先，白名单留空表示不限制；被拒绝的连接在密码校验前即被拦截。
- **传输加密可设置**：支持 `关闭（明文）`、`优先加密（默认）`、`强制加密` 三档；在设置页配置被控端策略，在连接对话框选择本次主控端的加密要求。双方支持时启用 **ChaCha20-Poly1305 帧级 AEAD 加密**（所有画面、输入、剪贴板、文件帧）。参照 RustDesk，每次连接使用临时 X25519 密钥交换实现前向保密，会话密钥由共享密钥与完整握手 transcript 经 HKDF-SHA256 派生为方向分离的收发子密钥；被控端使用持久化 Ed25519 长期身份对握手 transcript 签名，主控端校验签名并按设备码固定长期身份公钥（TOFU，指纹不一致直接拒绝连接）；任一方强制、另一方关闭时拒绝连接并给出明确提示。
- **protobuf 线协议**：TCP 控制消息与 UDP 局域网发现报文统一采用 protobuf 二进制编码（`prost`），视频/音频/文件块等大负载仍为二进制帧；剪贴板统一走 `MultiClipboards`（大负载再经 `ClipboardChunk` 分块承载）；`PROTOCOL_VERSION = 1`、发现魔数 `RESTDESK-LAN/1`，线协议不包含 JSON 编解码。本地配置、后台服务 IPC、诊断包与更新清单仍使用 JSON，不属于远程会话线协议；纯局域网 TCP 直连，不引入 KCP。
- **禁止本机连本机**：`127.0.0.1`、`localhost`、`0.0.0.0` 及本机任一网卡 IP 在提交连接前即被拒绝。
- **单会话互斥、暴力破解限速**：同一时间只允许一个主控端；同一 IP 2 分钟内连续 5 次密码错误锁定 60 秒。
- **Windows 后台服务（锁屏/登录/UAC 安全桌面控制）**：参照 RustDesk 的常驻服务架构，可在设置页安装后台服务（需管理员授权）。服务以 LocalSystem 在会话 0 运行，负责拉起并看护当前活动控制台会话内的 SYSTEM worker，worker 负责屏幕采集、键鼠注入、文件接收与局域网发现；因此被控端锁屏、登录界面与 UAC 安全桌面均可采集与操作。桌面端通过本地命名管道与 worker 通信，配置与一次性事件统一为快照；安装后桌面端自动切换到服务模式，卸载后自动切回本地模式。
- **远程系统动作**：会话工具条「操作」菜单支持发送 `Ctrl+Alt+Del`（由后台服务调用 `SendSAS`）、锁定远端与重启远端（需二次确认）；动作受被控端「键鼠控制」权限约束并回传执行结果。
- **阻止被控端本机用户输入（参照 RustDesk `BlockInput`）**：被控端同时授予「键鼠控制」与「阻止用户输入」权限时，主控端工具条显示「阻止用户输入 / 解除阻止用户输入」按钮（默认快捷键 `Ctrl+Alt+Shift+I`），经 `SessionOptionMsg.block_input` 调用 Win32 `BlockInput` 临时阻止被控端本机键鼠输入，并以 `BackNotification.BlockInputState` 回执成功或失败原因；只读模式下仅允许解除。被控端收回相关权限、会话结束或清理会话时自动恢复本机输入，避免把被控端锁死。
- **仅被控 / 仅主控定制模式（参照 RustDesk `hard_config` / `conn-type`）**：在程序同目录放置 `hard_config.toml`（或用环境变量 `RESTDESKLOCAL_HARD_CONFIG` 指定路径），写入 `conn-type = "incoming"` 可制作**仅被控版本**（只接受其他设备连接，隐藏并拦截所有主动连接入口，仅保留「切换控制端」的已验证一次性反向回连）；写入 `conn-type = "outgoing"` 可制作**仅主控版本**（不启动被控端与后台服务 worker、不监听控制端口、不接受后台服务安装，发现服务只被动接收其他设备公告而不再公告自身或回复查询，界面隐藏设备码/密码与本机被控信息）；未配置或其它取值按默认双向模式运行。硬配置不提供界面修改入口，也不随用户配置保存；另支持十项 `hide-toolbar-*` 隐藏远程工具栏入口。
- **无控制台窗口**：release 版本采用 Windows GUI 子系统（PE subsystem=2），启动不弹控制台；debug 版本保留控制台便于诊断。

### 远程会话

- **实时屏幕与键鼠控制**：等比缩放居中显示、鼠标移动/左中右键/滚轮、键盘按键转发、失焦自动释放避免粘键；实时显示分辨率、帧率、码率、延迟。**多格式视频编解码（参照 RustDesk）**：Windows 硬件 H.264/H.265 通过 Media Foundation 枚举并创建硬件编码器（被控端）与硬件解码器（主控端）；软件 VP8/VP9 使用 libvpx、软件 AV1 使用 libaom（与 RustDesk 的软件编解码路径一致，实时模式、CBR、关闭周期性关键帧、首帧与切换显示器强制关键帧），两端握手时在 `AuthRequest`/`AuthResult` 中协商格式，主控端仅通告本机实际可解码的格式，设置页「视频编解码」可设置编解码器偏好（对应 RustDesk 的 `codec-preference`，默认自动，顺序 H.265 > H.264 > AV1 > VP9 > VP8）并开关硬件编解码（对应 RustDesk 的 `enable-hwcodec`，默认开启；关闭后改用软件 AV1、VP9、VP8，指定 H.264/H.265 偏好时回退软件格式，指定 AV1/VP9/VP8 时只请求该格式），并参照 RustDesk 的 `i444` 选项支持 VP9/AV1 软件编码的 4:4:4 真彩色（编码端 Profile 1/I444，默认 4:2:0；主控端在 `AuthRequest.video_i444` 与 `VideoCodecUpdateMsg.prefer_i444` 中声明，被控端仅对支持 4:4:4 的 VP9/AV1 启用并在会话内热重建编码器，主控端按实际解码帧回填色度，画质监测显示 `4:4:4`/`4:2:0`），会话「编码」菜单的「真彩色 (4:4:4)」开关即时生效并持久化为 `i444`，设置保存后对之后打开的会话（含切换控制端回连）生效；远程会话工具条「编码」下拉框与「硬件」复选框可像 RustDesk 一样在会话内即时切换编解码器偏好和硬件编解码开关（`VideoCodecUpdate=49` 帧通知被控端重建编码器继续推流，无需断开重连，并显示当前实际生效编码），切换后同时持久化到设置配置；编码/解码失败、分辨率或驱动不可用、主控端未通告能力时自动回退 JPEG，主控端非 JPEG 解码失败会发送 `VideoCodecRequest` 请求被控端后续统一回退 JPEG；视频帧头逐帧携带 codec 标识，H.264/H.265 原始码流为 Annex B，VP8/VP9/AV1 为各自原始压缩帧。
- **多会话标签页**：参照 RustDesk 的多远程会话标签页交互，主控端可同时保持多个远程连接并在顶部标签栏中切换（标签以设备码为主、`@主机名` 追加，点击 `×` 断开对应会话）；全部会话后台持续轮询画面与事件，仅当前活动标签参与本机剪贴板双向同步，切换/关闭时自动释放已按键鼠与退出全屏；标签栏「主页」可返回本机/设备/收藏/最近/设置页面，「+」直接打开新建连接对话框，连接成功后追加新标签并切换过去；各会话的独立显示器窗口按会话实例隔离，被控端只允许一个主控端连接的互斥约束不变。
- **远端光标同步**：参照 RustDesk 的 `CursorPosition` / `CursorData`，被控端在普通桌面会话中独立轮询鼠标光标（约 30ms）并发送虚拟桌面绝对坐标与可见性，形状按内容 id 去重（仅变化时发送完整 RGBA 形状，附 1px 黑色描边）；主控端按当前显示器/“全部显示器”裁剪视图原点换算位置与热点并叠加绘制，远端光标可见且在画面上叠加显示时隐藏本地系统光标。独立文件传输与查看摄像头会话不发送光标帧。
- **多显示器**：会话工具条显示器下拉框可切换被控端任意显示器，并提供「全部显示器」合并视图（参照 RustDesk 的“显示全部显示器”，按虚拟桌面坐标拼接所有屏幕，负坐标与屏幕间空隙均正确处理，键盘鼠标自动映射回虚拟桌面）；被控端按显示器序号创建采集源，输入坐标自动归一化到当前视口对应的虚拟桌面坐标。**显示器热插拔自动刷新**：被控端每秒枚举显示器/摄像头，列表变化时推送 `DisplayList` 帧；主控端自动更新显示器下拉框与「全部显示器」合并项，当前显示器被拔掉时自动回退到主显示器（或列表首项）并重建采集源，同序号分辨率/原点变化时也自动重建画面。
- **远程虚拟显示器（参照 RustDesk `ToggleVirtualDisplay`）**：被控端在 Windows 后台服务模式下（Windows 10 2004 及以上，沿用随包/已安装的 Amyuni `usbmmidd_v2` 虚拟显示驱动）通过 `AuthResult` 上报 `virtual_display_supported` 与当前活动数量；主控端在桌面会话且具备「键鼠控制」权限、非只读时，于显示器下拉框旁显示「虚拟显示器」菜单，支持 `+` 添加一块（最多 4 块）、`-` 移除一块与「拔出全部」（`display=-1`），隐私屏开启期间禁用操作。被控端按 RustDesk 行为在未授予键鼠权限时拒绝请求，操作成功/失败均以 `VirtualDisplay=54` 帧回执最新数量或错误原因；会话结束时自动复位全部虚拟显示器，避免遗留额外显示器。
- **新连接独立窗口选项（参照 RustDesk `enable-open-new-connections-in-tabs`）**：设置页「远程会话默认选项」提供「在新标签页中打开新连接」（配置项 `enable_open_new_connections_in_tabs` 默认开启，旧配置缺字段默认开启，仅被控模式隐藏该项）。开启时新的桌面远程连接在主窗口标签页中打开；关闭后每个新的桌面远程连接在独立顶层窗口打开（标题为「设备码@主机名 - RustDeskLocal」，主窗口保持当前标签或主页），关闭该窗口即断开对应会话。文件传输、查看摄像头、终端、端口转发与 RDP 连接始终使用标签页；Windows 会话切换自动重连保持原会话所在窗口形态，切换控制端反向回连按当前选项决定；多个独立窗口同时打开时仅最近获得焦点的窗口参与本机剪贴板同步。
- **每显示器独立窗口（Show displays as individual windows）**：参照 RustDesk，被控端有多个显示器时，可在显示器下拉框旁勾选「在独立窗口中显示每个显示器」。开启后从下拉框选择显示器会为其打开独立窗口（主窗口继续显示原显示器，被控端自动切到合并采集流，各窗口按虚拟桌面坐标裁剪出对应显示器并分别映射键鼠输入）；再次选择已打开的显示器会聚焦其窗口，关闭最后一个独立窗口或取消勾选会切回原显示器采集。每个独立窗口支持 F11 全屏、Esc 退出全屏、只读模式与剪贴板/音频等会话共享功能，选择仅保存为全局设置（配置项 `displays_as_individual_windows`），不会自动弹出所有显示器窗口。
- **主工具栏显示器切换按钮**：参照 RustDesk `allow-monitor-switch-main-toolbar`，设置页「远程会话默认选项」可勾选「在主工具栏显示显示器切换按钮」（配置项 `allow_monitor_switch_main_toolbar`，默认关闭）。开启后被控端有多个显示器时，第一行工具条显示「🖥 N」按钮，悬浮提示「切换显示器 (N/总数)」，点击按显示器顺序循环切换；当前为「全部显示器」合并视图时按钮显示 `*`。开启该开关后还可勾选「在折叠工具栏中显示」（`allow_monitor_switch_min_toolbar`，默认关闭），折叠工具栏时同样提供多显示器循环切换按钮。
- **工具栏停靠、折叠与隐藏（参照 RustDesk 远程工具栏）**：远程桌面与查看摄像头会话工具栏为浮动工具栏，可拖动到上/右/下/左任意边缘停靠（需在设置页开启「允许工具栏停靠到任意边缘」，默认固定顶部；拖动靠近另一边缘有 50px 迟滞吸附，位置与比例持久化），支持拖动把手、pin 固定（`pin_toolbar` 快捷键并立即保存）、折叠/展开（设置页「默认折叠工具栏」或 `toggle_toolbar` 快捷键切换；折叠后显示拖动、全屏、展开箭头与可选显示器切换按钮）以及自动隐藏（未固定且光标停留在远程画面内 5 秒后自动折叠）。整个工具栏可通过标签右键菜单或 `toggle_toolbar` 隐藏/显示，隐藏后不遮挡也不拦截画面输入；摄像头会话复用同一套浮动/折叠/隐藏框架。`hard_config.toml` 另支持 `hide-toolbar-display-settings`、`hide-toolbar-keyboard-settings`、`hide-toolbar-screenshot`、`hide-toolbar-switch-sides`、`hide-toolbar-voice-call` 等十项 `hide-toolbar-*` 开关（隐藏对应界面入口并同步禁用快捷键）。
- **查看摄像头（View Camera）**：参照 RustDesk 的 View Camera，连接对话框勾选「查看摄像头」后可仅查看被控端摄像头画面而不进入桌面控制。被控端通过 Media Foundation 枚举并采集第一台可用摄像头（尝试按原生分辨率输出 RGB32 并处理自底向上帧跨距），拒绝桌面输入、剪贴板、文件、隐私屏、聊天等帧，仅接受画面切换、画质/质量、延迟探针与断开；会话内可通过工具条下拉框切换其它摄像头，界面仅提供画面、摄像头切换、全屏、截图与录制；受被控端「查看摄像头」权限约束，未授权或无可用摄像头时返回明确失败原因。
- **独立文件传输连接（File Transfer）**：参照 RustDesk 的「传输文件」连接类型，连接对话框可勾选「传输文件」建立仅用于文件传输的独立会话（与「查看摄像头」互斥）。被控端校验「文件传输」权限后不枚举、不创建屏幕采集源，不推流、不启动剪贴板/隐私屏/聊天/语音等线程，并将会话权限收窄为仅文件传输；主控端拒绝键鼠输入与剪贴板同步，会话界面直接展示文件传输工具条与远程文件管理器窗口，支持目录浏览、新建/重命名/删除、上传与下载。未授权时返回明确失败原因「被控端未允许文件传输」。
- **屏幕采集（Windows）**：参照 RustDesk 默认优先使用 DXGI 桌面复制（Desktop Duplication）采集，可在设置页取消勾选「使用 DirectX 捕获屏幕」改用 GDI；DXGI 初始化或采集失败、显示器旋转、输出非 BGRA8（如 HDR 浮点格式）、锁屏/UAC 等输入桌面切换、`DXGI_ERROR_ACCESS_LOST` 或设备丢失时，当前采集源自动降级为 GDI `BitBlt` 并继续工作；桌面静止时 DXGI 无新帧会复用缓存帧，不中断会话。开关对之后打开的会话与切换显示器生效。
- **画质与性能**：预设（流畅 / 均衡 / 高清 / 原始）、帧率（5-60）、画质档位（10-95）与缩放（25%-100%，被控端采集后降采样）微调；参照 RustDesk 的 `video_qos` 实现**自适应码率**（设置页「自适应码率」，默认开启）：被控端每秒发送 `TestDelay` 延迟探针，主控端原样回显，按含视频排队在内的往返延迟扣除路径基线后自适应调整帧率（初始 15 fps，按回包质量加速/恢复/降帧，探针超 2 秒按秒减半且不低于 5 fps）与码率比例（确认拥塞时下调、每 3 秒最多恢复约 150 kbps）；帧率与画质比例映射到编码器创建参数/JPEG 质量：非 JPEG 编码器按当前分辨率与帧率/画质比例推算目标码率（200 kbps~20 Mbps，分辨率变化时重建），其中 H.264/H.265 按 RustDesk `base_bitrate × 比例 × 低码率倍率` 计算，VP8/VP9/AV1 按 `base_bitrate × 比例` 计算；运行中 QoS 比例变化时硬件编码器通过 `ICodecAPI`、libvpx 通过 `reconfigure`、libaom 通过 `reconfigure` 动态调整码率（不支持时告警一次并保持初始码率），JPEG 回退路径继续把码率比例映射为「用户设定质量 × 当前比例 / 画质档位目标比例」，质量只会下调、不会超过用户设定值，画质档位按 JPEG 质量映射为三档（≤60 流畅、≤82 均衡、>82 高清）。
- **远程音频**：参照 RustDesk 的 `audio_service` 与 `audio-input` 选项，被控端默认通过 Windows WASAPI 环回采集**系统声音**，也可在设置页「音频输入」选择麦克风等输入设备（按设备名匹配，设备已拔出时回退默认输入设备）；按设备格式映射到 8/12/16/24/48 kHz 档位后编码为 Opus（单/双声道、10 ms 一帧、默认 64 kbps），连续约 8 秒静音后暂停编码、检测到声音自动恢复并重发格式；主控端收到格式后创建 Opus 解码器，播放时按本机输出设备重采样与声道转换（重采样照搬 RustDesk `src/audio_resampler.rs` 的流式线性实现，输出缓冲上限 3 秒），非法包忽略不崩溃。工具条「声音」开关可实时向被控端发送启停控制；被控端未授予「远程音频」权限时开关置灰，会话中关闭该权限同样立即停音。音频输入设备保存后立即重建采集并重新下发音频格式，对当前与后续会话生效。被控端无音频设备时后台每 2 秒重试并限频记录日志，不影响画面会话。
- **语音通话（Voice Call）**：参照 RustDesk 的 `VoiceCallRequest` / `VoiceCallResponse`，主控端工具条「语音通话」发起请求，被控端本机页弹出接听/拒绝卡片；接听后被控端音频采集切换为默认输入设备（麦克风），主控端也采集默认麦克风，双方通过同一会话的 `AudioFormat` / `AudioFrame` 双向发送 Opus 音频并本地播放；挂断后恢复原音频输入源；受被控端「远程音频」权限约束。
- **RDP 会话共享（参照 RustDesk `share_rdp`）**：Windows 后台服务模式下默认开启（设置页「启用 RDP 会话共享」可关闭）。被控端检测到多个登录会话（控制台与远程桌面）时在 `AuthResult` 中下发 `windows_sessions`（会话 ID 与 `窗口站:用户名`）；主控端弹出「发现多个 Windows 登录会话」选择框，选择当前会话继续推流，选择其它会话则通过 `SelectedSid=55` 帧请求服务把 worker 切换到目标会话并关闭当前连接；主控端保留本次连接参数，在旧会话断开后等待服务切换并自动重连，重连到目标 worker 会话时自动发送 `SelectedSid` 继续推流（若仍连在旧 worker 会再次请求切换并重试，最多 5 次），无需用户手动重新连接。
- **隐私屏增强**：每台显示器一个置顶遮罩，优先使用 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 对截屏排除（主控端仍可正常看到并操作桌面）；Windows 10 2004 以下或抓屏排除不可用时，参照 RustDesk 自动降级为 Windows 放大镜（Magnification API）采集，并把遮罩窗口加入放大镜过滤列表排除在画面外；放大镜也不可用时进一步降级为虚拟显示驱动隐私屏（插入虚拟显示器、切为主屏并停用物理显示器，关闭或会话结束时恢复原显示拓扑）；可选同时**锁定被控端本机键鼠**（低级键鼠钩子拦截本机输入，放行带远程注入标记的事件，被控端按 `Ctrl+P` 强制解除）。会话结束自动撤下。
- **剪贴板扩展（双向）**：
  - 文本：双向同步，带回环抑制；超过单帧安全阈值的大文本/富文本自动拆分为 `ClipboardChunk` 分块（单块 1 MiB、总上限 64 MiB）并在对端重组，小块直接走 `MultiClipboards` 单帧；
  - 富文本：双向同步 HTML 与 RTF（参照 RustDesk 的 HTML/RTF 剪贴板格式），同时携带纯文本回退，Windows 下以 `HTML Format`、`Rich Text Format`、`CF_UNICODETEXT` 一次性写入，Office/网页/纯文本编辑器都能按各自支持的格式粘贴；
- 扩展格式：参照 RustDesk 增加 SVG 矢量图（`image/svg+xml` / `SVG Image`）与 Excel `XML Spreadsheet` 表格数据，双向同步，Excel 复制单元格可保留格式与公式；
  - 图片：双向同步（PNG/CF_DIB 互转）；
  - **多格式同时复制（MultiClipboards）**：参照 RustDesk 在一次 `MultiClipboards` 消息中同时携带文本、HTML、RTF、SVG、Excel XML、PNG/RGBA 图片等多种格式（Windows 单次写入 `HTML Format`/`Rich Text Format`/`image/svg+xml`+`SVG Image`/`XML Spreadsheet`/`CF_UNICODETEXT`/DIB+PNG），任取一种格式粘贴保持原始排版，避免逐格式同步相互覆盖；大内容由 `ClipboardChunk` 分块承载；已移除旧单格式剪贴板帧与接收分支，收发统一只走 `MultiClipboards`；
  - 文件：主控端复制文件/目录后自动上传并写入被控端剪贴板（被控端 `Ctrl+V` 可粘贴，目录只把顶层目录/文件放入剪贴板）；被控端复制文件或目录后主控端可看到条目列表（含目录与空目录标记），一键递归下载并在本机接收目录保留目录结构，完成后只把成功下载的顶层文件/目录写入本机剪贴板；会话工具条提供「文件复制粘贴」开关（参照 RustDesk `enable-file-copy-paste`，默认开启，只读模式或被控端收回文件传输权限时不可用/忽略），关闭后不再收发剪贴板文件但文本/图片剪贴板同步不受影响；
  - 优先级：文件 > 图片 > 富文本（HTML/RTF/SVG/Excel XML） > 文本；可随时关闭同步。
- **文件传输增强**：
  - 支持多文件、**整个目录递归**（保留目录结构与空目录）、拖拽文件或目录进会话窗口；
  - **双向**：发送到被控端（上传）、按远端绝对路径下载、下载远端剪贴板文件；
  - **断点续传**（`.part` + 元数据指纹，重连后可续传）、**取消传输**；
  - 工具栏下方显示方向箭头、进度条、成功保存路径或失败原因；同名文件自动重命名，路径清洗防目录穿越。
- **独立远程文件管理器**：会话工具条「文件管理器」打开本地/远端双栏窗口。支持左侧本地目录/右侧被控端目录双栏浏览：本地栏可导航路径/上级/主目录/刷新/隐藏文件过滤，选中后一键上传，或通过「上传文件…」「上传文件夹…」上传到当前远端目录；右侧远端列表显示名称/修改时间/大小、文件夹优先，支持双击进入目录、返回历史/上级/主目录/刷新/地址栏跳转、新建文件夹、重命名、删除二次确认（目录递归删除）、下载选中文件或目录到左栏当前本地目录（目录递归保留结构）；受被控端「文件传输」权限实时约束，相对路径、覆盖已有名称与非法名称会被拒绝。
- **键盘模式**：参照 RustDesk 提供「1:1 传输 / 翻译模式 / 传统模式」三种模式，可在设置页选择默认值并在会话工具条即时切换：1:1 传输使用扫描码按被控端键盘布局映射物理键位；翻译模式通过 Unicode 字符直传（中文、emoji 等不依赖被控端输入法）；传统模式发送虚拟键码；Ctrl/Alt/组合键仍走物理按键并同步修饰键。**AltGr 与扩展键**：主控端识别右侧 Alt（AltGr）并下发 `alt_right`，被控端注入 `AltRight`（`VK_RMENU`+扩展键标志），欧洲键盘的 AltGr 字符与组合正常工作；协议键码与 Windows 虚拟键码映射补充了 ISO 额外反斜杠键（`VK_OEM_102`/`OemAx`/`Oem8`/巴西 ABNT C1/C2）以及音量、媒体播放控制、浏览器与启动键，桌面端聚焦会话画面时轮询本机这些 egui 未暴露的扩展键并转发到被控端。
- **Win / Meta 键转发**：物理 Win 键可转发；另提供「Win 键」粘滞按钮（发送 `meta` 修饰状态），可组成 `Win+R` 等组合键而不触发主控端本机开始菜单。
- **流内文字聊天**：参照 RustDesk 会话内文字聊天，主控端工具条「聊天」与被控端本机页「打开文字聊天」均可开启双向聊天窗口（Enter 发送、未读计数、主控端消息自动提醒被控端）；消息走独立 `Chat` 帧，纯文本、去首尾空白、最长 4000 字符。
- **只读模式**：参照 RustDesk「只读」开关，开启后主控端不再发送键鼠与文本输入，并立即释放已按下的按键；仍可观看屏幕、使用文本/图片剪贴板同步、普通文件传输与文字聊天，剪贴板文件复制粘贴在只读模式下不可用。
- **会话结束后锁定**：参照 RustDesk 的 `lock-after-session-end` 选项，工具条勾选后通过 `SessionOption` 帧通知被控端；会话断开（切换控制端除外）且被控端仍授予「键盘/鼠标控制」权限时自动锁定被控端桌面，只读模式下该选项不可用并会临时关闭，退出只读后恢复。
- **快捷键**：参照 RustDesk，设置页「键盘快捷键」可开启远程会话快捷键、设置「透传给被控端」并进入「配置快捷键…」：按分组列出本项目已实现的动作（显示器切换、控制操作、显示、图像质量、键盘、聊天、全屏），支持录制组合键（至少一个修饰键，纯修饰键忽略、不支持按键提示、冲突时可替换）、清除单个绑定、恢复默认绑定（带确认）；配置保存在本机应用配置的 `keyboard_shortcuts` 字段，损坏时仅回退默认值。默认绑定为 `Ctrl+Alt+Shift` 组合（`Del` 发送 Ctrl+Alt+Del、`Enter` 全屏、`←/→` 切换显示器、`P` 截图、`M` 远端光标、`S` 静音、`C` 聊天、`I` 阻止/解除阻止用户输入）；会话中命中后本机执行动作，吞掉该按键的重复与抬起并释放远端已按下的键与修饰键，修饰键全部松开前不向远端残留同步。工具条可分别切换「显示远端光标」与「显示我的光标」（后者通过 `SessionOptionMsg.show_my_cursor` 让被控端在本机屏幕以置顶透明覆盖层显示主控端彩色箭头、名称与点击涟漪，不强制只读，与 RustDesk 白板一致）；工具条「鼠标」菜单与快捷键支持「交换鼠标左右键」（仅左/右键互换，切换前先释放已按下的鼠标键避免远端卡键）、「鼠标滚轮反向」（滚轮增量取反）以及「允许复制粘贴文件」快捷键（对应 RustDesk `toggle_enable_file_copy_paste`，只读或未授予文件传输权限时拒绝并提示）；连接多台显示器且处于单个显示器视图时，「鼠标」菜单还提供「缩放光标」（对应 RustDesk `zoom-cursor`，默认关闭：保持本机光标大小、仅热点对齐远端位置；开启后光标随画面缩放，快捷键 `toggle_zoom_cursor`）、「跟随远端光标」与「跟随远端窗口焦点」（对应 RustDesk `follow-remote-cursor` / `follow-remote-window`：被控端检测光标或前台窗口中心所在显示器变化并下发 `FollowCurrentDisplay` 通知，主控端自动切换到该显示器；开启跟随远端光标时自动保持显示远端光标；合并视图与独立窗口模式下不可用）；工具条第二行「质量监测」开关（对应 RustDesk `show-quality-monitor`）在远程画面右上角显示半透明画质监测浮层，实时列出 `Speed`（kB/s）、`FPS`、`Delay`（毫秒，帧率为 0 时显示 0ms）、`Target Bitrate`（kb）、`Codec` 与 `Chroma`（压缩编码 4:2:0、JPEG 为 -），其中延迟与目标码率取自被控端 `TestDelay` 探针回传值；新动作可在快捷键配置页自行绑定（含 `toggle_zoom_cursor`、`toggle_follow_remote_cursor`、`toggle_follow_remote_window`、`toggle_quality_monitor`），默认不占用按键。另保留 `F11` 本地切换全屏、全屏时 `Esc` 退出全屏。
- **远端截图**：工具条「截图」把当前远端画面另存为 PNG（参照 RustDesk 的截图/另存为；按需重新解码最近一帧 JPEG，不常驻整帧位图）。
- **会话录制**：参照 RustDesk 的主控端录制与服务端录制，公共录制实现抽取到 `restdesk-recording`。工具条「录制」按钮可随时开始/停止（被控端未授予「会话录制」权限时按钮置灰）；设置页「录制」可分别勾选「自动录制传入会话」（被控端本机按设置自动录制，不依赖主控端录制权限）与「自动录制传出会话」（连接成功后自动开始，受录制权限约束）。主控端录像默认保存到 `<用户目录>\Videos\RustDeskLocal\outgoing_<设备码>_<时间戳>_display<序号>_mjpeg.avi`；本地模式被控端传入录像默认保存到 `<用户目录>\Videos\RustDeskLocal\incoming_<设备码>_<时间戳>_display<序号>_mjpeg.avi`，后台服务模式保存到 `%ProgramData%\RustDeskLocal\recording`，可在设置页「录制」中通过「更改」自定义（对应 RustDesk 的 `windows-service-video-save-directory`，配置 `service_recording_dir` 仅接受绝对路径，空值或非法路径回退默认服务目录，保存后通知后台服务热更新）。设置页「录制」展示传入目录（仅安装后台服务时）与传出/目录路径，路径存在时可点击打开；用户目录与服务目录均可通过「更改」选择新目录（用户目录对应 RustDesk 的 `video-save-directory`，选中后立即保存，空值回退默认目录），对之后开始的会话生效。本项目录像统一封装为 MJPEG AVI（非 RustDesk 视频流的 WebM/MP4）：JPEG 回退路径直接写入；硬件编码 H.264/H.265 与软件编码 VP8/VP9/AV1 帧仅在开启录制时把主控端/被控端已解码的 RGB 转码为 JPEG 后写入，未录制时不产生额外转码开销；独立后台线程写盘不阻塞推流/收帧，切换显示器、分辨率变化、时间戳回退或达到 AVI 4 GiB 上限时自动另起文件，停止录制、断开会话或关闭窗口时自动写入索引并收尾；参照 RustDesk 的 `MIN_SECS = 1`，收尾时不足 1 秒的录像文件会自动删除并提示未保存。
- **切换控制端（Switch Sides）**：参照 RustDesk 的「切换控制端」，主控端在会话工具条「操作」→「切换控制端…」确认后结束当前会话，被控端自动以免密方式反向回连原主控端并共享其桌面（无需重新输入密码）；通过切换建立的被控会话会在本机页显示紫色「切回控制端」按钮，点击后对方自动再次切换回来。回连仅接受 10 秒内一次性 UUID 且校验对端设备码，仍受 IP 规则、单会话互斥与传输加密约束。

### 界面与系统集成

- **仿 RustDesk 侧边栏**：本机、局域网设备、收藏、最近连接、设置；底部实时显示被控状态与设备码。
- **收藏与最近连接**：设备列表可收藏/取消收藏；成功连接自动记录最近连接（去重、最多 12 条、显示相对时间），支持一键重连。
- **连接对话框**：输入地址与密码，选择本次传输加密要求，可勾选「查看摄像头」建立仅查看摄像头会话，或勾选「传输文件」建立独立文件传输会话（两者互斥），给出中文错误提示（密码错误、被控端忙、加密策略不匹配等）。
- **系统托盘**：关闭主窗口默认最小化到托盘（后台继续提供被控服务），托盘菜单支持「显示主界面 / 退出 RustDeskLocal」，双击托盘图标恢复窗口；可在设置中关闭或配置启动后直接隐藏到托盘。
- **开机自启**：设置页一键写入/删除当前用户注册表 `Run` 项。
- **会话期间保持屏幕常亮**：参照 RustDesk，可分别设置传出会话（本机控制其它电脑）与传入会话（本机被控）期间保持系统与屏幕常亮，默认开启。
- **传入会话移除桌面壁纸 / 自动断开不活跃会话 / 仅主窗口打开时允许连接（参照 RustDesk）**：设置页「远程会话默认选项」新增「传入会话时移除桌面壁纸」（对应 llow-remove-wallpaper，桌面会话授权后清空壁纸并在会话结束时恢复）、「自动关闭不活跃的会话」与超时分钟数（对应 llow-auto-disconnect / uto-disconnect-timeout，默认关闭，超时 0 按 10 分钟回退，键鼠输入、聊天、会话选项与切换显示器刷新活动时间，仅桌面会话生效）、以及后台服务模式下的「仅当主窗口打开时允许连接」（对应 llow-only-conn-window-open，仅安装后台服务后显示，检测同一桌面会话中是否存在当前程序的其它顶层窗口，未打开时拒绝传入连接）；壁纸操作使用 Windows SystemParametersInfoW 并在读取失败时回退当前用户注册表 BackgroundHistoryPath0。
- **双重认证（2FA）、受信任设备与 ID 白名单**：参照 RustDesk，可启用 TOTP 动态验证码校验（RFC 6238，Base32 密钥经本机密钥加密保存），主控端连接时需额外输入身份验证器中的 6 位验证码；通过验证时可勾选「记住此设备（30 天）」，被控端仅保存令牌摘要，设置页可查看与移除受信任设备，期间该主控端免验证码连接。设置页「受信任设备」提供「启用受信任设备」总开关（对应 `enable-trusted-devices`，默认开启；关闭立即清空已有受信任设备与令牌，重新开启后需重新验证并记住设备）。设置页安全设置提供「ID 白名单」（对应 `id_whitelist`，每行一条，留空不限制，支持 `*`/`?` 通配符；被控端在认证前及切换控制端免密回连时均校验，不匹配返回「本机设备码不在被控端 ID 白名单内」，并对失败次数做 1 分钟/累计限流）。
- **设置解锁 PIN**：参照 RustDesk「使用 PIN 码解锁设置」（`unlock-pin`），已安装后台服务时可为设置页设置至少 4 个字符的 PIN 码（加密保存），每次启动进入设置页需先输入 PIN 解锁，留空保存可关闭；未安装后台服务时仅保存配置、不锁定当前本地设置。
- **关闭多个标签前确认**：参照 RustDesk「Confirm before closing multiple tabs」（`enable-confirm-closing-tabs`，默认开启），退出应用时若打开多个远程会话标签，弹窗确认是否断开全部设备，并可在弹窗中取消勾选「关闭多个标签前确认」或于设置页关闭该选项；关闭单个标签、关闭到托盘、自动更新/提权重启不弹该确认。
- **会话间同步剪贴板**：参照 RustDesk `allow-sync-clipboard-between-sessions`（默认关闭），开启后在任一远程会话中收到的文本/图片等剪贴板内容会同步到其他已连接会话的被控端剪贴板，不回传给来源会话；本机系统剪贴板仍只由当前活动标签双向同步。设置页「远程会话默认选项」提供「会话间同步剪贴板」复选框与问号帮助。
- **终端应用复制到剪贴板（OSC 52）**：参照 RustDesk `allow-terminal-clipboard-write` 三态行为，远程终端解析 `ESC ] 52 ; <选择器> ; <base64> BEL/ST` 剪贴板写入请求。本地授权未配置时首次请求在终端顶部显示授权横幅（启用/拒绝），选择后持久化（配置项 `terminal_clipboard_write`：`unconfigured` / `allowed` / `denied`，设置页「允许终端应用复制到剪贴板」复选框对应允许/拒绝）；允许时直接把解码后的 UTF-8 文本写入本机剪贴板，拒绝时丢弃，横幅等待期间后续请求丢弃；手动输入、粘贴与终端显示不受影响。
- **端口转发**：参照 RustDesk 的独立 `ConnType::PortForward` 连接与本地端口转发页面。连接对话框勾选「端口转发」并填写主会话远端目标（默认 `localhost:3389`）；登录时被控端校验 `tunnel` 权限并绑定该目标，会话仅保留端口转发权限且只接受 `PortForwardChannel` 与心跳/断开帧，不采集屏幕、不启动推流/剪贴板/音频/聊天。主控端专用界面每行填写本地端口、远端主机与远端端口添加映射（远端主机与登录目标相同则复用主会话隧道，其它目标参照 RustDesk 为每条映射建立独立 `ConnType::PortForward` 登录会话与独立本地监听），通过 `PortForwardChannel` 多路复用承载多条通道并带 64 KiB 初始 / 256 KiB 通道窗口流控与 128 KiB 帧长上限；每次打开通道都校验与所在登录会话目标一致且权限实时有效，不一致返回「端口转发目标未授权」；会话中关闭「端口转发」权限会实时拒绝新通道并保留已建立通道；被控端只允许连接私有/回环地址。映射按设备键持久化，连接中或失败的规则保留在页面并显示原因。
- **RDP 转发**：参照 RustDesk 的独立 `ConnType::Rdp` 连接与 `port_forward::run_rdp`/`listen(port=0)` 行为。连接对话框勾选「RDP」后可填写被控端 RDP 端口（默认 3389）、用户名与可选密码；设备/收藏/最近卡片右键菜单提供「RDP」与「RDP 设置…」入口（设置按地址加密保存）。登录复用端口转发隧道并绑定被控端 `localhost:<rdp_port>`（同时兼容 `RDP:0` 元目标规范到 `localhost:3389`），被控端仅校验隧道权限与目标合法性。连接成功后主控端监听临时回环端口并自动执行 `cmdkey /delete:localhost`（有凭据时写入 `/generic:localhost` 用户与密码），再用 `mstsc /v:localhost:<本地端口>` 打开系统远程桌面；参照 RustDesk `set_rdp_window_title` 仅跟随本进程启动的 mstsc，每 500 ms 将包含 `localhost` 的窗口标题改写为设备码/主机名显示名直到其退出；专用 RDP 页面显示本地端口并提供「新建 RDP」按钮复用同一隧道再次打开窗口。RDP 端口、用户名与密码按远端地址保存，密码与其它敏感配置一样经跨平台 AEAD 加密落盘，不写明文。
- **自动更新**：设置页可手动检查更新，也可开启启动时自动检查；从 GitHub Releases 读取签名更新元数据（`rustdesklocal-update.json` 与 `.sig`），验证 Ed25519 签名后下载新版 `RustDeskLocal.exe`，按签名元数据校验大小与 SHA256，替换当前程序后自动重启（仅 Windows）。
- **防火墙放行与 UAC 提权**：设置页提供「以管理员身份重启（UAC 提权）」按钮（参照 RustDesk Elevate 通过 `ShellExecuteW(runas)` 重新启动自身，成功后退出当前实例）；防火墙规则块默认折叠，展开后可「一键放行（需管理员权限）」调用 `netsh` 添加 UDP 发现与 TCP 控制入站规则，并展示可复制的命令。
- **脱敏诊断包**：设置页「文件位置」可点击「导出诊断包…」选择保存位置，或命令行运行 `--export-diagnostics <输出.zip>`。诊断包包含 `summary.json`、`config.redacted.json`、脱敏后的桌面端与后台服务日志（`logs/desktop|service/*.log*`）及 `manifest.json`；仅保留版本、系统架构、功能开关与计数，IPv4/IPv6 地址、设备码、主机名与用户目录用户名均替换为占位符，不包含密码、密钥、IP 规则、收藏/最近连接设备或路径。该功能为项目额外排障加固，并非照搬 RustDesk 既有功能。
- **命令行**：`--selftest`（真实截屏 + 本机回环连接自检）、`--export-diagnostics <输出.zip>`（导出脱敏诊断包）、`--version`、`--help`。

---

## 快速开始

### 1. 构建

需要 Rust 稳定版工具链（支持 edition 2024，建议 1.93+）与 Windows 构建工具（MSVC，`stable-x86_64-pc-windows-msvc` 工具链；GNU 工具链无法构建 libvpx/libaom 绑定）。首次构建软件视频编解码依赖时，`shiguredo_libvpx` 与 `shiguredo_aom` 的构建脚本会从 GitHub Releases 下载预编译静态库并缓存，需要网络连接；仓库内 `vendor/shiguredo_libvpx` 为本地修补版（显式将 `g_lag_in_frames` 置 0，关闭 VP9 默认 25 帧前瞻缓冲以避免首帧约 0.8 秒延迟；新增 VP9 Profile 1 与 I444 帧检测/色度平面行数修正以支持 4:4:4 真彩色）。

```powershell
# 调试构建（控制台子系统）
cargo build -p restdesk-app

# 发布构建（LTO、strip；GUI 子系统，无控制台窗口）
cargo build --release -p restdesk-app
```

产物：`target\release\RustDeskLocal.exe`（调试版在 `target\debug\RustDeskLocal.exe`）。

### 离线安装（发布包）

GitHub Release 的 `RustDeskLocal-<版本>-windows-x64.zip` 为离线完整包，解压后包含 `RustDeskLocal.exe`、`README.md`、`LICENSE` 以及安装/卸载脚本：

```powershell
# 当前用户安装到 %LOCALAPPDATA%\Programs\RustDeskLocal，并创建桌面/开始菜单快捷方式
powershell -ExecutionPolicy Bypass -File .\install.ps1

# 可选：以管理员身份运行 PowerShell 后同时安装后台服务
powershell -ExecutionPolicy Bypass -File .\install.ps1 -InstallService

# 卸载（默认保留配置与日志；加 -PurgeData 同时清除用户数据）
powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\RustDeskLocal\uninstall.ps1"
```

也可以不安装，直接运行解压目录中的 `RustDeskLocal.exe`（绿色便携方式）。

### 2. 运行

在两台处于同一局域网的不同 Windows 电脑上分别运行 `RustDeskLocal.exe`（**不能在同一台电脑上自己连自己**）。

- **被控电脑**：打开「本机」页记下访问密码；在「设置」里可改为自定义密码并设置传输加密策略（默认优先加密）。
- **主控电脑**：
  - 打开「局域网设备」页，等待自动发现后点「连接」；或
  - 点「手动输入地址连接」，输入 `IP:21118`，输入密码并选择传输加密要求；需要仅查看被控端摄像头时勾选「查看摄像头」；仅传输文件时勾选「传输文件」；
  - 若关闭了自动发现，仍可手动输入 IP 连接。
- 成功连接后进入会话视图：顶部两行工具条提供显示器切换、画质预设与微调、录制、鼠标（交换左右键/滚轮反向）、操作菜单、隐私屏与锁定键鼠、剪贴板同步、文件复制粘贴、声音开关、文本直传、Win 键粘滞、只读模式、会话结束后锁定、聊天、发送文件/目录、下载远端文件、下载远端剪贴板文件以及传输进度列表；「查看摄像头」会话则显示精简工具条（摄像头切换、画面参数、质量监测开关、全屏、截图、录制、断开）和摄像头画面，开启质量监测后同样在画面右上角显示半透明画质监测浮层；「传输文件」会话显示文件传输工具条并自动打开远程文件管理器窗口。

### 3. 防火墙放行

首次运行时 Windows 防火墙可能弹窗，请勾选「专用网络」允许访问。也可以在「设置」页点击「一键放行（需管理员权限）」，或复制命令以管理员身份执行：

```powershell
netsh advfirewall firewall add rule name="RustDeskLocal 局域网发现 (UDP 21117)" dir=in action=allow protocol=UDP localport=21117 profile=private
netsh advfirewall firewall add rule name="RustDeskLocal 远程控制 (TCP 21118)" dir=in action=allow protocol=TCP localport=21118 profile=private
```

默认端口：**UDP 21117**（局域网发现）、**TCP 21118**（远程控制会话）。

### 4. 命令行用法

```text
RustDeskLocal                              启动图形界面（默认）
RustDeskLocal --selftest                   程序自检：真实截屏 + 本机回环连接，保存证据帧与 selftest-report.txt
RustDeskLocal --selftest --out <目录>      指定自检证据帧输出目录（默认 selftest-output）
RustDeskLocal --export-diagnostics <输出.zip>   导出脱敏诊断包（配置摘要与脱敏日志）
RustDeskLocal --service-status          查看后台服务安装/运行状态
RustDeskLocal --install-service [--from-config <配置>]   安装并启动后台服务（需管理员权限）
RustDeskLocal --uninstall-service       停止并卸载后台服务（需管理员权限）
RustDeskLocal --version / -V               打印版本号
RustDeskLocal --help / -h                  打印帮助
```

后台服务由 Windows 服务控制管理器调用 `--service`（会话 0，LocalSystem）与 `--service-worker --token <令牌>`（活动控制台会话，SYSTEM）运行，日常无需手动执行。发布版为 GUI 子系统，在 PowerShell 中直接运行命令行子命令时建议使用 `Start-Process ... -Wait -PassThru` 或改用调试版查看输出与退出码。

`--selftest` 不注入键鼠、不读写剪贴板，验证「采集 → 编码 → 加密传输 → 解码」链路。需要在**已解锁的可见桌面会话**中运行（锁屏或不可抓屏的远程会话中 GDI `BitBlt` 会失败）。发布版为 GUI 子系统，PowerShell 中请用 `Start-Process .\RustDeskLocal.exe -ArgumentList '--selftest','--out','selftest-output' -Wait` 等待结束后查看报告文件。

---

## 使用说明

### 侧边栏导航

| 页面 | 说明 |
| --- | --- |
| 本机 | 设备码、一次性密码（显示/隐藏/复制/刷新）、待审批卡片（接受/拒绝、倒计时）、当前会话权限复选框、允许被控开关、连接地址、当前被控状态（主控端、隐私屏、键鼠锁定、加密状态、累计会话数）、文件接收目录与最近接收文件；永久密码在设置页「安全与访问控制」中修改；通过切换控制端接入的会话额外显示「切回控制端」按钮。 |
| 局域网设备 | 自动发现开关、刷新、单播发现目标、在线设备列表（连接 / ☆ 收藏），以及手动输入地址连接。 |
| 收藏 | 已收藏设备地址列表，显示在线状态，可一键连接或取消收藏。 |
| 最近连接 | 最近成功连接的设备与相对时间，可重新连接、收藏或清空记录。 |
| 设置 | 控制端口、帧率上限、JPEG 质量、屏幕采集、自适应码率、音频输入设备（系统声音/麦克风）、传输加密（关闭/优先/强制）、「安全与访问控制」（一次性密码长度、验证方式、永久密码、审批方式、默认会话权限、IP 黑白名单）、会话默认选项（含在新标签页中打开新连接、主工具栏显示器切换按钮、默认折叠工具栏与工具栏停靠边缘）、录制（自动录制传入会话、自动录制传出会话、传入/传出录像目录展示与打开、更改用户与服务录像目录）、系统集成与后台运行、防火墙放行（规则默认折叠）与 UAC 提权重启、安全说明。 |

### 会话工具条

- **第一行**：连接状态、主机名与设备码、加密状态、显示器下拉框、画质预设、画质微调面板、分辨率/参数/实时帧率/码率/延迟、截图、录制、操作（切换控制端 / Ctrl+Alt+Del / 锁定远端 / 重启远端）、全屏、断开连接。存在远程会话时窗口顶部显示多会话标签栏（主页 / 各会话标签 / `+` 新建连接），会话全屏时隐藏、退出全屏后恢复。
- **画质微调**：展开后可调帧率（5-60）、JPEG 质量（10-95）、缩放（25%-100%）并应用；自适应码率由被控端根据延迟探针自动执行，可在设置页开关（对之后打开的会话生效）。
- **第二行**：隐私屏、锁定被控端键鼠、阻止用户输入（仅同时具备键鼠与阻止用户输入权限时显示）、剪贴板同步、文件复制粘贴、声音、文本直传、Win 键粘滞、只读、会话结束后锁定、聊天、发送文件、发送目录、下载远端文件、下载远端剪贴板文件。
- **声音**：默认开启，点击可随时开启/关闭被控端系统声音播放；被控端未授予「远程音频」权限时置灰不可点。
- **语音通话**：点击「语音通话」向被控端发起通话请求，被控端接听后按钮显示「● 通话中」，再次点击挂断；等待接听时显示「等待接听…」，被控端拒绝后恢复为「语音通话」。
- **下载远端文件**：输入远端绝对路径下载到本机接收目录。
- **远端剪贴板文件**：展示被控端剪贴板文件列表，可单个下载或“下载远端剪贴板文件”全部保存并写入本机剪贴板。
- **传输列表**：上传显示 `↑`、下载显示 `↓`，进行中显示进度条与「取消」，完成后显示保存路径或失败原因，8 秒后自动收起。

### 后台服务模式

设置页「后台服务」可安装或卸载 Windows 服务（安装/卸载通过 UAC 提权，状态卡片实时显示服务状态）：

- 未安装时被控端在当前桌面进程内直接运行，功能不受影响；
- 安装后服务自动启动，桌面端自动切换到服务模式并与 worker 共用 `%ProgramData%\RustDeskLocal\config.json`（敏感字段使用同目录 `config.key` 经 ChaCha20-Poly1305 加密，服务与交互用户均可解密）；
- 服务模式下可采集并控制锁屏、登录界面与 UAC 安全桌面，并支持 `Ctrl+Alt+Del`；
- 卸载后桌面端自动切回本地模式，并把共享配置写回当前用户配置。

### 隐私屏与锁定键鼠

勾选「隐私屏」后被控端所有显示器显示置顶遮罩并对截屏 API 不可见；勾选「锁定被控端键鼠」后，被控端本地键盘鼠标输入会被拦截（远程注入的事件带标记正常放行），被控端操作者可按 `Ctrl+P` 强制解除锁定。隐私屏实现按 `Auto`（默认，Win10 2004+ 抓屏排除；不支持时放大镜；仍不可用时虚拟显示）、`ExcludeFromCapture`（强制抓屏排除）、`Magnifier`（强制放大镜兼容采集）、`VirtualDisplay`（强制虚拟显示驱动隐私屏）选择；放大镜采集会把全部遮罩窗口加入 `MagSetWindowFilterList` 排除在画面之外，被控端本机 Ctrl+P 退出后自动恢复普通采集；虚拟显示模式会临时把虚拟显示器设为主屏并停用物理显示器，关闭、Ctrl+P 退出或会话结束时恢复原有显示拓扑并拔出本会话插入的虚拟显示器。抓屏排除、放大镜与虚拟显示均不可用时，主控端会恢复未勾选并提示原因。

### 文件与剪贴板

- 本机在资源管理器 `Ctrl+C` 复制文件或目录后，会话自动把这批内容上传到被控端并写入被控端剪贴板（`Ctrl+V` 可粘贴），顶层目录/文件进入剪贴板、嵌套条目仅用于落盘，同一批内容按路径 + 大小 + 修改时间签名去重；会话工具条「文件复制粘贴」关闭时不上传也不接收远端剪贴板文件列表（默认开启，只读模式或被控端收回文件传输权限时同样停止）。
- 被控端复制文件或目录后，主控端工具条出现远端剪贴板条目列表（目录标记为“目录”），可单个下载或全部保存：批量下载保留目录结构与空目录，重名顶层条目统一避让映射（如 `资料夹 (1)`），完成后只把成功下载的顶层根路径写入本机剪贴板。
- 本机复制图片会同步到被控端剪贴板，反之亦然（PNG 与 CF_DIB 互转）。
- 文本、图片、文件同时存在时按「文件 > 图片 > 文本」优先级同步；「剪贴板同步」与「文件复制粘贴」分别控制文本/图片与文件列表，关闭期间只跟随本机剪贴板序列号，不会误发旧内容。

---

## 数据与日志位置

| 内容 | 路径 |
| --- | --- |
| 配置文件 | `%APPDATA%\restdesk-local\config.json`（目录名沿用旧版以兼容已有配置） |
| 定制版本硬配置（可选） | 程序可执行文件同目录的 `hard_config.toml`（或环境变量 `RESTDESKLOCAL_HARD_CONFIG` 指定路径；`conn-type = "incoming"` 仅被控 / `"outgoing"` 仅主控，默认双向；不随用户配置保存） |
| 配置密钥文件 | `%APPDATA%\restdesk-local\config.key`（与配置文件同名同目录，需与配置一并保护与备份） |
| 日志文件 | `%APPDATA%\restdesk-local\logs\restdesk.log`（单文件上限 2 MiB，最多保留 2 份历史备份） |
| 后台服务共享配置 | `%ProgramData%\RustDeskLocal\config.json`（安装服务后使用，敏感字段由同目录 `config.key` 加密保存） |
| 后台服务日志 | `%ProgramData%\RustDeskLocal\logs\service.log`（服务与 worker 共用） |
| 文件接收目录 | 本地模式：`%USERPROFILE%\Downloads\RustDeskLocal`；服务模式：`%PUBLIC%\Downloads\RustDeskLocal`（不存在时自动创建；同名文件自动改名为 `名称 (1).扩展名`） |
| 自检证据帧与报告 | `--selftest` 时由 `--out` 指定，默认 `selftest-output\` |
| 脱敏诊断包 | 设置页「导出诊断包…」选择位置，或 `--export-diagnostics <输出.zip>`；可离线解压查看，不含密码、密钥、设备码、主机名与 IP 地址 |

配置字段：`device_id`、`control_port`、`discovery_port`、`discovery_enabled`、`fixed_password_protected`（`aeadv1:<nonce_hex>:<ciphertext_hex>` 密文，密钥在同目录 `config.key`）、`one_time_password_len`、`allow_numeric_one_time_password`（默认 `false`，参照 RustDesk 默认字母数字一次性密码；设为 `true` 仅使用数字）、`verification_method`、`approval_mode`、`host_permissions`、`id_whitelist`、`enable_trusted_devices`（默认 `true`）、`confirm_closing_tabs`（默认 `true`）、`sync_clipboard_between_sessions`（默认 `false`，参照 RustDesk 会话间同步剪贴板）、`ip_whitelist`、`ip_blacklist`、`unlock_pin_protected`、`fps`、`quality`、`dxgi_capture`（默认 `true`，是否使用 DirectX 捕获屏幕）、`adaptive_bitrate`（默认 `true`，是否启用自适应码率）、`encryption_mode`、`privacy_lock_input`、`text_input_mode`、`minimize_to_tray`、`start_minimized`、`favorites`、`recent`、`port_forwards`（按设备码保存的端口转发映射 `{local_port, remote_host, remote_port}` 列表）、`rdp_settings`（按远端地址保存的 RDP 设置 `{port, username}` 与经 `rdp_passwords_protected` 加密保存的密码）。永久密码、TOTP 密钥、被控端身份私钥、受信任设备令牌、解锁 PIN 与 RDP 密码均不写明文，仅接受跨平台 `aeadv1:` 密文；非法或无法解密的密文会被清空并告警。配置缺少新增字段时使用默认值（权限默认全部允许，`dxgi_capture` 与 `adaptive_bitrate` 默认开启）；非法字段加载时自动修正。

---

## 安全说明与已知限制

- **仅限局域网**：被控端只允许私有网段来源（`10/8`、`172.16/12`、`192.168/16`、`127/8`、链路本地及 IPv6 ULA/链路本地）；不提供公网中转、打洞或中继。
- **传输加密**：默认「优先加密」启用 ChaCha20-Poly1305 帧级 AEAD，握手与密码校验仍为挑战-响应；选择「关闭」时数据链路为明文，仅建议在完全可信的隔离网络使用。参照 RustDesk，每次连接临时生成 X25519 密钥（前向保密），会话密钥由共享密钥与完整握手 transcript v2 经 HKDF-SHA256 派生为方向分离的收发子密钥；transcript 除基础握手参数外还绑定连接类型、远程终端服务编号/持久化标志与端口转发登录目标（对应 RustDesk `login_scope_digest` 将审批/白名单决策与同一会话范围绑定的意图），审批后篡改上述范围会导致主控端验签失败。被控端使用 Ed25519 长期身份签名握手 transcript，主控端校验签名并按设备码固定公钥（首次连接 TOFU，此后指纹变化直接拒绝连接）。握手帧本身仍为明文（不传输密码），身份固定首次连接无带外指纹校验，与 RustDesk 的 `signed_id` 信任模型一致。永久密码、TOTP 密钥、被控端身份私钥、受信任设备令牌与解锁 PIN 使用同目录 `config.key` 经 ChaCha20-Poly1305 加密后写入配置，不依赖平台加密 API；单独拷贝 `config.json` 无法解密，但同时拷贝 `config.key` 或在有权限读取该目录的同一账户下可解密，需依赖数据目录访问权限保护。该加密存储属于本项目额外的安全加固，并非照搬 RustDesk 的密码存储实现。
- **后台服务与安全桌面**：服务以 LocalSystem 运行，worker 以 SYSTEM 令牌运行在活动控制台会话；服务与 worker 通过仅允许 SYSTEM 与 Administrators 访问的命名管道握手，并用一次性令牌、客户端进程 PID、会话与可执行文件路径校验身份；桌面端控制管道还要求同会话、同一可执行文件。`Ctrl+Alt+Del` 由服务临时调整 `SoftwareSASGeneration` 后调用 `SendSAS`，调用结束恢复原值；该注册表策略的修改需要服务具备管理员权限。服务共享配置通过 ACL 授权给安装用户修改，其它普通用户仅可读。
- **隐私屏实现**：按 RustDesk 顺序优先 `WDA_EXCLUDEFROMCAPTURE` 置顶遮罩，抓屏排除不可用时降级为 Windows 放大镜（Magnification API）采集并排除遮罩窗口，再不可用时降级为虚拟显示驱动隐私屏（Amyuni `usbmmidd_v2`）：通过 `virtual_display` 模块检测/安装驱动、插入虚拟显示器、切换显示拓扑并停用物理显示器，关闭时恢复物理显示器主屏与原位置并拔出本次插入的虚拟显示器；驱动安装需要本机已提供 `usbmmidd_v2` 目录（正式发布包会随附，安装在 exe 同目录）并具备管理员权限。锁屏/安全桌面等系统限制场景可能无法完全遮蔽，多显卡/特殊驱动组合下的拓扑切换与恢复仍需真机人工复验。
- **键鼠锁定钩子**：依赖低级键鼠钩子；`Ctrl+Alt+Del` 等系统安全序列无法拦截（Windows 限制）。该功能不宜在本机自动化测试中开启。
- **系统托盘与自启**：托盘图标在部分无任务栏/资源管理器异常环境下可能创建失败，此时关闭窗口将直接退出；开机自启写入当前用户注册表 `Run` 项。
- **非 Windows 平台**：只能编译与运行不依赖平台的单元测试，无法提供真实截屏/输入注入/隐私屏/文件对话框/托盘/自启。
- **自动化测试范围**：核心协议、传输加密、平台、被控端、主控端与桌面端纯函数均有单元/集成测试；release `--selftest` 已在本机可见桌面通过（真实截屏、加密回环，协商为 H.264 硬件编码，5 帧全部经硬件解码且 RGB/JPEG 解码校验成功）；远程终端由协议/平台单测、主控端×被控端回环集成测试（权限隔离、不推流、真实 shell 回显、断线重连恢复同一 shell 并重放输出、权限实时收回主动报错）、桌面端终端按键/尺寸单测及独立进程辅助管道冒烟测试覆盖，Windows SYSTEM 服务 token helper 与真实桌面 TUI（vim/Claude Code 等）交互仍待人工走查；本机实测 Media Foundation 硬件编码支持 H.264/H.265、硬件解码支持 H.264（H.265 解码按平台/驱动探测）；硬件编解码探测与可用设备上的合成帧编码→解码往返、软件 VP8/VP9/AV1 编码→解码往返由平台单测、协议/主控端单测、被控端协商单测与主控端×被控端回环集成测试覆盖，无硬件/驱动不可用时自动回退 JPEG 或使用软件编码；受「禁止本机连本机」约束，真实跨机 GUI 会话、不同 GPU/驱动组合下的硬件编解码与两台电脑上的手工验证仍需在真机进行。
- **远程音频与语音通话范围**：支持 Windows 系统声音环回与按设备名选择音频输入设备（麦克风等）采集，主控端仅支持默认输出设备播放；主控端播放参照 RustDesk `audio_playback.rs` / `audio_playback_recovery.rs` 实现欠载与清空跳变的 5 ms 线性淡入淡出去点击，并在输出流报错（过滤 `SetThreadPriority failed: ` 非致命警告）或新建输出流 5 秒未收到设备回调时，按 1 秒重试间隔在当前默认输出设备上自动重建输出流与重采样器；已参照 RustDesk 实现 Voice Call 双向语音通话（工具条发起、被控端接听/拒绝、双方默认麦克风 Opus 双向传输与本地播放、挂断恢复原音频源），按用户确认未实现音频输出设备选择与录制音频（RustDesk 无对应现成功能）；非 Windows 平台返回不支持。无音频设备、所选输入设备不存在或被系统策略禁止时静默降级（输入设备不存在时回退默认输入设备），不影响远程画面与键鼠控制；本机真实麦克风采集、双向通话听感与设备热插拔仍需在真机人工复验。
- **屏幕采集范围**：DXGI 桌面复制依赖显卡驱动、交互式桌面与桌面复制权限；远程会话、其它程序占用桌面复制或驱动不支持时会自动回退 GDI，旋转显示器与 HDR 输出也直接使用 GDI，不做 D3D11 VideoProcessor 旋转或 HDR 色调映射。当前自动化环境 `DuplicateOutput` 返回拒绝访问，已验证「优先 DXGI → 自动回退 GDI」可正常抓帧，真实 DXGI 采集路径需在普通物理桌面环境手动执行 ignored 冒烟测试 `真实_dxgi_采集一帧并复用缓存` 复验。
- **自适应码率（视频 QoS）范围**：单会话单观看者，沿用 RustDesk `video_qos.rs` 的延迟基线、启动加速、拥塞确认、超时刹车、动态画面判定与恢复保护规则；帧率调整直接作用于推流循环；硬件编码器参照 RustDesk 的 `base_bitrate` 分辨率预设乘以 QoS 比例（低码率区间 H.264/H.265 保留倍率）计算目标码率，创建时写入输出媒体类型并同步给 `ICodecAPI`；软件 VP8/VP9/AV1 编解码器同样按 `base_bitrate × 比例` 计算目标码率并支持运行时调整；运行中 QoS 比例变化时硬件编码器通过 `CODECAPI_AVEncCommonMeanBitRate`、libvpx/libaom 通过 `reconfigure` 动态调整平均码率（分辨率变化时重建编码器；编码器不支持运行时调整时仅告警一次并保持初始码率），JPEG 回退路径把码率比例映射为质量缩放；经核对 RustDesk 当前 master 仅在服务端 `video_qos.rs` 保留 `AutoAdjustFps` 处理分支（注释说明为兼容预留），客户端并未发送该消息，本项目同样只保留模块接口不接入协议；ABR 开关在会话建立时读取，修改设置对之后打开的会话生效。自动化测试覆盖延迟基线、抖动确认、恢复保护、静态/动态比例恢复与码率映射/运行时调整等纯逻辑，未在真实弱网/拥塞链路和多种 GPU 驱动上验证主观画质与延迟表现。
- **会话录制范围**：录像不包含声音；支持设置页「自动录制传出会话」（连接成功即开始，受被控端录制权限约束）与被控端「自动录制传入会话」（会话开始时按被控端本机设置自动录制到其录像目录，不依赖主控端录制权限，后台服务模式默认写入 `%ProgramData%\RustDeskLocal\recording`，支持通过设置页「更改」或配置 `service_recording_dir` 自定义为任意绝对路径（空值或非法路径回退默认目录，保存后经 `ReloadConfig` 热更新 worker 的 `HostState` 录像目录）；未实现录制音频（按用户确认不做，RustDesk 无对应现成功能）；参照 RustDesk 收尾时自动删除不足 1 秒的录像（含快速切换显示器/分辨率产生的短分段）；更改录像目录对之后开始的会话生效，正在进行的录制保持原文件。本项目以 MJPEG AVI 代替 RustDesk 的 WebM/MP4 封装（硬件编码帧在录制开启时按需转码为 JPEG，未录制时不转码），文件名时间戳取自本机本地时间；「会话录制」权限在认证时随 `AuthResult` 下发，会话中由被控端关闭该权限时会经 `PermissionInfo` 实时通知主控端，主控端立即停止已开始的录制并置灰按钮；自动化的 AVI 结构与索引校验已覆盖（含 incoming/outgoing 文件名、传出/传入自动录制与硬件帧转码），尚未用第三方播放器人工复验长录像与 4 GiB 自动拆分，自动录制 GUI 流程与两台真机之间传入录制待真机走查。
- **后台服务功能验证范围**：服务安装、启动、会话 0 服务 + 会话 1 worker 拉起、控制端口/UDP 发现监听、服务重启时 worker 优雅退出与重新拉起、卸载清理已实机验证；锁屏、登录界面、UAC 安全桌面下的实际采集/注入、`Ctrl+Alt+Del`、远程锁定/重启与桌面端服务模式切换的界面交互，仍需在真实锁屏/UAC 场景下人工验证；服务模式下的音频采集与锁屏/安全桌面音频行为也未做真实场景复验。
- **切换控制端安全边界**：回连免密仅适用于 10 秒内、一次性、绑定对端设备码的切换 UUID，UUID 本身作为本次会话密钥派生口令；切换回连仍需通过 IP 黑白名单、单会话互斥与加密协商，`SwitchBack` 仅允许对通过切换建立的会话发送一次。
- **切换控制端验证范围**：切换控制端的一次性 UUID、免密回连、伪造/重放拒绝、切回与二次切换已由回环集成测试覆盖；后台服务模式下的反向回连与桌面端联动（服务快照 `pending_switch` → 桌面端免密回连参数、沿用身份固定表、免密切换与切回）由桌面端集成测试覆盖；两台真实电脑之间的 GUI 确认框、自动回连、紫色「切回控制端」按钮交互及真实 Windows 服务（SCM）安装场景尚未人工走查。
- **查看摄像头范围**：参照 RustDesk 的 View Camera 仅支持 Windows 桌面端单向查看被控端摄像头，不支持麦克风/音频、双向通话或摄像头云台控制；被控端同一时间仍只允许一个会话（桌面或摄像头）。Windows 采集使用 Media Foundation 枚举并默认选择第一台摄像头，帧以 RGB32 读取后转为 RGB，并沿用统一视频管线（支持硬件 H.264/H.265 与软件 VP8/VP9/AV1 编解码及 JPEG 回退）；支持有/无摄像头与权限拒绝的自动化决策，但真实 USB/内置摄像头枚举、分辨率设置失败回退、跨机画面与不同驱动兼容性尚未真机复验。摄像头会话禁止桌面输入与剪贴板同步，切换摄像头由被控端重新创建采集源实现，不改变会话权限范围。
- **RustDesk 能力对照（2026-12-29 源码核实并已对齐）**：此前核实的 RustDesk 已有能力均已补齐——独立阻止被控端本机用户输入（对应 RustDesk 的 `enable-block-input` 权限、`block_input` 会话选项、`BackNotification.BlockInputState` 成功/失败回执与默认快捷键 `Ctrl+Alt+Shift+I`，权限收回与会话结束时自动恢复本机输入）、主控端音频播放已照搬 RustDesk `src/client/audio_playback.rs`（`AudioPlaybackRecovery` 5 ms 欠载/清空线性淡变去点击）与 `src/client/audio_playback_recovery.rs`（`PlaybackRecovery`：过滤 `SetThreadPriority failed: ` 非致命错误、1 秒重试间隔、5 秒启动确认超时、当前默认输出设备重建），Windows WASAPI 输出回调按帧调用恢复逻辑并对流错误做分类上报；Windows 硬件 H.264/H.265 编解码（本项目直接用系统 Media Foundation MFT，不引入 RustDesk 的 FFmpeg/hwcodec 依赖，能力按本机硬件探测、失败回退 JPEG，对应 RustDesk 启用 `hwcodec`/`vram` 后按 GPU 探测并回退软件编码的行为）、软件 VP8/VP9/AV1 编解码（核实 RustDesk `libs/scrap/src/common/codec.rs`、`vpxcodec.rs`、`aom.rs` 支持 VP8/VP9（libvpx）与 AV1（libaom）软件编解码及 `ability_vp8`/`ability_vp9`/`ability_av1` 能力协商；本项目引入 `shiguredo_libvpx` 与 `shiguredo_aom` 预编译静态库，实现实时 CBR、I420 与 RGB 转换、强制关键帧、动态码率与故障回退，协议枚举扩展为 Jpeg/H264/Hevc/Vp8/Vp9/Av1）、剪贴板 `MultiClipboards`（一次消息携带文本/RTF/HTML/图片/SVG/Excel XML 等多种格式）、会话中实时收回录制权限（`PermissionInfo` → 主控端立即停录）、每连接临时 X25519 密钥交换与 Ed25519 签名身份校验及 TOFU 身份固定（方向分离子密钥绑定完整握手 transcript，对应 RustDesk 的临时密钥 + `signed_id` + 方向分离子密钥，不是 X.509 证书）、服务模式切换控制端反向回连与桌面端联动的自动化集成测试、编码器运行时按 QoS 比例动态调整目标码率（对照 RustDesk `hwcodec` 的 `set_quality`/`set_bitrate`，硬件 H.264/H.265 与软件 VP8/VP9/AV1 均已接入）、主控端工具条可会话内实时切换编解码器偏好（对照 RustDesk `codec-preference` 菜单，被控端热重建编码器继续推流）与硬件编解码开关（对应 RustDesk `enable-hwcodec`，关闭后改用软件 AV1/VP9/VP8，重新开启切回硬件 H.264/H.265）。Windows Media Foundation 硬件编码器已参照 FFmpeg/hwcodec 的强制关键帧语义，通过 `CODECAPI_AVEncVideoForceKeyFrame`（`VT_UI4`）在首帧、切换显示器、分辨率/缩放变化时强制输出 IDR，并设置 `CODECAPI_AVLowLatencyMode`、`CODECAPI_AVEncCommonLowLatency` 与 `CODECAPI_AVEncMPVDefaultBPictureCount=0` 关闭 B 帧启动缓冲（本机实测 HEVC 首帧输出由输入第 4 帧提前到第 0 帧），且在编码器 `NOTACCEPTING` 时保留已产出的待取输出不再丢弃。文件传输未做分块级哈希校验与多文件并发压缩——经核实 RustDesk 亦非该实现，RustDesk 采用 128 KiB 分块压缩与基于大小/修改时间的 `FileTransferDigest` 续传/覆盖判断，本项目已对齐该方案。硬件编解码范围经核对 RustDesk `libs/scrap/src/common/hwcodec.rs`：其硬件编解码映射仅包含 H.264/H.265，VP8/VP9/AV1 在 RustDesk 中同样是 libvpx/libaom 软件编解码，因此本项目硬件 H.264/H.265（Media Foundation，不引入 FFmpeg/hwcodec）+ 软件 VP8/VP9/AV1 已与 RustDesk 的编解码格式覆盖范围一致，不存在尚未实现的 VP8/VP9/AV1 硬件加速缺口。**远程终端（参照 RustDesk）**已实现：协议连接类型 `Terminal`（仅授予 `terminal` 权限）、终端打开/数据/尺寸/关闭帧，平台层 `portable-pty` ConPTY（不可用时自动回退标准管道 shell）与按登录用户 token 拉起的 Windows helper 进程（`--terminal-helper` 受限命名管道，解决 SYSTEM 服务下 TUI 卡死，helper 独立写入 `terminal-helper.log` 并覆盖自然退出透传输出测试），被控端持久终端服务注册表（断线保留、重连恢复原 shell 并重放最近 8 KiB 输出、空服务 2 小时/非持久 1 小时清理），主控端 `ClientSession` 终端 API 与桌面端多标签终端界面（参照 RustDesk 终端标签：可新建/切换/关闭多个终端，按终端编号隔离 vt100 屏幕与输入，打开前的输入自动暂存并在打开后发送，进程退出自动关闭标签，关闭最后一个标签时按持久模式保留远端会话；`vt100` 解析、ANSI 256 色/样式/光标、全按键映射、尺寸同步、鼠标拖选高亮与 `Ctrl+C` 复制选区（无选区时照常发送中断）、右键复制选区/无选区时粘贴本机剪贴板文本、权限实时收回即停；重连时消费 `TerminalOpened.persistent_sessions` 自动批量恢复其余持久终端标签），连接对话框提供「远程终端」与「断线后保留终端会话」选项，并按被控端地址记住终端服务编号实现断线重连自动恢复，关闭「断线后保留终端会话」时清理旧映射且不保存非持久终端编号。Windows 后台服务 SYSTEM worker 下的 helper 真实 SCM 场景与真实桌面 TUI 交互仍待人工走查。
仍与 RustDesk 存在差异的范围：远程终端采用本项目自定义简洁帧与持久服务编号（语义对齐 RustDesk `terminal_service.rs` / `terminal_helper.rs` 与终端多标签、断开后保留、`persistent_sessions` 批量恢复行为，仅操作界面为 egui 实现而非 Flutter）；端口转发已照搬 RustDesk 的独立 `ConnType::PortForward` 连接、登录目标绑定、仅隧道权限、仅 `PortForwardChannel` 帧白名单与 `PortForwardChannel` 多路复用窗口流控，桌面端提供独立端口转发会话界面（每行填写本地端口、远端主机与远端端口；目标与主会话一致复用主会话，其它目标为每条映射建立独立登录会话与本地监听），并按设备码持久化 `port_forwards` 映射列表（添加/移除即写回配置，重连进入端口转发会话时恢复全部本地映射，连接中/失败规则保留并显示原因）；同一本地映射的多条连接各自打开独立复用通道共享所属 tunnel；参照 RustDesk 临时密码在手动刷新或重启前保持有效，不因成功登录轮换，保证多映射独立登录可用；RDP 已照搬 RustDesk 的独立 `ConnType::Rdp` 连接、登录目标复用端口转发隧道（兼容 `RDP:0` → `localhost:3389`）、临时回环端口监听 + `cmdkey` 凭据写入 + `mstsc /v:localhost:<port>` 启动、RDP 专用页面「新建 RDP」复用隧道以及 mstsc 窗口标题按设备码/主机名重设；设备卡片右键菜单提供「RDP」与按地址加密保存的「RDP 设置…」对话框；音频重采样已照搬 RustDesk `src/audio_resampler.rs`（`AudioResampler` / `FixedFrameAudioResampler` / `StreamingLinearAudioResampler`，未启用可选 sinc 后端）；「显示我的光标」已照搬 RustDesk `src/whiteboard/*`（`SessionOptionMsg.show_my_cursor`、节流与 300ms 补发、500ms 点击涟漪、彩色箭头与名称文字绘制、被控端本机屏幕置顶透明点击穿透覆盖层），并删除原有自制 `InputEvent::PeerCursor` 画面帧叠加实现。已明确不做项为打印机重定向、多语言、网络唤醒、KCP/WebRTC 传输与内网穿透（按纯局域网定位不做），音频输出设备选择与录制音频经核实 RustDesk 无对应现成功能亦不做。本项目未在多种真实 GPU/驱动组合上人工验证硬件视频编解码，也未在真实弱网下对比 VP8/VP9/AV1 主观画质与 CPU 占用。

---

## 项目结构

```text
.
├── .github/workflows/ci.yml   CI 与发布（Windows 构建、测试、打包、Release）
├── crates/
│   ├── restdesk-protocol/     线上协议：帧格式、消息定义、加密协商与密钥派生、文件名/相对路径清洗
│   ├── restdesk-transport/     TCP 长度前缀分帧连接封装、帧级 ChaCha20-Poly1305 加密、UDP 局域网发现与设备簿
│   ├── restdesk-platform/     Windows 屏幕采集（DXGI 桌面复制，失败回退 GDI）、键鼠注入（SendInput/Unicode）、剪贴板（文本/图片/文件）、隐私屏（多屏遮罩+键鼠锁定钩子）、系统摄像头枚举与 Media Foundation 采集、系统音频采集与播放（WASAPI 环回/音频输入设备枚举选择）、共享 Opus 编解码与语音采集（audio_codec）、虚拟显示驱动管理（virtual_display）、视频编解码（硬件 H.264/H.265 Media Foundation + 软件 VP8/VP9 libvpx + 软件 AV1 libaom）
│   ├── restdesk-recording/    会话录制公共实现：MJPEG AVI 写入器、后台录制线程与会话级录制开关（主控端 outgoing / 被控端 incoming 共用）
│   ├── restdesk-host/         被控端：并发连接管理、挑战响应认证、会话推流/输入/剪贴板/隐私屏/双向文件/音频采集编码（支持按配置热切换输入设备与语音通话切换默认麦克风）、视频 QoS（video_qos.rs）、传入会话自动录制
│   ├── restdesk-client/       主控端：连接认证、加密协商、帧接收、上传/下载/取消/目录/续传、音频解码播放、语音通话（麦克风采集与接听状态）、会话录制（复用 restdesk-recording）、事件分发
│   ├── restdesk-update/       更新元数据 Ed25519 验签校验、制品摘要校验与发布签发工具（restdesk-update-signer）
│   └── restdesk-app/          桌面 GUI（eframe/egui）
│       └── src/
│           ├── main.rs        程序入口与命令行解析
│           ├── config.rs      应用配置（含 `keyboard_shortcuts` 快捷键配置）
│           ├── shortcuts.rs   远程会话快捷键配置、默认绑定、匹配、冲突与键名映射
│           ├── selftest.rs    程序自检
│           ├── app/           主应用（状态与入口、生命周期、连接流程、页面、快捷键配置子页、纯函数辅助）
│           ├── infra/         基础设施（日志、脱敏诊断包、密钥保护、后台服务与 IPC、系统集成、自动更新、原生对话框、按键映射）
│           ├── session/       会话帧解码管线与端口转发/RDP 转发
│           └── ui/            主题与会话视图（session_view/ 按渲染、文件管理、文件传输、剪贴板与控制窗口拆分）
├── docs/architecture.md       架构设计文档
├── scripts/                   本地/CI 打包（含离线安装/卸载脚本）、更新元数据签名校验与 Release 发布脚本
├── .editorconfig              编辑器编码与缩进规范
├── .gitignore
├── Cargo.toml                 Cargo workspace 配置
├── Cargo.lock
├── LICENSE                    MIT 许可证
├── README.md
└── rustfmt.toml               rustfmt 配置
```

---

## 测试

```powershell
# 全量单元/集成测试（协议 97 + 传输 26 + 平台 107（+6 ignored）+ 被控端 97 + 主控端 106（16 单测 + 90 集成，另 +1 ignored）+ 录制 10 + 更新验签 10 + 桌面端 150 = 603 项通过；另含 7 项需真实设备/交互桌面的 ignored 手动冒烟测试：2 项音频、2 项 DXGI/GDI 真实抓屏、2 项放大镜真实采集/隐私遮罩排除、1 项真实光标形状采集；远程终端单元/集成测试见上；Windows 下由 `.cargo/config.toml` runner 自动复制为 `target/test-bin/<稳定名称>.exe` 执行，避免每次改动生成不同哈希名测试包触发防火墙弹窗）
cargo test --workspace

# 构建发布版
cargo build --release -p restdesk-app

# 程序自检（真实截屏 + 加密回环连接，需要已解锁的可见桌面会话）
Start-Process .\target\release\RustDeskLocal.exe -ArgumentList '--selftest','--out','selftest-output' -Wait
```

## 发布与更新签名

```powershell
# 1. 打包发行产物（正式版本使用 vX.Y.Z 标签格式）
pwsh -NoProfile -File ./scripts/package.ps1 -Version v0.1.0

# 2. 配置更新签名种子环境变量后，生成并校验 Ed25519 签名更新元数据
$env:RUSTDESK_UPDATE_ED25519_SEED = '<32 字节种子的规范 Base64>'
pwsh -NoProfile -File ./scripts/sign-update.ps1 -Tag v0.1.0

# 3. 推送 v* 标签后由 GitHub Actions 自动打包并发布 Release；配置了签名 Secret 时还会签名并上传更新元数据
```

- 普通 push `main` 或 Pull Request 的 CI 只做格式检查、测试、Release 构建、离线包打包与 artifact 上传，**不需要配置任何 Secret**。非 PR 构建会下载并校验虚拟显示驱动包，将其随离线完整包发布。
- 推送 `v*` 标签时会自动打包并创建 GitHub Release：若仓库 Actions Secrets 配置了 `RUSTDESK_UPDATE_ED25519_SEED`，则同时生成并上传 Ed25519 签名更新元数据以支持应用内自动更新；未配置该 Secret 时仍会正常发布离线完整包与校验文件，但跳过更新元数据（客户端不会自动发现该版本，可手动下载安装）。签名种子只存放在本地被忽略目录或 GitHub Actions Secret，不得提交仓库。
- 验签公钥内嵌在 `crates/restdesk-update/src/lib.rs` 的 `TRUSTED_UPDATE_PUBLIC_KEY`；`restdesk-update-signer check-key` 会校验新种子派生的公钥与内嵌公钥一致。
- Release 先上传 zip/exe 及 `.sha256`，配置签名时随后上传 `.json.sig`，最后上传 `rustdesklocal-update.json`；已发布签名更新元数据的 Release 不允许覆盖，修正产物需使用新 tag。
- `scripts/package.ps1` 生成的 `RustDeskLocal-<版本>-windows-x64.zip` 即离线完整包，内含 `RustDeskLocal.exe`、`README.md`、`LICENSE`、`install.ps1` 与 `uninstall.ps1`；CI 对其生成 `.sha256` 校验文件。

## 许可

本项目采用 [MIT License](LICENSE) 开源许可。发行包内随附 `LICENSE` 文件。

发行包额外附带 Amyuni Technologies 的 `usbmmidd_v2` 虚拟显示驱动用于隐私屏降级，其版权与许可声明随附于包内 `usbmmidd_v2/License.txt`，原样保留、不得移除或修改；该第三方驱动不纳入本项目 MIT 许可范围。GitHub Actions 打包时从官方地址下载并校验固定 SHA256 后放入发布包，仓库源码本身不提交驱动二进制。

本项目为独立实现的局域网远程桌面工具，未复制 RustDesk（AGPL-3.0）源代码，仅参考其交互与功能设计；第三方依赖遵循各自许可。