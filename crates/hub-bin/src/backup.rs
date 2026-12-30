//! How the nightly backup went. A script makes it (`deploy/backup.sh`),
//! because it needs files that the hub may not read. It leaves one line
//! behind: `ok <seconds since 1970>` or `failed <seconds> <reason>`.

use std::path::PathBuf;
use std::time::Duration;

use hub_core::entity::Timestamp;
use hub_core::notify::Notifier;
use hub_core::shutdown::Shutdown;
use hub_core::status::Reporter;

/// Where that line is. Without it nobody makes backups.
pub const ENV_STATUS: &str = "CASITA_BACKUP_STATUS";
const LOOK_EVERY: Duration = Duration::from_secs(15 * 60);
/// One may be missed, when the Pi was off at night.
const LONGEST_WAIT: i64 = 3 * 86_400;

/// `Err` says what is wrong, in the words of the household.
fn judge(line: &str, now: i64) -> Result<(), String> {
    let mut words = line.trim().splitn(3, ' ');
    let how = words.next().unwrap_or_default();
    let at: Option<i64> = words.next().and_then(|at| at.parse().ok());
    match (how, at) {
        ("ok", Some(at)) if now - at <= LONGEST_WAIT => Ok(()),
        ("ok", Some(at)) => Err(format!(
            "Die letzte Sicherung ist {} Tage alt.",
            (now - at) / 86_400
        )),
        ("failed", _) => Err(words.next().unwrap_or("Unbekannter Fehler.").to_owned()),
        _ => Err("Der Stand der Sicherung ist nicht lesbar.".to_owned()),
    }
}

/// Looks now and then, and tells the household once when it goes wrong.
pub async fn watch(file: PathBuf, status: Reporter, notifier: Notifier, shutdown: Shutdown) {
    let mut look = tokio::time::interval(LOOK_EVERY);
    let mut told = false;
    loop {
        tokio::select! {
            () = shutdown.requested() => return,
            _ = look.tick() => {}
        }
        // Until the first night there is none.
        let Ok(line) = tokio::fs::read_to_string(&file).await else {
            continue;
        };
        match judge(&line, Timestamp::now().millis() / 1000) {
            Ok(()) => {
                status.up();
                told = false;
            }
            Err(problem) => {
                status.down(&*problem);
                if !std::mem::replace(&mut told, true) {
                    notifier.send("backup", "Keine Sicherung", &problem);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_counts_for_three_days() {
        let now = 1_800_000_000;
        assert_eq!(judge(&format!("ok {}\n", now - 86_400), now), Ok(()));
        let old = judge(&format!("ok {}", now - 5 * 86_400), now).unwrap_err();
        assert!(old.contains("5 Tage"), "{old}");
        assert_eq!(
            judge(&format!("failed {now} Kein Platz mehr."), now),
            Err("Kein Platz mehr.".into())
        );
        for odd in ["", "ok", "ok soon", "nonsense 12"] {
            assert!(judge(odd, now).is_err(), "{odd}");
        }
    }
}
