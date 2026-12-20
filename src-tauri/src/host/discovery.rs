//! LAN Host discovery for the Client side (spec 02.4.6).
//!
//! [`Discovery`] keeps one long-lived mDNS browse of
//! `_mygitui._tcp.local.` per app process. Every resolved instance
//! becomes a [`DiscoveredHost`] and fans out to the frontend as a
//! `host-discovered` event; an instance that goes away (goodbye packet,
//! record expiry, browse stopped) emits `host-lost`. Discovery never
//! pairs anything (spec Q9): it yields connect candidates whose
//! identity the pairing ceremony still verifies (fingerprint + pin).
//!
//! Two things this module adds on top of a plain browse:
//!
//! * **Reachable-first addresses.** A Host announces every non-loopback
//!   interface address (mdns-sd `enable_addr_auto`), so a developer box
//!   with a Docker or VPN bridge announces `172.17.0.1` next to its LAN
//!   address. Addresses are ordered deterministically and, when there is
//!   more than one, probed once on the announced port (a TCP connect and
//!   nothing else) so the one that accepts connections leads.
//! * **Pinned endpoint refresh.** A paired Host whose announced
//!   fingerprint equals the recorded one gets its TCP endpoint re-pointed
//!   at the announced address, so a Host that moved (DHCP lease, Wi-Fi to
//!   Ethernet) keeps working without re-pairing. An announcement is
//!   anyone's to make and its fingerprint is unsigned, so the address is
//!   trusted only once it completes a TLS handshake presenting the
//!   certificate pinned at pairing; the refresh refuses an announcement
//!   whose fingerprint differs from the paired one, a record without a
//!   pin, an address that does not present the certificate, never adds a
//!   transport, and leaves hostname endpoints alone.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use super::client::{PairedHost, TransportKind};
use super::daemon::MDNS_SERVICE_TYPE;

/// Receives the discovery events below: `(event name, payload)`.
pub type Emitter = Arc<dyn Fn(String, Value) + Send + Sync>;

/// A resolved Host appeared or its record changed (payload: the Host).
pub const EVENT_DISCOVERED: &str = "host-discovered";
/// A Host's last instance went away (payload: `{host_id}`).
pub const EVENT_LOST: &str = "host-lost";
/// A paired Host's TCP endpoint was re-pointed (payload:
/// `{host_id, address, port}`).
pub const EVENT_ENDPOINT_REFRESHED: &str = "host-endpoint-refreshed";
/// The browse ended — on request or on its own, which is how the
/// frontend tells a browse that died from an empty LAN (payload:
/// `{error}`, set when the end was not asked for).
pub const EVENT_STOPPED: &str = "host-discovery-stopped";

/// A Host found via LAN mDNS discovery (`_mygitui._tcp`). Discovery
/// never pairs anything: it yields connect candidates whose identity
/// the pairing ceremony still verifies (fingerprint + pin).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DiscoveredHost {
    pub host_id: String,
    pub display_name: String,
    /// Fingerprint with dashes removed, as announced in TXT (`fp`).
    pub fingerprint: String,
    /// Preferred connect address: the first announced address that
    /// accepted a connection on `port` when there was a choice.
    pub address: String,
    pub port: u16,
    /// Every announced address, preferred first.
    #[serde(default)]
    pub addresses: Vec<String>,
    /// mDNS instance fullname the Host was resolved under.
    #[serde(default)]
    pub fullname: String,
}

/// How long one probe connect may take before the address counts as
/// unreachable (a firewalled host drops SYNs instead of refusing).
const PROBE_TIMEOUT: Duration = Duration::from_millis(700);
/// How long a probe result is reused for the same `(address, port)`: a
/// Host re-announces well before its record TTL expires, and every
/// re-announcement resolves again.
const PROBE_TTL: Duration = Duration::from_secs(30);
/// Probes in flight at once: a Host announcing a long list of addresses
/// must not mean a connection per address at the same moment.
const MAX_CONCURRENT_PROBES: usize = 8;
/// Addresses kept per Host, best first. Past this the list says more
/// about the announcer than about where the Host can be reached, and
/// every re-announcement would probe them all again.
const MAX_HOST_ADDRESSES: usize = 16;
/// How long the TLS handshake that checks an announced address against
/// the paired Host's certificate pin may take.
pub(crate) const VERIFY_TIMEOUT: Duration = Duration::from_secs(3);

/// Preferred-first ordering of the addresses a Host announced: routable
/// IPv4, then link-local IPv4, then IPv6, then IPv6 link-local. Loopback,
/// unspecified and multicast addresses never surface. Within a tier the
/// order is numeric, so the same announcement always yields the same
/// list (mdns-sd hands addresses over as a hash set).
pub(crate) fn order_addresses(addrs: &HashSet<IpAddr>) -> Vec<IpAddr> {
    fn rank(addr: &IpAddr) -> Option<u8> {
        match addr {
            IpAddr::V4(v4) => {
                if v4.is_loopback() || v4.is_unspecified() || v4.is_broadcast() || v4.is_multicast()
                {
                    None
                } else if v4.is_link_local() {
                    Some(1)
                } else {
                    Some(0)
                }
            }
            IpAddr::V6(v6) => {
                // An IPv4 address learnt over an IPv6 socket
                // (`::ffff:a.b.c.d`) ranks as the IPv4 address it is —
                // loopback included.
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return rank(&IpAddr::V4(v4));
                }
                let first = v6.segments()[0];
                if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                    None
                } else if first & 0xffc0 == 0xfe80 {
                    Some(3)
                } else {
                    Some(2)
                }
            }
        }
    }
    let mut ranked: Vec<(u8, IpAddr)> = addrs
        .iter()
        .filter_map(|a| rank(a).map(|r| (r, *a)))
        .collect();
    ranked.sort();
    ranked.into_iter().map(|(_, a)| a).collect()
}

/// True when `addr` accepts a TCP connection on `port` within
/// [`PROBE_TIMEOUT`].
async fn probe(addr: IpAddr, port: u16) -> bool {
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect((addr, port))).await,
        Ok(Ok(_))
    )
}

/// Stable partition: addresses that answered the probe first, the rest
/// after, original order kept inside each group.
fn reachable_first(addrs: &[IpAddr], answered: &HashMap<IpAddr, bool>) -> Vec<IpAddr> {
    let mut ordered: Vec<IpAddr> = addrs
        .iter()
        .copied()
        .filter(|a| answered.get(a) == Some(&true))
        .collect();
    ordered.extend(
        addrs
            .iter()
            .copied()
            .filter(|a| answered.get(a) != Some(&true)),
    );
    ordered
}

/// Per-session probe results, so a Host that re-announces is not
/// re-probed each time.
#[derive(Default)]
pub(crate) struct ProbeCache {
    answered: HashMap<(IpAddr, u16), (bool, Instant)>,
}

impl ProbeCache {
    /// Reorders `addrs` so those that accept a TCP connection on `port`
    /// lead. A single address is returned untouched: with nothing to
    /// prefer between, it is not probed at all.
    pub(crate) async fn prefer_reachable(&mut self, addrs: Vec<IpAddr>, port: u16) -> Vec<IpAddr> {
        if addrs.len() < 2 {
            return addrs;
        }
        let now = Instant::now();
        let cached: HashMap<IpAddr, bool> = addrs
            .iter()
            .filter_map(|a| {
                self.answered
                    .get(&(*a, port))
                    .filter(|(_, at)| now.duration_since(*at) < PROBE_TTL)
                    .map(|(ok, _)| (*a, *ok))
            })
            .collect();
        let to_probe: Vec<IpAddr> = addrs
            .iter()
            .copied()
            .filter(|a| !cached.contains_key(a))
            .collect();
        let probed: Vec<(IpAddr, bool)> = futures_util::stream::iter(to_probe)
            .map(|addr| async move { (addr, probe(addr, port).await) })
            .buffer_unordered(MAX_CONCURRENT_PROBES)
            .collect()
            .await;
        let at = Instant::now();
        // Expired entries leave with the new ones: results are only ever
        // read fresh, so nothing else would ever clear them.
        self.answered
            .retain(|_, (_, probed_at)| at.duration_since(*probed_at) < PROBE_TTL);
        let mut answered = cached;
        for (addr, ok) in probed {
            self.answered.insert((addr, port), (ok, at));
            answered.insert(addr, ok);
        }
        reachable_first(&addrs, &answered)
    }
}

/// Build a discovery candidate from a resolved mDNS service (pure).
/// `None` without a usable `hostId` TXT key, without any connect
/// address, for a record announcing no port, or when the service is this
/// device's own daemon (`self_host_id`), which announces on the LAN too
/// when Remote Access is on.
pub(crate) fn discovered_from_info(
    info: &mdns_sd::ServiceInfo,
    self_host_id: Option<&str>,
) -> Option<DiscoveredHost> {
    let host_id = info.get_property_val_str("hostId")?;
    if host_id.is_empty() || self_host_id == Some(host_id) || info.get_port() == 0 {
        return None;
    }
    let addresses = order_addresses(info.get_addresses());
    let address = addresses.first()?.to_string();
    Some(DiscoveredHost {
        host_id: host_id.to_string(),
        display_name: info
            .get_property_val_str("name")
            .filter(|n| !n.is_empty())
            .unwrap_or("mygitui-host")
            .to_string(),
        fingerprint: info
            .get_property_val_str("fp")
            .unwrap_or_default()
            .to_string(),
        address,
        port: info.get_port(),
        addresses: addresses
            .iter()
            .take(MAX_HOST_ADDRESSES)
            .map(ToString::to_string)
            .collect(),
        fullname: info.get_fullname().to_string(),
    })
}

/// What an upsert or remove did to the visible list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DiscoveryChange {
    /// First instance of this Host.
    Added(DiscoveredHost),
    /// Known Host whose record differs from the previous one (address,
    /// port, name, fingerprint, or the instance fullname).
    Updated(DiscoveredHost),
    /// The last instance of a Host went away.
    Removed(String),
}

/// Hosts currently resolved, keyed by mDNS instance fullname. A Host that
/// restarts its announcement can be resolved under a new fullname while
/// the old instance lingers; the newest record for a `host_id` wins and
/// the stale instance is dropped, so a Host is never listed twice.
#[derive(Default)]
pub(crate) struct DiscoveryTable {
    by_name: BTreeMap<String, DiscoveredHost>,
}

impl DiscoveryTable {
    pub(crate) fn upsert(&mut self, host: DiscoveredHost) -> Option<DiscoveryChange> {
        let previous = self
            .by_name
            .values()
            .find(|h| h.host_id == host.host_id)
            .cloned();
        self.by_name.retain(|_, h| h.host_id != host.host_id);
        self.by_name.insert(host.fullname.clone(), host.clone());
        match previous {
            Some(old) if old == host => None,
            Some(_) => Some(DiscoveryChange::Updated(host)),
            None => Some(DiscoveryChange::Added(host)),
        }
    }

    pub(crate) fn remove(&mut self, fullname: &str) -> Option<DiscoveryChange> {
        let removed = self.by_name.remove(fullname)?;
        let gone = !self.by_name.values().any(|h| h.host_id == removed.host_id);
        gone.then_some(DiscoveryChange::Removed(removed.host_id))
    }

    /// Display name, then host id.
    pub(crate) fn hosts(&self) -> Vec<DiscoveredHost> {
        let mut hosts: Vec<DiscoveredHost> = self.by_name.values().cloned().collect();
        hosts.sort_by(|a, b| {
            a.display_name
                .to_lowercase()
                .cmp(&b.display_name.to_lowercase())
                .then_with(|| a.host_id.cmp(&b.host_id))
        });
        hosts
    }
}

/// This device's own Host id, so the browse never lists the local
/// daemon as a "nearby" Host.
fn self_host_id() -> Option<String> {
    super::identity::load_host_identity()
        .ok()
        .map(|id| id.host_id())
}

/// Result of re-pointing a paired Host's endpoint from an announcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// No paired Host has this host id — discovery never pairs.
    Unpaired,
    /// The announcement carries a different fingerprint than the paired
    /// record; nothing is touched.
    FingerprintMismatch,
    /// Nothing to change (same address, no TCP endpoint, or the endpoint
    /// is a hostname the owner or DNS manages).
    Unchanged,
    /// The record would move, but carries no certificate pin (a pairing
    /// older than pins, or made over another transport). An announcement
    /// is anyone's to make and its fingerprint is unsigned: without the
    /// pin nothing proves the address is the Host's, so it is kept.
    NoPin,
    /// The address did not complete a TLS handshake presenting the pinned
    /// certificate, or did not answer in time; the endpoint is kept.
    Unverified,
    /// The TCP endpoint now points at the announced address.
    Updated,
}

/// The paired record stores the grouped uppercase form (`AB12-CD34-…`),
/// the announcement the bare hex: compare both without dashes.
pub(crate) fn fingerprints_match(paired: &str, announced: &str) -> bool {
    fn bare(fp: &str) -> String {
        fp.chars()
            .filter(|c| *c != '-')
            .flat_map(|c| c.to_lowercase())
            .collect()
    }
    !paired.is_empty() && !announced.is_empty() && bare(paired) == bare(announced)
}

/// Re-point a paired Host's TCP endpoint at the announced address
/// (pure; `refresh_paired_endpoint` is the persisting wrapper). Only a
/// literal-IP endpoint is refreshed: it is what goes stale when the Host
/// moves. A hostname was configured deliberately (DNS, a port forward)
/// and keeps resolving on its own, and no transport is ever added.
pub(crate) fn apply_discovered_address(
    hosts: &mut [PairedHost],
    found: &DiscoveredHost,
) -> RefreshOutcome {
    let Some(paired) = hosts.iter_mut().find(|h| h.host_id == found.host_id) else {
        return RefreshOutcome::Unpaired;
    };
    if !fingerprints_match(&paired.fingerprint, &found.fingerprint) {
        return RefreshOutcome::FingerprintMismatch;
    }
    if found.address.is_empty() || found.port == 0 {
        return RefreshOutcome::Unchanged;
    }
    let Some(endpoint) = paired
        .endpoints
        .iter_mut()
        .find(|e| e.transport == TransportKind::Tcp)
    else {
        return RefreshOutcome::Unchanged;
    };
    let current = endpoint
        .address
        .as_deref()
        .and_then(|a| a.parse::<IpAddr>().ok());
    if current.is_none() {
        return RefreshOutcome::Unchanged;
    }
    if current.map(|a| a.to_string()).as_deref() == Some(found.address.as_str())
        && endpoint.port == Some(found.port)
    {
        return RefreshOutcome::Unchanged;
    }
    endpoint.address = Some(found.address.clone());
    endpoint.port = Some(found.port);
    RefreshOutcome::Updated
}

/// Persisted, verified variant of [`apply_discovered_address`]: re-points
/// the paired Host's TCP endpoint and saves `hosts.json`. The record must
/// carry a certificate pin and the announced address must present that
/// certificate before anything moves. The change is applied under the
/// `hosts.json` lock to what is saved at that moment, so a Host un-paired
/// or re-paired while the handshake ran is left as that left it. The
/// connection cache re-reads `hosts.json` on every (re)connect, so the
/// new address is used by the next dial.
#[cfg(test)]
pub(crate) async fn refresh_paired_endpoint(found: &DiscoveredHost) -> RefreshOutcome {
    refresh_paired_endpoint_if(found, &|| true).await
}

/// [`refresh_paired_endpoint`] with a liveness check for the browse
/// session that asked for the refresh: a session superseded (stopped
/// or replaced) while the TLS handshake ran must not land its
/// re-point after all — the check runs again after the handshake,
/// immediately before `hosts.json` is edited.
async fn refresh_paired_endpoint_if(
    found: &DiscoveredHost,
    still_current: &(dyn Fn() -> bool + Send + Sync),
) -> RefreshOutcome {
    // Decided on a copy: no handshake, and no write, unless it would move.
    let (would_move, pin) = super::client::with_hosts(|hosts| {
        let mut record = hosts.iter().find(|h| h.host_id == found.host_id).cloned();
        let outcome = record
            .as_mut()
            .map(|record| apply_discovered_address(std::slice::from_mut(record), found))
            .unwrap_or(RefreshOutcome::Unpaired);
        (outcome, record.and_then(|record| record.tls_spki_pin))
    });
    if would_move != RefreshOutcome::Updated {
        return would_move;
    }
    let Some(pin) = pin.filter(|pin| !pin.is_empty()) else {
        tracing::warn!(
            host_id = %found.host_id,
            "discovery: the paired Host has no certificate pin, so its announced address is not trusted; the endpoint is kept"
        );
        return RefreshOutcome::NoPin;
    };
    if !super::client::presents_pinned_certificate(&found.address, found.port, &pin).await {
        tracing::warn!(
            host_id = %found.host_id,
            address = %found.address,
            port = found.port,
            "discovery: the announced address does not present the paired Host's certificate; the endpoint is kept"
        );
        return RefreshOutcome::Unverified;
    }
    if !still_current() {
        // The browse that asked for this refresh ended (or was
        // replaced) during the handshake: its re-point does not land.
        return RefreshOutcome::Unchanged;
    }
    match super::client::edit_hosts(|hosts| re_point(hosts, found, &pin)) {
        Ok(true) => RefreshOutcome::Updated,
        // Un-paired, re-paired, or moved on meanwhile: not this change to make.
        Ok(false) => RefreshOutcome::Unchanged,
        Err(e) => {
            tracing::warn!(
                error = %e,
                host_id = %found.host_id,
                "discovery: saving the refreshed endpoint failed"
            );
            RefreshOutcome::Unchanged
        }
    }
}

/// [`apply_discovered_address`] for a record that still carries the `pin`
/// that was verified a moment ago.
fn re_point(hosts: &mut [PairedHost], found: &DiscoveredHost, pin: &str) -> bool {
    hosts
        .iter()
        .any(|h| h.host_id == found.host_id && h.tls_spki_pin.as_deref() == Some(pin))
        && apply_discovered_address(hosts, found) == RefreshOutcome::Updated
}

/// Browse state and list at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct DiscoverySnapshot {
    /// A browse is running.
    pub watching: bool,
    pub hosts: Vec<DiscoveredHost>,
    /// Why the browse is not running after a `start` or an unexpected
    /// end (mDNS socket unavailable).
    pub error: Option<String>,
}

/// Payload of [`EVENT_ENDPOINT_REFRESHED`]: a paired Host's TCP
/// endpoint was re-pointed at its announced address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct EndpointRefreshed {
    pub host_id: String,
    pub address: String,
    pub port: u16,
}

/// Payload of [`EVENT_LOST`]: a discovered Host's last instance went
/// away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct DiscoveryLost {
    pub host_id: String,
}

/// Payload of [`EVENT_STOPPED`]: the browse ended; `error` is set
/// when the end was not asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct DiscoveryStopped {
    pub error: Option<String>,
}

#[derive(Default)]
struct Shared {
    /// Bumped by every `start`, so a session that is still winding down
    /// cannot clear or overwrite the list of its successor.
    generation: u64,
    running: bool,
    error: Option<String>,
    stop: Option<Arc<tokio::sync::Notify>>,
    hosts: Vec<DiscoveredHost>,
}

fn snapshot_of(shared: &Shared) -> DiscoverySnapshot {
    DiscoverySnapshot {
        watching: shared.running,
        hosts: shared.hosts.clone(),
        error: shared.error.clone(),
    }
}

/// The app's long-lived LAN browse. `start` and `stop` are idempotent
/// and safe to call in any order.
#[derive(Default)]
pub struct Discovery {
    shared: Arc<Mutex<Shared>>,
}

impl Discovery {
    pub fn snapshot(&self) -> DiscoverySnapshot {
        snapshot_of(&self.shared.lock())
    }

    /// Starts the browse (idempotent); `emitter` receives the events in
    /// the module doc while it runs. Fails when the mDNS socket cannot
    /// be opened.
    pub async fn start(&self, emitter: Emitter) -> Result<DiscoverySnapshot, String> {
        if self.shared.lock().running {
            return Ok(self.snapshot());
        }
        let daemon = mdns_sd::ServiceDaemon::new().map_err(|e| format!("mDNS daemon: {e}"))?;
        let receiver = match daemon.browse(MDNS_SERVICE_TYPE) {
            Ok(receiver) => receiver,
            Err(e) => {
                // The socket is open: `shutdown` is what stops its task.
                let _ = daemon.shutdown();
                return Err(format!("mDNS browse: {e}"));
            }
        };
        let stop = Arc::new(tokio::sync::Notify::new());
        let generation = {
            let mut shared = self.shared.lock();
            if shared.running {
                // A concurrent start won the race; this browse is surplus.
                let _ = daemon.shutdown();
                return Ok(snapshot_of(&shared));
            }
            shared.generation += 1;
            shared.running = true;
            shared.error = None;
            shared.hosts.clear();
            shared.stop = Some(stop.clone());
            shared.generation
        };
        tauri::async_runtime::spawn(run_session(
            daemon,
            receiver,
            generation,
            stop,
            Arc::clone(&self.shared),
            emitter,
        ));
        Ok(self.snapshot())
    }

    /// Stops the browse and clears the list (idempotent).
    pub fn stop(&self) -> DiscoverySnapshot {
        let mut shared = self.shared.lock();
        if let Some(stop) = shared.stop.take() {
            stop.notify_one();
        }
        shared.running = false;
        shared.hosts.clear();
        snapshot_of(&shared)
    }
}

async fn run_session(
    daemon: mdns_sd::ServiceDaemon,
    receiver: mdns_sd::Receiver<mdns_sd::ServiceEvent>,
    generation: u64,
    stop: Arc<tokio::sync::Notify>,
    shared: Arc<Mutex<Shared>>,
    emitter: Emitter,
) {
    let self_id = self_host_id();
    let mut table = DiscoveryTable::default();
    let mut probes = ProbeCache::default();
    let mut error: Option<String> = None;
    loop {
        tokio::select! {
            _ = stop.notified() => break,
            event = receiver.recv_async() => {
                match event {
                    Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) => {
                        let Some(mut found) = discovered_from_info(&info, self_id.as_deref()) else {
                            continue;
                        };
                        let addrs: Vec<IpAddr> =
                            found.addresses.iter().filter_map(|a| a.parse().ok()).collect();
                        let preferred = probes.prefer_reachable(addrs, found.port).await;
                        found.addresses = preferred.iter().map(ToString::to_string).collect();
                        found.address = found.addresses.first().cloned().unwrap_or_default();
                        if let Some(change) = table.upsert(found) {
                            publish(&shared, generation, &table, change, &emitter).await;
                        }
                    }
                    Ok(mdns_sd::ServiceEvent::ServiceRemoved(_, fullname)) => {
                        if let Some(change) = table.remove(&fullname) {
                            publish(&shared, generation, &table, change, &emitter).await;
                        }
                    }
                    Ok(mdns_sd::ServiceEvent::SearchStopped(_)) => break,
                    Err(_) => {
                        // The daemon closed the event channel: it is gone.
                        error = Some("mDNS daemon stopped".to_string());
                        break;
                    }
                    Ok(_) => {}
                }
            }
        }
    }
    // Drop the receiver first: a daemon task blocked on a full event
    // channel is released by the closed channel, and `shutdown` is what
    // stops the task (dropping the handle alone does not).
    drop(receiver);
    let done = daemon.shutdown();
    finish(&shared, generation, &table, error, &emitter);
    if let Ok(done) = done {
        let _ = tokio::time::timeout(Duration::from_secs(2), done.recv_async()).await;
    }
}

/// Records a change in the shared list and emits its events. A no-op
/// once a newer session owns the list, or once the browse was stopped
/// while the change was being handled.
async fn publish(
    shared: &Arc<Mutex<Shared>>,
    generation: u64,
    table: &DiscoveryTable,
    change: DiscoveryChange,
    emitter: &Emitter,
) {
    if shared.lock().generation != generation {
        return;
    }
    // `hosts.json`, and for a Host that moved a TLS handshake: neither
    // under the list lock, so a slow disk or a silent peer never holds up
    // `start`/`stop`.
    let outcome = match &change {
        DiscoveryChange::Added(host) | DiscoveryChange::Updated(host) => {
            // Re-checked after the handshake, before anything is
            // saved: a stop during that await must not re-point.
            refresh_paired_endpoint_if(host, &|| {
                let shared = shared.lock();
                shared.generation == generation && shared.running
            })
            .await
        }
        DiscoveryChange::Removed(_) => RefreshOutcome::Unchanged,
    };
    let discovered = match &change {
        DiscoveryChange::Added(host) | DiscoveryChange::Updated(host) => {
            match serde_json::to_value(host) {
                Ok(payload) => Some(payload),
                Err(e) => {
                    tracing::warn!(error = %e, "discovery: serializing a Host failed");
                    None
                }
            }
        }
        DiscoveryChange::Removed(_) => None,
    };
    // Emitted under the lock: a session that is being replaced cannot
    // interleave its last events with its successor's.
    let mut shared = shared.lock();
    if shared.generation != generation || !shared.running {
        return;
    }
    shared.hosts = table.hosts();
    match &change {
        DiscoveryChange::Added(host) | DiscoveryChange::Updated(host) => {
            if outcome == RefreshOutcome::Updated {
                tracing::info!(
                    address = %host.address,
                    port = host.port,
                    "discovery: re-pointed a paired Host at its announced address"
                );
                emitter(
                    EVENT_ENDPOINT_REFRESHED.to_string(),
                    serde_json::to_value(EndpointRefreshed {
                        host_id: host.host_id.clone(),
                        address: host.address.clone(),
                        port: host.port,
                    })
                    .unwrap_or(Value::Null),
                );
            }
            if let Some(payload) = discovered {
                emitter(EVENT_DISCOVERED.to_string(), payload);
            }
        }
        DiscoveryChange::Removed(host_id) => {
            emitter(
                EVENT_LOST.to_string(),
                serde_json::to_value(DiscoveryLost {
                    host_id: host_id.clone(),
                })
                .unwrap_or(Value::Null),
            );
        }
    }
}

/// Session teardown: marks the browse over, tells listeners every listed
/// Host is gone, then that the browse ended (the frontend only tracks
/// the list while it believes a browse is running). No-op once a newer
/// session owns the list.
fn finish(
    shared: &Arc<Mutex<Shared>>,
    generation: u64,
    table: &DiscoveryTable,
    error: Option<String>,
    emitter: &Emitter,
) {
    let mut shared = shared.lock();
    if shared.generation != generation {
        return;
    }
    // Retire this session: anything it still reports from here on is
    // dropped, and the next `start` gets a generation of its own.
    shared.generation += 1;
    shared.running = false;
    shared.stop = None;
    shared.error = error.clone();
    for host in table.hosts() {
        emitter(
            EVENT_LOST.to_string(),
            serde_json::to_value(DiscoveryLost {
                host_id: host.host_id.clone(),
            })
            .unwrap_or(Value::Null),
        );
    }
    shared.hosts.clear();
    emitter(
        EVENT_STOPPED.to_string(),
        serde_json::to_value(DiscoveryStopped { error }).unwrap_or(Value::Null),
    );
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::super::client::Endpoint;
    use super::*;

    fn service(name: &str, host_id: &str, fp: &str, addrs: &[IpAddr]) -> mdns_sd::ServiceInfo {
        let props: HashMap<String, String> = [
            ("hostId", host_id),
            ("fp", fp),
            ("name", &format!("{name} box")),
            ("v", "1.0"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        mdns_sd::ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            name,
            &format!("{name}.local."),
            addrs,
            9410,
            props,
        )
        .unwrap()
    }

    fn found(host_id: &str, address: &str, port: u16) -> DiscoveredHost {
        DiscoveredHost {
            host_id: host_id.into(),
            display_name: "Box".into(),
            fingerprint: "AB12CD34EF560078".into(),
            address: address.into(),
            port,
            addresses: vec![address.into()],
            // One mDNS instance fullname per Host, as a browse resolves them.
            fullname: format!("mygitui-{host_id}._mygitui._tcp.local."),
        }
    }

    fn endpoint(transport: TransportKind, address: Option<&str>) -> Endpoint {
        Endpoint {
            transport,
            address: address.map(Into::into),
            port: address.map(|_| 9410),
            socket_path: None,
            ssh_host: None,
            ssh_user: None,
            broker_path: None,
            ssh_alias: None,
        }
    }

    fn paired(host_id: &str, fingerprint: &str, tcp_address: Option<&str>) -> PairedHost {
        PairedHost {
            host_id: host_id.into(),
            display_name: "Paired".into(),
            fingerprint: fingerprint.into(),
            endpoints: vec![
                endpoint(TransportKind::Tcp, tcp_address),
                Endpoint {
                    ssh_host: Some("box".into()),
                    ..endpoint(TransportKind::Ssh, None)
                },
            ],
            host_pubkey_b64: String::new(),
            tls_spki_pin: Some("pin".into()),
            paired_at: String::new(),
            relay_url: None,
        }
    }

    fn ips(addrs: &[&str]) -> HashSet<IpAddr> {
        addrs.iter().map(|a| a.parse().unwrap()).collect()
    }

    fn strings(addrs: &[IpAddr]) -> Vec<String> {
        addrs.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn order_addresses_puts_routable_ipv4_first_and_drops_unusable() {
        let ordered = order_addresses(&ips(&[
            "fe80::1",
            "172.17.0.1",
            "127.0.0.1",
            "192.168.1.10",
            "::1",
            "fd00::5",
            "169.254.5.5",
            "0.0.0.0",
            // Learnt over an IPv6 socket: ranked as the IPv4 address it is.
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.30",
        ]));
        assert_eq!(
            strings(&ordered),
            [
                "172.17.0.1",
                "192.168.1.10",
                "::ffff:192.168.1.30",
                "169.254.5.5",
                "fd00::5",
                "fe80::1",
            ]
        );
    }

    #[test]
    fn reachable_first_keeps_order_inside_each_group() {
        let by_name: Vec<IpAddr> = vec![
            "10.0.0.1".parse().unwrap(),
            "10.0.0.2".parse().unwrap(),
            "10.0.0.3".parse().unwrap(),
            "10.0.0.4".parse().unwrap(),
        ];
        let answered: HashMap<IpAddr, bool> = [
            ("10.0.0.2".parse().unwrap(), true),
            ("10.0.0.4".parse().unwrap(), false),
            ("10.0.0.1".parse().unwrap(), true),
            ("10.0.0.3".parse().unwrap(), false),
        ]
        .into_iter()
        .collect();
        let ordered = reachable_first(&by_name, &answered);
        assert_eq!(
            strings(&ordered),
            ["10.0.0.1", "10.0.0.2", "10.0.0.3", "10.0.0.4"]
        );
    }

    #[tokio::test]
    async fn probe_answers_only_where_a_listener_accepts() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let live = listener.local_addr().unwrap().port();
        let closed = {
            let sock = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            sock.local_addr().unwrap().port()
        };
        let addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        assert!(probe(addr, live).await);
        assert!(!probe(addr, closed).await);
    }

    #[tokio::test]
    async fn prefer_reachable_leads_with_the_address_that_answers() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let unreachable: IpAddr = "192.0.2.250".parse().unwrap();
        let mut cache = ProbeCache::default();
        let ordered = cache
            .prefer_reachable(vec![unreachable, IpAddr::V4(Ipv4Addr::LOCALHOST)], port)
            .await;
        assert_eq!(ordered, [IpAddr::V4(Ipv4Addr::LOCALHOST), unreachable]);
        assert_eq!(cache.answered.len(), 2);
    }

    #[tokio::test]
    async fn prefer_reachable_returns_a_single_address_unprobed() {
        let mut cache = ProbeCache::default();
        let only: IpAddr = "192.0.2.250".parse().unwrap();
        assert_eq!(cache.prefer_reachable(vec![only], 9410).await, [only]);
        assert!(cache.answered.is_empty());
    }

    #[tokio::test]
    async fn prefer_reachable_drops_expired_results_with_the_new_ones() {
        let Some(expired) = Instant::now().checked_sub(PROBE_TTL + Duration::from_secs(1)) else {
            return;
        };
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut cache = ProbeCache::default();
        cache
            .answered
            .insert((IpAddr::V4(Ipv4Addr::LOCALHOST), 1), (true, expired));
        // Nothing probed: the cache is left as it is.
        cache
            .prefer_reachable(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)], port)
            .await;
        assert_eq!(cache.answered.len(), 1);
        let second: IpAddr = "127.0.0.2".parse().unwrap();
        let ordered = cache
            .prefer_reachable(vec![second, IpAddr::V4(Ipv4Addr::LOCALHOST)], port)
            .await;
        assert_eq!(ordered, [IpAddr::V4(Ipv4Addr::LOCALHOST), second]);
        // The two fresh results, and no longer the expired one.
        assert_eq!(cache.answered.len(), 2);
        assert!(cache
            .answered
            .values()
            .all(|(_, at)| at.elapsed() < PROBE_TTL));
    }

    #[test]
    fn discovered_from_info_requires_a_port() {
        let addrs = [IpAddr::V4("192.168.1.10".parse().unwrap())];
        let props: HashMap<String, String> = [("hostId".to_string(), "host_a".to_string())]
            .into_iter()
            .collect();
        let no_port = mdns_sd::ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            "mygitui-ab12",
            "mygitui-ab12.local.",
            addrs.as_slice(),
            0,
            props,
        )
        .unwrap();
        assert!(discovered_from_info(&no_port, None).is_none());
    }

    #[test]
    fn discovered_from_info_requires_host_id_and_an_address() {
        let addrs = [IpAddr::V4("192.168.1.10".parse().unwrap())];
        let info = service("mygitui-ab12", "host_a", "AB12CD34EF560078", &addrs);
        let host = discovered_from_info(&info, None).unwrap();
        assert_eq!(host.host_id, "host_a");
        assert_eq!(host.display_name, "mygitui-ab12 box");
        assert_eq!(host.fingerprint, "AB12CD34EF560078");
        assert_eq!(host.address, "192.168.1.10");
        assert_eq!(host.port, 9410);
        assert_eq!(host.fullname, info.get_fullname());
        assert_eq!(host.addresses, ["192.168.1.10"]);

        // This device's own daemon announces too: never a candidate.
        assert!(discovered_from_info(&info, Some("host_a")).is_none());
        // No address resolved yet: nothing to connect to.
        assert!(discovered_from_info(&service("mygitui-ab12", "host_a", "", &[]), None).is_none());

        let mut props: HashMap<String, String> = HashMap::new();
        props.insert("fp".to_string(), "AB12CD34".to_string());
        let anonymous = mdns_sd::ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            "mygitui-ab12",
            "mygitui-ab12.local.",
            addrs.as_slice(),
            9410,
            props,
        )
        .unwrap();
        assert!(discovered_from_info(&anonymous, None).is_none());
    }

    #[test]
    fn table_lists_each_host_once_and_reports_changes() {
        let mut table = DiscoveryTable::default();
        assert_eq!(
            table.upsert(found("host_a", "192.168.1.10", 9410)),
            Some(DiscoveryChange::Added(found(
                "host_a",
                "192.168.1.10",
                9410
            )))
        );
        assert_eq!(
            table.upsert(found("host_b", "192.168.1.11", 9410)),
            Some(DiscoveryChange::Added(found(
                "host_b",
                "192.168.1.11",
                9410
            )))
        );
        // The same record resolving again (TTL refresh) is not a change.
        assert_eq!(table.upsert(found("host_b", "192.168.1.11", 9410)), None);
        let moved = found("host_a", "192.168.1.20", 9410);
        assert_eq!(
            table.upsert(moved.clone()),
            Some(DiscoveryChange::Updated(moved.clone()))
        );
        let ids: Vec<String> = table.hosts().into_iter().map(|h| h.host_id).collect();
        assert_eq!(ids, ["host_a", "host_b"]);
        // One instance of a Host going away does not lose the Host while
        // another instance of it is still resolved.
        assert_eq!(table.remove("mygitui-zz99._mygitui._tcp.local."), None);
        assert_eq!(
            table.remove(&moved.fullname),
            Some(DiscoveryChange::Removed("host_a".into()))
        );
        assert!(table.remove(&moved.fullname).is_none());
        assert_eq!(table.hosts().len(), 1);
    }

    #[test]
    fn table_replaces_a_stale_instance_of_the_same_host() {
        let mut table = DiscoveryTable::default();
        let old = found("host_a", "192.168.1.10", 9410);
        table.upsert(old.clone());
        let mut fresh = found("host_a", "192.168.1.10", 9410);
        fresh.fullname = "mygitui-host_a-2._mygitui._tcp.local.".into();
        assert_eq!(
            table.upsert(fresh.clone()),
            Some(DiscoveryChange::Updated(fresh.clone()))
        );
        assert_eq!(table.hosts(), [fresh]);
        assert!(table.remove(&old.fullname).is_none());
    }

    #[test]
    fn fingerprints_match_ignores_grouping_and_case() {
        assert!(fingerprints_match(
            "AB12-CD34-EF56-0078",
            "ab12cd34ef560078"
        ));
        assert!(fingerprints_match(
            "ab12cd34ef560078",
            "AB12-CD34-EF56-0078"
        ));
        assert!(!fingerprints_match(
            "AB12-CD34-EF56-0078",
            "AB12-CD34-EF56-0079"
        ));
        assert!(!fingerprints_match("", "AB12CD34"));
        assert!(!fingerprints_match("AB12-CD34", ""));
    }

    #[test]
    fn refresh_repoints_only_a_pinned_ip_endpoint() {
        let fp = "AB12-CD34-EF56-0078";
        let announcement = found("host_a", "192.168.1.20", 9411);

        // Not paired: discovery never pairs.
        let mut hosts = vec![paired("host_other", fp, Some("192.168.1.9"))];
        assert_eq!(
            apply_discovered_address(&mut hosts, &announcement),
            RefreshOutcome::Unpaired
        );
        assert_eq!(
            hosts[0].endpoints[0].address.as_deref(),
            Some("192.168.1.9")
        );

        // Different fingerprint: an impostor on the LAN changes nothing.
        let mut hosts = vec![paired("host_a", "AB12-CD34-EF56-0000", Some("192.168.1.9"))];
        assert_eq!(
            apply_discovered_address(&mut hosts, &announcement),
            RefreshOutcome::FingerprintMismatch
        );
        assert_eq!(
            hosts[0].endpoints[0].address.as_deref(),
            Some("192.168.1.9")
        );

        // A hostname endpoint is DNS's or the owner's to manage.
        let mut hosts = vec![paired("host_a", fp, Some("studio.lan"))];
        assert_eq!(
            apply_discovered_address(&mut hosts, &announcement),
            RefreshOutcome::Unchanged
        );
        assert_eq!(hosts[0].endpoints[0].address.as_deref(), Some("studio.lan"));

        // Already there.
        let mut hosts = vec![paired("host_a", fp, Some("192.168.1.20"))];
        hosts[0].endpoints[0].port = Some(9411);
        assert_eq!(
            apply_discovered_address(&mut hosts, &announcement),
            RefreshOutcome::Unchanged
        );

        // Moved: the TCP endpoint follows, nothing else does.
        let mut hosts = vec![paired("host_a", fp, Some("192.168.1.9"))];
        assert_eq!(
            apply_discovered_address(&mut hosts, &announcement),
            RefreshOutcome::Updated
        );
        assert_eq!(hosts[0].endpoints.len(), 2);
        assert_eq!(
            hosts[0].endpoints[0].address.as_deref(),
            Some("192.168.1.20")
        );
        assert_eq!(hosts[0].endpoints[0].port, Some(9411));
        assert_eq!(hosts[0].endpoints[1].transport, TransportKind::Ssh);
        assert_eq!(hosts[0].tls_spki_pin.as_deref(), Some("pin"));

        // No TCP endpoint at all: none is added.
        let mut hosts = vec![paired("host_a", fp, None)];
        hosts[0].endpoints.remove(0);
        assert_eq!(
            apply_discovered_address(&mut hosts, &announcement),
            RefreshOutcome::Unchanged
        );
        assert_eq!(hosts[0].endpoints.len(), 1);
    }

    #[test]
    fn discovered_host_roundtrips_with_the_optional_fields() {
        let host = found("host_a", "192.168.1.10", 9410);
        let json = serde_json::to_string(&host).unwrap();
        assert_eq!(serde_json::from_str::<DiscoveredHost>(&json).unwrap(), host);
        let legacy = r#"{"host_id":"h","display_name":"d","fingerprint":"f","address":"10.0.0.1","port":9410}"#;
        let parsed: DiscoveredHost = serde_json::from_str(legacy).unwrap();
        assert!(parsed.addresses.is_empty());
        assert!(parsed.fullname.is_empty());
    }

    // Holding the env lock across awaits is the point (see
    // `HOST_ENV_TEST_LOCK`); contenders are other test threads.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn session_events_follow_the_list_and_end_with_stopped() {
        // `publish` refreshes the paired-Host store, which resolves via
        // env: point it at a scratch dir.
        let _env = crate::host::HOST_ENV_TEST_LOCK.lock();
        let dir =
            std::env::temp_dir().join(format!("mygitui-discovery-events-{}", std::process::id()));
        std::env::set_var("MYGITUI_CLIENT_DATA", &dir);

        let discovery = Discovery::default();
        let shared = Arc::clone(&discovery.shared);
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let emitter: Emitter = Arc::new(move |name, payload| sink.lock().push((name, payload)));
        let mut table = DiscoveryTable::default();
        {
            let mut guard = shared.lock();
            guard.generation = 7;
            guard.running = true;
        }
        let host = found("host_a", "192.168.1.10", 9410);
        table.upsert(host.clone());
        publish(&shared, 7, &table, DiscoveryChange::Added(host), &emitter).await;
        assert_eq!(shared.lock().hosts.len(), 1);
        finish(&shared, 7, &table, None, &emitter);
        // The session is over: nothing it says from here on reaches the app.
        publish(
            &shared,
            7,
            &table,
            DiscoveryChange::Added(found("host_b", "192.168.1.11", 9410)),
            &emitter,
        )
        .await;
        finish(&shared, 7, &table, Some("late".into()), &emitter);

        let names: Vec<String> = events.lock().iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(names, [EVENT_DISCOVERED, EVENT_LOST, EVENT_STOPPED]);
        assert_eq!(events.lock()[2].1, serde_json::json!({ "error": null }));
        let guard = shared.lock();
        assert!(!guard.running);
        assert!(guard.stop.is_none());
        assert!(guard.error.is_none());
        assert!(guard.hosts.is_empty());
        drop(guard);

        std::env::remove_var("MYGITUI_CLIENT_DATA");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_change_handled_across_a_stop_is_not_published() {
        // `stop` clears the list and says the browse is over; a change
        // the session was still handling must not put the Host back.
        let _scratch = super::super::client::test_support::ScratchHosts::new("discovery-stop");
        let discovery = Discovery::default();
        let shared = Arc::clone(&discovery.shared);
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let emitter: Emitter = Arc::new(move |name, payload| sink.lock().push((name, payload)));
        {
            let mut guard = shared.lock();
            guard.generation = 3;
            guard.running = true;
        }
        let mut table = DiscoveryTable::default();
        table.upsert(found("host_a", "192.168.1.10", 9410));
        discovery.stop();
        publish(
            &shared,
            3,
            &table,
            DiscoveryChange::Added(found("host_a", "192.168.1.10", 9410)),
            &emitter,
        )
        .await;
        assert!(events.lock().is_empty());
        assert!(shared.lock().hosts.is_empty());
    }

    /// `hosts.json` with one paired Host, for the refresh tests.
    fn paired_on_disk(paired: PairedHost) -> super::super::client::test_support::ScratchHosts {
        let scratch = super::super::client::test_support::ScratchHosts::new("discovery-refresh");
        super::super::client::save_hosts(&[paired]).unwrap();
        scratch
    }

    fn tcp_endpoint_of(host_id: &str) -> Option<(String, u16)> {
        super::super::client::with_hosts(|hosts| {
            hosts
                .iter()
                .find(|h| h.host_id == host_id)?
                .endpoints
                .iter()
                .find(|e| e.transport == TransportKind::Tcp)
                .and_then(|e| Some((e.address.clone()?, e.port?)))
        })
    }

    #[tokio::test]
    async fn a_refresh_without_a_pin_keeps_the_endpoint() {
        let fp = "AB12-CD34-EF56-0078";
        // The address would move (see `refresh_repoints_only_a_pinned_ip_endpoint`)
        // and does present *a* certificate: neither matters without a pin.
        let (port, _) = super::super::client::test_support::tls_host().await;
        for pin in [None, Some(String::new())] {
            let _scratch = paired_on_disk({
                let mut host = paired("host_a", fp, Some("192.168.1.9"));
                host.tls_spki_pin = pin;
                host
            });
            assert_eq!(
                refresh_paired_endpoint(&found("host_a", "127.0.0.1", port)).await,
                RefreshOutcome::NoPin
            );
            assert_eq!(
                tcp_endpoint_of("host_a"),
                Some(("192.168.1.9".into(), 9410))
            );
        }
    }

    #[tokio::test]
    async fn a_refresh_is_refused_where_the_pinned_certificate_is_not_presented() {
        let fp = "AB12-CD34-EF56-0078";
        // Someone announces the paired Host's (public) fingerprint at an
        // address of their own: it accepts connections, but offers no
        // certificate, let alone the pinned one.
        let port = super::super::client::test_support::plain_listener().await;
        let _scratch = paired_on_disk(paired("host_a", fp, Some("192.168.1.9")));
        assert_eq!(
            refresh_paired_endpoint(&found("host_a", "127.0.0.1", port)).await,
            RefreshOutcome::Unverified
        );
        assert_eq!(
            tcp_endpoint_of("host_a"),
            Some(("192.168.1.9".into(), 9410))
        );
        // Nothing answers there at all.
        let closed = super::super::client::test_support::closed_port();
        assert_eq!(
            refresh_paired_endpoint(&found("host_a", "127.0.0.1", closed)).await,
            RefreshOutcome::Unverified
        );
        assert_eq!(
            tcp_endpoint_of("host_a"),
            Some(("192.168.1.9".into(), 9410))
        );
    }

    #[tokio::test]
    async fn a_refresh_follows_the_address_that_presents_the_pin() {
        let fp = "AB12-CD34-EF56-0078";
        let (port, pin) = super::super::client::test_support::tls_host().await;
        let mut host = paired("host_a", fp, Some("192.168.1.9"));
        host.tls_spki_pin = Some(pin);
        let _scratch = paired_on_disk(host);
        assert_eq!(
            refresh_paired_endpoint(&found("host_a", "127.0.0.1", port)).await,
            RefreshOutcome::Updated
        );
        assert_eq!(tcp_endpoint_of("host_a"), Some(("127.0.0.1".into(), port)));
        // Already there: nothing is done a second time.
        assert_eq!(
            refresh_paired_endpoint(&found("host_a", "127.0.0.1", port)).await,
            RefreshOutcome::Unchanged
        );
    }

    #[tokio::test]
    async fn a_superseded_browse_does_not_repoint_after_the_handshake() {
        let fp = "AB12-CD34-EF56-0078";
        let (port, pin) = super::super::client::test_support::tls_host().await;
        let mut host = paired("host_a", fp, Some("192.168.1.9"));
        host.tls_spki_pin = Some(pin);
        let _scratch = paired_on_disk(host);
        // The browse that asked for this ended during the handshake:
        // the verified address does not land in `hosts.json`.
        assert_eq!(
            refresh_paired_endpoint_if(&found("host_a", "127.0.0.1", port), &|| false).await,
            RefreshOutcome::Unchanged
        );
        assert_eq!(
            tcp_endpoint_of("host_a"),
            Some(("192.168.1.9".into(), 9410))
        );
    }

    #[test]
    fn re_point_needs_the_record_still_on_the_verified_pin() {
        let mut hosts = vec![paired("host_a", "AB12-CD34-EF56-0078", Some("192.168.1.9"))];
        let moved = found("host_a", "192.168.1.20", 9411);
        assert!(re_point(&mut hosts, &moved, "pin"));
        assert_eq!(
            hosts[0].endpoints[0].address.as_deref(),
            Some("192.168.1.20")
        );
        // Re-paired with another certificate while the check ran: not
        // this change to make, and an un-paired record is not resurrected.
        let mut hosts = vec![paired("host_a", "AB12-CD34-EF56-0078", Some("192.168.1.9"))];
        assert!(!re_point(&mut hosts, &moved, "another pin"));
        assert_eq!(
            hosts[0].endpoints[0].address.as_deref(),
            Some("192.168.1.9")
        );
        let mut hosts: Vec<PairedHost> = Vec::new();
        assert!(!re_point(&mut hosts, &moved, "pin"));
    }

    #[test]
    fn finish_reports_why_an_unexpected_end_happened() {
        let _env = crate::host::HOST_ENV_TEST_LOCK.lock();
        let dir =
            std::env::temp_dir().join(format!("mygitui-discovery-end-{}", std::process::id()));
        std::env::set_var("MYGITUI_CLIENT_DATA", &dir);

        let discovery = Discovery::default();
        let shared = Arc::clone(&discovery.shared);
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let emitter: Emitter = Arc::new(move |name, payload| sink.lock().push((name, payload)));
        let table = DiscoveryTable::default();
        {
            let mut guard = shared.lock();
            guard.generation = 1;
            guard.running = true;
        }
        finish(
            &shared,
            1,
            &table,
            Some("mDNS daemon stopped".into()),
            &emitter,
        );
        let events = events.lock();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, EVENT_STOPPED);
        assert_eq!(events[0].1["error"], "mDNS daemon stopped");
        assert_eq!(shared.lock().error.as_deref(), Some("mDNS daemon stopped"));

        std::env::remove_var("MYGITUI_CLIENT_DATA");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
