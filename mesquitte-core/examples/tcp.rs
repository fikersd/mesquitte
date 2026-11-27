use std::{env, sync::OnceLock};

use log::info;
use mesquitte_core::{
    server::{
        config::{BrokerConfig, ServerConfig},
        state::GlobalState,
        tcp::server::TcpServer,
    },
    store::{
        Storage,
        memory::{
            MemoryStore, message::MessageMemoryStore, retain::RetainMessageMemoryStore,
            topic::TopicMemoryStore,
        },
    },
};
use mqtt_codec_kit::common::TopicFilter;

/// The example is a caller of the crate: it decides how to obtain its configuration.
/// The library itself never reads environment variables.
fn parse_args() -> (String, BrokerConfig) {
    let mut args = env::args().skip(1);
    let version = args.next().unwrap_or_else(|| "4".to_owned());
    let mut config = BrokerConfig::default();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--denied-subscriptions" => {
                let value = args
                    .next()
                    .expect("--denied-subscriptions requires a value");
                config.denied_subscription_filters = value
                    .split(',')
                    .filter_map(|filter| TopicFilter::new(filter.trim().to_owned()).ok())
                    .collect();
            }
            "--receive-maximum" => {
                let value = args.next().expect("--receive-maximum requires a value");
                let maximum = value.parse::<u16>().expect("invalid receive maximum");
                assert!(maximum > 0, "receive maximum must be greater than zero");
                config.receive_maximum = maximum;
            }
            other => panic!("unknown argument: {other}"),
        }
    }

    (version, config)
}

#[tokio::main]
async fn main() {
    if env::var_os("RUST_LOG").is_none() {
        unsafe {
            env::set_var("RUST_LOG", "tcp=info,mesquitte_core=info");
        }
    }
    env_logger::init();

    let topic_store = TopicMemoryStore::default();
    let message_store = MessageMemoryStore::new(102400, 30, 3);
    let retain_message_store = RetainMessageMemoryStore::default();

    let mem_store = MemoryStore::new(message_store, retain_message_store, topic_store);
    let storage = Storage::new(mem_store);

    let (version, broker_config) = parse_args();
    info!("broker config: {broker_config:?}");
    let global = GlobalState::with_config(storage, broker_config);

    static GLOBAL: OnceLock<GlobalState<MemoryStore>> = OnceLock::new();

    // The protocol version is the first CLI argument so one example serves both interoperability
    // suites: `tcp 4` for MQTT 3.1.1 and `tcp 5` for MQTT 5.0.
    let config = ServerConfig::new("0.0.0.0:1883".parse().unwrap(), None, &version).unwrap();
    info!("server config: {config:?}");
    let broker = TcpServer::new(config, GLOBAL.get_or_init(|| global))
        .await
        .unwrap();
    broker.serve().await.unwrap();
}
