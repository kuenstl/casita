//! Finds Shelly devices on the local network via mDNS (`_shelly._tcp`).

use hub_core::shutdown::Shutdown;
use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent};
use tokio::sync::mpsc;
use tracing::{debug, warn};

pub const SERVICE_TYPE: &str = "_shelly._tcp.local.";

/// A device announced on the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovered {
    /// mDNS instance name, e.g. `shelly1minig4-aabbccddeeff`. Stable per
    /// device, so a changed IP address updates the existing connection.
    pub name: String,
    /// `ip:port` of the device's HTTP/WebSocket server.
    pub address: String,
}

/// Converts a resolved service; `None` for Gen1 devices (no RPC) and for
/// announcements without an IPv4 address.
pub fn discovered(service: &ResolvedService) -> Option<Discovered> {
    let generation = service
        .get_property_val_str("gen")
        .and_then(|g| g.parse::<u32>().ok());
    // Gen1 devices do not set `gen` and normally do not use this service
    // type; anything explicitly below 2 cannot speak RPC.
    if generation.is_some_and(|g| g < 2) {
        return None;
    }
    let instance = service
        .fullname
        .strip_suffix(SERVICE_TYPE)?
        .trim_end_matches('.');
    let ip = service.get_addresses_v4().into_iter().min()?;
    Some(Discovered {
        name: instance.to_ascii_lowercase(),
        address: format!("{ip}:{}", service.port),
    })
}

/// Starts browsing. Devices are re-reported whenever they re-announce,
/// which is how a changed IP address is noticed.
pub fn spawn(shutdown: Shutdown) -> Result<mpsc::Receiver<Discovered>, mdns_sd::Error> {
    let daemon = ServiceDaemon::new()?;
    let events = daemon.browse(SERVICE_TYPE)?;
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = shutdown.requested() => break,
                event = events.recv_async() => match event {
                    Ok(ServiceEvent::ServiceResolved(service)) => {
                        match discovered(&service) {
                            Some(found) => {
                                debug!(name = %found.name, address = %found.address, "mdns: shelly found");
                                if tx.send(found).await.is_err() {
                                    break;
                                }
                            }
                            None => debug!(fullname = %service.fullname, "mdns: ignored"),
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!("mdns browsing stopped: {err}");
                        break;
                    }
                },
            }
        }
        let _ = daemon.shutdown();
    });
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdns_sd::ServiceInfo;

    fn service(instance: &str, ip: &str, port: u16, txt: &[(&str, &str)]) -> ResolvedService {
        ServiceInfo::new(SERVICE_TYPE, instance, "host.local.", ip, port, txt)
            .unwrap()
            .as_resolved_service()
    }

    #[test]
    fn gen4_device_is_reported_with_address() {
        let found = discovered(&service(
            "Shelly1MiniG4-AABBCCDDEEFF",
            "192.168.1.50",
            80,
            &[("gen", "4"), ("app", "Mini1G4"), ("ver", "1.6.0")],
        ));
        assert_eq!(
            found,
            Some(Discovered {
                name: "shelly1minig4-aabbccddeeff".into(),
                address: "192.168.1.50:80".into(),
            })
        );
    }

    #[test]
    fn gen1_and_addressless_services_are_ignored() {
        assert_eq!(
            discovered(&service(
                "shelly1-aabbcc",
                "192.168.1.51",
                80,
                &[("gen", "1")]
            )),
            None
        );
        assert_eq!(
            discovered(&service("shellyplus1-aabbcc", "", 80, &[("gen", "2")])),
            None
        );
    }

    #[test]
    fn missing_gen_is_accepted() {
        assert!(discovered(&service("shellyplus1-aabbcc", "10.0.0.2", 80, &[])).is_some());
    }
}
