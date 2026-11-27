# Eclipse Paho 互操作测试结果

本文档记录使用 [eclipse-paho/paho.mqtt.testing](https://github.com/eclipse-paho/paho.mqtt.testing) 的
`interoperability` 客户端套件对本 Broker 的验证结果。测试代码位于仓库外部，不随本项目发布。

## 测试环境

| 项目 | 值 |
| --- | --- |
| 被测版本 | `mesquitte-core 0.1.0`、`mqtt-codec-kit 1.0.5` |
| Rust | `1.95+`（edition 2024） |
| 协议栈 | MQTT 3.1.1（示例参数 `4`）与 MQTT 5.0（示例参数 `5`） |
| 传输 | 明文 TCP `0.0.0.0:1883` |
| 测试套件 | `paho.mqtt.testing/interoperability/client_test.py`、`client_test5.py` |
| Python | 3.13 |

## 复现命令

先编译示例并启动 Broker（两个版本不能同时监听 1883 端口）：

```bash
cargo build -p mesquitte-core --example tcp --features v5

# MQTT 3.1.1：拒绝订阅 test/nosubscribe
RUST_LOG=error ./target/debug/examples/tcp 4 \
  --denied-subscriptions test/nosubscribe

# MQTT 5.0：拒绝订阅 test/nosubscribe，并把服务端 Receive Maximum 设为 100
RUST_LOG=error ./target/debug/examples/tcp 5 \
  --denied-subscriptions test/nosubscribe \
  --receive-maximum 100
```

库本身不读取环境变量；示例程序作为调用者自行解析命令行参数并设置 `BrokerConfig`：

| 参数 | 作用 | 默认值 |
| --- | --- | --- |
| 第一个位置参数 | 协议版本：`4`（MQTT 3.1.1）或 `5`（MQTT 5.0） | `4` |
| `--denied-subscriptions <csv>` | 逗号分隔的订阅 filter 拒绝名单（精确匹配），被命中的 filter 在 SUBACK 中返回失败码 | 空（不拒绝） |
| `--receive-maximum <u16>` | 服务端通告的 Receive Maximum，限制每个客户端未确认的 QoS 1/2 报文数 | `65535` |

其余 `BrokerConfig` 字段由调用者在代码中直接设置；库 API 不依赖任何环境变量。

再运行对应套件（在工作目录 `paho.mqtt.testing/interoperability` 下）：

```bash
# MQTT 3.1.1：10 个用例
timeout 180 python3 client_test.py

# MQTT 5.0：27 个用例
timeout 300 python3 client_test5.py

# 单独运行某个用例（`-v` 由该脚本支持的 getopt 解析）
python3 client_test5.py -v Test.test_basic
```

> 注意：该套件不能用 `python3 -m unittest -v client_test5` 运行，`host` 全局变量只在脚本的
> `__main__` 分支里初始化，那样运行会报 `NameError: name 'host' is not defined`。

## MQTT 3.1.1 结果

完整套件运行完成，`Ran 10 tests in 38.955s`，结果：**10 通过 / 0 失败**。

| 用例 | 结果 |
| --- | --- |
| `test_basic` | 通过 |
| `test_dollar_topics` | 通过 |
| `test_keepalive` | 通过 |
| `test_offline_message_queueing` | 通过 |
| `test_overlapping_subscriptions` | 通过 |
| `test_redelivery_on_reconnect` | 通过 |
| `test_retained_message` | 通过 |
| `test_subscribe_failure` | 通过 |
| `test_unsubscribe` | 通过 |
| `test_zero_length_clientid` | 通过 |

## MQTT 5.0 结果

完整套件运行完成，`Ran 27 tests in 164.089s`，结果：**27 通过 / 0 失败 / 0 超时**。

| 用例 | 结果 |
| --- | --- |
| `test_assigned_clientid` | 通过 |
| `test_basic` | 通过 |
| `test_client_topic_alias` | 通过 |
| `test_dollar_topics` | 通过 |
| `test_flow_control1` | 通过 |
| `test_flow_control2` | 通过 |
| `test_keepalive` | 通过 |
| `test_maximum_packet_size` | 通过 |
| `test_offline_message_queueing` | 通过 |
| `test_overlapping_subscriptions` | 通过 |
| `test_payload_format` | 通过 |
| `test_publication_expiry` | 通过 |
| `test_redelivery_on_reconnect` | 通过 |
| `test_request_response` | 通过 |
| `test_retained_message` | 通过 |
| `test_server_keep_alive` | 通过 |
| `test_server_topic_alias` | 通过 |
| `test_session_expiry` | 通过 |
| `test_shared_subscriptions` | 通过 |
| `test_subscribe_failure` | 通过 |
| `test_subscribe_identifiers` | 通过 |
| `test_subscribe_options` | 通过 |
| `test_unsubscribe` | 通过 |
| `test_user_properties` | 通过 |
| `test_will_delay` | 通过 |
| `test_will_message` | 通过 |
| `test_zero_length_clientid` | 通过 |

## 失败用例的修复说明

### `test_subscribe_failure`（v3.1.1 / v5.0）

套件订阅 `test/nosubscribe`，期望 SUBACK 返回失败码 `0x80`。此前 Broker 会接受任何合法
filter。现在 Broker 支持订阅拒绝名单（`BrokerConfig::denied_subscription_filters`），
v3.1.1 返回 `SubscribeReturnCode::Failure`（`0x80`），v5.0 返回
`SubscribeReasonCode::UnspecifiedError`（同样是 `0x80`，与套件断言一致）。示例通过
`--denied-subscriptions` 参数配置，名单为空时行为不变。

### `test_flow_control2`（v5.0）

该用例读取 CONNACK 的 Receive Maximum，然后不读取 PUBREC 连续发送 `Receive Maximum + 1`
个 QoS 2 报文，期望收到 reason code `147`（Receive Maximum Exceeded）的 DISCONNECT。

使用默认的 `65535` 时，测试客户端 `mqtt/clients/V5/main.py:96 __nextMsgid()` 会死循环：
它的 packet identifier 分配器跳过 65535、只在 1..65534 之间循环，发完 65534 个报文后所有
ID 都被占用，再也分配不到新 ID（`faulthandler` 栈已确认）。这是测试客户端自身的缺陷，
Broker 的流控逻辑本身正确，反方向流控由 `test_flow_control1` 验证。

把服务端 Receive Maximum 配置为 `100` 后，用例只发送 101 个报文，Broker 在第 101 个
未确认的 QoS 2 PUBLISH 上正确断开连接，测试顺利完成。该配置通过示例的
`--receive-maximum` 参数设置，默认值仍是 MQTT 5 允许的 `65535`。

完整套件中该用例还暴露了一个关闭时序问题：服务端发送 DISCONNECT 后立即关闭写半连接，
客户端在发送剩余 PUBREL 时可能收到 `BrokenPipeError`。现在服务端发送 DISCONNECT 后会短暂
保留写半连接；同时，会话过期时间为 0 的 clean session 会先从全局连接表移除，避免随后重连
等待一个已停止读取的旧连接移交状态。关闭 socket 时忽略 `BrokenPipe`/`ConnectionReset`，
以免跳过清理流程。该修复已由全量 27 个用例验证。

## 互操作测试中发现并修复的问题

Paho 套件帮助定位了以下问题，均已修复并补充单元测试：

1. `ConnackProperties::fix_total_length()` 漏算 `shared_subscription_available`，导致 CONNACK
   属性长度少 2 字节，`2a 01` 溢出到下一个报文，客户端把短包当作 CONNACK 解析而断言失败。
2. MQTT 5 PUBLISH 允许带 Topic Alias 时 Topic Name 为空；编解码器原先拒绝空 Topic Name，
   使别名复用报文无法被解析。
3. `LastWill::encoded_length()` 对 topic/message 重复计算了 2 字节长度前缀，多算 4 字节。
4. `Maximum Packet Size` 方向被混淆：客户端 CONNECT 中声明的限制只约束服务端**发送**，
   不能用于拒绝客户端**上传**的报文。现拆分为 server/client 两个独立上限。
5. QoS 1/2 离线缓存与重发时未刷新 Message Expiry Interval，客户端收到的是原始间隔而不是
   剩余时间。现所有补发/重传路径都会刷新。
6. 缺少订阅拒绝能力，导致 `test_subscribe_failure` 失败。现支持配置化的订阅 filter 拒绝名单。
7. Receive Maximum 不可配置，默认值与 Paho 客户端的 packet ID 上限冲突，导致
   `test_flow_control2` 挂起。现可通过配置设置服务端 Receive Maximum。
8. 服务端 DISCONNECT 后过早关闭写半连接，客户端发送 PUBREL 时偶发 `BrokenPipeError`；
   clean session 的旧连接也可能阻塞后续重连的状态移交。现增加短暂宽限并提前注销此类会话。
9. CONNECT 认证、Keep Alive 上下限、Will QoS/Retain 能力、最大 QoS、Retain 开关、
   Topic Alias 上限、订阅标识符/通配符/共享订阅能力均由 `BrokerConfig` 驱动，
   不再使用硬编码值或无操作的占位注释。

## 其他说明

- MQTT 5 用例依赖 `--features v5` 编译的示例；默认 features 不含 v5。
- 完整运行 MQTT 5 套件约需 165 秒；此前逐用例运行每个用例都会执行清理与 retain 清理流程，
  单次耗时约 10~13 秒。
- 基础用户名/密码列表校验与增强认证方法名匹配已实现，但增强认证的质询/响应后端、
  通用 ACL 规则引擎、Retain 容量和最大连接数限制仍未实现。
