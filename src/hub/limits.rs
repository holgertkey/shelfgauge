//! Request rate limits of the hub, in memory (a restart clears them).
//!
//! - [`DeviceLimiter`]: a token bucket per device token, the main control: up to
//!   `requests_per_minute` requests at once, refilled at that rate.
//! - [`WindowLimiter`]: a fixed window per client address: one hour for the routes
//!   without a token (sign-in, invites, pairing, new libraries), one day for the
//!   libraries created with open registration. Keyed by [`client_key`]: the peer, or
//!   for a peer in `[server] trusted_proxies` the client it names in
//!   `X-Forwarded-For` (by default loopback is trusted: Caddy or the ngrok agent on
//!   the hub's machine). Requests from an untrusted loopback peer (a proxy on this
//!   machine with `trusted_proxies = []`) share one budget. An IPv6 client is counted
//!   by its /64, the block one subscriber usually gets.
//!
//! - [`LoginLimiter`]: failed password checks per address (or account) and per client
//!   address, answered with a growing delay, never a lock, on the hub's clock.
//!
//! Client addresses are never logged. The clock is passed in, so tests need not wait.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// The number of keys kept before stale entries are dropped.
const PRUNE_AT: usize = 4096;

/// A map of a limiter that drops its stale entries now and then: when it reaches
/// twice the size it had after the last pruning (at least [`PRUNE_AT`]). Pruning at a
/// fixed size instead scanned the whole map at every request once more than
/// [`PRUNE_AT`] keys were live (10 500 devices: a fifth of the hub's CPU, the load
/// test of 2026-12-11); now a scan is paid for by as many new keys.
#[derive(Debug)]
struct Pruned<K, V> {
    map: HashMap<K, V>,
    /// The size at which the next pruning runs.
    next: usize,
    /// Prunings so far (for tests).
    scans: u64,
}

impl<K, V> Default for Pruned<K, V> {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            next: PRUNE_AT,
            scans: 0,
        }
    }
}

impl<K: Eq + std::hash::Hash, V> Pruned<K, V> {
    /// Keeps only the entries `keep` accepts, when the map has grown enough.
    fn prune(&mut self, keep: impl FnMut(&K, &mut V) -> bool) {
        if self.map.len() >= self.next {
            self.map.retain(keep);
            self.next = PRUNE_AT.max(2 * self.map.len());
            self.scans += 1;
        }
    }
}

impl<K, V> std::ops::Deref for Pruned<K, V> {
    type Target = HashMap<K, V>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl<K, V> std::ops::DerefMut for Pruned<K, V> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.map
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    updated: Instant,
}

/// A token bucket per device id.
#[derive(Debug)]
pub(crate) struct DeviceLimiter {
    /// Changed by a reload ([`set_rate`](Self::set_rate)).
    per_minute: AtomicU32,
    buckets: Mutex<Pruned<i64, Bucket>>,
}

impl DeviceLimiter {
    /// Allows `per_minute` requests per device and minute.
    pub(crate) fn new(per_minute: u32) -> Self {
        Self {
            per_minute: AtomicU32::new(per_minute.max(1)),
            buckets: Mutex::new(Pruned::default()),
        }
    }

    /// Allows `per_minute` requests from now on; the buckets keep what they hold (a
    /// smaller rate caps them at the next request).
    pub(crate) fn set_rate(&self, per_minute: u32) {
        self.per_minute.store(per_minute.max(1), Ordering::Relaxed);
    }

    /// Takes one request of `device` at `now`: `Err` with the wait when its bucket is
    /// empty.
    pub(crate) fn take(&self, device: i64, now: Instant) -> Result<(), Duration> {
        let per_minute = f64::from(self.per_minute.load(Ordering::Relaxed));
        let rate = per_minute / 60.0;
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        // A bucket that has been refilled completely (in a minute) is the same as none.
        map.prune(|_, b| now.saturating_duration_since(b.updated) < Duration::from_secs(60));
        let bucket = map.entry(device).or_insert(Bucket {
            tokens: per_minute,
            updated: now,
        });
        let elapsed = now.saturating_duration_since(bucket.updated).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * rate).min(per_minute);
        bucket.updated = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1.0 - bucket.tokens) / rate))
        }
    }
}

/// An entry of `[server] trusted_proxies`: one address or a CIDR range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IpRange {
    network: IpAddr,
    prefix: u8,
}

impl IpRange {
    /// Parses `address` or `address/prefix` (`127.0.0.1`, `10.0.0.0/8`, `::1`,
    /// `fd00::/8`).
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let mut address: IpAddr = address.parse().ok()?;
        let prefix = match prefix {
            Some(prefix) => prefix
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= max_prefix(address))?,
            None => {
                address = address.to_canonical();
                max_prefix(address)
            }
        };
        Some(Self {
            network: mask(address, prefix),
            prefix,
        })
    }

    /// Whether `ip` (canonical) is in the range.
    pub(crate) fn contains(&self, ip: IpAddr) -> bool {
        ip.is_ipv4() == self.network.is_ipv4() && mask(ip, self.prefix) == self.network
    }
}

impl std::fmt::Display for IpRange {
    /// `network/prefix`, the network's bits past the prefix cleared.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix)
    }
}

fn max_prefix(ip: IpAddr) -> u8 {
    if ip.is_ipv4() { 32 } else { 128 }
}

/// `ip` with all but its first `prefix` bits cleared.
fn mask(ip: IpAddr, prefix: u8) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => {
            let bits = u32::from(v4) & u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V4(Ipv4Addr::from(bits))
        }
        IpAddr::V6(v6) => {
            let bits = u128::from(v6) & u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V6(Ipv6Addr::from(bits))
        }
    }
}

/// The key of a client's public budget: `None` for the shared budget.
///
/// A peer in `trusted` (a reverse proxy) is replaced by the rightmost address of the
/// `X-Forwarded-For` values (in header order) that is not itself trusted; values
/// that cannot be read (`forwarded` is `None`, or an entry is no address) or that
/// name only trusted addresses give the shared budget, never the proxy's own. An
/// untrusted loopback peer shares the budget too (an unlisted proxy on this machine).
/// IPv6 clients are keyed by their /64.
pub(crate) fn client_key(
    peer: Option<IpAddr>,
    forwarded: Option<&[&str]>,
    trusted: &[IpRange],
) -> Option<IpAddr> {
    let peer = peer?.to_canonical();
    let is_trusted = |ip: IpAddr| trusted.iter().any(|range| range.contains(ip));
    let client = if is_trusted(peer) {
        let entries: Vec<&str> = forwarded?.iter().flat_map(|v| v.split(',')).collect();
        let mut client = None;
        for entry in entries.into_iter().rev() {
            let ip = forwarded_address(entry)?;
            if !is_trusted(ip) {
                client = Some(ip);
                break;
            }
        }
        client?
    } else if peer.is_loopback() {
        return None;
    } else {
        peer
    };
    Some(match client {
        IpAddr::V6(_) => mask(client, 64),
        IpAddr::V4(_) => client,
    })
}

/// One `X-Forwarded-For` entry: an address, maybe with a port or in brackets.
fn forwarded_address(entry: &str) -> Option<IpAddr> {
    let entry = entry.trim();
    let ip = entry
        .parse::<IpAddr>()
        .or_else(|_| entry.parse::<SocketAddr>().map(|a| a.ip()))
        .or_else(|_| {
            entry
                .strip_prefix('[')
                .and_then(|e| e.strip_suffix(']'))
                .unwrap_or("")
                .parse::<IpAddr>()
        })
        .ok()?;
    Some(ip.to_canonical())
}

/// A minute, the window of an audience catalog's reads per read token.
pub(crate) const MINUTE: Duration = Duration::from_secs(60);

/// An hour, the window of the public budget.
pub(crate) const HOUR: Duration = Duration::from_secs(3600);

/// A day, the window of the new-account limit.
pub(crate) const DAY: Duration = Duration::from_secs(86_400);

#[derive(Debug, Clone, Copy)]
struct Window {
    started: Instant,
    requests: u32,
}

/// A fixed window per key: a client address (`None`: the shared budget of loopback
/// peers), or an account (the lookups of V3 Phase 48).
#[derive(Debug)]
pub(crate) struct WindowLimiter<K = Option<IpAddr>> {
    /// 0 = no limit; changed by a reload ([`set_limit`](Self::set_limit)).
    per_window: AtomicU32,
    length: Duration,
    windows: Mutex<Pruned<K, Window>>,
}

impl<K: Eq + std::hash::Hash + Copy> WindowLimiter<K> {
    /// Allows `per_window` events per address in each window of `length` (0 = no
    /// limit).
    pub(crate) fn new(per_window: u32, length: Duration) -> Self {
        Self {
            per_window: AtomicU32::new(per_window),
            length,
            windows: Mutex::new(Pruned::default()),
        }
    }

    /// Allows `per_window` events per window from now on (0 = no limit); the windows
    /// keep their counts.
    pub(crate) fn set_limit(&self, per_window: u32) {
        self.per_window.store(per_window, Ordering::Relaxed);
    }

    /// Counts an event of `address` at `now`: `Err` with the wait when its window is
    /// used up (nothing is counted then).
    pub(crate) fn begin(&self, address: K, now: Instant) -> Result<(), Duration> {
        self.with_window(address, now, true)
    }

    /// Like [`begin`](Self::begin) without counting: for events counted only when
    /// they succeed ([`count`](Self::count)).
    pub(crate) fn check(&self, address: K, now: Instant) -> Result<(), Duration> {
        self.with_window(address, now, false)
    }

    /// Counts an event of `address` in the window a [`check`](Self::check) opened.
    pub(crate) fn count(&self, address: K) {
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(window) = map.get_mut(&address) {
            window.requests = window.requests.saturating_add(1);
        }
    }

    fn with_window(&self, address: K, now: Instant, count: bool) -> Result<(), Duration> {
        let per_window = self.per_window.load(Ordering::Relaxed);
        if per_window == 0 {
            return Ok(());
        }
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        map.prune(|_, w| now.saturating_duration_since(w.started) < self.length);
        let window = map.entry(address).or_insert(Window {
            started: now,
            requests: 0,
        });
        let age = now.saturating_duration_since(window.started);
        if age >= self.length {
            *window = Window {
                started: now,
                requests: 0,
            };
        } else if window.requests >= per_window {
            return Err(self.length - age);
        }
        if count {
            window.requests += 1;
        }
        Ok(())
    }
}

/// What failed password checks are counted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LoginKey {
    /// The SHA-256 of an address `name.handle` (normalized) tried at sign-in.
    Address([u8; 32]),
    /// The internal id of an account whose current password a device confirms.
    Account(i64),
    /// A client address ([`client_key`]).
    Client(IpAddr),
}

impl LoginKey {
    /// Failures without a delay.
    fn free(self) -> u32 {
        match self {
            Self::Address(_) | Self::Account(_) => 3,
            // A family signs in from one home address.
            Self::Client(_) => 10,
        }
    }
}

/// The longest delay after failed password checks, in seconds: knowing someone's
/// address slows their sign-in down at worst this much, never locks it.
pub(crate) const MAX_LOGIN_DELAY: i64 = 900;

/// Failures are forgotten after this long without one (seconds).
const LOGIN_MEMORY: i64 = 86_400;

#[derive(Debug, Clone, Copy)]
struct Strikes {
    failures: u32,
    until: i64,
    last: i64,
}

/// Failed password checks per [`LoginKey`]: after a few free ones each failure makes
/// the key wait twice as long as the last, up to [`MAX_LOGIN_DELAY`]. Checked before
/// any hashing; a success clears its address or account. Times are Unix seconds.
#[derive(Debug, Default)]
pub(crate) struct LoginLimiter {
    strikes: Mutex<Pruned<LoginKey, Strikes>>,
}

impl LoginLimiter {
    /// `Err` with the wait when any of `keys` must still wait at `now`.
    pub(crate) fn check(&self, keys: &[LoginKey], now: i64) -> Result<(), Duration> {
        let map = self.strikes.lock().unwrap_or_else(|e| e.into_inner());
        let wait = (keys.iter())
            .filter_map(|key| map.get(key))
            .map(|strikes| strikes.until - now)
            .max()
            .unwrap_or(0);
        if wait > 0 {
            Err(Duration::from_secs(wait as u64))
        } else {
            Ok(())
        }
    }

    /// Counts a failure of each of `keys` at `now`.
    pub(crate) fn fail(&self, keys: &[LoginKey], now: i64) {
        let mut map = self.strikes.lock().unwrap_or_else(|e| e.into_inner());
        map.prune(|_, s| now - s.last < LOGIN_MEMORY);
        for key in keys {
            let strikes = map.entry(*key).or_insert(Strikes {
                failures: 0,
                until: now,
                last: now,
            });
            if now - strikes.last >= LOGIN_MEMORY {
                strikes.failures = 0;
            }
            strikes.failures += 1;
            strikes.last = now;
            let over = strikes.failures.saturating_sub(key.free());
            if over > 0 {
                let delay = 1i64
                    .checked_shl(over - 1)
                    .unwrap_or(MAX_LOGIN_DELAY)
                    .min(MAX_LOGIN_DELAY);
                strikes.until = now + delay;
            }
        }
    }

    /// Clears the failures of `key` (a correct password for it).
    pub(crate) fn succeed(&self, key: LoginKey) {
        let mut map = self.strikes.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_buckets_refill_over_time() {
        let limiter = DeviceLimiter::new(60);
        let start = Instant::now();
        for _ in 0..60 {
            limiter.take(1, start).unwrap();
        }
        let wait = limiter.take(1, start).unwrap_err();
        assert!(wait <= Duration::from_secs(1), "{wait:?}");
        assert!(limiter.take(2, start).is_ok(), "per device");
        assert!(limiter.take(1, start + Duration::from_secs(1)).is_ok());
        assert!(limiter.take(1, start + Duration::from_secs(1)).is_err());
    }

    /// Many live devices (more than [`PRUNE_AT`]) do not make every request scan the
    /// whole map (the load test of 2026-12-11: a fifth of the hub's CPU), and stale
    /// buckets are still dropped.
    #[test]
    fn many_live_devices_do_not_scan_the_buckets_at_every_request() {
        let limiter = DeviceLimiter::new(60);
        let start = Instant::now();
        let devices = 3 * PRUNE_AT as i64;
        for round in 0..10u64 {
            let now = start + Duration::from_secs(round * 5);
            for device in 0..devices {
                limiter.take(device, now).unwrap();
            }
        }
        let scans = limiter.buckets.lock().unwrap().scans;
        assert!(scans <= 3, "{scans} scans for {} requests", 10 * devices);
        // A minute later the stale ones go once the map grows again.
        let later = start + Duration::from_secs(120);
        for device in devices..3 * devices {
            limiter.take(device, later).unwrap();
        }
        let buckets = limiter.buckets.lock().unwrap();
        assert!(buckets.len() <= 2 * devices as usize, "{}", buckets.len());
        assert!(!buckets.contains_key(&0), "a stale bucket was dropped");
    }

    #[test]
    fn a_new_rate_keeps_the_buckets() {
        let limiter = DeviceLimiter::new(2);
        let start = Instant::now();
        limiter.take(1, start).unwrap();
        limiter.take(1, start).unwrap();
        limiter.set_rate(600);
        // The empty bucket stays empty, but refills at the new rate.
        assert!(limiter.take(1, start).is_err());
        assert!(limiter.take(1, start + Duration::from_millis(200)).is_ok());
        let window = WindowLimiter::new(1, HOUR);
        let ip: Option<IpAddr> = Some("192.0.2.1".parse().unwrap());
        window.begin(ip, start).unwrap();
        assert!(window.begin(ip, start).is_err());
        window.set_limit(2);
        window.begin(ip, start).unwrap();
        assert!(window.begin(ip, start).is_err(), "the count was kept");
        window.set_limit(0);
        window.begin(ip, start).unwrap();
    }

    #[test]
    fn public_windows_are_per_address_and_reset() {
        let limiter = WindowLimiter::new(2, HOUR);
        let start = Instant::now();
        let ip: Option<IpAddr> = Some("192.0.2.1".parse().unwrap());
        limiter.begin(ip, start).unwrap();
        limiter.begin(ip, start).unwrap();
        assert!(limiter.begin(ip, start).is_err());
        assert!(
            limiter.begin(None, start).is_ok(),
            "the proxy budget is separate"
        );
        assert!(limiter.begin(ip, start + HOUR).is_ok());
    }

    #[test]
    fn checked_windows_count_only_successes() {
        let limiter = WindowLimiter::new(1, DAY);
        let start = Instant::now();
        let ip: Option<IpAddr> = Some("192.0.2.1".parse().unwrap());
        limiter.check(ip, start).unwrap();
        limiter.check(ip, start).unwrap();
        limiter.count(ip);
        let wait = limiter.check(ip, start + HOUR).unwrap_err();
        assert_eq!(wait, DAY - HOUR);
        assert!(limiter.check(ip, start + DAY).is_ok());
        let unlimited = WindowLimiter::new(0, DAY);
        for _ in 0..10 {
            unlimited.begin(ip, start).unwrap();
        }
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn ranges(list: &[&str]) -> Vec<IpRange> {
        list.iter().map(|r| IpRange::parse(r).unwrap()).collect()
    }

    #[test]
    fn ranges_parse_and_match() {
        let lan = IpRange::parse("10.1.0.0/16").unwrap();
        assert!(lan.contains(ip("10.1.200.3")));
        assert!(!lan.contains(ip("10.2.0.1")));
        assert!(!lan.contains(ip("::1")));
        assert!(
            IpRange::parse("0.0.0.0/0")
                .unwrap()
                .contains(ip("192.0.2.1"))
        );
        let v6 = IpRange::parse("fd00::/8").unwrap();
        assert!(v6.contains(ip("fd12::1")));
        assert!(
            IpRange::parse("::ffff:127.0.0.1")
                .unwrap()
                .contains(ip("127.0.0.1"))
        );
        for bad in [
            "",
            "10.0.0.0/33",
            "::/129",
            "10.0.0.0/",
            "host",
            "10.0.0.1/8/8",
        ] {
            assert_eq!(IpRange::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn untrusted_peers_are_their_own_clients() {
        let trusted = ranges(&["127.0.0.1"]);
        let spoofed = Some(&["198.51.100.7"][..]);
        assert_eq!(
            client_key(Some(ip("192.0.2.1")), spoofed, &trusted),
            Some(ip("192.0.2.1")),
            "forwarded values of an untrusted peer are ignored"
        );
        assert_eq!(client_key(Some(ip("127.0.0.1")), spoofed, &[]), None);
        assert_eq!(client_key(Some(ip("::1")), None, &trusted), None);
        assert_eq!(client_key(None, spoofed, &trusted), None);
        assert_eq!(
            client_key(Some(ip("::ffff:192.0.2.1")), None, &[]),
            Some(ip("192.0.2.1"))
        );
    }

    #[test]
    fn a_trusted_proxy_names_the_rightmost_untrusted_client() {
        let trusted = ranges(&["127.0.0.1", "10.0.0.0/8"]);
        let local = Some(ip("127.0.0.1"));
        let key = |values: &[&str]| client_key(local, Some(values), &trusted);
        assert_eq!(key(&["192.0.2.1"]), Some(ip("192.0.2.1")));
        // nginx appends the peer to what the client sent: the client's own value is
        // left of it and not believed.
        assert_eq!(
            key(&["203.0.113.9, 192.0.2.1, 10.0.0.2"]),
            Some(ip("192.0.2.1"))
        );
        assert_eq!(key(&["203.0.113.9", "192.0.2.1"]), Some(ip("192.0.2.1")));
        assert_eq!(key(&[" 192.0.2.1:4711 "]), Some(ip("192.0.2.1")));
        assert_eq!(key(&["[2001:db8::1]:443"]), Some(ip("2001:db8::")));
        assert_eq!(key(&["[2001:db8::1]"]), Some(ip("2001:db8::")));
        // Nothing usable: the shared budget, never the proxy's own address.
        assert_eq!(key(&[]), None);
        assert_eq!(key(&["10.0.0.3"]), None);
        assert_eq!(key(&["192.0.2.1, unknown"]), None);
        assert_eq!(key(&[""]), None);
        assert_eq!(client_key(local, None, &trusted), None);
    }

    #[test]
    fn ipv6_clients_are_keyed_by_their_slash_64() {
        let a = client_key(Some(ip("2001:db8:1:2::1")), None, &[]);
        let b = client_key(Some(ip("2001:db8:1:2:ffff::9")), None, &[]);
        let c = client_key(Some(ip("2001:db8:1:3::1")), None, &[]);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn failed_logins_slow_down_and_never_lock() {
        let limiter = LoginLimiter::default();
        let address = LoginKey::Address([1; 32]);
        let other = LoginKey::Address([2; 32]);
        let mut now = 1000;
        for _ in 0..3 {
            limiter.check(&[address], now).unwrap();
            limiter.fail(&[address], now);
        }
        limiter.check(&[address], now).unwrap();
        let mut waits = Vec::new();
        for _ in 0..13 {
            limiter.fail(&[address], now);
            let wait = limiter.check(&[address], now).unwrap_err().as_secs() as i64;
            waits.push(wait);
            now += wait;
            // Once the wait is over the key may try again.
            limiter.check(&[address], now).unwrap();
        }
        assert_eq!(&waits[..5], [1, 2, 4, 8, 16]);
        assert_eq!(*waits.last().unwrap(), MAX_LOGIN_DELAY);
        limiter.check(&[other], 1000).unwrap();
        // A success clears it; a day without failures forgets them.
        limiter.fail(&[address], now);
        limiter.succeed(address);
        limiter.check(&[address], now).unwrap();
        for _ in 0..4 {
            limiter.fail(&[other], now);
        }
        assert!(limiter.check(&[address, other], now).is_err());
        limiter.fail(&[other], now + LOGIN_MEMORY + 1);
        limiter.check(&[other], now + LOGIN_MEMORY + 1).unwrap();
    }
}
