use std::{
    cmp,
    collections::{HashMap, HashSet, VecDeque},
    io,
    time::Duration,
};

use futures::SinkExt as _;
use kanal::AsyncReceiver;
use mqtt_codec_kit::{
    common::{
        Encodable, MATCH_ALL_STR, MATCH_ONE_STR, QualityOfService, SHARED_PREFIX, TopicFilter,
        TopicName, qos::QoSWithPacketIdentifier,
    },
    v5::{
        control::{
            AuthenticateReasonCode, DisconnectReasonCode, PubackReasonCode, PubcompReasonCode,
            PublishProperties, PubrecReasonCode, PubrelReasonCode,
        },
        packet::{
            AuthPacket, DisconnectPacket, PingrespPacket, PubackPacket, PubcompPacket,
            PublishPacket, PubrecPacket, PubrelPacket, SubackPacket, SubscribePacket,
            UnsubackPacket, UnsubscribePacket, VariablePacket, suback::SubscribeReasonCode,
            subscribe::RetainHandling, unsuback::UnsubscribeReasonCode,
        },
    },
};
use tokio::{
    io::AsyncWrite,
    time::{Instant, interval, interval_at},
};
use tokio_util::codec::{Encoder, FramedWrite};

use crate::{
    debug, error,
    protocols::{Error, ProtocolSessionState, v5::build_error_disconnect},
    server::state::{ForwardMessage, GlobalState},
    store::{
        message::{MessageStore, PendingPublishMessage, PublishMessage},
        retain::RetainMessageStore,
        topic::TopicStore,
    },
    warn,
};

use super::session::Session;

pub(crate) struct WriteLoop<T, E, S: 'static> {
    writer: FramedWrite<T, E>,
    read_rx: AsyncReceiver<VariablePacket>,
    forward_rx: AsyncReceiver<ForwardMessage>,
    session: Session,
    global: &'static GlobalState<S>,
    /// Topic aliases sent by this client, valid only for this connection.
    inbound_aliases: HashMap<u16, TopicName>,
    /// Topic aliases assigned for publications sent to this client.
    outbound_aliases: HashMap<TopicName, u16>,
    next_outbound_alias: u16,
    /// QoS 1/2 publications received from this client and not yet acknowledged.
    inbound_in_flight: HashSet<u16>,
    /// QoS 1/2 publications sent to this client and not yet acknowledged.
    outbound_in_flight: HashSet<u16>,
    /// Publications waiting for a free slot in the client's Receive Maximum window.
    deferred_publishes: VecDeque<ForwardMessage>,
    /// Set when the server sent a DISCONNECT before ending the connection.
    server_disconnect_sent: bool,
}

impl<T, E, S> WriteLoop<T, E, S>
where
    T: AsyncWrite + Unpin + Send + Sync + 'static,
    E: Encoder<VariablePacket, Error = io::Error> + Send + Sync + 'static,
    S: MessageStore + RetainMessageStore + TopicStore,
{
    pub fn new(
        writer: FramedWrite<T, E>,
        read_rx: AsyncReceiver<VariablePacket>,
        forward_rx: AsyncReceiver<ForwardMessage>,
        session: Session,
        global: &'static GlobalState<S>,
    ) -> Self {
        Self {
            writer,
            read_rx,
            forward_rx,
            session,
            global,
            inbound_aliases: HashMap::new(),
            outbound_aliases: HashMap::new(),
            next_outbound_alias: 1,
            inbound_in_flight: HashSet::new(),
            outbound_in_flight: HashSet::new(),
            deferred_publishes: VecDeque::new(),
            server_disconnect_sent: false,
        }
    }

    /// Handles the MQTT 5 re-authentication exchange. The method agreed during CONNECT must be
    /// repeated; with no challenge/response backend configured the exchange is acknowledged
    /// with AUTH Success.
    async fn handle_auth(&mut self, packet: AuthPacket) -> Result<(), Error> {
        // MQTT-4.12: an AUTH packet is only legal after an authentication method was agreed
        // during CONNECT. Without one there is no re-authentication exchange to continue.
        let Some(method) = self.session.authentication_method().map(str::to_owned) else {
            return Err(self
                .disconnect(
                    DisconnectReasonCode::ProtocolError,
                    "AUTH received without a negotiated authentication method",
                )
                .await);
        };
        let packet_method = packet
            .properties()
            .as_ref()
            .and_then(|properties| properties.authentication_method().as_deref());
        if packet_method != Some(method.as_str()) {
            return Err(self
                .disconnect(
                    DisconnectReasonCode::ProtocolError,
                    "AUTH authentication method does not match the negotiated method",
                )
                .await);
        }
        match packet.reason_code() {
            AuthenticateReasonCode::ReAuthenticate
            | AuthenticateReasonCode::ContinueAuthentication => {
                debug!("client#{} re-authentication", self.session.client_id());
                let reply = AuthPacket::new_success();
                self.writer.send(reply.into()).await?;
                Ok(())
            }
            AuthenticateReasonCode::Success => {
                let err = build_error_disconnect(
                    &self.session,
                    DisconnectReasonCode::ProtocolError,
                    "unexpected AUTH Success from client",
                );
                self.writer.send(err.into()).await?;
                self.server_disconnect_sent = true;
                Err(Error::ServerDisconnect)
            }
        }
    }

    /// Sends a DISCONNECT with an optional reason string and returns the error to end the loop.
    async fn disconnect(&mut self, reason: DisconnectReasonCode, message: &str) -> Error {
        let packet = build_error_disconnect(&self.session, reason, message);
        let _ = self.writer.send(packet.into()).await;
        self.server_disconnect_sent = true;
        Error::ServerDisconnect
    }

    /// Resolves a Topic Alias into a topic name, or records the alias for later publications.
    async fn resolve_inbound_alias(&mut self, packet: &mut PublishPacket) -> Result<(), Error> {
        let alias = packet.properties().topic_alias();
        let topic_is_empty = packet.topic_name().is_empty();

        match (topic_is_empty, alias) {
            (true, Some(alias)) if alias != 0 && alias <= self.session.server_topic_alias_max() => {
                match self.inbound_aliases.get(&alias).cloned() {
                    Some(topic) => {
                        packet.set_topic_name(topic);
                        Ok(())
                    }
                    None => Err(self
                        .disconnect(
                            DisconnectReasonCode::TopicAliasInvalid,
                            "unknown topic alias",
                        )
                        .await),
                }
            }
            (true, _) => Err(self
                .disconnect(
                    DisconnectReasonCode::TopicNameInvalid,
                    "empty topic name without a valid topic alias",
                )
                .await),
            (false, Some(alias)) => {
                if alias == 0 || alias > self.session.server_topic_alias_max() {
                    Err(self
                        .disconnect(
                            DisconnectReasonCode::TopicAliasInvalid,
                            "topic alias out of range",
                        )
                        .await)
                } else {
                    self.inbound_aliases
                        .insert(alias, packet.topic_name().clone());
                    Ok(())
                }
            }
            (false, None) => Ok(()),
        }
    }

    /// Builds the properties of an outgoing PUBLISH: client properties minus broker-only
    /// properties, the subscriber's subscription identifier, and a Topic Alias where useful.
    fn outgoing_properties(
        &mut self,
        message: &PublishMessage,
        subscription_ids: &[u32],
        publish: &mut PublishPacket,
    ) {
        let mut properties = PublishProperties::default();
        if let Some(source) = message.properties() {
            properties.set_payload_format_indicator(source.payload_format_indicator());
            properties.set_message_expiry_interval(source.message_expiry_interval());
            properties.set_response_topic(source.response_topic().clone());
            properties.set_correlation_data(source.correlation_data().clone().map(|v| v.0));
            for (key, value) in source.user_properties() {
                properties.add_user_property(key, value);
            }
            properties.set_content_type(source.content_type().clone());
        }
        if !subscription_ids.is_empty() {
            properties.set_subscription_identifiers(subscription_ids);
        }

        // CONNECT's TopicAliasMaximum is the client's receiving capacity; zero means that the
        // server must not use topic aliases on this connection at all.
        let alias_limit = self.session.client_topic_alias_max();
        let topic = publish.topic_name().clone();
        if alias_limit > 0 && !topic.is_empty() && topic.len() > 2 {
            let (alias, already_known) = match self.outbound_aliases.get(&topic) {
                Some(alias) => (*alias, true),
                None if self.next_outbound_alias <= alias_limit => {
                    let alias = self.next_outbound_alias;
                    self.next_outbound_alias += 1;
                    self.outbound_aliases.insert(topic, alias);
                    (alias, false)
                }
                None => (0, false),
            };
            if alias != 0 {
                properties.set_topic_alias(Some(alias));
                if already_known {
                    // Subsequent publications with the same alias may omit the topic name.
                    publish.set_topic_name(unsafe { TopicName::new_unchecked(String::new()) });
                }
            }
        }
        publish.set_properties(properties);
    }

    fn fits_max_packet_size(&self, publish: &PublishPacket) -> bool {
        publish.encoded_length() <= self.session.client_max_packet_size()
    }

    async fn handle_read_packet(&mut self, packet: VariablePacket) -> Result<(), Error> {
        debug!(
            r#"client#{} read packet: {:?}"#,
            self.session.client_id(),
            packet,
        );

        self.session.renew_last_packet_at();
        if packet.encoded_length() > self.session.server_max_packet_size() {
            return Err(self
                .disconnect(
                    DisconnectReasonCode::PacketTooLarge,
                    "received packet exceeds Maximum Packet Size",
                )
                .await);
        }
        match packet {
            VariablePacket::PingreqPacket(_packet) => {
                self.writer.send(PingrespPacket::new().into()).await?;
            }
            VariablePacket::PublishPacket(packet) => self.handle_publish(packet).await?,
            VariablePacket::PubrelPacket(packet) => self.handle_pubrel(packet).await?,
            VariablePacket::PubackPacket(packet) => self.handle_puback(packet).await?,
            VariablePacket::PubrecPacket(packet) => self.handle_pubrec(packet).await?,
            VariablePacket::SubscribePacket(packet) => self.handle_subscribe(packet).await?,
            VariablePacket::PubcompPacket(packet) => self.handle_pubcomp(packet).await?,
            VariablePacket::UnsubscribePacket(packet) => self.handle_unsubscribe(packet).await?,
            VariablePacket::DisconnectPacket(packet) => self.handle_disconnect(packet).await?,
            VariablePacket::AuthPacket(packet) => self.handle_auth(packet).await?,
            _ => {
                debug!("invalid packet: {:?}", packet);
                return Err(Error::ServerDisconnect);
            }
        };

        Ok(())
    }

    async fn handle_forwarded_publish(&mut self, packet: ForwardMessage) -> Result<(), Error> {
        match packet {
            ForwardMessage::Publish(filters, packet) => {
                debug!(
                    r#"""client#{} receive forwarded packet, filters: {:?}, packet: {:?}"""#,
                    self.session.client_id(),
                    filters,
                    packet,
                );

                // Merge all matching subscriptions for this client into one PUBLISH. MQTT 5
                // requires a single delivery carrying every matching SubscriptionIdentifier.
                let mut granted_qos = QualityOfService::Level0;
                let mut no_local = false;
                let mut retain_as_published = false;
                let mut subscription_ids = Vec::new();
                let mut matched = false;
                for (filter, qos) in &filters {
                    let Some(options) = self.session.subscriptions().get(filter) else {
                        continue;
                    };
                    matched = true;
                    granted_qos = cmp::max(granted_qos, *qos);
                    no_local |= options.no_local();
                    retain_as_published |= options.retain_as_published();
                    for id in self.session.subscription_identifiers(filter) {
                        if !subscription_ids.contains(id) {
                            subscription_ids.push(*id);
                        }
                    }
                }
                if !matched {
                    // The client may have unsubscribed while the publication was deferred.
                    return Ok(());
                }
                if no_local && packet.client_id() == self.session.client_id() {
                    return Ok(());
                }
                if packet.is_stale() {
                    return Ok(());
                }
                subscription_ids.sort_unstable();

                let final_qos = cmp::min(packet.qos(), granted_qos);
                if final_qos != QualityOfService::Level0
                    && self.outbound_in_flight.len()
                        >= self.session.client_receive_maximum() as usize
                {
                    // The client has already got as many QoS 1/2 messages as it advertised it
                    // can handle. Keep the publication until an acknowledgement frees a slot.
                    self.deferred_publishes
                        .push_back(ForwardMessage::Publish(filters, packet));
                    return Ok(());
                }
                let (p, qos) = match final_qos {
                    QualityOfService::Level0 => (None, QoSWithPacketIdentifier::Level0),
                    QualityOfService::Level1 => {
                        let packet_id = self.session.incr_server_packet_id();
                        (Some(packet_id), QoSWithPacketIdentifier::Level1(packet_id))
                    }
                    QualityOfService::Level2 => {
                        let packet_id = self.session.incr_server_packet_id();
                        (Some(packet_id), QoSWithPacketIdentifier::Level2(packet_id))
                    }
                };

                // Refresh the expiry interval at the moment of delivery: the remaining time
                // must account for the whole time the message spent in the broker.
                let mut message = *packet;
                message.refresh_expiry_interval();
                let mut publish =
                    PublishPacket::new(message.topic_name().clone(), qos, message.payload());
                publish.set_retain(message.retain() && retain_as_published);
                self.outgoing_properties(&message, &subscription_ids, &mut publish);
                if !self.fits_max_packet_size(&publish) {
                    // The server must not send an oversized packet. Silently drop it instead of
                    // tearing down the connection (MQTT-5.4).
                    debug!(
                        "client#{} publication exceeds Maximum Packet Size, dropped",
                        self.session.client_id()
                    );
                    return Ok(());
                }
                if let Some(packet_id) = p
                    && !message.expires_immediately()
                {
                    // Retransmissions must look like the original delivery, including the
                    // subscription identifiers and retain flag chosen for this subscriber.
                    let mut stored = message.clone();
                    stored.set_retain(publish.retain());
                    let mut properties = publish.properties().clone();
                    // Topic aliases are connection-local: a retransmission on a new connection
                    // must carry the full topic name.
                    properties.set_topic_alias(None);
                    stored.set_properties(Some(properties));
                    self.global
                        .storage
                        .save_pending_publish_message(
                            self.session.client_id(),
                            packet_id,
                            PendingPublishMessage::new(qos, stored),
                        )
                        .await?;
                    self.outbound_in_flight.insert(packet_id);
                }
                self.writer.send(publish.into()).await?;
                Ok(())
            }
            ForwardMessage::Online(sender) => {
                debug!("client#{} receive online message", self.session.client_id(),);
                if let Err(err) = sender
                    .send(ProtocolSessionState::V5(self.session.build_state()))
                    .await
                {
                    error!(
                        "client#{} send session state: {err}",
                        self.session.client_id()
                    );
                }
                // The new connection owns this session now. Suppress the Will and leave the
                // client map untouched so the new sender is not removed by cleanup.
                self.session.set_server_disconnected();
                self.session.suppress_will();
                Err(Error::DupClient(self.session.client_id().to_string()))
            }
            ForwardMessage::Kick(reason) => {
                debug!(
                    "client#{} receive kick message: {}",
                    self.session.client_id(),
                    reason,
                );
                self.remove_client().await?;
                Err(Error::Kick(self.session.client_id().to_string()))
            }
        }
    }

    async fn handle_publish(&mut self, mut packet: PublishPacket) -> Result<(), Error> {
        debug!(
            r#"client#{} received a publish packet, topic name: {:?}, payload: {:?}, flags: qos={:?}, retain={}, dup={}"#,
            self.session.client_id(),
            packet.topic_name(),
            packet.payload(),
            packet.qos(),
            packet.retain(),
            packet.dup(),
        );

        self.resolve_inbound_alias(&mut packet).await?;

        if packet.retain() && !self.global.config().retain_available {
            // Retained messages are disabled on this broker: deliver the publication once
            // as a normal message instead of storing it for future subscribers.
            packet.set_retain(false);
        }

        if packet.properties().subscription_identifier().is_some() {
            return Err(self
                .disconnect(
                    DisconnectReasonCode::ProtocolError,
                    "a client must not send a subscription identifier in PUBLISH",
                )
                .await);
        }
        if packet.properties().payload_format_indicator() == Some(1)
            && std::str::from_utf8(packet.payload()).is_err()
        {
            return Err(self
                .disconnect(
                    DisconnectReasonCode::PayloadFormatInvalid,
                    "payload is not valid UTF-8",
                )
                .await);
        }

        let qos = packet.qos();
        if !matches!(qos, QoSWithPacketIdentifier::Level0) {
            let packet_id = match qos {
                QoSWithPacketIdentifier::Level1(id) | QoSWithPacketIdentifier::Level2(id) => id,
                QoSWithPacketIdentifier::Level0 => unreachable!(),
            };
            if !packet.dup() {
                if self.inbound_in_flight.len() >= self.session.receive_maximum().into() {
                    return Err(self
                        .disconnect(
                            DisconnectReasonCode::ReceiveMaximumExceeded,
                            "received more than Receive Maximum publications",
                        )
                        .await);
                }
                self.inbound_in_flight.insert(packet_id);
            }
        }
        if matches!(qos, QoSWithPacketIdentifier::Level0) && packet.dup() {
            return Err(self
                .disconnect(
                    DisconnectReasonCode::ProtocolError,
                    "invalid duplicate flag in QoS 0 publish message",
                )
                .await);
        }

        let topic_name = packet.topic_name().to_string();
        if topic_name.is_empty()
            || topic_name.starts_with(SHARED_PREFIX)
            || topic_name.contains(MATCH_ALL_STR)
            || topic_name.contains(MATCH_ONE_STR)
        {
            return Err(self
                .disconnect(DisconnectReasonCode::TopicNameInvalid, "invalid topic name")
                .await);
        }

        match qos {
            QoSWithPacketIdentifier::Level0 => {
                self.forward_publish_packet((self.session.client_id().to_owned(), packet).into())
                    .await?;
            }
            QoSWithPacketIdentifier::Level1(packet_id) => {
                let reason = if packet.dup() {
                    PubackReasonCode::Success
                } else {
                    let delivered = self
                        .forward_publish_packet(
                            (self.session.client_id().to_owned(), packet).into(),
                        )
                        .await?;
                    if delivered == 0 {
                        PubackReasonCode::NoMatchingSubscribers
                    } else {
                        PubackReasonCode::Success
                    }
                };
                self.writer
                    .send(PubackPacket::new(packet_id, reason).into())
                    .await?;
                // QoS 1 completes from the server side as soon as PUBACK is sent; the slot must
                // be released here, not when an unrelated outbound PUBACK arrives.
                self.inbound_in_flight.remove(&packet_id);
            }
            QoSWithPacketIdentifier::Level2(packet_id) => {
                // A zero-interval message may be delivered once but must not be stored for
                // completion of the QoS 2 handshake after a disconnect.
                if !packet.dup() && packet.properties().message_expiry_interval() != Some(0) {
                    self.global
                        .storage
                        .save_publish_message(
                            self.session.client_id(),
                            packet_id,
                            (self.session.client_id().to_owned(), packet).into(),
                        )
                        .await?;
                }
                self.writer
                    .send(PubrecPacket::new(packet_id, PubrecReasonCode::Success).into())
                    .await?;
            }
        }
        Ok(())
    }

    async fn forward_publish_packet(&self, mut packet: PublishMessage) -> Result<usize, Error> {
        debug!(
            r#"client#{} forward publish message, topic name: {:?}, payload: {:?}, flags: qos={:?}, retain={}, dup={}"#,
            self.session.client_id(),
            packet.topic_name(),
            packet.payload(),
            packet.qos(),
            packet.retain(),
            packet.dup(),
        );

        if packet.is_stale() {
            return Ok(0);
        }
        // A client must not control the subscription identifier of a delivered message.
        packet.clear_subscription_identifier();

        if packet.retain() {
            // An empty retained payload always clears the retained message, even when the
            // publisher sets Message Expiry Interval to zero.
            if packet.payload().is_empty() {
                self.global.storage.remove(packet.topic_name()).await?;
            } else if !packet.expires_immediately() {
                self.global.storage.insert(packet.to_owned()).await?;
            }
        }

        // Forward the remaining expiry interval rather than the original one.
        packet.refresh_expiry_interval();

        // Collect every matching subscription for a client so that a single PUBLISH can carry
        // all of its subscription identifiers and the highest granted QoS.
        let mut deliveries: HashMap<
            String,
            (QualityOfService, Vec<(TopicFilter, QualityOfService)>),
        > = HashMap::new();
        let subscribes = self.global.storage.match_topic(packet.topic_name()).await?;
        for topic_content in subscribes {
            for (client_id, subscribe_qos, filter) in self.global.delivery_targets(&topic_content) {
                let topic_filter = match TopicFilter::new(filter) {
                    Ok(filter) => filter,
                    Err(err) => {
                        error!("forward publish message new topic filter: {err}");
                        continue;
                    }
                };
                let entry = deliveries
                    .entry(client_id)
                    .or_insert((subscribe_qos, Vec::new()));
                entry.0 = cmp::max(entry.0, subscribe_qos);
                entry.1.push((topic_filter, subscribe_qos));
            }
        }

        let mut delivered = 0;
        for (client_id, (_, filters)) in deliveries {
            if let Some(sender) = self.global.get_sender(&client_id) {
                if sender.is_disconnected() {
                    warn!("client#{:?} forward channel is closed", client_id,);
                    continue;
                }
                if let Err(err) = sender
                    .send(ForwardMessage::Publish(filters, Box::new(packet.clone())))
                    .await
                {
                    error!("{} send publish: {}", client_id, err,)
                } else {
                    delivered += 1;
                }
            }
        }

        Ok(delivered)
    }

    /// Sends publications that were held back because the client's Receive Maximum window was
    /// full. Called whenever an acknowledgement frees a slot.
    async fn drain_deferred(&mut self) -> Result<(), Error> {
        let mut waiting = std::mem::take(&mut self.deferred_publishes);
        let result = async {
            while self.outbound_in_flight.len() < self.session.client_receive_maximum() as usize {
                let Some(message) = waiting.pop_front() else {
                    break;
                };
                self.handle_forwarded_publish(message).await?;
            }
            Ok::<(), Error>(())
        }
        .await;
        // Always put back the publications that could not be sent, even on an error path.
        self.deferred_publishes.extend(waiting);
        result
    }

    /// Resends QoS 1/2 publications that the store reports as due for retransmission.
    async fn retry_pending_messages(&mut self) -> Result<(), Error> {
        let Some(messages) = self
            .global
            .storage
            .try_get_pending_messages(self.session.client_id())
            .await?
        else {
            return Ok(());
        };

        for (packet_id, mut pending) in messages {
            if pending.message().is_stale() {
                continue;
            }
            if self.outbound_in_flight.contains(&packet_id) {
                continue;
            }
            if self.outbound_in_flight.len() >= self.session.client_receive_maximum() as usize {
                break;
            }
            // The expiry interval is measured from the original publication time, so every
            // (re)transmission must carry the time remaining, not the original value.
            pending.message_mut().refresh_expiry_interval();
            let publish: PublishPacket = pending.into();
            self.writer.send(publish.into()).await?;
            self.outbound_in_flight.insert(packet_id);
        }
        Ok(())
    }

    async fn handle_pubrel(&mut self, packet: PubrelPacket) -> Result<(), Error> {
        debug!(
            "client#{} received a pubrel packet, id: {}",
            self.session.client_id(),
            packet.packet_identifier()
        );

        let message = self
            .global
            .storage
            .pubrel(self.session.client_id(), packet.packet_identifier())
            .await?;
        let reason = if message.is_some() {
            PubcompReasonCode::Success
        } else {
            PubcompReasonCode::PacketIdentifierNotFound
        };
        self.writer
            .send(PubcompPacket::new(packet.packet_identifier(), reason).into())
            .await?;
        // QoS 2 inbound completes when the server sends PUBCOMP (MQTT-4.3.3-4).
        self.inbound_in_flight.remove(&packet.packet_identifier());
        if let Some(msg) = message {
            self.forward_publish_packet(msg).await?;
        }
        Ok(())
    }

    async fn handle_puback(&mut self, packet: PubackPacket) -> Result<(), Error> {
        debug!(
            "client#{} received a puback packet, id: {}",
            self.session.client_id(),
            packet.packet_identifier()
        );

        // This PUBACK acknowledges one of our outbound publications; it has no relation to the
        // publications this client sent us.
        self.outbound_in_flight.remove(&packet.packet_identifier());
        self.global
            .storage
            .puback(self.session.client_id(), packet.packet_identifier())
            .await?;
        self.drain_deferred().await?;

        Ok(())
    }

    async fn handle_pubrec(&mut self, packet: PubrecPacket) -> Result<(), Error> {
        debug!(
            "client#{} received a pubrec packet, id: {}",
            self.session.client_id(),
            packet.packet_identifier()
        );

        let matched = self
            .global
            .storage
            .pubrec(self.session.client_id(), packet.packet_identifier())
            .await?;

        let pkt = if matched {
            PubrelPacket::new(packet.packet_identifier(), PubrelReasonCode::Success)
        } else {
            PubrelPacket::new(
                packet.packet_identifier(),
                PubrelReasonCode::PacketIdentifierNotFound,
            )
        };
        self.writer.send(pkt.into()).await?;
        Ok(())
    }

    async fn handle_pubcomp(&mut self, packet: PubcompPacket) -> Result<(), Error> {
        debug!(
            "client#{} received a pubcomp packet, id: {}",
            self.session.client_id(),
            packet.packet_identifier()
        );

        self.outbound_in_flight.remove(&packet.packet_identifier());
        self.global
            .storage
            .pubcomp(self.session.client_id(), packet.packet_identifier())
            .await?;
        self.drain_deferred().await?;

        Ok(())
    }

    async fn handle_will(&mut self) -> Result<(), Error> {
        debug!(
            r#"client#{} handle last will, client side disconnected: {}, server side disconnected: {}, last will: {:?}"#,
            self.session.client_id(),
            self.session.client_disconnected(),
            self.session.server_disconnected(),
            self.session.last_will(),
        );

        if let Some(last_will) = self.session.take_last_will() {
            self.forward_publish_packet((self.session.client_id().to_owned(), last_will).into())
                .await?;
        }
        Ok(())
    }

    async fn handle_subscribe(&mut self, packet: SubscribePacket) -> Result<(), Error> {
        debug!(
            r#"client#{} received a subscribe packet, packet id: {}, topics: {:?}"#,
            self.session.client_id(),
            packet.packet_identifier(),
            packet.subscribes(),
        );

        let subscription_id = match packet.properties().identifier() {
            None => None,
            Some(id) if id == 0 || id > u32::MAX as usize => {
                return Err(self
                    .disconnect(
                        DisconnectReasonCode::ProtocolError,
                        "Subscription identifier value is not allowed",
                    )
                    .await);
            }
            Some(id) => Some(id as u32),
        };
        if packet.subscribes().is_empty() {
            return Err(self
                .disconnect(DisconnectReasonCode::ProtocolError, "Subscription is empty")
                .await);
        }

        let config = self.global.config();
        if subscription_id.is_some() && !config.subscription_identifiers_available {
            let codes = vec![
                SubscribeReasonCode::SubscriptionIdentifiersNotSupported;
                packet.subscribes().len()
            ];
            self.writer
                .send(SubackPacket::new(packet.packet_identifier(), codes).into())
                .await?;
            return Ok(());
        }

        let mut reason_codes = Vec::with_capacity(packet.subscribes().len());
        let mut pkts = Vec::new();
        for (filter, sub_opts) in packet.subscribes() {
            if filter.is_shared() && !config.shared_subscription_available {
                reason_codes.push(SubscribeReasonCode::SharedSubscriptionNotSupported);
                continue;
            }
            if !config.wildcard_subscription_available
                && (filter.contains(MATCH_ALL_STR) || filter.contains(MATCH_ONE_STR))
            {
                reason_codes.push(SubscribeReasonCode::WildcardSubscriptionsNotSupported);
                continue;
            }
            if config.is_subscription_denied(filter) {
                debug!(
                    "client#{} subscription to {} is not allowed",
                    self.session.client_id(),
                    filter
                );
                // Paho's interoperability suite expects the generic SUBACK failure code 0x80,
                // which is Unspecified Error in MQTT 5.
                reason_codes.push(SubscribeReasonCode::UnspecifiedError);
                continue;
            }
            let granted_qos = sub_opts.qos().min(config.max_qos);
            let mut options = *sub_opts;
            options.set_qos(granted_qos);
            self.global
                .storage
                .subscribe(self.session.client_id(), filter, granted_qos)
                .await?;
            let existed = self.session.subscribe(filter.clone(), options);
            self.session
                .set_subscription_identifier(filter, subscription_id);
            let subscription_ids: Vec<u32> = subscription_id.into_iter().collect();
            // Shared subscriptions do not receive retained messages. RetainHandling=1 means
            // "send only when this filter did not already exist".
            let send_retain = config.retain_available
                && !filter.is_shared()
                && match sub_opts.retain_handling() {
                    RetainHandling::SendAtSubscribe => true,
                    RetainHandling::SendAtSubscribeIfNotExist => !existed,
                    RetainHandling::DoNotSend => false,
                };
            if send_retain {
                let retain_messages =
                    RetainMessageStore::search(self.global.storage.as_ref(), filter).await?;
                for stored in retain_messages {
                    if stored.is_stale() {
                        self.global.storage.remove(stored.topic_name()).await?;
                        continue;
                    }
                    let mut msg = (*stored).clone();
                    msg.refresh_expiry_interval();
                    if msg.expires_immediately() {
                        continue;
                    }
                    if sub_opts.no_local() && msg.client_id() == self.session.client_id() {
                        continue;
                    }

                    let final_qos = cmp::min(granted_qos, msg.qos());
                    let qos = match final_qos {
                        QualityOfService::Level0 => QoSWithPacketIdentifier::Level0,
                        QualityOfService::Level1 => {
                            QoSWithPacketIdentifier::Level1(self.session.incr_server_packet_id())
                        }
                        QualityOfService::Level2 => {
                            QoSWithPacketIdentifier::Level2(self.session.incr_server_packet_id())
                        }
                    };

                    let mut publish =
                        PublishPacket::new(msg.topic_name().to_owned(), qos, msg.payload());
                    publish.set_retain(true);
                    publish.set_dup(msg.dup());
                    self.outgoing_properties(&msg, &subscription_ids, &mut publish);
                    if !self.fits_max_packet_size(&publish) {
                        // Never send a packet larger than the client's Maximum Packet Size.
                        continue;
                    }
                    if let QoSWithPacketIdentifier::Level1(id)
                    | QoSWithPacketIdentifier::Level2(id) = qos
                    {
                        let mut pending = msg.clone();
                        pending.set_retain(publish.retain());
                        let mut properties = publish.properties().clone();
                        properties.set_topic_alias(None);
                        pending.set_properties(Some(properties));
                        self.global
                            .storage
                            .save_pending_publish_message(
                                self.session.client_id(),
                                id,
                                PendingPublishMessage::new(qos, pending),
                            )
                            .await?;
                    }
                    pkts.push(publish);
                }
            }

            let reason_code = match granted_qos {
                QualityOfService::Level0 => SubscribeReasonCode::GrantedQos0,
                QualityOfService::Level1 => SubscribeReasonCode::GrantedQos1,
                QualityOfService::Level2 => SubscribeReasonCode::GrantedQos2,
            };
            reason_codes.push(reason_code);
        }
        self.writer
            .send(SubackPacket::new(packet.packet_identifier(), reason_codes).into())
            .await?;

        for publish in pkts {
            self.writer.send(publish.into()).await?;
        }
        Ok(())
    }

    async fn handle_unsubscribe(&mut self, packet: UnsubscribePacket) -> Result<(), Error> {
        debug!(
            r#"client#{} received a unsubscribe packet, packet id: {}, topics: {:?}"#,
            self.session.client_id(),
            packet.packet_identifier(),
            packet.subscribes(),
        );

        let mut reason_codes = Vec::with_capacity(packet.subscribes().len());
        for filter in packet.subscribes() {
            self.session.unsubscribe(filter);

            match self
                .global
                .storage
                .unsubscribe(self.session.client_id(), filter)
                .await
            {
                Ok(_) => reason_codes.push(UnsubscribeReasonCode::Success),
                Err(err) => {
                    error!("Failed to unsubscribe from topic {:?}: {}", filter, err);
                    reason_codes.push(UnsubscribeReasonCode::ImplementationSpecificError);
                }
            }
        }

        self.writer
            .send(UnsubackPacket::new(packet.packet_identifier(), reason_codes).into())
            .await?;

        Ok(())
    }

    async fn handle_disconnect(&mut self, packet: DisconnectPacket) -> Result<(), Error> {
        debug!(
            "client#{} received a disconnect packet",
            self.session.client_id()
        );

        if let Some(value) = packet.properties().session_expiry_interval() {
            self.session.set_session_expiry_interval(value);
            // A zero interval ends the session immediately; a positive value keeps it alive
            // until the expiry timer fires or the client reconnects.
            self.session.set_clean_session(value == 0);
        }

        match packet.reason_code() {
            DisconnectReasonCode::NormalDisconnection => {
                self.session.clear_last_will();
                self.session.suppress_will();
            }
            // 0x04 explicitly asks the server to publish the Will.
            DisconnectReasonCode::DisconnectWithWillMessage => {}
            _ => self.session.suppress_will(),
        }
        self.session.set_client_disconnected();
        Err(Error::Disconnect)
    }

    async fn remove_client(&self) -> Result<(), Error> {
        if self.session.clean_session() {
            self.global.remove_client(self.session.client_id());
            for topic_filter in self.session.subscriptions().keys() {
                self.global
                    .storage
                    .unsubscribe(self.session.client_id(), topic_filter)
                    .await?;
            }
            self.global
                .storage
                .clear_all(self.session.client_id())
                .await?;
        }
        Ok(())
    }

    async fn handle_clean_message(&mut self, packet: ForwardMessage) -> Result<bool, Error> {
        match packet {
            ForwardMessage::Publish(filters, packet) => {
                debug!(
                    r#"""client#{} receive forward packet, filters: {:?}, packet: {:?}"""#,
                    self.session.client_id(),
                    filters,
                    packet,
                );
                let mut granted_qos = QualityOfService::Level0;
                let mut retain_as_published = false;
                let mut subscription_ids = Vec::new();
                let mut matched = false;
                for (filter, qos) in &filters {
                    let Some(options) = self.session.subscriptions().get(filter) else {
                        continue;
                    };
                    matched = true;
                    granted_qos = cmp::max(granted_qos, *qos);
                    retain_as_published |= options.retain_as_published();
                    for id in self.session.subscription_identifiers(filter) {
                        if !subscription_ids.contains(id) {
                            subscription_ids.push(*id);
                        }
                    }
                }
                if !matched || packet.is_stale() || packet.expires_immediately() {
                    return Ok(false);
                }

                let final_qos = cmp::min(packet.qos(), granted_qos);
                let (packet_id, qos) = match final_qos {
                    QualityOfService::Level0 => return Ok(false),
                    QualityOfService::Level1 => {
                        let packet_id = self.session.incr_server_packet_id();
                        (packet_id, QoSWithPacketIdentifier::Level1(packet_id))
                    }
                    QualityOfService::Level2 => {
                        let packet_id = self.session.incr_server_packet_id();
                        (packet_id, QoSWithPacketIdentifier::Level2(packet_id))
                    }
                };

                let mut message = *packet;
                message.refresh_expiry_interval();
                message.set_retain(message.retain() && retain_as_published);
                if let Some(mut properties) = message.properties().cloned() {
                    properties.set_topic_alias(None);
                    if !subscription_ids.is_empty() {
                        subscription_ids.sort_unstable();
                        properties.set_subscription_identifiers(&subscription_ids);
                    }
                    message.set_properties(Some(properties));
                }
                self.global
                    .storage
                    .save_pending_publish_message(
                        self.session.client_id(),
                        packet_id,
                        PendingPublishMessage::new(qos, message),
                    )
                    .await?;

                Ok(false)
            }
            ForwardMessage::Online(sender) => {
                debug!("client#{} receive online message", self.session.client_id(),);
                if let Err(err) = sender
                    .send(ProtocolSessionState::V5(self.session.build_state()))
                    .await
                {
                    error!(
                        "client#{} send session state: {err}",
                        self.session.client_id(),
                    );
                }

                // add_client has already installed the new connection's sender. Removing it
                // here would make the new session unable to receive forwarded publications.
                self.session.set_server_disconnected();
                self.session.suppress_will();
                Ok(true)
            }
            ForwardMessage::Kick(reason) => {
                debug!(
                    "client#{} receive kick message: {}",
                    self.session.client_id(),
                    reason,
                );
                self.remove_client().await?;
                Ok(true)
            }
        }
    }

    async fn handle_clean_session(&mut self) -> Result<(), Error> {
        debug!(
            r#"client#{} handle clean session, clean session: {}, keep alive: {}, client side disconnected: {}, server side disconnected: {}, session expiry: {}"#,
            self.session.client_id(),
            self.session.clean_session(),
            self.session.keep_alive(),
            self.session.client_disconnected(),
            self.session.server_disconnected(),
            self.session.session_expiry_interval(),
        );

        if self.server_disconnect_sent && self.session.session_expiry_interval() == 0 {
            // Nothing will be queued for this session, so unregister it before the grace
            // period. A reconnect then starts fresh instead of waiting for a session state
            // response from a connection that has already stopped reading packets.
            self.global.remove_client(self.session.client_id());
        }
        if self.server_disconnect_sent {
            // Keep the write half open briefly so the client can finish sending PUBRELs for
            // publications we acknowledged before the DISCONNECT.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // The peer may have closed the socket already. Closing it is still the right thing to
        // do, and a broken pipe here must not skip the rest of the session cleanup.
        let _ = self.writer.close().await;
        if self.session.server_disconnected() {
            return Ok(());
        }

        if !self.session.will_suppressed() {
            // The Will must be published at the earlier of Will Delay and Session Expiry.
            // A zero session expiry ends the session immediately and therefore publishes at once.
            let will_delay = self.session.will_delay_interval();
            let session_expiry = self.session.session_expiry_interval();
            let delay = if will_delay == 0 || session_expiry == 0 {
                0
            } else {
                cmp::min(will_delay, session_expiry)
            };
            if delay == 0 {
                self.handle_will().await?;
            } else if let Some(will) = self.session.take_last_will() {
                // MQTT 5 Will Delay: suppress the Will if the session is taken over before the
                // delay expires. Publications arriving during the delay are still stored.
                let timer = tokio::time::sleep(Duration::from_secs(delay as u64));
                tokio::pin!(timer);
                loop {
                    tokio::select! {
                        _ = &mut timer => {
                            self.forward_publish_packet((self.session.client_id().to_owned(), will).into()).await?;
                            break;
                        }
                        out = self.forward_rx.recv() => match out {
                            Ok(ForwardMessage::Online(sender)) => {
                                if let Err(err) = sender.send(ProtocolSessionState::V5(self.session.build_state())).await {
                                    error!("client#{} send session state: {err}", self.session.client_id());
                                }
                                // A takeover cancels the delayed Will. The incoming connection
                                // installs its own sender, so do not remove it here.
                                self.session.set_server_disconnected();
                                return Ok(());
                            }
                            Ok(ForwardMessage::Kick(reason)) => {
                                debug!("client#{} receive kick message: {}", self.session.client_id(), reason);
                                self.remove_client().await?;
                                return Ok(());
                            }
                            Ok(message) => {
                                if self.handle_clean_message(message).await? {
                                    return Ok(());
                                }
                            }
                            Err(err) => {
                                error!("handle deliver failed: {err}");
                                break;
                            }
                        },
                    }
                }
            }
        }

        if self.session.session_expiry_interval() > 0 {
            let dur = Duration::from_secs(self.session.session_expiry_interval() as u64);
            let mut tick = interval_at(Instant::now() + dur, dur);

            loop {
                tokio::select! {
                    out = self.forward_rx.recv() => {
                        match out {
                            Ok(p) => if self.handle_clean_message(p).await? {
                                break;
                            },
                            Err(err) => {
                                error!("handle deliver failed: {err}");
                                break;
                            },
                        }
                    }
                    _ = tick.tick() => {
                        debug!("handle clean session client#{} session expired", self.session.client_id());
                        // The session has outlived its expiry interval: drop the client channel
                        // and every piece of persisted session state.
                        self.session.set_clean_session(true);
                        self.remove_client().await?;
                        break;
                    }
                }
            }
            // A takeover already handed the session (and the clients map) to the new connection.
            if self.session.server_disconnected() {
                return Ok(());
            }
            if self.session.clean_session() {
                self.remove_client().await?;
            }
        } else {
            if self.session.clean_session() {
                self.remove_client().await?;
                return Ok(());
            }
            while let Ok(p) = self.forward_rx.recv().await {
                let stop = self.handle_clean_message(p).await?;
                if stop {
                    break;
                }
            }
        }
        Ok(())
    }

    async fn handle_pending_messages(&mut self) -> Result<(), Error> {
        let ret = self
            .global
            .storage
            .get_all_pending_messages(self.session.client_id())
            .await;

        match ret {
            Ok(Some(messages)) => {
                for (packet_id, mut pending_message) in messages {
                    if pending_message.message().is_stale() {
                        // The message expired while the client was offline; drop it from the
                        // session instead of replaying it on reconnect.
                        match pending_message.qos() {
                            QoSWithPacketIdentifier::Level1(_) => {
                                self.global
                                    .storage
                                    .puback(self.session.client_id(), packet_id)
                                    .await?;
                            }
                            QoSWithPacketIdentifier::Level2(_) => {
                                self.global
                                    .storage
                                    .pubcomp(self.session.client_id(), packet_id)
                                    .await?;
                            }
                            QoSWithPacketIdentifier::Level0 => {}
                        }
                        continue;
                    }
                    // A message queued while the client was offline must report the expiry
                    // time left at delivery, not the interval it had when first published.
                    pending_message.message_mut().refresh_expiry_interval();
                    self.outbound_in_flight.insert(packet_id);
                    match pending_message.pubrec_at() {
                        Some(_) => {
                            self.writer
                                .send(
                                    PubrelPacket::new(packet_id, PubrelReasonCode::Success).into(),
                                )
                                .await?;
                        }
                        None => {
                            let pkt: PublishPacket = pending_message.into();
                            self.writer.send(pkt.into()).await?;
                        }
                    }
                }
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(err) => Err(Error::Io(err)),
        }
    }

    pub async fn write_to_client(mut self)
    where
        T: AsyncWrite + Unpin,
        E: Encoder<VariablePacket, Error = io::Error>,
    {
        if let Err(err) = self.handle_pending_messages().await {
            error!("handle pending messages: {err}");
        }

        let mut keep_alive = if self.session.keep_alive() > 0 {
            let half_interval = Duration::from_millis(self.session.keep_alive() as u64 * 500);
            Some((
                interval_at(Instant::now() + half_interval, half_interval),
                half_interval * 3,
            ))
        } else {
            None
        };
        let mut retry_tick = interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                res = self.read_rx.recv() => match res {
                    Ok(pkt) =>   {
                        if let Err(err) = self.handle_read_packet(pkt).await {
                            // A protocol error is an abnormal disconnection: the Will must
                            // still be published. Only a takeover sets server_disconnected.
                            error!("handle read packet: {}", err);
                            break;
                        }
                    },
                    Err(err) => {
                        error!("receive read packet: {}", err);
                        break;
                    },
                },
                res = self.forward_rx.recv() => match res {
                    Ok(pkt) => {
                        if let Err(err) = self.handle_forwarded_publish(pkt).await {
                            error!("handle forward packet: {}", err);
                            break;
                        }
                    },
                    Err(err) => {
                        error!("receive forward packet: {}", err);
                        break;
                    },
                },
                Some(dur) = async {
                    if let Some((ticker, timeout)) = keep_alive.as_mut() {
                        ticker.tick().await;
                        Some(timeout)
                    } else {
                        None
                    }
                } => {
                    if &self.session.last_packet_at().elapsed() > dur {
                        break;
                    }
                },
                _ = retry_tick.tick() => {
                    if let Err(err) = self.retry_pending_messages().await {
                        error!("retry pending messages: {err}");
                    }
                },
            }
        }

        tokio::spawn(async move {
            if let Err(err) = self.handle_clean_session().await {
                error!("handle clean session: {err}");
            }
        });
    }
}
