use super::{MobileConnection, MobileProfile};
use anyhow::{ensure, Context, Result};
use futures_util::{stream::FuturesUnordered, StreamExt};
use polar_station_protocol::mobile_wire::{
    MobileAddressV1, MobileNetworkV1, MOBILE_ADDRESS_LIMIT, MOBILE_SERVICE_PORT,
};
use std::{
    collections::{HashSet, VecDeque},
    future::Future,
    net::SocketAddr,
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{sleep_until, timeout, Instant},
};

const ROUTE_STAGGER: Duration = Duration::from_millis(150);
const TAILSCALE_DELAY: Duration = Duration::from_millis(300);
const DISCOVERY_WINDOW: Duration = Duration::from_secs(2);
const MAX_PARALLEL_ROUTES: usize = 2;

#[derive(Default, serde::Serialize)]
pub struct DialTimings {
    pub resolve_ms: u128,
    pub tcp_ms: u128,
    pub tls_ms: u128,
    pub websocket_ms: u128,
    pub activate_ms: u128,
}

pub struct ConnectedRoute {
    pub connection: MobileConnection,
    pub address: MobileAddressV1,
    pub learned: Vec<MobileAddressV1>,
    pub timings: DialTimings,
}

pub async fn socket_addresses(address: &str) -> Result<Vec<SocketAddr>> {
    if let Ok(socket) = address.parse() {
        ensure!(
            MobileAddressV1::from_socket(socket).validate(),
            "Invalid Station address"
        );
        return Ok(vec![socket]);
    }
    let (host, port) = address.rsplit_once(':').context("Enter a host and port")?;
    let port = port.parse()?;
    let route = MobileAddressV1 {
        network: MobileNetworkV1::LocalNetwork,
        host: host.into(),
        port,
    };
    ensure!(route.validate(), "Invalid Station address");
    Ok(timeout(
        Duration::from_secs(3),
        tokio::net::lookup_host((host, port)),
    )
    .await?
    .context("Could not resolve the Station address")?
    .take(4)
    .collect())
}

pub async fn connect_routes(
    profile: &MobileProfile,
    exact: Option<MobileAddressV1>,
    saved: Vec<MobileAddressV1>,
    discovered: Vec<MobileAddressV1>,
    mut hints: watch::Receiver<Vec<MobileAddressV1>>,
) -> Result<ConnectedRoute> {
    ensure!(
        discovered.len() <= MOBILE_ADDRESS_LIMIT,
        "Too many discovered Station addresses"
    );
    if let Some(route) = exact {
        ensure!(route.validate(), "Enter a valid host and port");
        return dial(profile, route).await;
    }
    let pairing = MobileAddressV1::from_socket(profile.address);
    let service = MobileAddressV1 {
        port: MOBILE_SERVICE_PORT,
        ..pairing.clone()
    };
    let (first, remaining) = saved.split_at(saved.len().min(1));
    let initial_hints = hints.borrow_and_update().clone();
    let candidates = first
        .iter()
        .cloned()
        .chain(discovered)
        .chain(initial_hints)
        .chain(remaining.iter().cloned())
        .chain(profile.addresses.iter().cloned())
        .chain([service, pairing]);
    race_routes(candidates, hints, |route| dial(profile, route)).await
}

fn permanent_connection_error(error: &anyhow::Error) -> bool {
    matches!(error.to_string().split(':').next(), Some("grant_revoked" | "mobile_version_mismatch"))
}

async fn dial(profile: &MobileProfile, route: MobileAddressV1) -> Result<ConnectedRoute> {
    let mut error = anyhow::anyhow!("No Station address is reachable");
    let started = Instant::now();
    let sockets = socket_addresses(&route.authority()).await?;
    let resolve_ms = started.elapsed().as_millis();
    for socket in sockets {
        match timeout(Duration::from_secs(4), async {
            let (mut connection, mut timings) =
                MobileConnection::connect_timed(profile, socket).await?;
            let started = Instant::now();
            let activated = connection.activate(profile.offer_id).await?;
            timings.resolve_ms = resolve_ms;
            timings.activate_ms = started.elapsed().as_millis();
            let known = activated
                .get("addresses")
                .cloned()
                .and_then(|routes| serde_json::from_value(routes).ok())
                .unwrap_or_default();
            Ok::<_, anyhow::Error>((connection, known, timings))
        })
        .await
        {
            Ok(Ok((connection, learned, timings))) => {
                return Ok(ConnectedRoute {
                    connection,
                    address: route,
                    learned,
                    timings,
                });
            }
            Ok(Err(next)) if permanent_connection_error(&next) => return Err(next),
            Ok(Err(next)) => error = next,
            Err(_) => error = anyhow::anyhow!("Connection timed out"),
        }
    }
    Err(error)
}

#[derive(Default)]
struct Candidates {
    lan: VecDeque<MobileAddressV1>,
    tailscale: VecDeque<MobileAddressV1>,
    attempted: HashSet<String>,
}

impl Candidates {
    fn add(&mut self, route: MobileAddressV1, priority: bool) {
        if !route.validate()
            || !self
                .attempted
                .insert(route.authority().to_ascii_lowercase())
        {
            return;
        }
        let queue = match route.network {
            MobileNetworkV1::LocalNetwork => &mut self.lan,
            MobileNetworkV1::Tailscale => &mut self.tailscale,
        };
        if priority {
            queue.push_front(route)
        } else {
            queue.push_back(route)
        }
    }
}

async fn race_routes<T, F>(
    routes: impl IntoIterator<Item = MobileAddressV1>,
    mut hints: watch::Receiver<Vec<MobileAddressV1>>,
    dial: impl Fn(MobileAddressV1) -> F,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    let started = Instant::now();
    let tailscale_at = started + TAILSCALE_DELAY;
    let discovery_until = started + DISCOVERY_WINDOW;
    let mut candidates = Candidates::default();
    for route in routes {
        candidates.add(route, false);
    }
    let mut attempts = FuturesUnordered::new();
    let mut discover = true;
    let mut tailscale_started = false;
    let mut next_slot = started;
    let mut failure = anyhow::anyhow!("No Station address is reachable");
    loop {
        let now = Instant::now();
        let mut wake = None;
        if attempts.len() < MAX_PARALLEL_ROUTES {
            let slot = if attempts.is_empty() { now } else { next_slot };
            let has_lan = !candidates.lan.is_empty();
            let has_tail = !candidates.tailscale.is_empty();
            if has_lan || has_tail {
                let start_at = if has_lan {
                    slot
                } else {
                    slot.max(tailscale_at)
                };
                if start_at > now {
                    wake = Some(start_at);
                } else {
                    let prefer_tail =
                        has_tail && now >= tailscale_at && (!tailscale_started || !has_lan);
                    let route = if prefer_tail {
                        tailscale_started = true;
                        candidates.tailscale.pop_front()
                    } else {
                        candidates.lan.pop_front()
                    };
                    if let Some(route) = route {
                        attempts.push(dial(route));
                        next_slot = now + ROUTE_STAGGER;
                        continue;
                    }
                }
            }
        }
        if discover && now >= discovery_until {
            discover = false;
        }
        if attempts.is_empty() && !discover && wake.is_none() {
            return Err(failure);
        }
        tokio::select! {
            biased;
            Some(result) = attempts.next(), if !attempts.is_empty() => match result {
                Ok(value) => return Ok(value),
                Err(error) if permanent_connection_error(&error) => return Err(error),
                Err(error) => failure = error,
            },
            result = hints.changed(), if discover => {
                discover = result.is_ok();
                if discover {
                    for route in hints.borrow_and_update().iter().rev() {
                        candidates.add(route.clone(), true);
                    }
                }
            },
            _ = sleep_until(discovery_until), if discover => discover = false,
            _ = async { sleep_until(wake.expect("scheduled route")).await }, if wake.is_some() => (),
        }
    }
}


