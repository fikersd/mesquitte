# Mesquitte

一个用 Rust 编写的 MQTT 服务端框架与协议编解码库，基于 Tokio 异步运行时，支持 [MQTT v3.1.1](https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html) 与 [MQTT v5.0](https://docs.oasis-open.org/mqtt/mqtt/v5.0/os/mqtt-v5.0-os.html)。

项目以 Workspace 形式组织，核心思路是：**协议编解码与网络 I/O 解耦、传输层与会话逻辑解耦、存储后端可替换**。目前 `mesquitte-core` 仍处于 `0.1.0` 开发阶段，适合用于学习、二次开发和原型验证。

## 项目结构

| 目录 | 版本 | 说明 |
| --- | --- | --- |
| [`mqtt-codec-kit`](mqtt-codec-kit) | `1.0.5` | MQTT v3.1.1 / v5.0 报文编解码库；支持同步 `Read`/`Write`、异步 `parse` 以及 `tokio-util` 的 `Decoder`/`Encoder` |
| [`mesquitte-core`](mesquitte-core) | `0.1.0` | 异步 MQTT Broker 框架：连接管理、会话与遗嘱、QoS 1/2 状态机、订阅匹配、Retain 消息、多传输监听 |

主要模块：

```text
mesquitte-core/src
├── broker/       # 汇总多个传输层监听器的 Broker
├── protocols/    # v4 / v5 连接事件循环（读写分离 + 消息转发）
├── server/       # TCP / TLS、WebSocket / WSS、QUIC 监听器及全局连接状态
└── store/        # 存储抽象与内存实现（消息、Retain、订阅 Topic）
```

## 核心特性

- **双协议版本**：MQTT 3.1.1（默认启用）与 MQTT 5.0（通过 `v5` feature 启用，支持 CONNECT/CONNACK 属性、原因码、AUTH、共享订阅等）
- **多种传输方式**：
  - MQTT over TCP（`mqtt`）
  - MQTT over TLS（`mqtts`，rustls）
  - MQTT over WebSocket / Secure WebSocket（`ws` / `wss`）
  - MQTT over QUIC（`quic`，基于 s2n-quic）
  - 每个监听器按可用 CPU 核数启动多个 worker，并在 Unix 平台上使用 `SO_REUSEPORT`
- **MQTT 语义**：QoS 0/1/2、Retain 消息、Last Will（含 v5 Will Delay）、话题通配符、共享订阅（v4/v5，组内轮询）、Clean Session 与会话接管、Keep Alive 超时
- **MQTT 5 属性**：Topic Alias、Subscription Identifier、Message Expiry Interval、Receive Maximum 流控、Session Expiry Interval、`No Local` / `Retain As Published` / `Retain Handling`、`Response Information`、最大报文长度检查，以及待重发 QoS 消息的定时重传
- **可替换存储**：`MessageStore`、`RetainMessageStore`、`TopicStore` 三个异步 trait；内置基于 `DashMap` / `RwLock` 的内存实现 `MemoryStore`
- **清晰的连接模型**：每个客户端由 `ReadLoop` / `WriteLoop` 两个任务处理，通过 channel 与全局 `GlobalState` 交互

## 环境要求

- Rust `1.95+`（Workspace 使用 `edition = "2024"`、`resolver = "3"`，`rust-version = "1.95"`）

## 快速开始

```bash
# 检查 / 构建整个 Workspace
cargo check --workspace
cargo build --release

# 运行测试（编解码库单元测试 + 核心存储/共享订阅单元测试）
cargo test --workspace
cargo test --workspace --all-features

# 启动一个纯 TCP 的 MQTT 3.1.1 Broker（监听 0.0.0.0:1883）
cargo run -p mesquitte-core --example tcp

# 启用 MQTT 5.0 时，需要同时打开 v5 feature，并把协议版本参数设为 5
cargo run -p mesquitte-core --example tcp --features v5 -- 5

# 其他示例：WebSocket（8883）、QUIC（1883，需 TLS 证书）、多传输组合
cargo run -p mesquitte-core --example ws
cargo run -p mesquitte-core --example quic
cargo run -p mesquitte-core --example broker
```

> 示例中的证书位于 `mesquitte-core/examples/certs/`，仅用于本地测试，请勿用于生产环境。

### 搭建一个简单的 Broker

`ServerConfig` 的第三个参数是协议版本字符串：`"4"` 表示 3.1.1，`"5"` 表示 5.0（需要启用 `v5` feature）。`GlobalState` 需要 `'static` 引用，示例中用 `OnceLock` 持有。

```rust
use std::sync::OnceLock;

use mesquitte_core::{
    server::{config::ServerConfig, state::GlobalState, tcp::server::TcpServer},
    store::{
        Storage,
        memory::{
            MemoryStore,
            message::MessageMemoryStore,
            retain::RetainMessageMemoryStore,
            topic::TopicMemoryStore,
        },
    },
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // max_packets、max_timeout（秒）、max_attempts：控制 QoS 消息缓存与重传
    let store = MemoryStore::new(
        MessageMemoryStore::new(102400, 30, 3),
        RetainMessageMemoryStore::default(),
        TopicMemoryStore::default(),
    );
    let global = GlobalState::new(Storage::new(store));
    static GLOBAL: OnceLock<GlobalState<MemoryStore>> = OnceLock::new();
    let global = GLOBAL.get_or_init(|| global);

    let config = ServerConfig::new("0.0.0.0:1883".parse()?, None, "4")?;
    TcpServer::new(config, global).await?.serve().await?;
    Ok(())
}
```

### Broker 配置

`BrokerConfig` 统一保存协议能力、认证与内部 channel 大小；默认值保持兼容行为（允许匿名、
不拒绝订阅、最大 QoS 2、Retain 开启、Receive Maximum 65535）。**库本身不读取环境变量**：
调用者自行决定配置来源（配置文件、命令行参数、应用代码等），并直接设置公开字段。

```rust
use mesquitte_core::server::config::BrokerConfig;

let mut config = BrokerConfig::default();
config.max_qos = mqtt_codec_kit::common::QualityOfService::Level1;
config.retain_available = false;
```

| 字段 | 作用 |
| --- | --- |
| `allow_anonymous` / `credentials` / `authentication_method` | CONNECT 认证 |
| `denied_subscription_filters` | 精确匹配的订阅拒绝名单 |
| `receive_maximum` / `max_qos` / `retain_available` | 流控与基本能力 |
| `min_keep_alive` / `max_keep_alive` | Keep Alive 上下限 |
| `forward_channel_size` / `io_channel_size` | 内部 channel 容量 |
| `max_session_expiry_interval` / `server_max_packet_size` / `server_topic_alias_max` | MQTT 5 上限 |
| `wildcard_subscription_available` / `subscription_identifiers_available` / `shared_subscription_available` | MQTT 5 能力开关 |
| `session_state_timeout` | 旧连接移交会话状态的等待时间 |

示例程序作为调用者自行解析两个命令行参数 `--denied-subscriptions` 与 `--receive-maximum`，
仅用于 Paho 互操作套件；这不是库 API。

使用 TLS 时，提供 `TlsConfig` 并调用 `serve_tls()`（需要 `mqtts` feature）：

```rust
use mesquitte_core::server::config::{ServerConfig, TlsConfig};

let tls = TlsConfig::new(
    None,                       // 可选 CA，用于校验客户端证书
    "cert.pem".into(),
    "key.pem".into(),
    false,                      // fail_if_no_peer_cert
);
let config = ServerConfig::new("0.0.0.0:8883".parse()?, Some(tls), "4")?;
TcpServer::new(config, global).await?.serve_tls().await?;
```

WebSocket 使用 `WsServer`（`ws` / `wss`），QUIC 使用 `QuicServer`（`quic`，`ServerConfig` 必须包含 TLS 证书和私钥）。`Broker` 可将多个已创建的监听器聚合，并通过 `serve()` 一并启动。

### 自定义存储后端

实现以下三个 trait 后，用 `Storage::new(...)` 包装并传给 `GlobalState` 即可替换默认内存存储（例如接入 Redis、数据库或分布式存储）：

| Trait | 职责 |
| --- | --- |
| `store::message::MessageStore` | QoS 1/2 报文、待重发消息、定时重传与 PUBACK/PUBREC/PUBREL/PUBCOMP 状态 |
| `store::retain::RetainMessageStore` | Retain 消息的插入、删除与按 Topic Filter 查询 |
| `store::topic::TopicStore` | 订阅/取消订阅、记录每个客户端的原始订阅 Filter，以及按 Topic Name 匹配订阅者（含共享订阅分组） |

可参考 `mesquitte-core/src/store/memory/` 中的实现。

### 使用编解码库

`mqtt-codec-kit` 可独立使用，不依赖 Broker：

```rust
use std::io::Cursor;

use mqtt_codec_kit::common::{Decodable, Encodable, TopicName, qos::QoSWithPacketIdentifier};
use mqtt_codec_kit::v4::packet::{PublishPacket, VariablePacket};

let packet = PublishPacket::new(
    TopicName::new("mqtt/learning").unwrap(),
    QoSWithPacketIdentifier::Level2(10),
    b"Hello MQTT!".to_vec(),
);

let mut buf = Vec::new();
packet.encode(&mut buf).unwrap();

let decoded = VariablePacket::decode(&mut Cursor::new(&buf)).unwrap();
assert_eq!(VariablePacket::PublishPacket(packet), decoded);
```

启用 `parse` feature 可用 `VariablePacket::parse(&mut async_reader).await`；启用 `tokio-codec` 可用 `MqttDecoder` / `MqttEncoder` 配合 `tokio_util::codec::FramedRead` / `FramedWrite`。

## Feature 一览

`mesquitte-core`（默认：`v4, mqtt, mqtts, ws, wss, quic, log`）：

| Feature | 说明 |
| --- | --- |
| `v4` / `v5` | MQTT 3.1.1 / 5.0 协议栈；至少需要启用一个 |
| `mqtt` / `mqtts` | TCP 明文 / TLS 监听（`serve()` / `serve_tls()`） |
| `ws` / `wss` | WebSocket / Secure WebSocket 监听 |
| `quic` | QUIC 监听（s2n-quic） |
| `rustls` | TLS 依赖（由 `mqtts`/`wss` 间接启用） |
| `log` | 通过 `log` crate 输出日志；可配合 `env_logger` 使用 |

`mqtt-codec-kit`：`v4`、`v5`、`parse`（异步解析）、`tokio-codec`（Tokio Codec 适配）。

## 当前限制

- `mesquitte-core` 仍在早期开发阶段。已实现基础用户名/密码校验、增强认证方法名匹配，以及大部分可配置的能力上限；但通用 ACL 规则引擎、增强认证的质询/响应后端、`ServerReference` 与请求/响应插件、Retain 容量和最大连接数限制、指标监控仍未实现，暂不建议直接暴露到公网生产环境。
- 使用 `Broker` 聚合监听器时，`serve()` 启动的是各传输的普通监听方法；TLS 场景推荐直接使用 `TcpServer` / `WsServer` 的 `serve_tls()`，或通过 `default-features = false` 只启用所需的传输类型。
- `ServerConfig` 配置的版本必须与编译时启用的协议 feature 匹配，否则服务端会拒绝对应版本的客户端。
- 订阅拒绝名单（`BrokerConfig::denied_subscription_filters`）目前是精确匹配，不等同于通用 ACL 规则引擎。
- Eclipse Paho 互操作套件目前全部通过：MQTT 3.1.1 为 10/10，MQTT 5.0 为 27/27。完整运行命令、配置说明与失败用例的修复记录见 [`docs/paho-interoperability.md`](docs/paho-interoperability.md)。

## 许可证

本项目采用 [Apache-2.0](LICENSE) 许可证。
