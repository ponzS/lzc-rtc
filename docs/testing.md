# 构建与测试

本项目按 `spec-workflow` 管理。[需求](../spec/media/sender/REQ.md)和[验收场景](../spec/media/sender/AC.md)定义当前范围。测试使用真实 SDP、UDP、DTLS/SRTP、丢包重传以及浏览器解码。静态检查、构建和浏览器验收分别记录。

## 本地检查

[构建与测试](../README.md#构建与测试)列出了默认配置、完整功能和 Clippy 的检查命令。

本地联调时，可将宿主的依赖临时改为 `lzc-rtc = { path = "../lzc-rtc", features = ["data-channel"] }`，路径相对于宿主的 `Cargo.toml`。联调结束后请恢复原有的 Git 依赖。

## 浏览器与传输验收

```sh
./run-ac.sh --dry-run --selector media/sender
./run-ac.sh --selector media/sender --json
```

统一入口需要 Python 3 和 Go。首次安装独立的 `spec-workflow` 验收工具需要 Gitee 访问权限，如有需要可对该命令设置 `GOPRIVATE=gitee.com/linakesi/spec-workflow`。测试映射和报告由 [项目执行器](../spec-tests/project-ac-executor) 管理，报告留在 `spec-tests/.run-ac/`。

完整播放验收默认在 macOS 通过 VideoToolbox 强制硬编，使用临时 WebKit 接收两种视频和 Opus，核对至少 20 个解码帧、10 个不同画面和非零音频信号。其他系统可通过 `--browser` 指定支持两种视频的 Chromium，通过 `--samples` 指定素材目录。分别用 [vt-sample.m](../spec-tests/vt-sample.m) 生成其下的 `h264` 和 `h265` 目录，各包含 60 个编号从 `000.bin` 开始的访问单元。UDP 测试使用的 `desktop-idr.h264` 来自同一工具的第一帧，不包含用户桌面内容。

在能同时提供两组硬编码样本时，用 `cargo run --locked --example loopback -- <素材根目录> auto` 验证自动协商。接收端仅支持 H.264 时应保留 H.264 和 Opus。强制测试某个编码时仍使用独立的单格式入口。

## 体积测量

```sh
cargo fetch --locked
python3 spec-tests/measure.py
python3 spec-tests/measure.py --data-channel
```

脚本使用独立 Cargo 消费程序和项目的 `compact` 配置，检查生产依赖树，输出完整链接后的可执行文件和 gzip 级别 6 的字节数。测试入口会保留协商、收包、发送、定时和关闭代码，见 [size.rs](../spec-tests/size.rs)。它只用于链接测量，实际播放由浏览器验收覆盖。

历史数据及其测试条件见[性能与回归记录](benchmarks.md)。
