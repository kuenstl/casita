//! The adapter against a pretend weather service.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use hub_core::config::WeatherConfig;
use hub_core::entity::{EntityId, EntityState, SensorValue};
use hub_core::shutdown;
use hub_core::status::StatusBoard;
use hub_core::store::StateStore;
use hub_weather::WeatherAdapter;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What the pretend service answers next: (status line, body).
type Answer = Arc<Mutex<(&'static str, String)>>;

/// A recorded nowcast moved in time so that it starts now.
fn nowcast(amounts: [f64; 12]) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let quarter = now - now % 900;
    let times: Vec<String> = (1..=12).map(|step| iso(quarter + step * 900)).collect();
    serde_json::json!({
        "reference_time": iso(quarter),
        "timestamps": times,
        "features": [{
            "type": "Feature",
            "geometry": {"type": "Point", "coordinates": [16.37, 48.21]},
            "properties": {"parameters": {"rr": {
                "name": "precipitation sum", "unit": "kg m-2", "data": amounts
            }}}
        }]
    })
    .to_string()
}

/// Unix seconds as the service writes times: `2026-12-20T14:00+00:00`.
fn iso(seconds: u64) -> String {
    let days = seconds / 86_400;
    let (hour, minute) = (seconds % 86_400 / 3600, seconds % 3600 / 60);
    // Civil date from days since 1970 (Howard Hinnant's civil_from_days).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}+00:00")
}

async fn serve(answer: Answer) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/nowcast", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0; 4096];
            let read = socket.read(&mut buffer).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
            seen.lock()
                .unwrap()
                .push(request.lines().next().unwrap_or("").to_owned());
            let (status, body) = answer.lock().unwrap().clone();
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (address, requests)
}

fn config() -> WeatherConfig {
    WeatherConfig {
        enabled: true,
        latitude: Some(48.21),
        longitude: Some(16.37),
        name: "Wetter".into(),
    }
}

fn number(store: &StateStore, key: &str) -> Option<(f64, bool)> {
    let entity = store.get(&EntityId::new("weather", "geosphere", key))?;
    match entity.state.as_ref()? {
        EntityState::Sensor {
            value: SensorValue::Number(number),
        } => Some((*number, entity.available)),
        _ => None,
    }
}

async fn until(what: &str, mut holds: impl FnMut() -> bool) {
    for _ in 0..200 {
        if holds() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never happened: {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn mirrors_rain_and_follows_new_answers() {
    // The same in every step, so a quarter hour ending mid-test changes nothing.
    let amounts = [0.5; 12];
    let answer: Answer = Arc::new(Mutex::new(("200 OK", nowcast(amounts))));
    let (address, requests) = serve(Arc::clone(&answer)).await;
    let store = StateStore::new(64);
    let (trigger, shutdown) = shutdown::channel();
    let adapter = WeatherAdapter::new(store.clone(), &config(), None)
        .unwrap()
        .for_test(&address, 48.21, 16.37);
    let task = tokio::spawn(adapter.run(shutdown));

    until("first rain value", || number(&store, "rain").is_some()).await;
    assert_eq!(number(&store, "rain"), Some((2.0, true)));
    assert_eq!(number(&store, "rain_next_hour"), Some((2.0, true)));
    let entity = store
        .get(&EntityId::new("weather", "geosphere", "rain"))
        .unwrap();
    assert_eq!(entity.info.name, "Wetter rain");
    assert_eq!(entity.info.unit.as_deref(), Some("mm/h"));
    assert!(entity.info.commands.is_empty());
    assert_eq!(
        requests.lock().unwrap()[0],
        "GET /nowcast?parameters=rr&lat_lon=48.21,16.37&output_format=geojson HTTP/1.1"
    );

    *answer.lock().unwrap() = ("200 OK", nowcast([0.0; 12]));
    until("dry again", || number(&store, "rain") == Some((0.0, true))).await;
    assert_eq!(number(&store, "rain_next_hour"), Some((0.0, true)));

    trigger.trigger();
    task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn goes_unavailable_when_answers_stop_and_recovers() {
    let answer: Answer = Arc::new(Mutex::new(("200 OK", nowcast([0.1; 12]))));
    let (address, _) = serve(Arc::clone(&answer)).await;
    let store = StateStore::new(64);
    let (trigger, shutdown) = shutdown::channel();
    let adapter = WeatherAdapter::new(store.clone(), &config(), None)
        .unwrap()
        .for_test(&address, 48.21, 16.37);
    let task = tokio::spawn(adapter.run(shutdown));
    until("first rain value", || {
        number(&store, "rain") == Some((0.4, true))
    })
    .await;

    // The service refuses: the last value stays, but is no longer trusted.
    *answer.lock().unwrap() = (
        "400 Bad Request",
        r#"{"detail":"Requested point is outside of dataset bounds!"}"#.into(),
    );
    until("unavailable", || {
        number(&store, "rain") == Some((0.4, false))
    })
    .await;
    assert_eq!(number(&store, "rain_next_hour"), Some((0.4, false)));

    // Nonsense instead of a nowcast is no better.
    *answer.lock().unwrap() = ("200 OK", "<html>maintenance</html>".into());
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(number(&store, "rain"), Some((0.4, false)));

    *answer.lock().unwrap() = ("200 OK", nowcast([0.2; 12]));
    until("available again", || {
        number(&store, "rain") == Some((0.8, true))
    })
    .await;

    trigger.trigger();
    task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_is_reported_without_saying_where_the_house_is() {
    let board = StatusBoard::default();
    let (trigger, shutdown) = shutdown::channel();
    // Nothing listens there.
    let adapter = WeatherAdapter::new(StateStore::new(64), &config(), None)
        .unwrap()
        .for_test("http://127.0.0.1:1/nowcast", 48.21, 16.37)
        .with_status(board.part("weather"));
    let task = tokio::spawn(adapter.run(shutdown));
    until("the failure", || !board.problems().is_empty()).await;
    let problem = board.problems().remove(0).last_problem.unwrap();
    assert!(problem.message.contains("cannot be reached"));
    assert!(!problem.message.contains("48.21"), "{}", problem.message);
    trigger.trigger();
    task.await.unwrap();
}

#[tokio::test]
async fn needs_a_place() {
    let config = WeatherConfig {
        latitude: None,
        ..config()
    };
    assert!(WeatherAdapter::new(StateStore::new(8), &config, None).is_err());
}
