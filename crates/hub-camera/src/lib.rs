//! Dahua cameras over their local HTTP interface: the event stream
//! (motion, person detected), still pictures and video. The hub only ever reads
//! from a camera; it changes nothing on it.

mod adapter;
pub mod certificates;
pub mod check;
pub mod dhip;
pub mod digest;
mod events;
mod live;
mod md5;
mod mp4;
mod recording;
pub mod relay;
mod still;
pub mod video;

pub use adapter::{Camera, CameraAdapter, CameraError, CameraOptions, CameraSpec, Protocol};
pub use events::{Event, EventParser};
