use std::{fmt, mem};

use foldhash::{HashMap, HashMapExt};
use mqtt_codec_kit::{
    common::TopicFilter, v5::packet::connect::LastWill, v5::packet::subscribe::SubscribeOptions,
};
use tokio::time::Instant;

pub const DEFAULT_MAX_PACKET_SIZE: u32 = 5 + 268_435_455;
/// A Receive Maximum of 65535 means "no practical limit" (the largest legal value).
pub const DEFAULT_RECEIVE_MAXIMUM: u16 = u16::MAX;
#[derive(Clone)]
pub struct Session {
    connected_at: Instant,
    // last package timestamp
    last_packet_at: Instant,
    // For record packet id send from server to client
    server_packet_id: u16,

    client_id: String,
    username: Option<String>,
    keep_alive: u16,
    clean_session: bool,
    last_will: Option<LastWill>,
    will_delay_interval: u32,
    subscriptions: HashMap<TopicFilter, SubscribeOptions>,
    /// Subscription identifiers from the most recent SUBSCRIBE, kept per filter so that
    /// delivered PUBLISH packets can carry the identifier back to the subscriber.
    subscription_identifiers: HashMap<TopicFilter, Vec<u32>>,

    /// Reserved for username/password or enhanced authentication support.
    #[allow(dead_code)]
    authorized: bool,
    assigned_client_id: bool,
    client_disconnected: bool,
    server_disconnected: bool,
    /// True when the Will must not be published (clean DISCONNECT or session takeover).
    will_suppressed: bool,

    server_keep_alive: bool,
    session_expiry_interval: u32,
    /// Receive Maximum chosen by the server and advertised in CONNACK. It limits the number of
    /// unacknowledged QoS 1/2 publications received from the client.
    receive_maximum: u16,
    /// Receive Maximum advertised by the client. It limits the number of unacknowledged QoS 1/2
    /// publications the server may send to the client.
    client_receive_maximum: u16,
    /// Maximum Packet Size chosen by the server; limits packets received from the client.
    server_max_packet_size: u32,
    /// Maximum Packet Size advertised by the client; limits packets sent to the client.
    client_max_packet_size: u32,
    /// Topic Alias Maximum advertised by the server; limits aliases received from the client.
    server_topic_alias_max: u16,
    /// Topic Alias Maximum advertised by the client; limits aliases sent by the server.
    client_topic_alias_max: u16,
    request_response_info: bool,
    request_problem_info: bool,
    user_properties: Vec<(String, String)>,
    authentication_method: Option<String>,
    // authentication_data: Option<Arc<String>>,
}

impl Session {
    pub fn new(client_id: &str, assigned_client_id: bool, receive_maximum: u16) -> Self {
        Self {
            connected_at: Instant::now(),
            last_packet_at: Instant::now(),
            server_packet_id: 1,

            client_id: client_id.to_string(),
            assigned_client_id,
            username: None,
            keep_alive: 0,
            clean_session: true,
            last_will: None,
            will_delay_interval: 0,
            subscriptions: HashMap::new(),
            subscription_identifiers: HashMap::new(),

            authorized: false,
            client_disconnected: false,
            server_disconnected: false,
            will_suppressed: false,
            server_keep_alive: false,

            session_expiry_interval: 0,
            receive_maximum,
            client_receive_maximum: DEFAULT_RECEIVE_MAXIMUM,
            server_max_packet_size: DEFAULT_MAX_PACKET_SIZE,
            client_max_packet_size: DEFAULT_MAX_PACKET_SIZE,
            server_topic_alias_max: u16::MAX,
            // MQTT 5 default: the client does not accept topic aliases unless it asks for them.
            client_topic_alias_max: 0,
            request_response_info: false,
            request_problem_info: true,
            user_properties: Vec::new(),
            authentication_method: None,
        }
    }

    pub fn last_packet_at(&self) -> &Instant {
        &self.last_packet_at
    }

    pub fn renew_last_packet_at(&mut self) {
        self.last_packet_at = Instant::now();
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn set_username(&mut self, username: Option<String>) {
        self.username = username
    }

    pub fn keep_alive(&self) -> u16 {
        self.keep_alive
    }

    /// Sets the Keep Alive already clamped to the broker bounds by the connection setup.
    pub fn set_keep_alive(&mut self, keep_alive: u16) {
        self.keep_alive = keep_alive;
    }

    pub fn clean_session(&self) -> bool {
        self.clean_session
    }

    #[allow(dead_code)]
    pub fn authorized(&self) -> bool {
        self.authorized
    }

    #[allow(dead_code)]
    pub fn set_authorized(&mut self, authorized: bool) {
        self.authorized = authorized;
    }

    #[allow(dead_code)]
    pub fn disconnected(&self) -> bool {
        self.client_disconnected || self.server_disconnected
    }

    pub fn client_disconnected(&self) -> bool {
        self.client_disconnected
    }

    pub fn set_client_disconnected(&mut self) {
        self.client_disconnected = true
    }

    pub fn server_disconnected(&self) -> bool {
        self.server_disconnected
    }

    pub fn set_server_disconnected(&mut self) {
        self.server_disconnected = true
    }

    pub fn will_suppressed(&self) -> bool {
        self.will_suppressed
    }

    pub fn suppress_will(&mut self) {
        self.will_suppressed = true
    }

    pub fn set_server_keep_alive(&mut self, server_keep_alive: bool) {
        self.server_keep_alive = server_keep_alive
    }

    pub fn last_will(&self) -> Option<&LastWill> {
        self.last_will.as_ref()
    }

    pub fn clear_last_will(&mut self) {
        self.last_will = None
    }

    pub fn take_last_will(&mut self) -> Option<LastWill> {
        self.last_will.take()
    }

    pub fn set_last_will(&mut self, last_will: LastWill) {
        self.last_will = Some(last_will);
    }

    pub fn will_delay_interval(&self) -> u32 {
        self.will_delay_interval
    }

    pub fn set_will_delay_interval(&mut self, will_delay_interval: u32) {
        self.will_delay_interval = will_delay_interval;
    }

    pub fn set_clean_session(&mut self, clean_session: bool) {
        self.clean_session = clean_session;
    }

    pub fn subscriptions(&self) -> &HashMap<TopicFilter, SubscribeOptions> {
        &self.subscriptions
    }

    pub fn subscribe(&mut self, topic: TopicFilter, options: SubscribeOptions) -> bool {
        self.subscriptions.insert(topic, options).is_some()
    }

    pub fn unsubscribe(&mut self, topic: &TopicFilter) {
        self.subscriptions.remove(topic);
        self.subscription_identifiers.remove(topic);
    }

    pub fn set_subscription_identifier(&mut self, topic: &TopicFilter, identifier: Option<u32>) {
        match identifier {
            Some(identifier) => {
                self.subscription_identifiers
                    .insert(topic.clone(), vec![identifier]);
            }
            None => {
                self.subscription_identifiers.remove(topic);
            }
        }
    }

    pub fn subscription_identifiers(&self, topic: &TopicFilter) -> &[u32] {
        self.subscription_identifiers
            .get(topic)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn incr_server_packet_id(&mut self) -> u16 {
        let old_value = self.server_packet_id;
        self.server_packet_id = self.server_packet_id.wrapping_add(1);
        if self.server_packet_id == 0 {
            // Zero is not a valid packet identifier.
            self.server_packet_id = 1;
        }
        old_value
    }

    pub fn assigned_client_id(&self) -> bool {
        self.assigned_client_id
    }

    pub fn server_keep_alive(&self) -> bool {
        self.server_keep_alive
    }

    pub fn session_expiry_interval(&self) -> u32 {
        self.session_expiry_interval
    }

    pub fn set_session_expiry_interval(&mut self, session_expiry_interval: u32) {
        self.session_expiry_interval = session_expiry_interval;
    }

    pub fn receive_maximum(&self) -> u16 {
        self.receive_maximum
    }

    #[allow(dead_code)]
    pub fn set_receive_maximum(&mut self, receive_maximum: u16) {
        self.receive_maximum = receive_maximum;
    }

    pub fn client_receive_maximum(&self) -> u16 {
        self.client_receive_maximum
    }

    pub fn set_client_receive_maximum(&mut self, client_receive_maximum: u16) {
        self.client_receive_maximum = client_receive_maximum;
    }

    pub fn server_max_packet_size(&self) -> u32 {
        self.server_max_packet_size
    }

    pub fn set_server_max_packet_size(&mut self, max_packet_size: u32) {
        self.server_max_packet_size = max_packet_size;
    }

    pub fn client_max_packet_size(&self) -> u32 {
        self.client_max_packet_size
    }

    /// The Maximum Packet Size from CONNECT limits what the server may send, not what it may
    /// receive. Keeping the two directions separate prevents an inbound PUBLISH from being
    /// rejected because the client set a small receive limit for itself.
    pub fn set_client_max_packet_size(&mut self, max_packet_size: u32) {
        self.client_max_packet_size = max_packet_size;
    }

    pub fn server_topic_alias_max(&self) -> u16 {
        self.server_topic_alias_max
    }

    pub fn set_server_topic_alias_max(&mut self, topic_alias_max: u16) {
        self.server_topic_alias_max = topic_alias_max;
    }

    pub fn client_topic_alias_max(&self) -> u16 {
        self.client_topic_alias_max
    }

    pub fn set_client_topic_alias_max(&mut self, topic_alias_max: u16) {
        self.client_topic_alias_max = topic_alias_max;
    }

    pub fn request_response_info(&self) -> bool {
        self.request_response_info
    }

    pub fn set_request_response_info(&mut self, request_response_info: bool) {
        self.request_response_info = request_response_info;
    }

    pub fn request_problem_info(&self) -> bool {
        self.request_problem_info
    }

    pub fn set_request_problem_info(&mut self, request_problem_info: bool) {
        self.request_problem_info = request_problem_info;
    }

    #[allow(dead_code)]
    pub fn user_properties(&self) -> &Vec<(String, String)> {
        self.user_properties.as_ref()
    }

    pub fn set_user_properties(&mut self, user_properties: Vec<(String, String)>) {
        self.user_properties = user_properties;
    }

    pub fn set_authentication_method(&mut self, authentication_method: &str) {
        self.authentication_method = Some(authentication_method.to_owned());
    }

    pub fn authentication_method(&self) -> Option<&str> {
        self.authentication_method.as_deref()
    }

    pub fn build_state(&mut self) -> SessionState {
        let mut subscriptions = HashMap::new();
        mem::swap(&mut self.subscriptions, &mut subscriptions);
        let mut subscription_identifiers = HashMap::new();
        mem::swap(
            &mut self.subscription_identifiers,
            &mut subscription_identifiers,
        );

        SessionState {
            server_packet_id: self.server_packet_id,
            subscriptions,
            subscription_identifiers,
        }
    }

    pub fn copy_state(&mut self, state: SessionState) {
        self.server_packet_id = state.server_packet_id;
        self.subscriptions = state.subscriptions;
        self.subscription_identifiers = state.subscription_identifiers;
    }
}

impl fmt::Display for Session {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            r#"client# {} session, connect at: {:?}, clean session: {}, keep alive: {}, assigned client id: {}"#,
            self.client_id,
            self.connected_at,
            self.clean_session,
            self.keep_alive,
            self.assigned_client_id
        )
    }
}

pub struct SessionState {
    server_packet_id: u16,
    subscriptions: HashMap<TopicFilter, SubscribeOptions>,
    subscription_identifiers: HashMap<TopicFilter, Vec<u32>>,
}

impl SessionState {
    pub fn subscriptions(&self) -> &HashMap<TopicFilter, SubscribeOptions> {
        &self.subscriptions
    }
}
