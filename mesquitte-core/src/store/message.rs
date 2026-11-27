use std::{fmt::Debug, future::Future, io, time::SystemTime};

use mqtt_codec_kit::common::{QualityOfService, TopicName, qos::QoSWithPacketIdentifier};
#[cfg(feature = "v4")]
use mqtt_codec_kit::v4::{
    packet::PublishPacket as V4PublishPacket, packet::connect::LastWill as V4LastWill,
};
#[cfg(feature = "v5")]
use mqtt_codec_kit::v5::{
    control::PublishProperties, packet::PublishPacket as V5PublishPacket,
    packet::connect::LastWill as V5LastWill,
};

pub fn get_unix_ts() -> u64 {
    match SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
        Ok(n) => n.as_secs(),
        Err(_) => panic!("SystemTime before UNIX EPOCH!"),
    }
}

#[derive(Clone, Debug)]
pub struct PublishMessage {
    client_id: String,
    topic_name: TopicName,
    payload: Vec<u8>,
    qos: QualityOfService,
    retain: bool,
    dup: bool,
    /// Time at which the message was received by the broker (unix timestamp in seconds).
    /// Used to enforce the MQTT 5 Message Expiry Interval for retained/offline messages.
    created_at: u64,
    #[cfg(feature = "v5")]
    properties: Option<PublishProperties>,
}

impl PublishMessage {
    pub fn created_at(&self) -> u64 {
        self.created_at
    }

    /// True when the MQTT 5 Message Expiry Interval has elapsed.
    #[cfg(feature = "v5")]
    pub fn is_expired(&self) -> bool {
        self.remaining_expiry_interval() == Some(0)
    }

    /// A zero expiry interval means the message may be delivered to current subscribers but
    /// must not be stored for later delivery.
    #[cfg(feature = "v5")]
    pub fn expires_immediately(&self) -> bool {
        self.properties
            .as_ref()
            .and_then(PublishProperties::message_expiry_interval)
            == Some(0)
    }

    /// True when the message was stored long enough ago that its expiry interval has elapsed.
    /// A zero interval is excluded here: such messages are still delivered once.
    #[cfg(feature = "v5")]
    pub fn is_stale(&self) -> bool {
        self.properties
            .as_ref()
            .and_then(PublishProperties::message_expiry_interval)
            .is_some_and(|interval| interval > 0)
            && self.is_expired()
    }

    /// Remaining Message Expiry Interval, decremented by the time the message spent in the broker.
    #[cfg(feature = "v5")]
    pub fn remaining_expiry_interval(&self) -> Option<u32> {
        let interval = self
            .properties
            .as_ref()
            .and_then(PublishProperties::message_expiry_interval)?;
        let elapsed = get_unix_ts().saturating_sub(self.created_at);
        Some(interval.saturating_sub(elapsed.min(u32::MAX as u64) as u32))
    }

    /// Rewrite the Message Expiry Interval so that downstream clients get the remaining time.
    #[cfg(feature = "v5")]
    pub fn refresh_expiry_interval(&mut self) {
        let remaining = self.remaining_expiry_interval();
        if let Some(properties) = self.properties.as_mut() {
            if properties.message_expiry_interval().is_some() {
                properties.set_message_expiry_interval(remaining);
            }
            self.created_at = get_unix_ts();
        }
    }

    /// A Subscription Identifier is only ever sent by a server to the subscriber that requested
    /// it, so any identifier received from a publishing client must be removed.
    #[cfg(feature = "v5")]
    pub fn clear_subscription_identifier(&mut self) {
        if let Some(properties) = self.properties.as_mut() {
            let mut replacement = PublishProperties::default();
            replacement.set_payload_format_indicator(properties.payload_format_indicator());
            replacement.set_message_expiry_interval(properties.message_expiry_interval());
            replacement.set_response_topic(properties.response_topic().clone());
            replacement.set_correlation_data(properties.correlation_data().clone().map(|v| v.0));
            for (key, value) in properties.user_properties() {
                replacement.add_user_property(key, value);
            }
            replacement.set_content_type(properties.content_type().clone());
            *properties = replacement;
        }
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn topic_name(&self) -> &TopicName {
        &self.topic_name
    }

    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    pub fn qos(&self) -> QualityOfService {
        self.qos
    }

    pub fn dup(&self) -> bool {
        self.dup
    }

    pub fn retain(&self) -> bool {
        self.retain
    }

    pub fn set_retain(&mut self, retain: bool) {
        self.retain = retain
    }

    #[cfg(feature = "v5")]
    pub fn properties(&self) -> Option<&PublishProperties> {
        self.properties.as_ref()
    }

    #[cfg(feature = "v5")]
    pub fn set_properties(&mut self, properties: Option<PublishProperties>) {
        self.properties = properties;
    }
}

#[cfg(feature = "v4")]
impl From<(String, V4PublishPacket)> for PublishMessage {
    fn from((client_id, packet): (String, V4PublishPacket)) -> Self {
        let mut payload = vec![0u8; packet.payload().len()];
        payload.copy_from_slice(packet.payload());

        Self {
            client_id,
            topic_name: packet.topic_name().to_owned(),
            payload,
            qos: packet.qos().into(),
            retain: packet.retain(),
            dup: packet.dup(),
            created_at: get_unix_ts(),
            #[cfg(feature = "v5")]
            properties: None,
        }
    }
}

#[cfg(feature = "v5")]
impl From<(String, V5PublishPacket)> for PublishMessage {
    fn from((client_id, packet): (String, V5PublishPacket)) -> Self {
        let mut payload = vec![0u8; packet.payload().len()];
        payload.copy_from_slice(packet.payload());

        Self {
            client_id,
            topic_name: packet.topic_name().to_owned(),
            payload,
            qos: packet.qos().into(),
            retain: packet.retain(),
            dup: packet.dup(),
            created_at: get_unix_ts(),
            properties: Some(packet.properties().to_owned()),
        }
    }
}

#[cfg(feature = "v4")]
impl From<(String, V4LastWill)> for PublishMessage {
    fn from((client_id, packet): (String, V4LastWill)) -> Self {
        let mut payload = vec![0u8; packet.message().0.len()];
        payload.copy_from_slice(&packet.message().0);

        Self {
            client_id,
            topic_name: packet.topic().to_owned(),
            payload,
            qos: packet.qos(),
            retain: packet.retain(),
            dup: false,
            created_at: get_unix_ts(),
            #[cfg(feature = "v5")]
            properties: None,
        }
    }
}

#[cfg(feature = "v5")]
impl From<(String, V5LastWill)> for PublishMessage {
    fn from((client_id, value): (String, V5LastWill)) -> Self {
        let mut payload = vec![0u8; value.message().0.len()];
        payload.copy_from_slice(&value.message().0);

        let mut publish_properties = PublishProperties::default();
        let properties = value.properties();
        publish_properties.set_payload_format_indicator(properties.payload_format_indicator());
        publish_properties.set_message_expiry_interval(properties.message_expiry_interval());
        publish_properties.set_response_topic(properties.response_topic().clone());
        publish_properties.set_correlation_data(properties.correlation_data().clone().map(|v| v.0));
        for (key, value) in properties.user_properties() {
            publish_properties.add_user_property(key, value);
        }
        publish_properties.set_content_type(properties.content_type().clone());

        Self {
            client_id,
            topic_name: value.topic().to_owned(),
            payload,
            qos: value.qos(),
            retain: value.retain(),
            dup: false,
            created_at: get_unix_ts(),
            properties: Some(publish_properties),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PendingPublishMessage {
    message: PublishMessage,
    qos: QoSWithPacketIdentifier,
    dup: bool,
    pubrec_at: Option<u64>,
}

impl PendingPublishMessage {
    pub fn new(qos: QoSWithPacketIdentifier, message: PublishMessage) -> Self {
        Self {
            pubrec_at: None,
            qos,
            dup: message.dup,
            message,
        }
    }

    pub fn pubrec_at(&self) -> Option<u64> {
        self.pubrec_at
    }

    pub fn renew_pubrec_at(&mut self) {
        self.pubrec_at = Some(get_unix_ts())
    }

    pub fn message(&self) -> &PublishMessage {
        &self.message
    }

    pub fn message_mut(&mut self) -> &mut PublishMessage {
        &mut self.message
    }

    pub fn dup(&self) -> bool {
        self.dup
    }

    pub fn set_dup(&mut self, dup: bool) {
        self.dup = dup;
    }

    pub fn qos(&self) -> QoSWithPacketIdentifier {
        self.qos
    }
}

#[cfg(all(test, feature = "v5"))]
mod tests {
    use super::*;
    use mqtt_codec_kit::common::qos::QoSWithPacketIdentifier;

    fn publish_with_expiry(interval: u32) -> PublishMessage {
        let mut packet = V5PublishPacket::new(
            TopicName::new("test").unwrap(),
            QoSWithPacketIdentifier::Level0,
            vec![1, 2, 3],
        );
        let mut properties = PublishProperties::default();
        properties.set_message_expiry_interval(Some(interval));
        packet.set_properties(properties);
        ("publisher".to_owned(), packet).into()
    }

    #[test]
    fn zero_expiry_is_delivered_once_but_not_stored() {
        let message = publish_with_expiry(0);
        assert!(message.expires_immediately());
        assert!(!message.is_stale());
    }

    #[test]
    fn expired_stored_messages_are_detected() {
        let mut message = publish_with_expiry(1);
        message.created_at -= 2;
        assert!(message.is_expired());
        assert!(message.is_stale());
    }
}

pub trait MessageStore: Send + Sync {
    fn save_publish_message(
        &self,
        client_id: &str,
        packet_id: u16,
        message: PublishMessage,
    ) -> impl Future<Output = Result<bool, io::Error>> + Send;

    fn pubrel(
        &self,
        client_id: &str,
        packet_id: u16,
    ) -> impl Future<Output = Result<Option<PublishMessage>, io::Error>> + Send;

    fn save_pending_publish_message(
        &self,
        client_id: &str,
        packet_id: u16,
        message: PendingPublishMessage,
    ) -> impl Future<Output = Result<bool, io::Error>> + Send;

    fn try_get_pending_messages(
        &self,
        client_id: &str,
    ) -> impl Future<Output = Result<Option<Vec<(u16, PendingPublishMessage)>>, io::Error>> + Send;

    fn get_all_pending_messages(
        &self,
        client_id: &str,
    ) -> impl Future<Output = Result<Option<Vec<(u16, PendingPublishMessage)>>, io::Error>> + Send;

    fn puback(
        &self,
        client_id: &str,
        packet_id: u16,
    ) -> impl Future<Output = Result<bool, io::Error>> + Send;

    fn pubrec(
        &self,
        client_id: &str,
        packet_id: u16,
    ) -> impl Future<Output = Result<bool, io::Error>> + Send;

    fn pubcomp(
        &self,
        client_id: &str,
        packet_id: u16,
    ) -> impl Future<Output = Result<bool, io::Error>> + Send;

    fn is_full(&self, client_id: &str) -> impl Future<Output = Result<bool, io::Error>> + Send;

    fn message_count(
        &self,
        client_id: &str,
    ) -> impl Future<Output = Result<usize, io::Error>> + Send;

    fn clear_all(&self, client_id: &str) -> impl Future<Output = Result<(), io::Error>> + Send;
}
