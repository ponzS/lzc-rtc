# 接入 lzc-rtc

从[添加 Cargo 依赖](../README.md#接入)开始。发布时建议像[懒猫远程](https://github.com/ponzS/lightos-remote-desktop/blob/main/Cargo.toml)一样，用 `rev` 固定已验证的完整提交哈希。

## 建立会话

浏览器创建一路 `recvonly` 视频和可选的一路 `recvonly` 音频。宿主通过已认证的信令通道接收原始 SDP offer，调用 `Session::accept`，将 answer 发回同一个会话。

每个实例使用宿主绑定的一个具体 UDP 地址，浏览器必须能访问该地址。宿主应在交换候选地址和收发网络包前实施网络准入策略。`add_remote_candidate` 仅校验 UDP 候选格式。库不会主动扫描信令中的地址，也不内置地址发现、TURN 或 ICE 重启。网络路径变更时请关闭旧会话并重新协商。

完整的 UDP 事件循环见 [loopback/main.rs](../spec-tests/loopback/main.rs)，浏览器接收端见 [receiver.html](../spec-tests/loopback/receiver.html)。测试服务器只允许本机访问，不能代替产品鉴权或证明跨网可达。

## 编码选择与降级

H.264 的 Constrained Baseline 和 Main 分别使用 `VideoCodec::H264` 与 `VideoCodec::H264Main`。宿主应根据编码器探测结果传入可用路径。仅当接收端明确提供对应 profile 和 packetization-mode=1 时才能协商 Main。客户端仅支持 Baseline 时，可通过另一条路径降级到 OpenH264。

以下示例假设宿主已在目标分辨率和帧率下验证过 H.264 软件编码，浏览器未报告解码器类型。

```rust
use lzc_rtc::{Decoder, Encoder, VideoCodec, VideoPath};

fn software_avc() -> VideoPath {
    VideoPath {
        codec: VideoCodec::H264,
        encoder: Encoder::Software,
        decoder: Decoder::Unknown,
    }
}
```

- 先按 offer 和宿主提供的可用路径取交集。优先双端硬件加速，随后优先被控端硬编，再比较解码能力。能力相同优先 H.265。保留软件兼容路径。
- 浏览器可能不公开解码器信息。此时传入 `Decoder::Unknown`。省电提示用 `PowerEfficient`，只在有明确硬件证据时用 `Hardware`。详见 [WebRTC 接收端统计](https://www.w3.org/TR/webrtc-stats/#dom-rtcinboundrtpstreamstats-powerefficientdecoder)。
- 通过 `negotiated()` 获得选中路径、接收端等级和负载类型。H.264 的两种 profile 均使用 packetization-mode 1。H.265 支持 Main、Main tier。WebKit 可省略的参数按 [RFC 7798 §7.1](https://www.rfc-editor.org/rfc/rfc7798.html#section-7.1) 补全。
- 若所选编码器无法持续工作，宿主可从 `alternatives()` 取剩余方案，关闭旧会话并重新协商。不要在已协商的 RTP 流里直接变更编码格式。无共同视频格式时返回 `NoVideo`。音频缺少 Opus 时允许仅发送视频。
- 宿主负责限制尝试次数，观察浏览器首帧和后续播放情况，必要时回到 WebSocket。连接成功仅代表传输就绪。

## 事件循环

宿主可在启动时调用 `Session::prepare()?`，提前完成一次加密组件自检。省略时首次建连自动完成。升级旧代码时注意 `Error::Transport` 携带的错误类型变为 `dimpl::Error`，另有 `Crypto` 和 `PeerFingerprint`。指纹错误必须终止本次协商。任何兼容回退都要受原有会话鉴权约束。

**每次只提交一个输入。** 调用 `accept` 后，以及每次提交网络包、候选地址、定时器或媒体输入后，循环调用 `poll_output()`，直到收到 `Timeout` 或 `Closed`。未排空时再次写入会返回 `DrainRequired`。

| 输出 | 宿主操作 |
| --- | --- |
| `Transmit` | 检查目标地址并通过已绑定的 UDP 套接字发送。收到 UDP 数据时调用 `receive`。 |
| `Timeout` | 用最近一次截止时间替换旧定时器。到期调用 `handle_timeout`。默认建连期限为 8 秒。 |
| `Connected` | 安排首个关键帧。 |
| `KeyframeRequested` | 响应 PLI 或 FIR，安排新关键帧。 |
| `BandwidthEstimate` | 按音视频总带宽分配预算。 |
| `Stats` | 读取实际发送速率、往返延迟、丢包和当前对端地址。 |
| `Data` | 启用 [输入通道](#可选的输入通道) 后，校验权限及消息内容。 |
| `Closed` | 停止定时器并释放会话。 |

授权失效或切换桌面时立即调用 `close()`，丢弃宿主已取出的旧包，清除播放与编码队列。

### 提交音视频

采集前调用 `video_ready`，积压时跳过原始帧。已有新关键帧时可直接提交，达到队列上限后用它替换陈旧的视频和重传队列。

使用同一单调时钟的采集时间，按时间递增调用 `write_video` 和 `write_opus`。视频每次传一个完整 Annex B 访问单元，禁用 B 帧。首帧和积压丢帧后须带 SPS、PPS 和独立可解码的画面，H.265 还须带 VPS。单帧上限 8 MiB。音频每次一个原始 Opus 包，最多 1100 字节，RTP 时钟为 48 kHz。

调用 `last_video_timestamp()` 可查询最后一次成功提交的视频 RTP 时间戳。时钟为 90 kHz，按 32 位回绕。首次成功前返回 `None`，拒绝写入不会推进时间。仅在同一会话内与接收端的画面反馈匹配。要确认送达、解码或显示，仍需接收端反馈。

## 可选的输入通道

在 Cargo 依赖中加入 `features = ["data-channel"]`，引入 `sctp-proto`。浏览器发起 DTLS，SCTP 复用经验证的 BUNDLE 传输。只接收两条带外协商的流，无需 DCEP。浏览器在创建 offer 前建立通道。

```js
const control = pc.createDataChannel("control", { negotiated: true, id: 0, ordered: true });
const motion = pc.createDataChannel("motion", { negotiated: true, id: 2, ordered: false, maxRetransmits: 0 });
```

`Output::Data { stream, data }` 只交付原始消息，单条最多 4096 字节，待取队列上限为 64 条。宿主负责授权、消息校验、输入顺序、确认及回退。未协商数据通道时继续使用原媒体路径。SCTP 异常仅停用数据通道。关闭会话会销毁待取队列。

## 发送引擎

`lzc-rtc` 自行管理 SDP、单路 UDP 的 ICE 受控端、SRTP/SRTCP 封装、RTP 分片、RTCP、发送节奏、重传和带宽反馈。完整的 [str0m](https://github.com/algesten/str0m) 仅用于测试，充当独立接收端。发布依赖保留 `str0m-proto` 中的密码接口与辅助函数，以及各平台加密适配库。DTLS 1.2 交给 [dimpl](https://docs.rs/dimpl/)，Apple 平台使用系统加密接口，Windows 使用 CNG，其他目标使用 AWS-LC。

- [ICE 连接检查](../src/ice.rs)仅向经过认证的请求来源发起反向验证。支持浏览器作为控制端，在单个 BUNDLE 上复用音视频和 RTCP。只有对端提名、反向检查通过并核对 SDP 中的 SHA-256 证书指纹后，才允许出媒体包。检查流程见 [RFC 8445](https://www.rfc-editor.org/rfc/rfc8445.html)。按 [RFC 7675](https://www.rfc-editor.org/rfc/rfc7675.html#section-5.1) 定期确认对端仍同意收流，30 秒无有效应答就关闭会话。
- [媒体保护](../src/secure.rs)按照 [DTLS-SRTP](https://www.rfc-editor.org/rfc/rfc5764.html) 导出密钥，支持 [AES-CM/HMAC](https://www.rfc-editor.org/rfc/rfc3711.html) 和 [AES-GCM](https://www.rfc-editor.org/rfc/rfc7714.html)。控制包校验通过后才推进防重放窗口。每次新会话使用独立证书、ICE 凭据和密钥。
- [发送器](../src/rtp.rs)优先调度 Opus，视频按码率分片发送。重传历史最多保留 1024 个包，超过 500 毫秒的包不再重传。有新鲜 RTT 反馈时，还要用包龄、半程 RTT 和抖动估算能否及时送达。这个截止时间是发送端的估值，接收端的真实播放时刻不可见。协商到 RTX 时使用独立序号和 SSRC，未协商时重发原密文。
- [带宽控制](../src/bandwidth.rs)依据传输层反馈、RTCP 接收报告和 REMB 调整速率估计。配合 TWCC 延迟趋势、RTT 基线与抖动判断排队，避免仅因短时随机丢包过度降速。出现积压时缩减发包余量，链路恢复且有实际负载时逐步回升。桌面静止时不因低丢包持续抬高估算。该算法面向单路桌面，尚需跨网弱网对照测试。
