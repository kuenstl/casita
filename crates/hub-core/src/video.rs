//! Live video on its way from a camera to whoever watches it.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{broadcast, watch};

/// So many packets a viewer may be behind (at two a second, some seconds)
/// before it starts afresh with the newest picture.
const BACKLOG: usize = 16;
/// Far more than one key frame and what follows until the next. A camera
/// that sends no more key frames must not fill the memory.
const MAX_START_BYTES: usize = 32 * 1024 * 1024;

/// Some frames of video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub bytes: Bytes,
    /// Whether playing can begin here.
    pub key: bool,
}

/// What a viewer gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Watched {
    /// The video begins, or begins anew: what came before is over.
    Start {
        /// As browsers name it, e.g. `avc1.4d001e`.
        codec: Arc<str>,
        /// What a player needs before the first packet.
        init: Bytes,
    },
    Packet(Bytes),
}

/// Enough to begin playing now.
#[derive(Debug, Default)]
struct Current {
    start: Option<Watched>,
    /// From the newest key frame on.
    packets: Vec<Bytes>,
    bytes: usize,
}

#[derive(Debug)]
struct Shared {
    current: Mutex<Current>,
    viewers: watch::Sender<usize>,
    live: broadcast::Sender<Watched>,
}

/// One stream of video. Clones are the same stream.
#[derive(Debug, Clone)]
pub struct Feed(Arc<Shared>);

impl Default for Feed {
    fn default() -> Self {
        Self(Arc::new(Shared {
            current: Mutex::default(),
            viewers: watch::Sender::new(0),
            live: broadcast::Sender::new(BACKLOG),
        }))
    }
}

impl Feed {
    fn current(&self) -> MutexGuard<'_, Current> {
        self.0
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The camera begins to send.
    pub fn start(&self, codec: &str, init: Bytes) {
        let start = Watched::Start {
            codec: codec.into(),
            init,
        };
        let mut current = self.current();
        *current = Current {
            start: Some(start.clone()),
            ..Current::default()
        };
        // Under the lock, so that no viewer sees it twice or not at all.
        let _ = self.0.live.send(start);
    }

    pub fn send(&self, packet: Packet) {
        let mut current = self.current();
        if current.start.is_none() {
            return;
        }
        if packet.key || current.bytes > MAX_START_BYTES {
            current.packets.clear();
            current.bytes = 0;
        }
        // Without a key frame before it, it is no use to a new viewer.
        if packet.key || !current.packets.is_empty() {
            current.bytes += packet.bytes.len();
            current.packets.push(packet.bytes.clone());
        }
        let _ = self.0.live.send(Watched::Packet(packet.bytes));
    }

    /// The camera is away. New viewers wait instead of seeing old pictures.
    pub fn stop(&self) {
        *self.current() = Current::default();
    }

    pub fn watch(&self) -> Viewer {
        self.0.viewers.send_modify(|viewers| *viewers += 1);
        let (waiting, live) = self.join();
        Viewer {
            feed: self.clone(),
            waiting,
            live,
        }
    }

    fn join(&self) -> (std::vec::IntoIter<Watched>, broadcast::Receiver<Watched>) {
        let current = self.current();
        let packets = current.packets.iter().cloned().map(Watched::Packet);
        let waiting: Vec<_> = current.start.iter().cloned().chain(packets).collect();
        (waiting.into_iter(), self.0.live.subscribe())
    }

    /// Returns once somebody watches.
    pub async fn wanted(&self) {
        let _ = self.0.viewers.subscribe().wait_for(|n| *n > 0).await;
    }

    /// Returns once nobody has watched for this long.
    pub async fn unwanted_for(&self, time: Duration) {
        let mut viewers = self.0.viewers.subscribe();
        loop {
            let _ = viewers.wait_for(|n| *n == 0).await;
            let back = viewers.wait_for(|n| *n > 0);
            if tokio::time::timeout(time, back).await.is_err() {
                return;
            }
        }
    }
}

/// Somebody watching a [`Feed`], until dropped.
#[derive(Debug)]
pub struct Viewer {
    feed: Feed,
    waiting: std::vec::IntoIter<Watched>,
    live: broadcast::Receiver<Watched>,
}

impl Viewer {
    /// The next part, as soon as there is one. Whoever is too slow starts
    /// afresh. Nothing is lost when the future is dropped.
    pub async fn next(&mut self) -> Watched {
        loop {
            if let Some(waiting) = self.waiting.next() {
                return waiting;
            }
            match self.live.recv().await {
                Ok(watched) => return watched,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    (self.waiting, self.live) = self.feed.join();
                }
                // Not while `feed` holds the sender.
                Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
            }
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.feed.0.viewers.send_modify(|viewers| *viewers -= 1);
    }
}

/// The two pictures of one lens.
#[derive(Debug, Clone, Default)]
pub struct LensFeeds {
    pub large: Feed,
    /// In a format every browser plays.
    pub small: Feed,
}

/// A camera whose video can be watched.
#[derive(Debug, Clone, Default)]
pub struct CameraFeeds {
    pub id: String,
    pub name: String,
    pub lenses: Vec<LensFeeds>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(name: &'static str, key: bool) -> Packet {
        Packet {
            bytes: Bytes::from_static(name.as_bytes()),
            key,
        }
    }

    /// What is there without waiting, as text.
    fn seen(viewer: &mut Viewer) -> Vec<String> {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let mut seen = Vec::new();
        loop {
            let next = std::pin::pin!(viewer.next());
            match std::future::Future::poll(next, &mut context) {
                std::task::Poll::Ready(Watched::Start { codec, .. }) => {
                    seen.push(format!("start {codec}"));
                }
                std::task::Poll::Ready(Watched::Packet(bytes)) => {
                    seen.push(String::from_utf8(bytes.to_vec()).unwrap());
                }
                std::task::Poll::Pending => return seen,
            }
        }
    }

    #[tokio::test]
    async fn a_viewer_begins_at_the_newest_key_frame() {
        let feed = Feed::default();
        let mut early = feed.watch();
        assert!(seen(&mut early).is_empty());
        feed.send(packet("before the start", true));
        feed.start("avc1", Bytes::new());
        for (name, key) in [("a1", true), ("a2", false), ("b1", true), ("b2", false)] {
            feed.send(packet(name, key));
        }
        let mut late = feed.watch();
        assert_eq!(seen(&mut early), ["start avc1", "a1", "a2", "b1", "b2"]);
        assert_eq!(seen(&mut late), ["start avc1", "b1", "b2"]);
        feed.send(packet("b3", false));
        assert_eq!(seen(&mut late), ["b3"]);

        feed.stop();
        assert!(seen(&mut feed.watch()).is_empty());
        feed.start("hvc1", Bytes::new());
        assert_eq!(seen(&mut late), ["start hvc1"]);
    }

    #[tokio::test]
    async fn a_slow_viewer_starts_afresh() {
        let feed = Feed::default();
        let mut slow = feed.watch();
        feed.start("avc1", Bytes::new());
        for _ in 0..BACKLOG {
            feed.send(packet("old", true));
        }
        feed.send(packet("new", true));
        assert_eq!(seen(&mut slow), ["start avc1", "new"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_feed_knows_whether_it_is_watched() {
        let feed = Feed::default();
        let short = Duration::from_millis(10);
        let wait = |feed: &Feed| {
            let feed = feed.clone();
            async move { tokio::time::timeout(short, feed.wanted()).await.is_ok() }
        };
        assert!(!wait(&feed).await);
        let viewer = feed.watch();
        assert!(wait(&feed).await);
        let gone = tokio::spawn({
            let feed = feed.clone();
            async move { feed.unwanted_for(short).await }
        });
        tokio::time::sleep(short * 5).await;
        assert!(!gone.is_finished());
        drop(viewer);
        // A page loaded anew.
        tokio::time::sleep(short / 2).await;
        let viewer = feed.watch();
        tokio::time::sleep(short * 5).await;
        assert!(!gone.is_finished());
        drop(viewer);
        gone.await.unwrap();
    }
}
