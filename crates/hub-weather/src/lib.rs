//! Rain from GeoSphere Austria's nowcast: a forecast in 15-minute steps
//! on a 1 km grid, refreshed every 15 minutes. Read-only by nature.

mod adapter;
mod nowcast;

pub use adapter::{WeatherAdapter, WeatherError};
pub use nowcast::{Nowcast, NowcastError, Rain};
