//! Traffic statistics of outgoing sessions, per peer ID and calendar month.
//!
//! A session samples the byte counters of its connection (`Stream::traffic`) once a second
//! and adds the difference here. The counts wait in memory and go to one small file,
//! `traffic_stats.json` in the config directory:
//!
//! - when a session ends;
//! - every 15 minutes while there is something new;
//! - when a phone app leaves the screen;
//! - when the month changes.
//!
//! Nothing is written while nothing changed. A write adds the pending counts to what the file
//! holds (another process may have written it too), drops the months beyond the retention,
//! and replaces the file through a temporary one.

use hbb_common::{
    config::{keys, option2bool, Config, LocalConfig},
    log,
    rendezvous_proto::ConnType,
    traffic::TrafficTotals,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU8, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

const FILE_NAME: &str = "traffic_stats.json";
const FILE_VERSION: u32 = 1;
/// The longest the counts of a running session wait in memory.
const FLUSH_INTERVAL: Duration = Duration::from_secs(15 * 60);
pub(crate) const DEFAULT_RETENTION_MONTHS: u32 = 12;
const RETENTION_CHOICES: [u32; 4] = [3, 6, 12, 24];

/// What a session is for. Every kind counts in the totals; a peer's dialog shows them apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionKind {
    Desktop,
    File,
    Terminal,
    Camera,
    /// Port forwarding and RDP.
    Forward,
}

impl SessionKind {
    pub(crate) fn from_conn_type(conn_type: ConnType) -> Self {
        match conn_type {
            ConnType::FILE_TRANSFER => Self::File,
            ConnType::PORT_FORWARD | ConnType::RDP => Self::Forward,
            ConnType::VIEW_CAMERA => Self::Camera,
            ConnType::TERMINAL => Self::Terminal,
            ConnType::DEFAULT_CONN => Self::Desktop,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::File => "file",
            Self::Terminal => "terminal",
            Self::Camera => "camera",
            Self::Forward => "forward",
        }
    }
}

/// The network a phone uses. Desktop does not tell them apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NetworkKind {
    All = 0,
    Wifi = 1,
    Mobile = 2,
    Other = 3,
}

impl NetworkKind {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Wifi,
            2 => Self::Mobile,
            3 => Self::Other,
            _ => Self::All,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Wifi => "wifi",
            Self::Mobile => "mobile",
            Self::Other => "other",
        }
    }
}

/// Until the Android app reports its network, the traffic counts as "other".
static NETWORK: AtomicU8 = AtomicU8::new(if cfg!(target_os = "android") {
    NetworkKind::Other as u8
} else {
    NetworkKind::All as u8
});

/// Set by the Android app when the default network changes: 1 Wi-Fi (or Ethernet), 2 mobile
/// data, 3 anything else.
#[cfg(target_os = "android")]
pub(crate) fn set_network_kind(kind: i32) {
    let kind = match kind {
        1 => NetworkKind::Wifi,
        2 => NetworkKind::Mobile,
        _ => NetworkKind::Other,
    };
    let previous = NETWORK.swap(kind as u8, Ordering::Relaxed);
    if previous != kind as u8 {
        log::info!("traffic statistics: network is now {}", kind.key());
    }
}

fn current_network() -> NetworkKind {
    NetworkKind::from_u8(NETWORK.load(Ordering::Relaxed))
}

/// Received and sent bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Bytes {
    #[serde(default)]
    rx: u64,
    #[serde(default)]
    tx: u64,
}

impl Bytes {
    fn add(&mut self, other: Bytes) {
        self.rx = self.rx.saturating_add(other.rx);
        self.tx = self.tx.saturating_add(other.tx);
    }

    fn is_empty(&self) -> bool {
        self.rx == 0 && self.tx == 0
    }
}

/// One peer in one month.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct PeerMonth {
    #[serde(default)]
    sessions: u64,
    #[serde(default)]
    seconds: u64,
    /// Session kind → network kind → bytes.
    #[serde(default)]
    traffic: BTreeMap<String, BTreeMap<String, Bytes>>,
}

impl PeerMonth {
    fn add(&mut self, other: &PeerMonth) {
        self.sessions = self.sessions.saturating_add(other.sessions);
        self.seconds = self.seconds.saturating_add(other.seconds);
        for (kind, networks) in &other.traffic {
            let ours = self.traffic.entry(kind.clone()).or_default();
            for (network, bytes) in networks {
                ours.entry(network.clone()).or_default().add(*bytes);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.sessions == 0
            && self.seconds == 0
            && self
                .traffic
                .values()
                .all(|networks| networks.values().all(Bytes::is_empty))
    }

    fn total(&self) -> Bytes {
        let mut total = Bytes::default();
        for networks in self.traffic.values() {
            for bytes in networks.values() {
                total.add(*bytes);
            }
        }
        total
    }

    fn by_network(&self) -> BTreeMap<String, Bytes> {
        let mut result: BTreeMap<String, Bytes> = BTreeMap::new();
        for networks in self.traffic.values() {
            for (network, bytes) in networks {
                result.entry(network.clone()).or_default().add(*bytes);
            }
        }
        result
    }

    fn by_kind(&self) -> BTreeMap<String, Bytes> {
        self.traffic
            .iter()
            .map(|(kind, networks)| {
                let mut total = Bytes::default();
                for bytes in networks.values() {
                    total.add(*bytes);
                }
                (kind.clone(), total)
            })
            .collect()
    }
}

/// The file, and also the shape of the counts waiting in memory.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct StatsFile {
    #[serde(default)]
    version: u32,
    /// Month "YYYY-MM" → peer ID → counts.
    #[serde(default)]
    months: BTreeMap<String, BTreeMap<String, PeerMonth>>,
}

impl StatsFile {
    fn peer_month(&mut self, month: &str, id: &str) -> &mut PeerMonth {
        self.months
            .entry(month.to_owned())
            .or_default()
            .entry(id.to_owned())
            .or_default()
    }

    fn add(&mut self, other: &StatsFile) {
        for (month, peers) in &other.months {
            for (id, counts) in peers {
                self.peer_month(month, id).add(counts);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.months
            .values()
            .all(|peers| peers.values().all(PeerMonth::is_empty))
    }

    /// Keeps `retention` months up to and including `current`.
    fn prune(&mut self, current: &str, retention: u32) {
        let oldest = month_back(current, retention.saturating_sub(1));
        self.months
            .retain(|month, _| month.as_str() >= oldest.as_str());
    }

    fn remove_peer(&mut self, id: &str) {
        for peers in self.months.values_mut() {
            peers.remove(id);
        }
        self.months.retain(|_, peers| !peers.is_empty());
    }
}

/// "YYYY-MM" `back` months before `month`.
fn month_back(month: &str, back: u32) -> String {
    let (year, number) = parse_month(month).unwrap_or((1970, 1));
    let index = year * 12 + (number - 1) - back as i64;
    format!(
        "{:04}-{:02}",
        index.div_euclid(12),
        index.rem_euclid(12) + 1
    )
}

fn parse_month(month: &str) -> Option<(i64, i64)> {
    let (year, number) = month.split_once('-')?;
    let year = year.parse().ok()?;
    let number: i64 = number.parse().ok()?;
    (1..=12).contains(&number).then_some((year, number))
}

fn current_month() -> String {
    chrono::Local::now().format("%Y-%m").to_string()
}

pub(crate) fn enabled() -> bool {
    option2bool(
        keys::OPTION_ENABLE_TRAFFIC_STATS,
        &LocalConfig::get_option(keys::OPTION_ENABLE_TRAFFIC_STATS),
    )
}

pub(crate) fn retention_months() -> u32 {
    normalize_retention(&LocalConfig::get_option(keys::OPTION_TRAFFIC_STATS_MONTHS))
}

fn normalize_retention(value: &str) -> u32 {
    value
        .trim()
        .parse()
        .ok()
        .filter(|months| RETENTION_CHOICES.contains(months))
        .unwrap_or(DEFAULT_RETENTION_MONTHS)
}

/// The counts that have not reached the file yet.
#[derive(Default)]
struct Ledger {
    pending: StatsFile,
    /// When the counts waiting now started to wait.
    pending_since: Option<Instant>,
}

static LEDGER: Mutex<Ledger> = Mutex::new(Ledger {
    pending: StatsFile {
        version: FILE_VERSION,
        months: BTreeMap::new(),
    },
    pending_since: None,
});

fn file_path() -> PathBuf {
    Config::path(FILE_NAME)
}

fn read_file(path: &Path) -> StatsFile {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return StatsFile::default(),
        Err(error) => {
            log::warn!(
                "traffic statistics: cannot read {}: {error}",
                path.display()
            );
            return StatsFile::default();
        }
    };
    match serde_json::from_str::<StatsFile>(&text) {
        Ok(stats) => stats,
        Err(error) => {
            // Kept aside for a look, never in the way of a session.
            let aside = path.with_extension("json.corrupt");
            log::warn!(
                "traffic statistics: {} is not readable ({error}); moved to {} and started again",
                path.display(),
                aside.display()
            );
            std::fs::rename(path, aside).ok();
            StatsFile::default()
        }
    }
}

fn write_file(path: &Path, stats: &StatsFile) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec(stats)?)?;
    std::fs::rename(&temporary, path)
}

/// Adds `pending` to the file at `path` and keeps `retention` months up to `month`.
fn merge_into_file(
    path: &Path,
    pending: &StatsFile,
    month: &str,
    retention: u32,
) -> std::io::Result<()> {
    let mut stats = read_file(path);
    stats.version = FILE_VERSION;
    stats.add(pending);
    stats.prune(month, retention);
    write_file(path, &stats)
}

fn add_pending(month: String, id: &str, update: impl FnOnce(&mut PeerMonth)) {
    let mut ledger = LEDGER.lock().unwrap();
    update(ledger.pending.peer_month(&month, id));
    ledger.pending_since.get_or_insert_with(Instant::now);
}

/// Adds what a connection to `id` sent and received since the last sample.
pub(crate) fn record(id: &str, kind: SessionKind, delta: TrafficTotals) {
    if delta.is_empty() || id.is_empty() || !enabled() {
        return;
    }
    let bytes = Bytes {
        rx: delta.rx_bytes,
        tx: delta.tx_bytes,
    };
    add_pending(current_month(), id, |counts| {
        counts
            .traffic
            .entry(kind.key().to_owned())
            .or_default()
            .entry(current_network().key().to_owned())
            .or_default()
            .add(bytes);
    });
}

/// A session to `id` ended after `seconds`.
pub(crate) fn session_ended(id: &str, seconds: u64) {
    if id.is_empty() || !enabled() {
        return;
    }
    add_pending(current_month(), id, |counts| {
        counts.sessions = counts.sessions.saturating_add(1);
        counts.seconds = counts.seconds.saturating_add(seconds);
    });
    flush();
}

/// Writes the waiting counts if they have waited long enough or belong to an earlier month.
pub(crate) fn flush_if_due() {
    let due = {
        let ledger = LEDGER.lock().unwrap();
        flush_due(&ledger, Instant::now(), &current_month())
    };
    if due {
        flush();
    }
}

fn flush_due(ledger: &Ledger, now: Instant, month: &str) -> bool {
    let Some(since) = ledger.pending_since else {
        return false;
    };
    now.saturating_duration_since(since) >= FLUSH_INTERVAL
        || ledger.pending.months.keys().any(|pending| pending != month)
}

/// Writes the waiting counts now. Nothing is written when nothing waits.
pub(crate) fn flush() {
    let pending = {
        let mut ledger = LEDGER.lock().unwrap();
        if ledger.pending_since.is_none() {
            return;
        }
        ledger.pending_since = None;
        std::mem::take(&mut ledger.pending)
    };
    if pending.is_empty() {
        return;
    }
    let path = file_path();
    if let Err(error) = merge_into_file(&path, &pending, &current_month(), retention_months()) {
        log::warn!(
            "traffic statistics: cannot write {}: {error}",
            path.display()
        );
        // Tried again with the next flush.
        let mut ledger = LEDGER.lock().unwrap();
        let mut back = pending;
        back.add(&ledger.pending);
        ledger.pending = back;
        ledger.pending_since.get_or_insert_with(Instant::now);
    }
}

/// What the file holds plus what is still waiting: what the user sees.
fn current_view() -> StatsFile {
    let mut stats = read_file(&file_path());
    stats.add(&LEDGER.lock().unwrap().pending);
    stats
}

/// Clears the counts of `id`, or all of them.
pub(crate) fn reset(id: Option<&str>) {
    {
        let mut ledger = LEDGER.lock().unwrap();
        match id {
            Some(id) => ledger.pending.remove_peer(id),
            None => ledger.pending.months.clear(),
        }
        if ledger.pending.is_empty() {
            ledger.pending_since = None;
        }
    }
    let path = file_path();
    let result = match id {
        Some(id) => {
            let mut stats = read_file(&path);
            stats.remove_peer(id);
            write_file(&path, &stats)
        }
        None => match std::fs::remove_file(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
    };
    if let Err(error) = result {
        log::warn!(
            "traffic statistics: cannot reset {}: {error}",
            path.display()
        );
    }
}

/// The months of a period, newest first: "this" month, "last" month, or the last N months.
fn period_months(period: &str, current: &str) -> Vec<String> {
    match period {
        "last" => vec![month_back(current, 1)],
        "this" => vec![current.to_owned()],
        count => {
            let count: u32 = count.parse().unwrap_or(1).clamp(1, 24);
            (0..count).map(|back| month_back(current, back)).collect()
        }
    }
}

fn bytes_json(bytes: Bytes) -> serde_json::Value {
    serde_json::json!({ "rx": bytes.rx, "tx": bytes.tx })
}

fn map_json(map: &BTreeMap<String, Bytes>) -> serde_json::Value {
    serde_json::Value::Object(
        map.iter()
            .filter(|(_, bytes)| !bytes.is_empty())
            .map(|(key, bytes)| (key.clone(), bytes_json(*bytes)))
            .collect(),
    )
}

/// The totals and the peers of a period, for the settings page.
fn summary_of(stats: &StatsFile, period: &str, current: &str) -> serde_json::Value {
    let months = period_months(period, current);
    let mut peers: BTreeMap<String, PeerMonth> = BTreeMap::new();
    for month in &months {
        if let Some(month_peers) = stats.months.get(month) {
            for (id, counts) in month_peers {
                peers.entry(id.clone()).or_default().add(counts);
            }
        }
    }
    let mut total = PeerMonth::default();
    for counts in peers.values() {
        total.add(counts);
    }
    let mut rows: Vec<(&String, &PeerMonth)> = peers
        .iter()
        .filter(|(_, counts)| !counts.is_empty())
        .collect();
    rows.sort_by(|a, b| {
        let a_total = a.1.total();
        let b_total = b.1.total();
        (b_total.rx + b_total.tx)
            .cmp(&(a_total.rx + a_total.tx))
            .then_with(|| a.0.cmp(b.0))
    });
    serde_json::json!({
        "period": period,
        "months": months,
        "enabled": enabled(),
        "retention": retention_months(),
        "total": bytes_json(total.total()),
        "networks": map_json(&total.by_network()),
        "sessions": total.sessions,
        "seconds": total.seconds,
        "peers": rows.into_iter().map(|(id, counts)| serde_json::json!({
            "id": id,
            "total": bytes_json(counts.total()),
            "networks": map_json(&counts.by_network()),
            "sessions": counts.sessions,
            "seconds": counts.seconds,
        })).collect::<Vec<_>>(),
    })
}

/// Every kept month of one peer, newest first, for its dialog.
fn peer_of(stats: &StatsFile, id: &str) -> serde_json::Value {
    let months: Vec<serde_json::Value> = stats
        .months
        .iter()
        .rev()
        .filter_map(|(month, peers)| {
            let counts = peers.get(id).filter(|counts| !counts.is_empty())?;
            Some(serde_json::json!({
                "month": month,
                "total": bytes_json(counts.total()),
                "networks": map_json(&counts.by_network()),
                "kinds": map_json(&counts.by_kind()),
                "sessions": counts.sessions,
                "seconds": counts.seconds,
            }))
        })
        .collect();
    serde_json::json!({ "id": id, "enabled": enabled(), "months": months })
}

/// JSON of `summary_of` for the current month.
pub(crate) fn summary(period: &str) -> String {
    summary_of(&current_view(), period, &current_month()).to_string()
}

/// JSON of `peer_of`.
pub(crate) fn peer(id: &str) -> String {
    peer_of(&current_view(), id).to_string()
}

/// Samples one connection's counters for the statistics of `id`.
pub(crate) struct SessionTraffic {
    id: String,
    kind: SessionKind,
    last: TrafficTotals,
    started: Instant,
}

impl SessionTraffic {
    pub(crate) fn new(id: String, conn_type: ConnType) -> Self {
        Self {
            id,
            kind: SessionKind::from_conn_type(conn_type),
            last: TrafficTotals::default(),
            started: Instant::now(),
        }
    }

    /// Adds what the connection carried since the last sample.
    pub(crate) fn sample(&mut self, totals: Option<TrafficTotals>) {
        let Some(totals) = totals else {
            return;
        };
        record(&self.id, self.kind, totals.since(&self.last));
        self.last = totals;
        flush_if_due();
    }

    /// The last sample, and the session counted as ended.
    pub(crate) fn finish(mut self, totals: Option<TrafficTotals>) {
        let Some(totals) = totals else {
            return;
        };
        record(&self.id, self.kind, totals.since(&self.last));
        self.last = totals;
        session_ended(&self.id, self.started.elapsed().as_secs());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn traffic(rx: u64, tx: u64) -> TrafficTotals {
        TrafficTotals {
            tx_bytes: tx,
            rx_bytes: rx,
            ..Default::default()
        }
    }

    fn counts(kind: &str, network: &str, rx: u64, tx: u64) -> PeerMonth {
        let mut month = PeerMonth::default();
        month
            .traffic
            .entry(kind.to_owned())
            .or_default()
            .insert(network.to_owned(), Bytes { rx, tx });
        month
    }

    fn stats(entries: &[(&str, &str, PeerMonth)]) -> StatsFile {
        let mut stats = StatsFile::default();
        for (month, id, counts) in entries {
            stats.peer_month(month, id).add(counts);
        }
        stats
    }

    #[test]
    fn months_count_back_over_the_year() {
        assert_eq!(month_back("2026-12", 0), "2026-12");
        assert_eq!(month_back("2026-12", 11), "2026-01");
        assert_eq!(month_back("2026-03", 3), "2025-12");
        assert_eq!(month_back("2026-01", 24), "2024-01");
        assert_eq!(period_months("this", "2026-01"), ["2026-01"]);
        assert_eq!(period_months("last", "2026-01"), ["2025-12"]);
        assert_eq!(
            period_months("3", "2026-02"),
            ["2026-02", "2026-01", "2025-12"]
        );
    }

    #[test]
    fn retention_keeps_the_chosen_months() {
        assert_eq!(normalize_retention(""), 12);
        assert_eq!(normalize_retention("6"), 6);
        assert_eq!(normalize_retention("24"), 24);
        assert_eq!(normalize_retention("7"), 12);
        assert_eq!(normalize_retention("x"), 12);

        let mut stats = stats(&[
            ("2025-12", "a", counts("desktop", "all", 1, 1)),
            ("2026-01", "a", counts("desktop", "all", 1, 1)),
            ("2026-03", "a", counts("desktop", "all", 1, 1)),
        ]);
        stats.prune("2026-03", 3);
        assert_eq!(
            stats.months.keys().cloned().collect::<Vec<_>>(),
            ["2026-01", "2026-03"]
        );
    }

    #[test]
    fn session_kinds_from_the_connection_type() {
        assert_eq!(
            SessionKind::from_conn_type(ConnType::DEFAULT_CONN),
            SessionKind::Desktop
        );
        assert_eq!(
            SessionKind::from_conn_type(ConnType::FILE_TRANSFER),
            SessionKind::File
        );
        assert_eq!(
            SessionKind::from_conn_type(ConnType::PORT_FORWARD),
            SessionKind::Forward
        );
        assert_eq!(
            SessionKind::from_conn_type(ConnType::RDP),
            SessionKind::Forward
        );
        assert_eq!(
            SessionKind::from_conn_type(ConnType::VIEW_CAMERA),
            SessionKind::Camera
        );
        assert_eq!(
            SessionKind::from_conn_type(ConnType::TERMINAL),
            SessionKind::Terminal
        );
    }

    /// Two processes (the app and a `--connect`) write the same file: each adds its own
    /// counts to what the file holds, nothing is overwritten.
    #[test]
    fn writes_add_to_what_the_file_holds() {
        let dir = std::env::temp_dir().join(format!("traffic-stats-{}", std::process::id()));
        let path = dir.join("merge.json");
        std::fs::remove_file(&path).ok();

        let first = stats(&[("2026-12", "a", counts("desktop", "wifi", 100, 10))]);
        let second = stats(&[
            ("2026-12", "a", counts("desktop", "wifi", 50, 5)),
            ("2026-12", "a", counts("file", "mobile", 7, 3)),
            ("2026-12", "b", counts("terminal", "all", 1, 2)),
        ]);
        merge_into_file(&path, &first, "2026-12", 12).unwrap();
        merge_into_file(&path, &second, "2026-12", 12).unwrap();

        let file = read_file(&path);
        assert_eq!(file.version, FILE_VERSION);
        let a = &file.months["2026-12"]["a"];
        assert_eq!(a.traffic["desktop"]["wifi"], Bytes { rx: 150, tx: 15 });
        assert_eq!(a.traffic["file"]["mobile"], Bytes { rx: 7, tx: 3 });
        assert_eq!(a.total(), Bytes { rx: 157, tx: 18 });
        assert_eq!(file.months["2026-12"]["b"].total(), Bytes { rx: 1, tx: 2 });
        // No temporary file is left.
        assert!(!path.with_extension("json.tmp").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_broken_file_is_moved_aside_and_counting_starts_again() {
        let dir = std::env::temp_dir().join(format!("traffic-stats-broken-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("broken.json");
        std::fs::write(&path, b"{ not json").unwrap();

        assert_eq!(read_file(&path), StatsFile::default());
        assert!(!path.exists());
        assert!(path.with_extension("json.corrupt").exists());
        let pending = stats(&[("2026-12", "a", counts("desktop", "all", 1, 1))]);
        merge_into_file(&path, &pending, "2026-12", 12).unwrap();
        assert_eq!(
            read_file(&path).months["2026-12"]["a"].total(),
            Bytes { rx: 1, tx: 1 }
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn writes_are_due_after_the_interval_or_at_a_new_month() {
        let now = Instant::now();
        let mut ledger = Ledger::default();
        // Nothing waits: never due.
        assert!(!flush_due(&ledger, now, "2026-12"));

        ledger
            .pending
            .peer_month("2026-12", "a")
            .add(&counts("desktop", "all", 1, 1));
        ledger.pending_since = Some(now);
        assert!(!flush_due(
            &ledger,
            now + Duration::from_secs(60),
            "2026-12"
        ));
        assert!(flush_due(&ledger, now + FLUSH_INTERVAL, "2026-12"));
        // The month changed during the session: the old month is written at once.
        assert!(flush_due(&ledger, now + Duration::from_secs(1), "2027-01"));
    }

    #[test]
    fn the_summary_of_a_period_orders_the_peers_by_traffic() {
        let mut big = counts("desktop", "wifi", 9_000, 1_000);
        big.add(&counts("desktop", "mobile", 500, 100));
        big.sessions = 2;
        big.seconds = 600;
        let file = stats(&[
            ("2026-11", "small", counts("file", "wifi", 10, 1)),
            ("2026-12", "big", big),
            ("2026-12", "small", counts("terminal", "mobile", 20, 2)),
            ("2026-09", "old", counts("desktop", "wifi", 1_000_000, 0)),
        ]);
        let summary = summary_of(&file, "3", "2026-12");
        assert_eq!(
            summary["months"],
            serde_json::json!(["2026-12", "2026-11", "2026-10"])
        );
        assert_eq!(
            summary["total"],
            serde_json::json!({ "rx": 9_530, "tx": 1_103 })
        );
        assert_eq!(
            summary["networks"]["wifi"],
            serde_json::json!({ "rx": 9_010, "tx": 1_001 })
        );
        assert_eq!(
            summary["networks"]["mobile"],
            serde_json::json!({ "rx": 520, "tx": 102 })
        );
        assert_eq!(summary["sessions"], 2);
        let ids: Vec<&str> = summary["peers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|peer| peer["id"].as_str().unwrap())
            .collect();
        // Out of the period: "old".
        assert_eq!(ids, ["big", "small"]);
        assert_eq!(
            summary["peers"][1]["total"],
            serde_json::json!({ "rx": 30, "tx": 3 })
        );

        let last = summary_of(&file, "last", "2026-12");
        assert_eq!(last["total"], serde_json::json!({ "rx": 10, "tx": 1 }));
    }

    #[test]
    fn a_peer_shows_its_months_newest_first_with_kinds_and_networks() {
        let mut december = counts("desktop", "wifi", 100, 10);
        december.add(&counts("file", "mobile", 40, 4));
        december.sessions = 3;
        december.seconds = 90;
        let file = stats(&[
            ("2026-11", "a", counts("terminal", "all", 5, 5)),
            ("2026-12", "a", december),
            ("2026-12", "b", counts("desktop", "all", 1, 1)),
        ]);
        let peer = peer_of(&file, "a");
        assert_eq!(peer["months"][0]["month"], "2026-12");
        assert_eq!(
            peer["months"][0]["total"],
            serde_json::json!({ "rx": 140, "tx": 14 })
        );
        assert_eq!(
            peer["months"][0]["kinds"]["file"],
            serde_json::json!({ "rx": 40, "tx": 4 })
        );
        assert_eq!(
            peer["months"][0]["networks"]["mobile"],
            serde_json::json!({ "rx": 40, "tx": 4 })
        );
        assert_eq!(peer["months"][0]["sessions"], 3);
        assert_eq!(peer["months"][1]["month"], "2026-11");
        assert_eq!(peer["months"].as_array().unwrap().len(), 2);
        assert_eq!(peer_of(&file, "nobody")["months"], serde_json::json!([]));
    }

    #[test]
    fn removing_a_peer_drops_its_months_only() {
        let mut file = stats(&[
            ("2026-11", "a", counts("desktop", "all", 1, 1)),
            ("2026-12", "a", counts("desktop", "all", 1, 1)),
            ("2026-12", "b", counts("desktop", "all", 1, 1)),
        ]);
        file.remove_peer("a");
        assert_eq!(file.months.keys().cloned().collect::<Vec<_>>(), ["2026-12"]);
        assert!(file.months["2026-12"].contains_key("b"));
    }

    /// The sampler adds each second's difference; a new connection under the same session
    /// (a reconnect) starts its counters again and is still counted in full.
    #[test]
    fn the_sampler_adds_differences_and_survives_a_new_connection() {
        let mut ledger = StatsFile::default();
        let mut last = TrafficTotals::default();
        for reading in [
            traffic(100, 10),
            traffic(250, 30),
            traffic(40, 5),
            traffic(90, 9),
        ] {
            let delta = reading.since(&last);
            last = reading;
            ledger.peer_month("2026-12", "a").add(&counts(
                "desktop",
                "all",
                delta.rx_bytes,
                delta.tx_bytes,
            ));
        }
        assert_eq!(
            ledger.months["2026-12"]["a"].total(),
            Bytes { rx: 340, tx: 39 }
        );
    }
}
