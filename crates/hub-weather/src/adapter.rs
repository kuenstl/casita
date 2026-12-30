//! Asks the weather service on a timer and mirrors the answer as two
//! sensors.

use std::sync::Arc;
use std::time::Duration;

use hub_core::body::LimitedBody;
use hub_core::config::WeatherConfig;
use hub_core::entity::{
    DeviceInfo, EntityId, EntityInfo, EntityKind, EntityState, SensorValue, Timestamp,
};
use hub_core::record::Recorder;
use hub_core::shutdown::Shutdown;
use hub_core::status::Reporter;
use hub_core::store::StateStore;
use tracing::{debug, info, warn};

use crate::nowcast::{Nowcast, NowcastError};

const ADAPTER: &str = "weather";
const DEVICE: &str = "geosphere";
const SERVICE: &str =
    "https://dataset.api.hub.geosphere.at/v1/timeseries/forecast/nowcast-v1-15min-1km";
/// The nowcast is recomputed every 15 minutes; asking every 5 keeps the
/// delay short and stays far below the service's limit of 240 an hour.
const FETCH_EVERY: Duration = Duration::from_secs(5 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// The values move on to the next quarter hour between two answers.
const TICK: Duration = Duration::from_secs(30);
/// Without a fresh answer for this long the sensors go unavailable: a
/// forecast that old must not keep an awning out.
const STALE_AFTER: Duration = Duration::from_secs(30 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// An answer is a few kilobytes.
const MAX_ANSWER_BYTES: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum WeatherError {
    #[error("cannot set up the HTTPS client: {0}")]
    Client(#[source] reqwest::Error),
    #[error("weather.latitude and weather.longitude are required")]
    NoPlace,
    #[error("the weather service cannot be reached: {0}")]
    Request(#[source] reqwest::Error),
    #[error("the weather service answered {status}: {detail}")]
    Refused { status: u16, detail: String },
    #[error("the weather service sent far more than a forecast")]
    TooLarge,
    #[error(transparent)]
    Nowcast(#[from] NowcastError),
}

pub struct WeatherAdapter {
    store: StateStore,
    client: reqwest::Client,
    url: String,
    name: String,
    recorder: Option<Arc<Recorder>>,
    timing: Timing,
    status: Reporter,
}

#[derive(Debug, Clone, Copy)]
struct Timing {
    fetch_every: Duration,
    retry_after: Duration,
    tick: Duration,
    stale_after: Duration,
}

impl WeatherAdapter {
    pub fn new(
        store: StateStore,
        config: &WeatherConfig,
        recorder: Option<Arc<Recorder>>,
    ) -> Result<Self, WeatherError> {
        let (Some(latitude), Some(longitude)) = (config.latitude, config.longitude) else {
            return Err(WeatherError::NoPlace);
        };
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(WeatherError::Client)?;
        Ok(Self {
            store,
            client,
            url: url(SERVICE, latitude, longitude),
            name: config.name.clone(),
            recorder,
            timing: Timing {
                fetch_every: FETCH_EVERY,
                retry_after: RETRY_AFTER,
                tick: TICK,
                stale_after: STALE_AFTER,
            },
            status: Reporter::default(),
        })
    }

    /// Reports whether the weather service answers.
    pub fn with_status(mut self, status: Reporter) -> Self {
        self.status = status;
        self
    }

    /// Points the adapter at another server and shortens every wait.
    #[doc(hidden)]
    pub fn for_test(mut self, service: &str, latitude: f64, longitude: f64) -> Self {
        self.url = url(service, latitude, longitude);
        self.timing = Timing {
            fetch_every: Duration::from_millis(100),
            retry_after: Duration::from_millis(50),
            tick: Duration::from_millis(20),
            stale_after: Duration::from_millis(400),
        };
        self
    }

    fn entity(key: &str) -> EntityId {
        EntityId::new(ADAPTER, DEVICE, key)
    }

    fn register(&self) {
        for (key, label, unit) in [
            ("rain", "rain", "mm/h"),
            ("rain_next_hour", "rain next hour", "mm"),
        ] {
            self.store.upsert(EntityInfo {
                id: Self::entity(key),
                kind: EntityKind::Sensor,
                name: format!("{} {label}", self.name),
                device: DeviceInfo {
                    name: self.name.clone(),
                    manufacturer: Some("GeoSphere Austria".into()),
                    model: Some("Nowcast 15 min, 1 km".into()),
                },
                class: Some(key.into()),
                unit: Some(unit.into()),
                commands: Vec::new(),
            });
        }
    }

    async fn fetch(&self) -> Result<Nowcast, WeatherError> {
        let mut response = self
            .client
            .get(&self.url)
            .send()
            .await
            .map_err(request_error)?;
        let status = response.status();
        let mut body = LimitedBody::new(MAX_ANSWER_BYTES);
        while let Some(chunk) = response.chunk().await.map_err(request_error)? {
            body.push(&chunk).map_err(|_| WeatherError::TooLarge)?;
        }
        let body = body.into_text();
        if let Some(recorder) = &self.recorder {
            recorder.record(ADAPTER, "nowcast", body.as_bytes());
        }
        if !status.is_success() {
            let detail = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|json| json.get("detail")?.as_str().map(str::to_owned))
                .unwrap_or_else(|| "no detail".into());
            return Err(WeatherError::Refused {
                status: status.as_u16(),
                detail,
            });
        }
        Ok(Nowcast::parse(&body)?)
    }

    /// Writes what the nowcast says about this moment, or marks the
    /// sensors unavailable when it says nothing trustworthy.
    fn publish(&self, nowcast: Option<&Nowcast>, fresh: bool) {
        let now = Timestamp::now();
        let rain = nowcast
            .filter(|_| fresh)
            .and_then(|nowcast| nowcast.rain_at(now.millis()));
        let Some(rain) = rain else {
            self.store
                .set_available_where(|id| id.adapter() == ADAPTER, false, now);
            return;
        };
        for (key, value) in [("rain", rain.rate), ("rain_next_hour", rain.next_hour)] {
            let Some(value) = SensorValue::number(value) else {
                continue;
            };
            if let Err(err) =
                self.store
                    .set_state(&Self::entity(key), EntityState::Sensor { value }, now)
            {
                warn!(%err, "cannot store the rain value");
            }
        }
    }

    pub async fn run(self, shutdown: Shutdown) {
        self.register();
        let timing = self.timing;
        let mut nowcast: Option<Nowcast> = None;
        let mut last_answer: Option<tokio::time::Instant> = None;
        let mut next_fetch = tokio::time::Instant::now();
        let mut failing = false;
        loop {
            if tokio::time::Instant::now() >= next_fetch {
                let fetched = tokio::select! {
                    fetched = self.fetch() => fetched,
                    () = shutdown.requested() => return,
                };
                match fetched {
                    Ok(fresh) => {
                        if failing || nowcast.is_none() {
                            info!("rain forecast received");
                        } else {
                            debug!("rain forecast received");
                        }
                        failing = false;
                        self.status.up();
                        nowcast = Some(fresh);
                        last_answer = Some(tokio::time::Instant::now());
                        next_fetch = tokio::time::Instant::now() + timing.fetch_every;
                    }
                    Err(err) => {
                        // Once per outage; the retries would fill the log.
                        if !failing {
                            warn!(%err, "no rain forecast; trying again every minute");
                        }
                        failing = true;
                        self.status.down(err.to_string());
                        next_fetch = tokio::time::Instant::now() + timing.retry_after;
                    }
                }
            }
            let fresh = last_answer.is_some_and(|at| at.elapsed() < timing.stale_after);
            self.publish(nowcast.as_ref(), fresh);
            tokio::select! {
                () = tokio::time::sleep(timing.tick) => {}
                () = shutdown.requested() => return,
            }
        }
    }
}

/// Without the address, which says where the house is.
fn request_error(err: reqwest::Error) -> WeatherError {
    WeatherError::Request(err.without_url())
}

fn url(service: &str, latitude: f64, longitude: f64) -> String {
    format!("{service}?parameters=rr&lat_lon={latitude},{longitude}&output_format=geojson")
}
