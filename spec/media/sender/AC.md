# 场景 1：优先选择两端都能硬件加速的路径
ID: SC-HARDWARE-FIRST
Profile: smoke
Gate: required
Given 浏览器可以接收 H.264 和 H.265，宿主提供两种可用编码路径，其中只有一种已确认双端硬件加速
When 宿主为该浏览器建立发送会话
Then 协商结果选中双端硬件加速的路径
And 返回给浏览器的视频格式与选中的路径一致

# 场景 2：首选编码失效后仍能用兼容路径连接
ID: SC-USABLE-FALLBACK
Profile: smoke
Gate: required
Given 首选的 H.265 硬件编码路径失效，浏览器也接受 H.264 但无法报告硬解状态，被控机仍有可用的 H.264 软件编码器
When 宿主排除失效路径并重新协商
Then 宿主获得可用的 H.264 发送会话
And 接收端的硬件解码能力仍标为未知

# 场景 3：浏览器能播放协商的桌面画面和声音
ID: SC-BROWSER-PLAYBACK
Profile: full
Gate: required
Given 已授权的浏览器支持 H.264、H.265 和 Opus，宿主具备对应的编码数据
When 宿主分别建立 H.264 和 H.265 会话并发送连续变化的画面和有声的 Opus 音频
Then 浏览器在两次会话中都按协商格式连续解码并显示变化的画面
And 浏览器在两次会话中都解码出有声音频

# 场景 4：丢包后能修复画面并向宿主反馈
ID: SC-RECOVERY-FEEDBACK
Profile: standard
Gate: required
Given 发送端与接收端正在传输视频并已协商丢包重传和关键帧反馈
When 接收端漏收一个可重传的视频包并在之后主动要求重新同步画面
Then 接收端通过重传获得缺失的视频数据
And 宿主收到该会话的关键帧请求以及反映当前传输的带宽和质量反馈

# 场景 5：无法建立媒体连接时宿主可以接管
ID: SC-CONNECTION-UNAVAILABLE
Profile: smoke
Gate: required
Given 宿主需要在无法建立媒体连接时使用其他传输方式
When 宿主分别遇到双方没有共同视频格式和协商后对端持续不可达的情况
Then 宿主能够分别识别格式不兼容与建连超时
And 失败的会话不继续发送媒体

# 场景 6：撤销会话立即停止发送
ID: SC-SESSION-REVOKED
Profile: standard
Gate: required
Given 浏览器的媒体连接已经建立且宿主已提交尚未发送的画面
When 宿主撤销这个会话
Then 该会话不再输出任何待发数据
And 该会话拒绝后续的媒体和网络输入

# 场景 7：已认证传输上的可选控制通道
ID: SC-INPUT-CHANNELS
Profile: standard
Gate: required
Given 宿主启用数据通道且已授权浏览器建立媒体会话
When 浏览器在同一连接上通过可靠有序流和不可靠无序流分别发送短消息
Then 宿主能按流区分收到的消息，图像与音频继续传输
And 未协商数据通道的浏览器仍能收看音视频，宿主可以沿用 WebSocket 控制
And 撤销会话后不再交付已排队的输入
