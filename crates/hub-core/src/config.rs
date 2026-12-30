//! Configuration: one TOML file, secrets from environment variables.

use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::groups::{GroupConfig, Groups};
use crate::recordings::Recordings;
use crate::rooms::{DashboardConfig, RoomConfig, Rooms};

pub const ENV_MQTT_PASSWORD: &str = "CASITA_MQTT_PASSWORD";
pub const ENV_SHELLY_PASSWORD: &str = "CASITA_SHELLY_PASSWORD";
pub const ENV_API_TOKEN: &str = "CASITA_API_TOKEN";
pub const ENV_RADIO_PIN: &str = "CASITA_RADIO_PIN";
pub const ENV_CAMERA_PASSWORD: &str = "CASITA_CAMERA_PASSWORD";
pub const ENV_VAPID_PRIVATE_KEY: &str = "CASITA_VAPID_PRIVATE_KEY";
const MAX_CAMERA_LENSES: u32 = 4;
/// Shorter tokens are refused; they would be guessable.
pub const MIN_API_TOKEN_LEN: usize = 16;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config file {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid config: {0}")]
    Invalid(String),
}

/// A secret value that never shows up in logs or debug output.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// While true, no command can reach a device. Defaults to true so that
    /// leaving it out can never make the hub more dangerous.
    #[serde(default = "default_true")]
    pub read_only: bool,
    #[serde(default)]
    pub log: LogConfig,
    pub mqtt: Option<MqttConfig>,
    #[serde(default)]
    pub z2m: Z2mConfig,
    #[serde(default)]
    pub somfy: SomfyConfig,
    #[serde(default)]
    pub shelly: ShellyConfig,
    #[serde(default)]
    pub weather: WeatherConfig,
    /// `[[radio]]` tables: internet radios the UNDOK app can control.
    #[serde(default, rename = "radio")]
    pub radios: Vec<RadioConfig>,
    /// Filled from `CASITA_RADIO_PIN`, never from the file. Radios leave
    /// the factory with 1234, which is used when this is not set.
    #[serde(skip)]
    pub radio_pin: Option<Secret>,
    /// `[[camera]]` tables: Dahua cameras whose events the hub follows.
    #[serde(default, rename = "camera")]
    pub cameras: Vec<CameraConfig>,
    /// Filled from `CASITA_CAMERA_PASSWORD`, never from the file.
    #[serde(skip)]
    pub camera_password: Option<Secret>,
    #[serde(default)]
    pub recordings: RecordingsConfig,
    #[serde(default)]
    pub history: HistoryConfig,
    #[serde(default)]
    pub api: ApiConfig,
    /// IANA name such as `Europe/Vienna`, used for times of day in
    /// automations. Defaults to the system time zone.
    pub timezone: Option<String>,
    /// `[[automation]]` tables, interpreted by the automation engine.
    #[serde(default, rename = "automation")]
    pub automations: Vec<toml::Table>,
    /// `[[room]]` tables: how the dashboard groups entities.
    #[serde(default, rename = "room")]
    pub rooms: Vec<RoomConfig>,
    /// `[[group]]` tables: covers the dashboard moves with one control.
    #[serde(default, rename = "group")]
    pub groups: Vec<GroupConfig>,
    #[serde(default)]
    pub dashboard: DashboardConfig,
    #[serde(default)]
    pub notifications: NotificationsConfig,
    #[serde(default)]
    pub alerts: AlertsConfig,
}

/// Notifications the hub raises by itself.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertsConfig {
    /// How long a device must be unreachable before a notification is
    /// raised, e.g. `"15m"`. Absent: no such notifications.
    pub offline_after: Option<String>,
    /// Devices (`<adapter>.<device>`) or entities to stay quiet about.
    #[serde(default)]
    pub ignore: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationsConfig {
    /// `mailto:` address or `https://` URL where a push service can reach
    /// whoever runs this hub. Sent along with every push message.
    pub contact: Option<String>,
    /// Filled from `CASITA_VAPID_PRIVATE_KEY`, never from the file: the
    /// key that identifies this hub to the push services (32 bytes,
    /// base64url). Web Push is on when it is set.
    #[serde(skip)]
    pub vapid_private_key: Option<Secret>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Trace,
    Debug,
    #[default]
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    #[serde(default)]
    pub level: LogLevel,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MqttConfig {
    pub host: String,
    #[serde(default = "default_mqtt_port")]
    pub port: u16,
    pub username: Option<String>,
    /// Filled from `CASITA_MQTT_PASSWORD`, never from the file.
    #[serde(skip)]
    pub password: Option<Secret>,
    #[serde(default = "default_client_id")]
    pub client_id: String,
    #[serde(default = "default_keepalive")]
    pub keepalive_secs: u16,
}

/// An internet radio with a Frontier Silicon chipset (UNDOK app).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RadioConfig {
    /// What the dashboard calls it.
    pub name: String,
    /// The middle part of the entity id `radio.<id>.power`. Defaults to
    /// the name in lower case with everything but a-z and 0-9 as `_`.
    pub id: Option<String>,
    /// Address on the home network, e.g. `192.168.1.60`.
    pub host: String,
}

impl RadioConfig {
    /// What the entity id is built from.
    pub fn device_id(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.name)
    }
}

/// A Dahua camera on the home network.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraConfig {
    /// What the dashboard and notifications call it.
    pub name: String,
    /// The middle part of the entity ids `camera.<id>.person` and
    /// `camera.<id>.motion`. Defaults to the name, as for radios.
    pub id: Option<String>,
    /// Address on the home network, e.g. `192.168.1.70`.
    pub host: String,
    /// The account on the camera. The password comes from
    /// `CASITA_CAMERA_PASSWORD`.
    #[serde(default = "default_camera_user")]
    pub user: String,
    /// How to talk to the camera.
    #[serde(default)]
    pub protocol: CameraProtocol,
    /// How many lenses the camera has. With `protocol = "app"` the video of
    /// each runs all the time; 0 fetches video only for a picture.
    #[serde(default = "default_camera_lenses")]
    pub lenses: u32,
    /// Whether a detected person raises a notification (with a picture
    /// where the protocol offers one).
    #[serde(default = "default_true")]
    pub notify: bool,
    /// Whether video is recorded while a person is seen. Only where video
    /// runs all the time: `protocol = "app"` and at least one lens.
    #[serde(default = "default_true")]
    pub record: bool,
    /// Whether the hub only takes video from the camera it saw first, by
    /// the key it encrypts with.
    #[serde(default = "default_true")]
    pub check_key: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CameraProtocol {
    /// The camera's web interface on port 80: events and pictures.
    #[default]
    Http,
    /// The protocol of Dahua's own app on port 37777, for cameras without
    /// a web interface: events, no pictures.
    App,
}

impl CameraConfig {
    /// What the entity ids are built from.
    pub fn device_id(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.name)
    }

    /// Whether anything is recorded.
    pub fn records(&self) -> bool {
        self.record && self.protocol == CameraProtocol::App && self.lenses > 0
    }
}

/// Video recorded while a camera sees a person.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordingsConfig {
    /// The directory they are kept in. By default `recordings` next to the
    /// history database.
    pub path: Option<PathBuf>,
    /// Older ones are deleted.
    #[serde(default = "default_keep_days")]
    pub keep_days: u32,
    /// Beyond this, the oldest are deleted (1 GB is 1000 MB).
    #[serde(default = "default_max_gb")]
    pub max_gb: u32,
}

impl Default for RecordingsConfig {
    fn default() -> Self {
        Self {
            path: None,
            keep_days: default_keep_days(),
            max_gb: default_max_gb(),
        }
    }
}

fn default_keep_days() -> u32 {
    14
}

fn default_max_gb() -> u32 {
    10
}

fn default_camera_user() -> String {
    "admin".into()
}

fn default_camera_lenses() -> u32 {
    1
}

/// Rain from GeoSphere Austria's nowcast for one place.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeatherConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The place to ask about, in decimal degrees. It is sent to the
    /// weather service with every request; two decimals are enough for
    /// its 1 km grid.
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    /// What the dashboard calls it.
    #[serde(default = "default_weather_name")]
    pub name: String,
}

impl Default for WeatherConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            latitude: None,
            longitude: None,
            name: default_weather_name(),
        }
    }
}

fn default_weather_name() -> String {
    "Wetter".into()
}

/// The area GeoSphere's nowcast covers: Austria and a margin around it.
const WEATHER_LATITUDES: std::ops::RangeInclusive<f64> = 45.51..=49.47;
const WEATHER_LONGITUDES: std::ops::RangeInclusive<f64> = 8.10..=17.74;

/// Somfy RTS shades through an ESPSomfy-RTS bridge.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SomfyConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The bridge's address on the home network, e.g. `192.168.1.80`.
    pub host: Option<String>,
    /// The middle part of the entity ids `somfy.<id>.shade_<number>`.
    #[serde(default = "default_somfy_id")]
    pub id: String,
    /// The ports are fixed in the bridge's firmware; other values are for
    /// port forwarding and the simulator.
    #[serde(default = "default_somfy_http_port")]
    pub http_port: u16,
    #[serde(default = "default_somfy_ws_port")]
    pub ws_port: u16,
}

impl Default for SomfyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: None,
            id: default_somfy_id(),
            http_port: default_somfy_http_port(),
            ws_port: default_somfy_ws_port(),
        }
    }
}

fn default_somfy_id() -> String {
    "somfy".into()
}

fn default_somfy_http_port() -> u16 {
    8081
}

fn default_somfy_ws_port() -> u16 {
    8080
}

/// A topic prefix must be a plain topic: usable both to subscribe below
/// it and to publish below it.
fn is_plain_topic(topic: &str) -> bool {
    !(topic.is_empty()
        || topic.starts_with('/')
        || topic.ends_with('/')
        || topic.contains(['#', '+']))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Z2mConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_base_topic")]
    pub base_topic: String,
}

impl Default for Z2mConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_topic: default_base_topic(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShellyConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Discover devices via mDNS (`_shelly._tcp`).
    #[serde(default = "default_true")]
    pub mdns: bool,
    /// Devices to connect to regardless of discovery.
    #[serde(default, rename = "device")]
    pub devices: Vec<ShellyDeviceConfig>,
    /// Filled from `CASITA_SHELLY_PASSWORD`, never from the file.
    #[serde(skip)]
    pub password: Option<Secret>,
}

impl Default for ShellyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mdns: true,
            devices: Vec::new(),
            password: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShellyDeviceConfig {
    /// IP address or hostname, optionally with `:port`.
    pub host: String,
    /// Shown instead of the name stored on the device.
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryConfig {
    #[serde(default = "default_history_path")]
    pub path: PathBuf,
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            path: default_history_path(),
            retention_days: default_retention_days(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiConfig {
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Filled from `CASITA_API_TOKEN`, never from the file. Commands sent
    /// through the API must carry it as a bearer token.
    #[serde(skip)]
    pub token: Option<Secret>,
    /// Further names the hub is reached by. Addresses, names without a
    /// dot, `.local`, `.lan` and Tailscale names always work; any other is
    /// refused, or a website could pose as the hub ("DNS rebinding").
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub control_from: ControlFrom,
}

/// From where the API token is accepted. Everywhere else the hub only
/// shows, whatever token a request carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ControlFrom {
    /// Through `tailscale serve`, and on the hub's own machine.
    #[default]
    Tailscale,
    /// Also over the plain home network, where the token can be read along.
    Anywhere,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            token: None,
            allowed_hosts: Vec::new(),
            control_from: ControlFrom::default(),
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_mqtt_port() -> u16 {
    1883
}
fn default_client_id() -> String {
    "casita".into()
}
fn default_keepalive() -> u16 {
    30
}
fn default_base_topic() -> String {
    "zigbee2mqtt".into()
}
fn default_history_path() -> PathBuf {
    "casita.db".into()
}
fn default_retention_days() -> u32 {
    30
}
fn default_listen() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 8080))
}

impl Config {
    /// Loads the file and takes secrets from the process environment.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_owned(),
            source,
        })?;
        Self::parse(&text, |name| std::env::var(name).ok())
    }

    /// Parses config text; `env` looks up secrets (injected for tests).
    pub fn parse(text: &str, env: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let mut config: Config = toml::from_str(text)?;
        let secret = |name: &str| env(name).filter(|v| !v.is_empty()).map(Secret::new);
        if let Some(mqtt) = &mut config.mqtt {
            mqtt.password = secret(ENV_MQTT_PASSWORD);
        }
        config.shelly.password = secret(ENV_SHELLY_PASSWORD);
        config.api.token = secret(ENV_API_TOKEN);
        config.radio_pin = secret(ENV_RADIO_PIN);
        config.camera_password = secret(ENV_CAMERA_PASSWORD);
        config.notifications.vapid_private_key = secret(ENV_VAPID_PRIVATE_KEY);
        config.validate()?;
        Ok(config)
    }

    /// The room layout for the dashboard.
    pub fn rooms(&self) -> Result<Rooms, String> {
        Rooms::new(&self.rooms, &self.dashboard)
    }

    /// The covers that the dashboard moves together.
    pub fn groups(&self) -> Result<Groups, String> {
        Groups::new(&self.groups)
    }

    /// Where recorded video is kept, and how much of it.
    pub fn recordings(&self) -> Recordings {
        let config = &self.recordings;
        let dir = match &config.path {
            Some(path) => path.clone(),
            None => self.history.path.with_file_name("recordings"),
        };
        Recordings::new(
            &dir,
            Duration::from_secs(u64::from(config.keep_days) * 86_400),
            u64::from(config.max_gb) * 1_000_000_000,
        )
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |msg: String| Err(ConfigError::Invalid(msg));

        if let Some(mqtt) = &self.mqtt {
            if mqtt.host.trim().is_empty() {
                return invalid("mqtt.host must not be empty".into());
            }
            if mqtt.port == 0 {
                return invalid("mqtt.port must not be 0".into());
            }
            if mqtt.client_id.is_empty() {
                return invalid("mqtt.client_id must not be empty".into());
            }
            if mqtt.keepalive_secs < 5 {
                return invalid("mqtt.keepalive_secs must be at least 5".into());
            }
            if mqtt.password.is_some() && mqtt.username.is_none() {
                return invalid(format!(
                    "{ENV_MQTT_PASSWORD} is set but mqtt.username is missing"
                ));
            }
        }

        if self.z2m.enabled {
            if self.mqtt.is_none() {
                return invalid("z2m.enabled requires an [mqtt] section".into());
            }
            let topic = &self.z2m.base_topic;
            if !is_plain_topic(topic) {
                return invalid(format!(
                    "z2m.base_topic {topic:?} must be a plain topic without wildcards or leading/trailing '/'"
                ));
            }
        }

        if self.somfy.enabled {
            let Some(host) = &self.somfy.host else {
                return invalid("somfy.enabled requires somfy.host, the bridge's address".into());
            };
            if host.trim().is_empty() || host.contains(['/', ' ', '?', '#', '@', ':']) {
                return invalid(format!(
                    "somfy.host {host:?} must be a bare host without a port"
                ));
            }
            let id = &self.somfy.id;
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
            {
                return invalid(format!(
                    "somfy.id {id:?} may only contain a-z, 0-9, '_' and '-'"
                ));
            }
        }

        let mut radio_ids = std::collections::HashSet::new();
        for radio in &self.radios {
            if radio.name.trim().is_empty() {
                return invalid("radio.name must not be empty".into());
            }
            let host = &radio.host;
            if host.trim().is_empty() || host.contains(['/', ' ', '?', '#']) || host.contains("://")
            {
                return invalid(format!(
                    "radio.host {host:?} must be a bare host or host:port"
                ));
            }
            if let Some(id) = &radio.id
                && (id.is_empty()
                    || !id
                        .bytes()
                        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-')))
            {
                return invalid(format!(
                    "radio.id {id:?} may only contain a-z, 0-9, '_' and '-'"
                ));
            }
            let id = crate::entity::EntityId::new("radio", radio.device_id(), "power");
            if !radio_ids.insert(id.clone()) {
                return invalid(format!(
                    "two radios would both be {id}; give them different names"
                ));
            }
        }
        if let Some(pin) = &self.radio_pin
            && !pin.expose().bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return invalid(format!("{ENV_RADIO_PIN} must be digits or letters only"));
        }

        let mut camera_ids = std::collections::HashSet::new();
        for camera in &self.cameras {
            if camera.name.trim().is_empty() {
                return invalid("camera.name must not be empty".into());
            }
            let host = &camera.host;
            if host.trim().is_empty() || host.contains(['/', ' ', '?', '#', '@']) {
                return invalid(format!(
                    "camera.host {host:?} must be a bare host or host:port"
                ));
            }
            if let Some(id) = &camera.id
                && (id.is_empty()
                    || !id
                        .bytes()
                        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-')))
            {
                return invalid(format!(
                    "camera.id {id:?} may only contain a-z, 0-9, '_' and '-'"
                ));
            }
            let user = &camera.user;
            if user.is_empty()
                || !user
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            {
                return invalid(format!(
                    "camera.user {user:?} may only contain letters, digits, '_', '-' and '.'"
                ));
            }
            if camera.lenses > MAX_CAMERA_LENSES {
                return invalid(format!("camera.lenses must be at most {MAX_CAMERA_LENSES}"));
            }
            let id = crate::entity::EntityId::new("camera", camera.device_id(), "person");
            if !camera_ids.insert(id.clone()) {
                return invalid(format!(
                    "two cameras would both be {id}; give them different names"
                ));
            }
        }
        if !self.cameras.is_empty() && self.camera_password.is_none() {
            return invalid(format!("[[camera]] requires {ENV_CAMERA_PASSWORD}"));
        }

        if self.weather.enabled {
            let (Some(latitude), Some(longitude)) = (self.weather.latitude, self.weather.longitude)
            else {
                return invalid(
                    "weather.enabled requires weather.latitude and weather.longitude".into(),
                );
            };
            if !WEATHER_LATITUDES.contains(&latitude) || !WEATHER_LONGITUDES.contains(&longitude) {
                return invalid(format!(
                    "weather: {latitude}, {longitude} is outside the area the rain forecast \
                     covers (Austria and its surroundings, latitude 45.51 to 49.47, \
                     longitude 8.10 to 17.74)"
                ));
            }
            if self.weather.name.trim().is_empty() {
                return invalid("weather.name must not be empty".into());
            }
        }

        if let Some(device) = self.shelly.devices.iter().find(|d| {
            d.host.trim().is_empty() || d.host.contains(['/', ' ']) || d.host.contains("://")
        }) {
            return invalid(format!(
                "shelly.device host {:?} must be a bare host or host:port",
                device.host
            ));
        }
        if let Some(device) = self
            .shelly
            .devices
            .iter()
            .find(|d| d.name.as_ref().is_some_and(|name| name.trim().is_empty()))
        {
            return invalid(format!(
                "shelly.device {:?}: name must not be empty; leave it out to use the device's own",
                device.host
            ));
        }

        match &self.api.token {
            Some(token) if token.expose().len() < MIN_API_TOKEN_LEN => {
                return invalid(format!(
                    "{ENV_API_TOKEN} must be at least {MIN_API_TOKEN_LEN} characters"
                ));
            }
            None if !self.read_only => {
                return invalid(format!(
                    "read_only = false requires {ENV_API_TOKEN}, so that not everyone \
                     on the network can switch devices"
                ));
            }
            _ => {}
        }
        if let Some(host) = self.api.allowed_hosts.iter().find(|host| {
            host.is_empty()
                || !host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        }) {
            return invalid(format!(
                "api.allowed_hosts {host:?} must be a bare host name such as \"hub.example.org\""
            ));
        }
        if self
            .timezone
            .as_deref()
            .is_some_and(|tz| tz.trim().is_empty())
        {
            return invalid("timezone must not be empty".into());
        }

        self.rooms().map_err(ConfigError::Invalid)?;
        self.groups().map_err(ConfigError::Invalid)?;

        let notifications = &self.notifications;
        if let Some(contact) = &notifications.contact
            && !(contact.starts_with("mailto:") && contact.contains('@')
                || contact.starts_with("https://"))
        {
            return invalid(format!(
                "notifications.contact {contact:?} must be a mailto: address or an https:// URL"
            ));
        }
        if let Some(key) = &notifications.vapid_private_key {
            if crate::notify::base64url::decode(key.expose()).is_none_or(|k| k.len() != 32) {
                return invalid(format!(
                    "{ENV_VAPID_PRIVATE_KEY} must be 32 bytes in base64url"
                ));
            }
            if notifications.contact.is_none() {
                return invalid(format!(
                    "{ENV_VAPID_PRIVATE_KEY} is set but notifications.contact is missing"
                ));
            }
        }

        if self.history.retention_days == 0 {
            return invalid("history.retention_days must be at least 1".into());
        }
        if self.recordings.keep_days == 0 || self.recordings.max_gb == 0 {
            return invalid(
                "recordings.keep_days and recordings.max_gb must be at least 1; \
                 set record = false at the camera to record nothing"
                    .into(),
            );
        }
        if self.history.path.as_os_str().is_empty() {
            return invalid("history.path must not be empty".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn parse(text: &str) -> Result<Config, ConfigError> {
        Config::parse(text, no_env)
    }

    fn invalid_message(text: &str) -> String {
        parse(text)
            .expect_err("config should be rejected")
            .to_string()
    }

    #[test]
    fn example_file_is_valid() {
        let config = parse(include_str!("../../../casita.example.toml")).unwrap();
        assert!(config.read_only);
        assert!(config.z2m.enabled);
        assert!(config.shelly.enabled);
        assert_eq!(config.mqtt.unwrap().port, 1883);
        assert_eq!(config.history.retention_days, 30);
    }

    #[test]
    fn empty_file_gives_safe_defaults() {
        let config = parse("").unwrap();
        assert!(config.read_only, "read_only must default to true");
        assert!(config.mqtt.is_none());
        assert!(!config.z2m.enabled);
        assert!(!config.shelly.enabled);
        assert_eq!(config.log.level, LogLevel::Info);
        assert_eq!(config.api.listen.port(), 8080);
    }

    #[test]
    fn recordings_go_next_to_the_history_unless_said_otherwise() {
        let config = parse("[history]\npath = \"/data/casita.db\"").unwrap();
        assert_eq!(config.recordings().dir(), Path::new("/data/recordings"));
        assert_eq!(
            (config.recordings.keep_days, config.recordings.max_gb),
            (14, 10)
        );
        let config = parse("[recordings]\npath = \"/mnt/usb\"\nkeep_days = 3").unwrap();
        assert_eq!(config.recordings().dir(), Path::new("/mnt/usb"));
        assert!(invalid_message("[recordings]\nmax_gb = 0").contains("max_gb"));

        for (extra, records) in [
            ("protocol = \"app\"", true),
            ("protocol = \"app\"\nlenses = 0", false),
            ("protocol = \"app\"\nrecord = false", false),
            ("", false),
        ] {
            let text = format!("[[camera]]\nname = \"Door\"\nhost = \"cam\"\n{extra}");
            let config = Config::parse(&text, |name| {
                (name == ENV_CAMERA_PASSWORD).then(|| "x".into())
            })
            .unwrap();
            assert_eq!(config.cameras[0].records(), records, "{extra}");
        }
    }

    #[test]
    fn control_is_through_tailscale_unless_said_otherwise() {
        for text in ["", "[api]", "[api]\ncontrol_from = \"tailscale\""] {
            let config = parse(text).unwrap();
            assert_eq!(config.api.control_from, ControlFrom::Tailscale, "{text}");
        }
        let config = parse("[api]\ncontrol_from = \"anywhere\"").unwrap();
        assert_eq!(config.api.control_from, ControlFrom::Anywhere);
        assert!(invalid_message("[api]\ncontrol_from = \"lan\"").contains("lan"));
    }

    #[test]
    fn allowed_hosts_are_bare_names() {
        let config = parse("[api]\nallowed_hosts = [\"pi.fritz.box\"]").unwrap();
        assert_eq!(config.api.allowed_hosts, ["pi.fritz.box"]);
        for bad in ["", "*", "http://pi.example", "pi.example:8080"] {
            let message = invalid_message(&format!("[api]\nallowed_hosts = [{bad:?}]"));
            assert!(message.contains("allowed_hosts"), "{bad}: {message}");
        }
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(invalid_message("readonly = false").contains("unknown field"));
        assert!(
            invalid_message("[mqtt]\nhost = \"h\"\npassword = \"x\"").contains("unknown field")
        );
    }

    #[test]
    fn secrets_come_from_env_only() {
        let env = |name: &str| match name {
            ENV_MQTT_PASSWORD => Some("mq".to_string()),
            ENV_SHELLY_PASSWORD => Some("sh".to_string()),
            _ => None,
        };
        let config = Config::parse("[mqtt]\nhost = \"h\"\nusername = \"u\"", env).unwrap();
        assert_eq!(
            config
                .mqtt
                .as_ref()
                .unwrap()
                .password
                .as_ref()
                .unwrap()
                .expose(),
            "mq"
        );
        assert_eq!(config.shelly.password.as_ref().unwrap().expose(), "sh");
        let debug = format!("{config:?}");
        assert!(
            !debug.contains("\"mq\"") && !debug.contains("\"sh\""),
            "{debug}"
        );
    }

    #[test]
    fn empty_env_secret_counts_as_unset() {
        let config = Config::parse("[mqtt]\nhost = \"h\"", |_| Some(String::new())).unwrap();
        assert!(config.mqtt.unwrap().password.is_none());
    }

    #[test]
    fn password_without_username_is_rejected() {
        let err = Config::parse("[mqtt]\nhost = \"h\"", |_| Some("pw".into())).unwrap_err();
        assert!(err.to_string().contains("mqtt.username"));
    }

    #[test]
    fn somfy_is_off_by_default_and_needs_the_bridges_address() {
        let config = Config::parse("", |_| None).unwrap();
        assert!(!config.somfy.enabled);
        assert!(invalid_message("[somfy]\nenabled = true").contains("somfy.host"));

        // No [mqtt] section needed.
        let config =
            Config::parse("[somfy]\nenabled = true\nhost = \"192.168.1.80\"", |_| None).unwrap();
        assert!(config.mqtt.is_none());
        assert_eq!(config.somfy.id, "somfy");
        assert_eq!((config.somfy.http_port, config.somfy.ws_port), (8081, 8080));

        for host in ["", "http://192.168.1.80", "192.168.1.80:8081", "a b"] {
            let text = format!("[somfy]\nenabled = true\nhost = {host:?}");
            assert!(invalid_message(&text).contains("somfy.host"), "{host}");
        }
        let text = "[somfy]\nenabled = true\nhost = \"h\"\nid = \"My shades\"";
        assert!(invalid_message(text).contains("somfy.id"));
        // From when the bridge was read over MQTT.
        let err = Config::parse("[somfy]\nroot_topic = \"somfy\"", |_| None).unwrap_err();
        assert!(err.to_string().contains("root_topic"), "{err}");
    }

    #[test]
    fn weather_needs_a_place_inside_the_forecast_area() {
        let config = Config::parse("", |_| None).unwrap();
        assert!(!config.weather.enabled);
        assert_eq!(config.weather.name, "Wetter");
        assert!(invalid_message("[weather]\nenabled = true").contains("latitude"));
        assert!(
            invalid_message("[weather]\nenabled = true\nlatitude = 52.5\nlongitude = 13.4")
                .contains("outside the area")
        );
        // Swapped by mistake.
        assert!(
            invalid_message("[weather]\nenabled = true\nlatitude = 16.37\nlongitude = 48.21")
                .contains("outside the area")
        );
        let config = Config::parse(
            "[weather]\nenabled = true\nlatitude = 48.21\nlongitude = 16.37\nname = \"Garten\"",
            |_| None,
        )
        .unwrap();
        assert_eq!(config.weather.latitude, Some(48.21));
        assert_eq!(config.weather.name, "Garten");
        // Off: a place outside the area is not looked at.
        assert!(Config::parse("[weather]\nlatitude = 1.0\nlongitude = 1.0", |_| None).is_ok());
    }

    #[test]
    fn radios_need_a_name_a_host_and_distinct_ids() {
        let config = Config::parse(
            "[[radio]]\nname = \"Küche\"\nhost = \"192.168.1.60\"",
            |name| (name == ENV_RADIO_PIN).then(|| "4711".to_owned()),
        )
        .unwrap();
        assert_eq!(config.radios.len(), 1);
        assert_eq!(config.radios[0].device_id(), "Küche");
        let named = Config::parse(
            "[[radio]]\nname = \"Küche\"\nid = \"kueche\"\nhost = \"h\"",
            |_| None,
        )
        .unwrap();
        assert_eq!(named.radios[0].device_id(), "kueche");
        assert!(
            invalid_message("[[radio]]\nname = \"a\"\nid = \"Küche\"\nhost = \"h\"")
                .contains("radio.id")
        );
        assert_eq!(config.radio_pin.as_ref().map(Secret::expose), Some("4711"));
        assert!(Config::parse("", |_| None).unwrap().radio_pin.is_none());

        assert!(invalid_message("[[radio]]\nname = \" \"\nhost = \"h\"").contains("radio.name"));
        assert!(
            invalid_message("[[radio]]\nname = \"a\"\nhost = \"http://h/\"").contains("radio.host")
        );
        assert!(
            invalid_message(
                "[[radio]]\nname = \"Kitchen radio\"\nhost = \"a\"\n[[radio]]\nname = \"KITCHEN RADIO\"\nhost = \"b\""
            )
            .contains("radio.kitchen")
        );
        let err = Config::parse("[[radio]]\nname = \"a\"\nhost = \"h\"", |_| {
            Some("12&value=1".into())
        })
        .unwrap_err();
        assert!(err.to_string().contains(ENV_RADIO_PIN));
    }

    #[test]
    fn cameras_need_a_password_from_the_environment() {
        let password =
            |name: &str| (name == ENV_CAMERA_PASSWORD).then(|| "s3cret \"x\"".to_owned());
        let text = "[[camera]]\nname = \"Haustür\"\nid = \"door\"\nhost = \"192.168.1.70\"";
        let config = Config::parse(text, password).unwrap();
        assert_eq!(config.cameras[0].device_id(), "door");
        assert_eq!(config.cameras[0].user, "admin");
        assert!(config.cameras[0].notify);
        assert_eq!(config.cameras[0].lenses, 1);
        assert_eq!(config.cameras[0].protocol, CameraProtocol::Http);
        let app = Config::parse(&format!("{text}\nprotocol = \"app\""), password).unwrap();
        assert_eq!(app.cameras[0].protocol, CameraProtocol::App);
        assert!(Config::parse(&format!("{text}\nprotocol = \"rtsp\""), password).is_err());
        assert!(!format!("{config:?}").contains("s3cret"));
        assert!(invalid_message(text).contains(ENV_CAMERA_PASSWORD));
        // The password belongs in the environment, not in the file.
        assert!(Config::parse(&format!("{text}\npassword = \"x\""), password).is_err());

        let bad = |extra: &str| {
            Config::parse(&format!("[[camera]]\nname = \"a\"\n{extra}"), password)
                .unwrap_err()
                .to_string()
        };
        assert!(bad("host = \"admin:pw@h\"").contains("camera.host"));
        assert!(bad("host = \"http://h\"").contains("camera.host"));
        assert!(bad("host = \"h\"\nuser = \"a\\\"b\"").contains("camera.user"));
        assert!(bad("host = \"h\"\nlenses = 5").contains("camera.lenses"));
        assert!(bad("host = \"h\"\nid = \"A\"").contains("camera.id"));
        assert!(bad("host = \"h\"\n[[camera]]\nname = \"A\"\nhost = \"i\"").contains("camera.a"));
    }

    #[test]
    fn z2m_needs_mqtt() {
        assert!(invalid_message("[z2m]\nenabled = true").contains("[mqtt]"));
    }

    #[test]
    fn bad_values_are_rejected() {
        let mqtt = "[mqtt]\nhost = \"h\"\n";
        assert!(
            invalid_message(&format!(
                "{mqtt}[z2m]\nenabled = true\nbase_topic = \"a/#\""
            ))
            .contains("base_topic")
        );
        assert!(invalid_message("[history]\nretention_days = 0").contains("retention_days"));
        assert!(invalid_message("[api]\nlisten = \"nope\"").contains("listen"));
        assert!(invalid_message("[log]\nlevel = \"loud\"").contains("level"));
        assert!(invalid_message("[[shelly.device]]\nhost = \"http://1.2.3.4\"").contains("host"));
        assert!(invalid_message("[mqtt]\nhost = \"h\"\nkeepalive_secs = 1").contains("keepalive"));
    }

    #[test]
    fn static_shelly_devices_parse() {
        let config = parse(
            "[shelly]\nenabled = true\nmdns = false\n[[shelly.device]]\nhost = \"192.168.1.50\"\n[[shelly.device]]\nhost = \"192.168.1.51\"\nname = \"Schlafzimmer Rollladen\"",
        )
        .unwrap();
        assert!(!config.shelly.mdns);
        assert_eq!(config.shelly.devices[0].host, "192.168.1.50");
        assert_eq!(config.shelly.devices[0].name, None);
        assert_eq!(
            config.shelly.devices[1].name.as_deref(),
            Some("Schlafzimmer Rollladen")
        );
        assert!(invalid_message("[[shelly.device]]\nhost = \"h\"\nname = \" \"").contains("name"));
    }

    #[test]
    fn going_writable_requires_an_api_token() {
        let token = |value: &'static str| {
            move |name: &str| (name == ENV_API_TOKEN).then(|| value.to_string())
        };
        assert!(invalid_message("read_only = false").contains(ENV_API_TOKEN));
        let err = Config::parse("read_only = false", token("short")).unwrap_err();
        assert!(err.to_string().contains("at least 16"));

        let config = Config::parse("read_only = false", token("0123456789abcdef")).unwrap();
        assert!(!config.read_only);
        assert_eq!(
            config.api.token.as_ref().unwrap().expose(),
            "0123456789abcdef"
        );
        assert!(!format!("{config:?}").contains("0123456789abcdef"));
        // A token alone does not make the hub writable.
        assert!(
            Config::parse("", token("0123456789abcdef"))
                .unwrap()
                .read_only
        );
        assert!(invalid_message("[api]\ntoken = \"x\"").contains("unknown field"));
    }

    #[test]
    fn automations_and_timezone_are_carried_through() {
        let config = parse(
            "timezone = \"Europe/Vienna\"\n[[automation]]\nname = \"a\"\n[[automation]]\nname = \"b\"",
        )
        .unwrap();
        assert_eq!(config.timezone.as_deref(), Some("Europe/Vienna"));
        assert_eq!(config.automations.len(), 2);
        assert!(invalid_message("timezone = \" \"").contains("timezone"));
    }

    #[test]
    fn rooms_are_validated() {
        let config = parse(
            "[dashboard]\nhidden = [\"*.linkquality\"]\n\
             [[room]]\nname = \"Bath\"\nmembers = [\"z2m.0x01\"]",
        )
        .unwrap();
        assert_eq!(config.rooms.len(), 1);
        config.rooms().unwrap();
        assert!(invalid_message("[[room]]\nname = \"\"").contains("room name"));
        assert!(invalid_message("[[room]]\nname = \"A\"\nmembers = [\"x\"]").contains("neither"));
    }

    #[test]
    fn groups_are_validated() {
        let config =
            parse("[[group]]\nname = \"First floor\"\nmembers = [\"somfy.somfy.shade_1\"]")
                .unwrap();
        assert_eq!(config.groups.len(), 1);
        config.groups().unwrap();
        assert!(invalid_message("[[group]]\nname = \"A\"\nmembers = []").contains("no members"));
        assert!(invalid_message("[[group]]\nname = \"A\"").contains("members"));
    }

    #[test]
    fn push_needs_a_valid_key_and_a_contact() {
        let key = |value: &'static str| {
            move |name: &str| (name == ENV_VAPID_PRIVATE_KEY).then(|| value.to_string())
        };
        let good = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
        let contact = "[notifications]\ncontact = \"mailto:me@example.com\"";
        let config = Config::parse(contact, key(good)).unwrap();
        assert!(config.notifications.vapid_private_key.is_some());
        assert!(!format!("{config:?}").contains(good));
        assert!(
            parse(contact)
                .unwrap()
                .notifications
                .vapid_private_key
                .is_none()
        );

        let err = Config::parse("", key(good)).unwrap_err().to_string();
        assert!(err.contains("notifications.contact"), "{err}");
        let err = Config::parse(contact, key("tooshort"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("32 bytes"), "{err}");
        assert!(invalid_message("[notifications]\ncontact = \"me\"").contains("mailto:"));
        assert!(
            invalid_message("[notifications]\nvapid_private_key = \"x\"").contains("unknown field")
        );
    }
}
