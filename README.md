<h1 align="center">lzc-rtc</h1>

<p align="center">为远程桌面设计的 Rust WebRTC 发送库</p>
<p align="center">
  <a href="#接入">接入</a> ·
  <a href="#构建与测试">构建与测试</a> ·
  <a href="docs/benchmarks.md">性能记录</a> ·
  <a href="https://github.com/ponzS/lightos-remote-desktop">懒猫远程</a>
</p>

lzc-rtc 把已编码的桌面画面和声音发送到浏览器。每个 `Session` 服务一个接收端，支持一路 H.264 或 H.265 视频、可选的 Opus 音频，以及从浏览器返回的控制消息。

库采用 **Sans I/O** 设计。你可以沿用应用现有的 UDP 套接字、定时器和异步运行时。lzc-rtc 不启动线程或后台服务，也不依赖 FFmpeg。

## 工作方式

| 阶段 | lzc-rtc | 宿主应用 |
| --- | --- | --- |
| 建立连接 | 协商 SDP，处理 ICE 检查和 DTLS 握手 | 鉴权、交换信令、管理 UDP 地址和网络访问权限 |
| 发送画面与声音 | 将视频和音频封装为 RTP，加密并安排发包时间 | 采集、编码，按采集时间提交帧，收发 UDP 包 |
| 适应网络变化 | 处理丢包重传，报告带宽估算和关键帧请求 | 调整码率和帧率，生成关键帧，必要时切换传输方式 |
| 接收控制消息 | 可选的两条 DataChannel 分别接收可靠有序消息和允许丢弃的无序消息 | 校验操作权限，处理按键、点击和指针移动 |

协商时优先选择两端都有硬件加速的路径，能力相同时优先 H.265。浏览器未报告解码能力时使用 `Decoder::Unknown`。如果首选编码器失效，宿主可用 `alternatives()` 取得其他可用路径并重新协商。

## 接入

需要 Rust 1.89 或更高版本。在宿主的 `Cargo.toml` 中添加依赖。

```toml
[dependencies]
lzc-rtc = { git = "https://github.com/ponzS/lzc-rtc.git" }
```

只传音视频时使用默认配置。还要接收键鼠消息时，在依赖中加入 `features = ["data-channel"]`。发布时建议像[懒猫远程](https://github.com/ponzS/lightos-remote-desktop/blob/main/Cargo.toml)一样，用 `rev` 固定验证过的提交。

### 接受浏览器连接

浏览器创建一路 `recvonly` 视频和可选的音频。宿主通过已认证的信令通道接收 SDP offer，传入浏览器可达的本地 UDP 地址和实测可用的编码路径。

```rust
use lzc_rtc::{Config, Error, Session, VideoPath};
use std::{net::SocketAddr, time::Instant};

fn accept(
    local: SocketAddr,
    offer: &str,
    paths: Vec<VideoPath>,
) -> Result<(Session, String), Error> {
    let config = Config::new(local, paths);
    Session::accept(config, offer, Instant::now())
}
```

将返回的 SDP answer 发回同一个浏览器，并保存 `Session`。调用 `accept` 后以及每次提交输入后，都要循环调用 `poll_output()`，直到收到 `Timeout` 或 `Closed`。

1. 遇到 `Transmit`，校验目标地址并发送 UDP 包。收到网络包时调用 `receive`，定时器到期时调用 `handle_timeout`。
2. 遇到 `Connected`，请求首个关键帧。视频通过 `write_video` 提交 Annex B 访问单元，音频通过 `write_opus` 提交原始 Opus 包。
3. 授权撤销时调用 `close()` 并丢弃旧包。收到 `Closed` 后停止定时器并释放会话。

[完整接入指南](docs/integration.md) · [Rust 事件循环](spec-tests/loopback/main.rs) · [浏览器接收示例](spec-tests/loopback/receiver.html)

## 构建与测试

在仓库根目录执行。基础检查需要 Rust、Clippy、CMake 和本机编译工具链，无需 Gitee 账号。

```sh
cargo build --locked
cargo test --locked
cargo test --locked --all-features
cargo clippy --locked --all-targets --all-features -- -D warnings
```

全功能测试包含 `data-channel`。验证浏览器实际解码、声音播放和传输恢复时，请先按[测试指南](docs/testing.md)准备环境，再运行 `./run-ac.sh --selector media/sender --json`。首次安装完整验收工具需要访问 Gitee。

## 许可证

本项目与懒猫远程采用相同的 [PolyForm Noncommercial License 1.0.0](LICENSE)，允许许可证规定的非商业用途。第三方依赖保留各自的许可证。
