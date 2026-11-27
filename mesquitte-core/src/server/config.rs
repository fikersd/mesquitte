use std::{net::SocketAddr, path::PathBuf, time::Duration};

use mqtt_codec_kit::common::{ProtocolLevel, QualityOfService, TopicFilter};

use super::Error;

/// A username/password pair accepted during CONNECT.
#[derive(Clone, Debug)]
pub struct Credential {
    pub username: String,
    pub password: String,
}

impl Credential {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }
}

/// Broker-wide protocol behaviour shared by every connection.
///
/// Defaults keep the historical behaviour: anonymous clients are accepted, every legal filter
/// may be subscribed, and all MQTT 5 capabilities are advertised at their maximum values.
/// The crate never reads process environment variables; callers construct this value themselves
/// from whatever source they prefer (configuration files, CLI arguments, application code, ...).
#[derive(Clone, Debug)]
pub struct BrokerConfig {
    /// Topic filters for which SUBSCRIBE requests are rejected. Matching is exact.
    pub denied_subscription_filters: Vec<TopicFilter>,
    /// Whether a CONNECT without credentials is accepted when no matching credential exists.
    pub allow_anonymous: bool,
    /// Credentials accepted for username/password authentication.
    pub credentials: Vec<Credential>,
    /// Enhanced authentication method required on CONNECT, if any.
    pub authentication_method: Option<String>,

    /// Maximum unacknowledged QoS 1/2 publications accepted from a client (MQTT 5).
    pub receive_maximum: u16,
    /// Highest QoS granted for subscriptions and accepted for Will messages.
    pub max_qos: QualityOfService,
    /// Whether retained messages are accepted and advertised as available.
    pub retain_available: bool,
    /// Bounds applied to the Keep Alive requested by a client. Zero still means "disabled".
    pub max_keep_alive: u16,
    pub min_keep_alive: u16,
    /// Capacity of the channel carrying forwarded publications to a connection.
    pub forward_channel_size: usize,
    /// Capacity of the channel carrying decoded packets to the write loop.
    pub io_channel_size: usize,
    /// Largest Session Expiry Interval a client may request (MQTT 5).
    pub max_session_expiry_interval: u32,
    /// Largest packet the server will accept from a client (MQTT 5).
    pub server_max_packet_size: u32,
    /// Number of topic aliases a client may define (MQTT 5).
    pub server_topic_alias_max: u16,
    pub wildcard_subscription_available: bool,
    pub subscription_identifiers_available: bool,
    pub shared_subscription_available: bool,
    /// Time allowed for the previous connection to hand over its session state.
    pub session_state_timeout: Duration,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        Self {
            denied_subscription_filters: Vec::new(),
            allow_anonymous: true,
            credentials: Vec::new(),
            authentication_method: None,
            receive_maximum: u16::MAX,
            max_qos: QualityOfService::Level2,
            retain_available: true,
            max_keep_alive: 60,
            min_keep_alive: 5,
            forward_channel_size: 8,
            io_channel_size: 8,
            max_session_expiry_interval: u32::MAX,
            server_max_packet_size: 5 + 268_435_455,
            server_topic_alias_max: u16::MAX,
            wildcard_subscription_available: true,
            subscription_identifiers_available: true,
            shared_subscription_available: true,
            session_state_timeout: Duration::from_secs(10),
        }
    }
}

impl BrokerConfig {
    /// Returns true when the client is not allowed to subscribe to this filter.
    pub fn is_subscription_denied(&self, filter: &TopicFilter) -> bool {
        self.denied_subscription_filters
            .iter()
            .any(|denied| **denied == **filter)
    }

    /// Validates the CONNECT credentials. A username without a password is checked against
    /// a configured credential with an empty password.
    pub fn is_authenticated(&self, username: Option<&str>, password: Option<&str>) -> bool {
        match username {
            Some(username) => self.credentials.iter().any(|credential| {
                credential.username == username && credential.password == password.unwrap_or("")
            }),
            None => self.allow_anonymous,
        }
    }

    /// Applies the configured bounds to a requested Keep Alive. Zero disables keep alive and
    /// is left untouched.
    pub fn clamp_keep_alive(&self, requested: u16) -> u16 {
        if requested == 0 || self.min_keep_alive > self.max_keep_alive {
            requested
        } else {
            requested.clamp(self.min_keep_alive, self.max_keep_alive)
        }
    }

    pub fn forward_channel_size(&self) -> usize {
        self.forward_channel_size.max(1)
    }

    pub fn io_channel_size(&self) -> usize {
        self.io_channel_size.max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_subscription_filters_are_matched_exactly() {
        let mut config = BrokerConfig::default();
        assert!(!config.is_subscription_denied(&TopicFilter::new("test/nosubscribe").unwrap()));

        config
            .denied_subscription_filters
            .push(TopicFilter::new("test/nosubscribe").unwrap());

        assert!(config.is_subscription_denied(&TopicFilter::new("test/nosubscribe").unwrap()));
        assert!(!config.is_subscription_denied(&TopicFilter::new("test/allowed").unwrap()));
        assert!(!config.is_subscription_denied(&TopicFilter::new("test/#").unwrap()));
    }

    #[test]
    fn authentication_accepts_configured_credentials_or_anonymous_clients() {
        let mut config = BrokerConfig::default();
        assert!(config.is_authenticated(None, None));
        assert!(!config.is_authenticated(Some("user"), Some("pass")));

        config.allow_anonymous = false;
        assert!(!config.is_authenticated(None, None));

        config.credentials.push(Credential::new("user", "pass"));
        assert!(config.is_authenticated(Some("user"), Some("pass")));
        assert!(!config.is_authenticated(Some("user"), Some("wrong")));
        assert!(!config.is_authenticated(Some("unknown"), Some("pass")));
    }

    #[test]
    fn keep_alive_bounds_leave_zero_untouched() {
        let config = BrokerConfig::default();
        assert_eq!(config.clamp_keep_alive(0), 0);
        assert_eq!(config.clamp_keep_alive(1), 5);
        assert_eq!(config.clamp_keep_alive(30), 30);
        assert_eq!(config.clamp_keep_alive(65535), 60);
    }
}

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub addr: SocketAddr,
    pub tls: Option<TlsConfig>,
    pub version: ProtocolLevel,
}

impl ServerConfig {
    pub fn new(addr: SocketAddr, tls: Option<TlsConfig>, version: &str) -> Result<Self, Error> {
        Ok(Self {
            addr,
            tls,
            version: version.parse::<u8>()?.try_into()?,
        })
    }
}

#[derive(Clone, Debug)]
pub struct TlsConfig {
    pub ca_file: Option<PathBuf>,
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
    pub fail_if_no_peer_cert: bool,
}

impl TlsConfig {
    pub fn new(
        ca_file: Option<PathBuf>,
        cert_file: PathBuf,
        key_file: PathBuf,
        fail_if_no_peer_cert: bool,
    ) -> Self {
        Self {
            ca_file,
            cert_file,
            key_file,
            fail_if_no_peer_cert,
        }
    }
}
