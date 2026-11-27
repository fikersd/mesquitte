use std::fmt::Display;

use dashmap::DashMap;
use foldhash::HashMap;
use kanal::{AsyncSender, bounded_async};
use mqtt_codec_kit::common::{QualityOfService, TopicFilter};
use tokio::time;

use crate::{
    protocols::ProtocolSessionState,
    server::config::BrokerConfig,
    store::{Storage, message::PublishMessage, topic::TopicContent},
    warn,
};

pub enum AddClientReceipt {
    Present(ProtocolSessionState),
    New,
}

#[derive(Debug, PartialEq)]
pub enum KickReason {
    FromAdmin,
}

impl Display for KickReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KickReason::FromAdmin => write!(f, "kicked by admin"),
        }
    }
}

#[derive(Debug)]
pub enum ForwardMessage {
    /// All (filter, granted QoS) pairs that matched for one subscriber. Keeping them together
    /// lets MQTT 5 deliver one PUBLISH carrying every matching SubscriptionIdentifier.
    Publish(Vec<(TopicFilter, QualityOfService)>, Box<PublishMessage>),
    Online(AsyncSender<ProtocolSessionState>),
    Kick(KickReason),
}

/// Shared broker state for all connections.
///
/// Tunables that affect forwarding and protocol negotiation are held by [`BrokerConfig`] and
/// applied when a connection is established; no per-connection copies are needed here.
pub struct GlobalState<S> {
    pub storage: Storage<S>,
    clients: DashMap<String, AsyncSender<ForwardMessage>, foldhash::fast::RandomState>,
    /// Round-robin cursor used to pick one member of each shared subscription group.
    shared_cursors: DashMap<String, usize, foldhash::fast::RandomState>,
    config: BrokerConfig,
}

impl<S> GlobalState<S> {
    pub fn new(storage: Storage<S>) -> Self {
        Self::with_config(storage, BrokerConfig::default())
    }

    pub fn with_config(storage: Storage<S>, config: BrokerConfig) -> Self {
        Self {
            storage,
            clients: DashMap::default(),
            shared_cursors: DashMap::default(),
            config,
        }
    }

    pub fn config(&self) -> &BrokerConfig {
        &self.config
    }

    /// Selects a single subscriber for a shared subscription group. Every member of the group
    /// receives a fair share of the messages; non-shared subscribers are handled by the caller.
    pub fn select_shared_client(
        &self,
        topic_filter: &str,
        group: &str,
        clients: &HashMap<String, QualityOfService>,
    ) -> Option<(String, QualityOfService)> {
        if clients.is_empty() {
            return None;
        }

        // A persistent session may stay in the topic tree after its channel has closed. Picking
        // such a member would silently drop the publication, so only consider live receivers.
        let mut members: Vec<_> = clients
            .iter()
            .filter(|(id, _)| {
                self.get_sender(id)
                    .is_some_and(|sender| !sender.is_disconnected())
            })
            .map(|(id, qos)| (id.clone(), *qos))
            .collect();
        // If every member is offline, leave the cursor untouched and let the caller decide
        // whether to queue the message for later (persistent session) or drop it.
        if members.is_empty() {
            return None;
        }
        // HashMap iteration order is randomized; sorting keeps the distribution deterministic.
        members.sort_by(|a, b| a.0.cmp(&b.0));
        let key = format!("{topic_filter}\0{group}");
        let mut cursor = self.shared_cursors.entry(key).or_insert(0);
        let index = *cursor % members.len();
        *cursor = cursor.wrapping_add(1);
        Some(members.swap_remove(index))
    }

    /// Resolves a matched topic node into concrete (client id, granted QoS, subscription filter)
    /// deliveries. One client is selected per shared-subscription group; every ordinary
    /// subscriber receives the message.
    pub fn delivery_targets(
        &self,
        content: &TopicContent,
    ) -> Vec<(String, QualityOfService, String)> {
        let fallback = content.topic_filter.clone().unwrap_or_default();
        let filter_for = |client_id: &str| {
            content
                .filter_for(client_id)
                .map(str::to_owned)
                .unwrap_or_else(|| fallback.clone())
        };

        let mut targets = Vec::new();
        for (client_id, qos) in &content.clients {
            targets.push((client_id.clone(), *qos, filter_for(client_id)));
        }
        for (group, clients) in &content.shared_clients {
            let filter = clients
                .keys()
                .find_map(|client_id| content.shared_filter_for(group, client_id))
                .map(str::to_owned)
                .unwrap_or_else(|| fallback.clone());
            if let Some((client_id, qos)) = self.select_shared_client(&filter, group, clients) {
                targets.push((client_id, qos, filter));
            }
        }
        targets
    }

    pub async fn add_client(
        &self,
        client_id: &str,
        new_sender: AsyncSender<ForwardMessage>,
    ) -> AddClientReceipt {
        if let Some(old_sender) = self.get_sender(client_id)
            && !old_sender.is_closed()
        {
            let receive_timeout = self.config.session_state_timeout;
            let (control_sender, control_receiver) = bounded_async(1);
            let ret = old_sender
                .send(ForwardMessage::Online(control_sender))
                .await;
            match ret {
                Ok(_) => match time::timeout(receive_timeout, control_receiver.recv()).await {
                    Ok(data) => match data {
                        Ok(state) => {
                            self.clients.insert(client_id.to_owned(), new_sender);
                            return AddClientReceipt::Present(state);
                        }
                        Err(err) => {
                            warn!("add client failed: {err}");
                        }
                    },
                    Err(_) => {
                        warn!("receive old session state timeout");
                    }
                },
                Err(err) => {
                    warn!("send online failed: {err}")
                }
            }
        }

        self.clients.insert(client_id.to_owned(), new_sender);
        AddClientReceipt::New
    }

    pub fn remove_client(&self, client_id: &str) {
        self.clients.remove(client_id);
    }

    pub fn get_sender(&self, client_id: &str) -> Option<AsyncSender<ForwardMessage>> {
        self.clients.get(client_id).map(|s| s.value().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Storage, memory::MemoryStore};

    fn shared_content() -> TopicContent {
        let mut content = TopicContent::default();
        content
            .clients
            .insert("plain".into(), QualityOfService::Level0);
        content
            .client_filters
            .insert("plain".into(), "sport/#".into());
        let mut group = HashMap::default();
        group.insert("a".into(), QualityOfService::Level1);
        group.insert("b".into(), QualityOfService::Level2);
        content.shared_clients.insert("g".into(), group);
        let mut shared_filters = HashMap::default();
        for member in ["a", "b"] {
            shared_filters.insert(member.into(), "$share/g/sport/#".into());
        }
        content
            .shared_client_filters
            .insert("g".into(), shared_filters);
        content
    }

    #[test]
    fn delivery_targets_rotate_shared_subscribers() {
        let state = GlobalState::new(Storage::new(MemoryStore::default()));
        // Keep the receivers alive so the senders appear connected.
        let mut receivers = Vec::new();
        for client in ["a", "b"] {
            let (sender, receiver) = bounded_async(1);
            state.clients.insert(client.to_owned(), sender);
            receivers.push(receiver);
        }
        let content = shared_content();

        let first = state.delivery_targets(&content);
        let second = state.delivery_targets(&content);
        let third = state.delivery_targets(&content);

        assert_eq!(first.len(), 2);
        assert_eq!(second.len(), 2);
        let plain: Vec<_> = first
            .iter()
            .filter(|(client, _, _)| client == "plain")
            .collect();
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].1, QualityOfService::Level0);
        assert_eq!(plain[0].2, "sport/#");

        let first_shared = first
            .iter()
            .find(|(client, _, _)| client != "plain")
            .unwrap();
        let second_shared = second
            .iter()
            .find(|(client, _, _)| client != "plain")
            .unwrap();
        assert_ne!(first_shared.0, second_shared.0);
        assert_eq!(first_shared.2, "$share/g/sport/#");

        let third_shared = third
            .iter()
            .find(|(client, _, _)| client != "plain")
            .unwrap();
        assert_eq!(third_shared.0, first_shared.0);
    }

    #[test]
    fn shared_group_skips_members_without_a_live_channel() {
        let state = GlobalState::new(Storage::new(MemoryStore::default()));
        // Both members are present in the topic tree; "a" has lost its receiver.
        let (sender_a, receiver_a) = bounded_async(1);
        state.clients.insert("a".to_owned(), sender_a);
        drop(receiver_a);
        let (sender_b, _receiver_b) = bounded_async(1);
        state.clients.insert("b".to_owned(), sender_b);
        let content = shared_content();

        for _ in 0..3 {
            let targets = state.delivery_targets(&content);
            let shared: Vec<_> = targets
                .iter()
                .filter(|(client, _, _)| client != "plain")
                .collect();
            assert_eq!(shared.len(), 1);
            assert_eq!(shared[0].0, "b");
        }
    }
}
