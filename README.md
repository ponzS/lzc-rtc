# lzc-rtc

懒猫远程的单向 WebRTC 发送库。一个 Rust 实例对应一个已授权的浏览器会话。宿主提供压缩后的 H.264 或 H.265 视频和可选的 Opus 音频。库返回浏览器可用的 SDP、待发送的 UDP 包、连接状态与编码反馈。

库通过 Cargo 集成，无需常驻进程。它不启动线程、不创建套接字，不访问屏幕、输入设备或剪贴板。正常依赖不含 FFmpeg、音视频编码器或 HTTP 服务。

本项目与[懒猫远程](https://github.com/ponzS/lightos-remote-desktop)采用相同的 [PolyForm Noncommercial License 1.0.0](LICENSE)，允许许可证规定的非商业用途。第三方依赖保留各自的许可证。

H.264 的 Constrained Baseline 和 Main 分别使用 `VideoCodec::H264` 与 `VideoCodec::H264Main`。宿主应根据编码器探测结果传入可用路径。仅当接收端明确提供对应 profile 和 packetization-mode=1 时才能协商 Main。客户端仅支持 Baseline 时，可通过另一条路径降级到 OpenH264。

## 发送引擎

`lzc-rtc` 自行管理 SDP、单路 UDP 的 ICE 受控端、SRTP/SRTCP 封装、RTP 分片、RTCP、发送节奏、重传和带宽反馈。完整的 [str0m](https://github.com/algesten/str0m) 仅用于测试，充当独立接收端。发布依赖保留 `str0m-proto` 中的密码接口与辅助函数，以及各平台加密适配库。DTLS 1.2 交给 [dimpl](https://docs.rs/dimpl/)，Apple 平台使用系统加密接口，Windows 使用 CNG，其他目标使用 AWS-LC。

- [ICE 连接检查](src/ice.rs)仅向经过认证的请求来源发起反向验证。支持浏览器作为控制端，在单个 BUNDLE 上复用音视频和 RTCP。只有对端提名、反向检查通过并核对 SDP 中的 SHA-256 证书指纹后，才允许出媒体包。检查流程见 [RFC 8445](https://www.rfc-editor.org/rfc/rfc8445.html)。按 [RFC 7675](https://www.rfc-editor.org/rfc/rfc7675.html#section-5.1) 定期确认对端仍同意收流，30 秒无有效应答就关闭会话。
- [媒体保护](src/secure.rs)按照 [DTLS-SRTP](https://www.rfc-editor.org/rfc/rfc5764.html) 导出密钥，支持 [AES-CM/HMAC](https://www.rfc-editor.org/rfc/rfc3711.html) 和 [AES-GCM](https://www.rfc-editor.org/rfc/rfc7714.html)。控制包校验通过后才推进防重放窗口。每次新会话使用独立证书、ICE 凭据和密钥。
- [发送器](src/rtp.rs)优先调度 Opus，视频按码率分片发送。重传历史最多保留 1024 个包，超过 500 毫秒的包不再重传。有新鲜 RTT 反馈时，还要用包龄、半程 RTT 和抖动估算能否及时送达。这个截止时间是发送端的估值，接收端的真实播放时刻不可见。协商到 RTX 时使用独立序号和 SSRC，未协商时重发原密文。
- [带宽控制](src/bandwidth.rs)依据传输层反馈、RTCP 接收报告和 REMB 调整速率估计。配合 TWCC 延迟趋势、RTT 基线与抖动判断排队，避免仅因短时随机丢包过度降速。出现积压时缩减发包余量，链路恢复且有实际负载时逐步回升。桌面静止时不因低丢包持续抬高估算。该算法面向单路桌面，尚需跨网弱网对照测试。

## 宿主接入

需要 Rust 1.89 或更高版本。通过 Cargo 从 GitHub 引用，发布时建议像[懒猫远程](https://github.com/ponzS/lightos-remote-desktop/blob/main/Cargo.toml)一样用 `rev` 固定到已验证的完整提交哈希。

```toml
[dependencies]
lzc-rtc = { git = "https://github.com/ponzS/lzc-rtc.git" }
```

浏览器创建一路 `recvonly` 视频和可选的一路 `recvonly` 音频。宿主通过已认证的信令通道获取原始 SDP offer，并将 answer 发回同一个会话。每个实例绑定一个具体的 UDP 地址，宿主必须在收发和交换候选地址前实施网络准入策略。当前版本需要浏览器能访问这个地址。`add_remote_candidate` 只检查 UDP 候选格式。库不主动扫描信令中的地址，不内置地址发现、TURN 或 ICE 重启。网络路径变更时请关闭旧会话并重新协商。

### 可选的输入通道

启用 Cargo feature `data-channel` 会引入 `sctp-proto 0.10.9`。浏览器发起 DTLS，SCTP 复用经验证的 BUNDLE 传输。只接收两条带外协商的流，无需 DCEP。浏览器在创建 offer 之前调用

```js
const control = pc.createDataChannel("control", { negotiated: true, id: 0, ordered: true });
const motion = pc.createDataChannel("motion", { negotiated: true, id: 2, ordered: false, maxRetransmits: 0 });
```

`Output::Data { stream, data }` 只交付原始消息，单条最多 4096 字节，待取队列上限为 64 条。宿主负责授权、消息校验、输入顺序、确认及回退。未协商数据通道时继续使用原媒体路径。SCTP 异常仅停用数据通道。关闭会话会销毁待取队列。

2026-12-16 在 Mac ARM64 上运行 `python3 spec-tests/measure.py` 及附加 `--data-channel` 的 compact 消费程序分别为 789120 和 1005888 字节，gzip -6 后为 421067 和 552083 字节。WebKit 七个场景通过，Brave 也通过了新增的双流用例。两者都用了真实 H.264、H.265 画面与 Opus 声音。

```rust
use lzc_rtc::{Config, Decoder, Encoder, Error, Session, VideoCodec, VideoPath};
use std::{net::SocketAddr, time::Instant};

fn accept(local: SocketAddr, offer: &str, paths: Vec<VideoPath>)
    -> Result<(Session, String), Error>
{
    Session::accept(Config::new(local, paths), offer, Instant::now())
}

// 宿主只应传入在目标分辨率和帧率下实测可用的路径。
fn software_avc() -> VideoPath {
    VideoPath {
        codec: VideoCodec::H264,
        encoder: Encoder::Software,
        decoder: Decoder::Unknown,
    }
}
```

完整的 UDP 事件循环见 [loopback/main.rs](spec-tests/loopback/main.rs)，浏览器接收端见 [receiver.html](spec-tests/loopback/receiver.html)。测试服务器只允许本机访问，不能代替产品鉴权或证明跨网可达。

### 编码选择与降级

- 先按 offer 和宿主提供的可用路径取交集。优先双端硬件加速，随后优先被控端硬编，再比较解码能力。能力相同优先 H.265。保留软件兼容路径。
- 浏览器可能不公开解码器信息。此时传入 `Decoder::Unknown`。省电提示用 `PowerEfficient`，只在有明确硬件证据时用 `Hardware`。详见 [WebRTC 接收端统计](https://www.w3.org/TR/webrtc-stats/#dom-rtcinboundrtpstreamstats-powerefficientdecoder)。
- 通过 `negotiated()` 获得选中路径、接收端等级和负载类型。H.264 支持 Constrained Baseline、packetization-mode 1，H.265 支持 Main、Main tier。WebKit 可省略的参数按 [RFC 7798 §7.1](https://www.rfc-editor.org/rfc/rfc7798.html#section-7.1) 补全。
- 若所选编码器无法持续工作，宿主可从 `alternatives()` 取剩余方案，关闭旧会话并重新协商。不要在已协商的 RTP 流里直接变更编码格式。无共同视频格式时返回 `NoVideo`。音频缺少 Opus 时允许仅发送视频。
- 宿主负责限制尝试次数，观察浏览器首帧和后续播放情况，必要时回到 WebSocket。连接成功仅代表传输就绪。

### 事件循环

宿主可在启动时调用 `Session::prepare()?`，提前完成一次加密组件自检。省略时首次建连自动完成。升级旧代码时注意 `Error::Transport` 携带的错误类型变为 `dimpl::Error`，另有 `Crypto` 和 `PeerFingerprint`。指纹错误必须终止本次协商。任何兼容回退都要受原有会话鉴权约束。

1. 调用 `accept` 后，以及每次提交一个网络包、候选地址、定时器或媒体输入后，循环调用 `poll_output()`，直到 `Timeout` 或 `Closed`。未排空时再次写入会返回 `DrainRequired`。
2. 按宿主的地址策略发送 `Transmit`，使用最近一次 `Timeout` 的单调时间设置定时器，触发时调用 `handle_timeout`。收到 UDP 数据时调用 `receive`。默认建连期限为 8 秒。
3. 收到 `Connected` 时安排首个关键帧。采集前调用 `video_ready`，积压时跳过原始帧。已有新关键帧时可直接提交，达到队列上限后用它替换陈旧的视频和重传队列。调用 `last_video_timestamp()` 可查询最后一次成功提交的视频 RTP 时间戳，时钟为 90 kHz，按 32 位回绕。首次成功前返回 `None`，拒绝写入不会推进时间。仅在同一会话内与接收端的画面反馈匹配，单独的时间戳不能证明已送达、已解码或已显示。收到 PLI 或 FIR 后安排新的关键帧，按 `BandwidthEstimate` 分配总带宽。每次 `Stats` 报告实际发送速率、往返延迟、丢包和当前候选地址等信息。
4. 使用同一单调时钟的采集时间，按时间递增调用 `write_video` 和 `write_opus`。视频每次传一个完整 Annex B 访问单元，禁用 B 帧。首帧和积压丢帧后须带 SPS、PPS 和独立可解码的画面，H.265 还须带 VPS。单帧上限 8 MiB。音频每次一个原始 Opus 包，最多 1100 字节，RTP 时钟为 48 kHz。
5. 授权失效或切换桌面时立即 `close()`，丢弃宿主已取出的旧包，清除播放与编码队列。收到 `Closed` 后停止定时器并释放会话。

## 开发与验收

本项目按 `spec-workflow` 管理。[需求](spec/media/sender/REQ.md)和[验收场景](spec/media/sender/AC.md)定义当前范围。测试使用真实 SDP、UDP、DTLS/SRTP、丢包重传以及浏览器解码。静态检查、构建和浏览器验收分别记录。

### 参与贡献

欢迎在 [GitHub Issues](https://github.com/ponzS/lzc-rtc/issues) 报告问题，或向 `main` 分支提交 [Pull Request](https://github.com/ponzS/lzc-rtc/pulls)。请附上系统和浏览器版本、复现步骤、预期与实际表现，以及已运行的测试。公开日志前请移除认证信息、地址和 SDP 中的连接凭据。

安装 Rust、Clippy 和 CMake 后，可以直接运行以下开发检查，无需 Gitee 账号。第二条测试命令同时覆盖懒猫远程启用的 `data-channel` 功能。

```sh
cargo test --locked
cargo test --locked --all-features
cargo clippy --locked --all-targets --all-features -- -D warnings
```

本地联调时，可将宿主的依赖临时改为 `lzc-rtc = { path = "../lzc-rtc", features = ["data-channel"] }`，路径相对于宿主的 `Cargo.toml`。提交 PR 前请移除本地路径。

### 完整验收

```sh
./run-ac.sh --dry-run --selector media/sender
./run-ac.sh --selector media/sender --json
```

统一入口需要 Python 3 和 Go。首次安装独立的 `spec-workflow` 验收工具需要 Gitee 访问权限，如有需要可对该命令设置 `GOPRIVATE=gitee.com/linakesi/spec-workflow`。测试映射和报告由 [项目执行器](spec-tests/project-ac-executor) 管理，报告留在 `spec-tests/.run-ac/`。

完整播放验收默认在 macOS 通过 VideoToolbox 强制硬编，使用临时 WebKit 接收两种视频和 Opus，核对至少 20 个解码帧、10 个不同画面和非零音频信号。其他系统可通过 `--browser` 指定支持两种视频的 Chromium，通过 `--samples` 指定素材目录。分别用 [vt-sample.m](spec-tests/vt-sample.m) 生成其下的 `h264` 和 `h265` 目录，各包含 60 个编号从 `000.bin` 开始的访问单元。UDP 测试使用的 `desktop-idr.h264` 来自同一工具的第一帧，不包含用户桌面内容。

在能同时提供两组硬编码样本时，用 `cargo run --locked --example loopback -- <素材根目录> auto` 验证自动协商。接收端仅支持 H.264 时应保留 H.264 和 Opus。强制测试某个编码时仍使用独立的单格式入口。

## 体积测量

先执行 `cargo fetch --locked`，再运行 `python3 spec-tests/measure.py`。脚本使用独立 Cargo 消费程序和项目的 `compact` 配置，检查生产依赖树，输出完整链接后的可执行文件和 gzip 级别 6 的字节数。测试入口会保留协商、收包、发送、定时和关闭代码，见 [size.rs](spec-tests/size.rs)。它只用于链接测量，实际播放由浏览器验收覆盖。

| 平台 | 未压缩字节 | gzip 字节 |
| --- | ---: | ---: |
| macOS ARM64 | 789,104 | 419,607 |
| Windows 10 x64 | 717,312 | 328,324 |
| Linux x64 | 2,249,592 | 1,040,097 |

2026-12-15 实测。macOS、Windows 使用 Rust 1.97.1，Linux 使用 1.89.0，静态链接 AWS-LC。原有 macOS 发送程序使用同样的优化参数为 1,837,488 字节。宿主通过 Cargo 集成时，需要在工作区根清单配置相同的构建参数。最终包体增量以宿主两次相同条件的打包结果为准。

### 2026-12-16 拥塞控制回归记录

实现提交 `564fb46`。本地 Rust 测试 19 项通过，Clippy 已通过。跨网弱网、画质和长稳指标另做实测。宿主暂时需要恢复旧算法时，可一起还原 Cargo.toml 和 Cargo.lock 的库引用至 `f1ccd93`。

### 2026-12-17 视频播放延迟

支持视频接收端主动声明的 [RTP playout-delay 扩展](https://webrtc.googlesource.com/src/+/refs/heads/main/docs/native-code/rtp-hdrext/playout-delay/README.md)。低抖动路径请求尽快呈现。有丢包、抖动超过 8 ms、平滑 RTT 超过 50 ms 或刚降速时，允许接收端在 0 至 250 ms 之间自行调节。播放时间由浏览器决定。扩展与 TWCC 共用 RTP 扩展头，拒绝有冲突的编号。未协商时不发送此提示，音频不使用此扩展。

默认与 data-channel 构建各通过 19 项测试，Clippy 通过。media/sender 首轮 WebKit 在验证双控制通道后退出码 3，随后两次完整重测均为 7/7，尚未定位首轮失败原因。Mac 上 24 次连续点击至浏览器刷新回显的中位数为 65 ms，仍需针对静止后首次输入、弱网恢复和 4K 滚动做端到端评估。

### 2026-12-17 静止后的首批视频

静止 250 ms 之后，仅在近期测到低 RTT、低抖动、零丢包且未降速的连接上，允许首批 RTP 视频复用有限的空闲发送时间。额外使用的时间计入原发送计划，最多按 24 ms 和 12 个 1200 字节包中较小的额度计算。已用完、队列空、重传或清空媒体时恢复原有节奏，持续码率和音频调度不变。

桌面回环每轮静止 8 至 11 秒，三次点击到浏览器刷新回显的中位数 Windows 从 128 降到 100 ms，Mac 从 180 降到 164 ms。样本较少，不能外推至公网。默认和 data-channel 测试各 19 项通过，Clippy 与 media/sender 7 项通过。

### 2026-12-17 大关键帧的发包节奏

对已确认低延迟、低抖动、无丢包且未处于降速恢复期的连接，速率估算至少 1 Mbps 时，允许 16 KiB 以上的独立关键帧短时按估算的三倍发包，受配置上限约束。每秒至多一个，从入队起最多 120 ms，逐包复查。普通预测帧、音频优先级、重传、编码预算与强制请求关键帧的条件保持不变。

Mac M4、Brave、HEVC 4K 虚拟桌面回环滚动，最长画面间隔从 219 / 203 ms 降到 133 / 150 ms。Windows RTX 3060、Edge、H.264 4K 两次为 117 / 83 ms。暂未覆盖限速网络中链路突然恶化的全部情况。

默认和 data-channel 各 19 项测试、Clippy 与规格校验通过。并发交叉编译时有一轮 WebKit H.265 已收到两条控制流但最终状态为 disconnected。未改测试或超时，独立重跑三轮均为 7/7，初次断开的原因尚未确认。

### 突发丢包与限速恢复

在每个估算周期内按有效包数合并 TWCC 反馈，避免只看临近决策时的一小批包。最近一秒有丢包且 RTT 相对基线升高超过 12 ms 时，暂停额外的发包加速。新鲜 RTT 恢复到 12 ms 内且与基线相差不超过 2 ms 时更新排队估计。近期降速、仍有视频负载且反馈已连续干净时，每轮最多恢复四分之一，受降速前的估算与配置上限约束。空闲桌面不主动探测升速。

M4 与 Brave 的 1080p HEVC 连接经本机 UDP 转发。限速 2.3 Mbps、队列 125 ms、附加单向 25–37 ms 和 1.2% 随机丢包，持续 3.9 秒。旧版三次最长停顿 2761、227、2163 ms。本次候选两组三次为 320、281、413 和 1974、309、389 ms。限速解除到后续首次显示刷新为 1 至 32 ms。仍有一次接近两秒的停顿，估算码率和文字清晰度的恢复时间应另外测量。协议两种配置各 19 项、浏览器与传输验收 7 项、Clippy 和规格校验通过。

### 2026-12-17 缩短超高清大关键帧的等待

先满足现有的低延迟、低抖动、无丢包和近期未降速条件。当估算至少 4 Mbps，RTT 不超过 3 ms，抖动小于 1.5 ms，且帧按原三倍速发送仍需超过 100 ms 时，按 100 ms 的负载量估计发送速度。瞬时上限取估算五倍与用户配置上限中较小者，最多持续 155 ms。每秒最多一次，每包核对反馈。普通关键帧保留 120 ms 限制，重传、预测帧和音频不使用新额度。

M4、Brave、VideoToolbox、HEVC 4K 虚拟主屏、60 FPS 上限同机真实滚动。两轮改动前实际显示 56.3、56.1 FPS，各有两次 217–269 ms 的停顿。只提高速度仍有 284、217 ms 停顿。调整上述时间后，两轮均为 57.5 FPS，最长间隔约 167 ms。瞬时发送速度会提高，不能外推到公网。1080p 限速丢包后恢复清晰的三次观察为 142、157、307 ms。

默认与全功能配置各通过 19 项，Clippy 和 media/sender 7 个场景均通过。
