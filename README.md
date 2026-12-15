# lzc-rtc

懒猫远程的单向 WebRTC 发送库。一个 Rust 实例对应一个已授权的浏览器会话。宿主提供压缩后的 H.264 或 H.265 视频和可选的 Opus 音频。库返回浏览器可用的 SDP、待发送的 UDP 包、连接状态与编码反馈。

库通过 Cargo 集成，无需常驻进程。它不启动线程、不创建套接字，不访问屏幕、输入设备或剪贴板。正常依赖不含 FFmpeg、音视频编码器或 HTTP 服务。WebRTC 协议使用 [str0m](https://github.com/algesten/str0m)，Apple 平台使用系统加密接口，Windows 使用 CNG，其他目标使用 AWS-LC。

## 宿主接入

需要 Rust 1.89 或更高版本。开发时可从相邻的工作区目录引用，发布时固定到经过验证的 Git 提交。

```toml
[dependencies]
lzc-rtc = { path = "../lzc-rtc" }
```

浏览器创建一路 `recvonly` 视频和可选的一路 `recvonly` 音频。宿主通过已认证的信令通道获取原始 SDP offer，并将 answer 发回同一个会话。每个实例绑定一个具体的 UDP 地址，宿主必须在收发和交换候选地址前实施网络准入策略。当前版本支持主机候选地址及远端增量 UDP 候选地址，未内置地址发现或 TURN 中继。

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

1. 调用 `accept` 后，以及每次提交一个网络包、候选地址、定时器或媒体输入后，循环调用 `poll_output()`，直到 `Timeout` 或 `Closed`。未排空时再次写入会返回 `DrainRequired`。
2. 按宿主的地址策略发送 `Transmit`，使用最近一次 `Timeout` 的单调时间设置定时器，触发时调用 `handle_timeout`。收到 UDP 数据时调用 `receive`。默认建连期限为 8 秒。
3. 收到 `Connected` 时安排首个关键帧。采集前调用 `video_ready`，积压时跳过原始帧。收到 PLI 或 FIR 后安排新的关键帧，按 `BandwidthEstimate` 分配总带宽。每次 `Stats` 报告实际发送速率、往返延迟、丢包和当前候选地址等信息。
4. 使用同一单调时钟的采集时间，按时间递增调用 `write_video` 和 `write_opus`。视频每次传一个完整 Annex B 访问单元，禁用 B 帧。首帧和积压丢帧后须带 SPS、PPS 和独立可解码的画面，H.265 还须带 VPS。单帧上限 8 MiB。音频每次一个原始 Opus 包，最多 1100 字节，RTP 时钟为 48 kHz。
5. 授权失效或切换桌面时立即 `close()`，丢弃宿主已取出的旧包，清除播放与编码队列。收到 `Closed` 后停止定时器并释放会话。

## 开发与验收

本项目按 `spec-workflow` 管理。[需求](spec/media/sender/REQ.md)和[验收场景](spec/media/sender/AC.md)定义当前范围。测试使用真实 SDP、UDP、DTLS/SRTP、丢包重传以及浏览器解码。静态检查、构建和浏览器验收分别记录。

```sh
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
./run-ac.sh --dry-run --selector media/sender
./run-ac.sh --selector media/sender --json
```

统一入口需要 Python 3 和 Go。首次安装运行时需有 Gitee 访问权限，如有需要可对该命令设置 `GOPRIVATE=gitee.com/linakesi/spec-workflow`。开发测试的 Opus 编码器需要 CMake。测试映射和报告由 [项目执行器](spec-tests/project-ac-executor) 管理，报告留在 `spec-tests/.run-ac/`。

完整播放验收默认在 macOS 通过 VideoToolbox 强制硬编，使用临时 WebKit 接收两种视频和 Opus，核对至少 20 个解码帧、10 个不同画面和非零音频信号。其他系统可通过 `--browser` 指定支持两种视频的 Chromium，通过 `--samples` 指定素材目录。分别用 [vt-sample.m](spec-tests/vt-sample.m) 生成其下的 `h264` 和 `h265` 目录，各包含 60 个编号从 `000.bin` 开始的访问单元。UDP 测试使用的 `desktop-idr.h264` 来自同一工具的第一帧，不包含用户桌面内容。
