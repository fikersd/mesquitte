use std::{future::Future, io};

use foldhash::{HashMap, HashMapExt};
use mqtt_codec_kit::common::{QualityOfService, TopicFilter, TopicName};

#[derive(Debug, Clone)]
pub struct TopicContent {
    /// One of the topic filters that matched. Kept for backwards compatibility with custom
    /// store implementations; use `client_filters` when it is populated.
    pub topic_filter: Option<String>,
    pub clients: HashMap<String, QualityOfService>,
    /// Group name -> (client id -> granted QoS) for shared subscriptions.
    pub shared_clients: HashMap<String, HashMap<String, QualityOfService>>,
    /// The exact non-shared filter each client subscribed with. A single node of the topic trie
    /// can be reached by several different filters (`sport/+`, `sport/tennis`), so the filter
    /// has to be tracked per client rather than per node.
    pub client_filters: HashMap<String, String>,
    /// Group name -> (client id -> shared filter). Kept separate from `client_filters` so that
    /// a client subscribed to both `sport/#` and `$share/g/sport/#` keeps both filters.
    pub shared_client_filters: HashMap<String, HashMap<String, String>>,
}

impl Default for TopicContent {
    fn default() -> Self {
        Self {
            topic_filter: Default::default(),
            clients: HashMap::new(),
            shared_clients: HashMap::new(),
            client_filters: HashMap::new(),
            shared_client_filters: HashMap::new(),
        }
    }
}

impl TopicContent {
    /// Returns the non-shared filter that a client actually subscribed with.
    /// The `topic_filter` fallback is applied by `delivery_targets`, not here: a client that
    /// only has a shared subscription at this node must not inherit another client's filter.
    pub fn filter_for(&self, client_id: &str) -> Option<&str> {
        self.client_filters.get(client_id).map(String::as_str)
    }

    /// Returns the shared filter a client subscribed with in the given group.
    pub fn shared_filter_for(&self, group: &str, client_id: &str) -> Option<&str> {
        self.shared_client_filters
            .get(group)
            .and_then(|clients| clients.get(client_id))
            .map(String::as_str)
    }
}

pub trait TopicStore: Send + Sync {
    fn match_topic(
        &self,
        topic_name: &TopicName,
    ) -> impl Future<Output = io::Result<Vec<TopicContent>>> + Send;

    fn subscribe(
        &self,
        client_id: &str,
        topic_filter: &TopicFilter,
        qos: QualityOfService,
    ) -> impl Future<Output = io::Result<()>> + Send;

    fn unsubscribe(
        &self,
        client_id: &str,
        topic_filter: &TopicFilter,
    ) -> impl Future<Output = io::Result<bool>> + Send;
}
