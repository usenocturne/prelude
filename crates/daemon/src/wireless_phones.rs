use std::{
    collections::{HashMap, VecDeque},
    fmt,
    net::TcpStream,
    os::fd::{AsFd, BorrowedFd},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use prelude_wireless::bluez::RfcommConnection;

const RETAINED_ENDED_SESSIONS: usize = 4;
const BOOTSTRAP_WINDOW: Duration = Duration::from_secs(60);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
struct Slot<T> {
    id: u64,
    peer: String,
    owner: Option<String>,
    station: Option<String>,
    connection: Option<T>,
    claimed: bool,
}

#[derive(Debug)]
struct Slots<T> {
    current: Option<Slot<T>>,
    ended: VecDeque<EndedPhone>,
    next_id: u64,
}

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Self {
            current: None,
            ended: VecDeque::new(),
            next_id: 0,
        }
    }
}

impl<T> Slots<T> {
    fn end_current(&mut self, clean: bool) {
        let Some(slot) = self.current.take() else {
            return;
        };
        if self.ended.len() == RETAINED_ENDED_SESSIONS {
            self.ended.pop_front();
        }
        self.ended.push_back(EndedPhone {
            owner: slot.owner,
            station: slot.station,
            clean,
            at: Instant::now(),
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EndedPhone {
    pub(crate) owner: Option<String>,
    pub(crate) station: Option<String>,
    pub(crate) clean: bool,
    pub(crate) at: Instant,
}

trait EndSession: Send + Sync {
    fn end(&self, id: u64, clean: bool);
}

impl<T: Send> EndSession for Mutex<Slots<T>> {
    fn end(&self, id: u64, clean: bool) {
        let mut slots = lock(self);
        if slots.current.as_ref().is_some_and(|slot| slot.id == id) {
            slots.end_current(clean);
        }
    }
}

pub struct WirelessPhone<T> {
    id: u64,
    peer: String,
    slots: Arc<Mutex<Slots<T>>>,
}

pub type WirelessAndroidAutoPhone = WirelessPhone<TcpStream>;
pub type WirelessCarPlayPhone = WirelessPhone<RfcommConnection>;

impl<T> Clone for WirelessPhone<T> {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            peer: self.peer.clone(),
            slots: Arc::clone(&self.slots),
        }
    }
}

impl<T> fmt::Debug for WirelessPhone<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WirelessPhone")
            .field("id", &self.id)
            .field("peer", &self.peer)
            .field("in_use", &self.is_in_use())
            .finish()
    }
}

impl<T> PartialEq for WirelessPhone<T> {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl<T> Eq for WirelessPhone<T> {}

impl<T> WirelessPhone<T> {
    pub fn peer(&self) -> &str {
        &self.peer
    }

    pub fn is_in_use(&self) -> bool {
        lock(&self.slots)
            .current
            .as_ref()
            .is_some_and(|slot| slot.id == self.id && slot.claimed)
    }
}

impl<T: Send + 'static> WirelessPhone<T> {
    pub fn claim(&self) -> Option<(T, WirelessLease)> {
        let connection = {
            let mut slots = lock(&self.slots);
            let slot = slots.current.as_mut().filter(|slot| slot.id == self.id)?;
            let connection = slot.connection.take()?;
            slot.claimed = true;
            connection
        };
        Some((
            connection,
            WirelessLease {
                id: self.id,
                clean: AtomicBool::new(false),
                slots: Arc::clone(&self.slots) as Arc<dyn EndSession>,
            },
        ))
    }
}

pub struct WirelessLease {
    id: u64,
    clean: AtomicBool,
    slots: Arc<dyn EndSession>,
}

impl fmt::Debug for WirelessLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WirelessLease")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl WirelessLease {
    pub fn ended_by_phone(&self) {
        self.clean.store(true, Ordering::Release);
    }
}

impl Drop for WirelessLease {
    fn drop(&mut self) {
        self.slots.end(self.id, self.clean.load(Ordering::Acquire));
    }
}

pub struct WirelessPhones<T> {
    slots: Arc<Mutex<Slots<T>>>,
}

impl<T> Clone for WirelessPhones<T> {
    fn clone(&self) -> Self {
        Self {
            slots: Arc::clone(&self.slots),
        }
    }
}

impl<T> Default for WirelessPhones<T> {
    fn default() -> Self {
        Self {
            slots: Arc::default(),
        }
    }
}

impl<T> fmt::Debug for WirelessPhones<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WirelessPhones")
            .field("occupied", &!self.is_empty())
            .finish()
    }
}

impl<T> WirelessPhones<T> {
    pub fn snapshot(&self) -> Vec<WirelessPhone<T>> {
        lock(&self.slots)
            .current
            .iter()
            .map(|slot| WirelessPhone {
                id: slot.id,
                peer: slot.peer.clone(),
                slots: Arc::clone(&self.slots),
            })
            .collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        lock(&self.slots).current.is_none()
    }

    pub(crate) fn active_owner(&self) -> Option<String> {
        lock(&self.slots)
            .current
            .as_ref()
            .filter(|slot| slot.claimed)
            .and_then(|slot| slot.owner.clone())
    }

    #[cfg(test)]
    pub(crate) fn belongs_to(&self, owner: &str) -> bool {
        lock(&self.slots)
            .current
            .as_ref()
            .is_some_and(|slot| slot.owner.as_deref() == Some(owner))
    }

    pub(crate) fn withdraw_queued(&self, matches: impl Fn(Option<&str>) -> bool) {
        let mut slots = lock(&self.slots);
        if slots
            .current
            .as_ref()
            .is_some_and(|slot| !slot.claimed && matches(slot.owner.as_deref()))
        {
            slots.current = None;
        }
    }

    pub(crate) fn take_ended(&self) -> Vec<EndedPhone> {
        lock(&self.slots).ended.drain(..).collect()
    }

    #[cfg(test)]
    pub(crate) fn offer(&self, connection: T, peer: String) -> bool {
        self.offer_from(connection, peer, None, None)
    }

    pub(crate) fn offer_from(
        &self,
        connection: T,
        peer: String,
        owner: Option<String>,
        station: Option<String>,
    ) -> bool {
        let mut slots = lock(&self.slots);
        if slots.current.as_ref().is_some_and(|slot| slot.claimed) {
            return false;
        }
        let id = slots.next_id;
        slots.next_id += 1;
        slots.current = Some(Slot {
            id,
            peer,
            owner,
            station,
            connection: Some(connection),
            claimed: false,
        });
        true
    }
}

impl<T: AsFd> WirelessPhones<T> {
    pub(crate) fn retire_closed(&self) {
        let mut slots = lock(&self.slots);
        if slots.current.as_ref().is_some_and(|slot| {
            slot.connection
                .as_ref()
                .is_some_and(|connection| hung_up(connection.as_fd()))
        }) {
            slots.end_current(false);
        }
    }
}

#[cfg(target_os = "linux")]
fn read_hang_up() -> PollFlags {
    PollFlags::from_bits_retain(0x2000)
}

#[cfg(not(target_os = "linux"))]
fn read_hang_up() -> PollFlags {
    PollFlags::empty()
}

fn hung_up(connection: BorrowedFd<'_>) -> bool {
    let mut descriptors = [PollFd::new(connection, read_hang_up())];
    if !matches!(poll(&mut descriptors, PollTimeout::ZERO), Ok(ready) if ready > 0) {
        return false;
    }
    descriptors[0].revents().is_none_or(|events| {
        events.intersects(
            read_hang_up() | PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL,
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserAction {
    Connect,
    Dismiss,
    Forget,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct UserActions(Arc<Mutex<HashMap<String, (UserAction, Instant)>>>);

impl UserActions {
    pub(crate) fn record(&self, address: &str, action: UserAction) {
        lock(&self.0).insert(address.to_owned(), (action, Instant::now()));
    }

    pub(crate) fn supersedes(&self, address: &str, since: Instant) -> bool {
        lock(&self.0)
            .get(address)
            .is_some_and(|(_, at)| *at >= since)
    }

    pub(crate) fn forgotten_since(&self, address: &str, since: Instant) -> bool {
        is_forgotten(&lock(&self.0), address, since)
    }

    pub(crate) fn unless_forgotten<R>(
        &self,
        address: &str,
        since: Instant,
        change: impl FnOnce() -> R,
    ) -> Option<R> {
        let actions = lock(&self.0);
        (!is_forgotten(&actions, address, since)).then(change)
    }
}

fn is_forgotten(
    actions: &HashMap<String, (UserAction, Instant)>,
    address: &str,
    since: Instant,
) -> bool {
    matches!(actions.get(address), Some((UserAction::Forget, at)) if *at >= since)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StationOwner {
    attempt: u64,
    pub(crate) address: String,
    pub(crate) since: Instant,
}

#[derive(Debug, Default)]
struct Bootstraps {
    next_id: u64,
    pending: HashMap<u64, String>,
    accepted: Vec<StationOwner>,
    stations: HashMap<String, StationOwner>,
}

impl Bootstraps {
    fn waiting_for_owner(&mut self, station: Option<&str>) -> bool {
        self.accepted
            .retain(|owner| owner.since.elapsed() < BOOTSTRAP_WINDOW);
        let known = station.and_then(|mac| self.stations.get(mac));
        // Only accepted offers expire. A live RFCOMM attempt can still succeed
        // after that window and be the source of an unknown TCP connection.
        self.pending.values().any(|address| {
            known.map_or(self.accepted.len() < 2, |owner| &owner.address == address)
                && !self.accepted.iter().any(|owner| &owner.address == address)
        })
    }
}

#[derive(Debug, Default)]
pub(crate) struct BootstrapLedger {
    state: Mutex<Bootstraps>,
    changed: Condvar,
}

impl BootstrapLedger {
    pub(crate) fn begin(&self, address: &str) -> u64 {
        let mut bootstraps = lock(&self.state);
        let id = bootstraps.next_id;
        bootstraps.next_id += 1;
        bootstraps.pending.insert(id, address.to_owned());
        id
    }

    pub(crate) fn accepted(&self, id: u64) -> bool {
        let mut bootstraps = lock(&self.state);
        let Some(address) = bootstraps.pending.remove(&id) else {
            return false;
        };
        bootstraps
            .accepted
            .retain(|owner| owner.address != address && owner.since.elapsed() < BOOTSTRAP_WINDOW);
        bootstraps.accepted.push(StationOwner {
            attempt: id,
            address,
            since: Instant::now(),
        });
        self.changed.notify_all();
        true
    }

    pub(crate) fn abandon(&self, id: u64) {
        if lock(&self.state).pending.remove(&id).is_some() {
            self.changed.notify_all();
        }
    }

    pub(crate) fn failed(&self, id: u64) {
        let mut bootstraps = lock(&self.state);
        bootstraps.pending.remove(&id);
        bootstraps.accepted.retain(|owner| owner.attempt != id);
        self.changed.notify_all();
    }

    pub(crate) fn forget(&self, address: &str) {
        let mut bootstraps = lock(&self.state);
        bootstraps.pending.retain(|_, peer| peer != address);
        bootstraps.accepted.retain(|owner| owner.address != address);
        // Keep the old station timestamp so a late TCP retry still fails the forget check.
        self.changed.notify_all();
    }

    pub(crate) fn in_progress(&self, address: &str) -> bool {
        let bootstraps = lock(&self.state);
        bootstraps.pending.values().any(|peer| peer == address)
            || bootstraps
                .accepted
                .iter()
                .any(|owner| owner.address == address && owner.since.elapsed() < BOOTSTRAP_WINDOW)
    }

    pub(crate) fn station_of(&self, address: &str) -> Option<String> {
        lock(&self.state)
            .stations
            .iter()
            .find(|(_, owner)| owner.address == address)
            .map(|(station, _)| station.clone())
    }

    pub(crate) fn owner_of(&self, station: Option<&str>, wait: Duration) -> Option<StationOwner> {
        // The TCP handshake can finish before the WPP success event reaches its RFCOMM thread.
        let (mut bootstraps, outcome) = self
            .changed
            .wait_timeout_while(lock(&self.state), wait, |state| {
                state.waiting_for_owner(station)
            })
            .unwrap_or_else(PoisonError::into_inner);
        let known = station.and_then(|mac| bootstraps.stations.get(mac));
        let index = match known {
            Some(known) => bootstraps
                .accepted
                .iter()
                .position(|owner| owner.address == known.address),
            // An unresolved second bootstrap could be the source of this TCP connection.
            None if !outcome.timed_out() && bootstraps.accepted.len() == 1 => Some(0),
            None => None,
        };
        let Some(index) = index else {
            return known.cloned();
        };
        let owner = bootstraps.accepted.swap_remove(index);
        if let Some(station) = station {
            bootstraps
                .stations
                .retain(|_, previous| previous.address != owner.address);
            bootstraps
                .stations
                .insert(station.to_owned(), owner.clone());
        }
        Some(owner)
    }
}

#[derive(Debug, Default)]
pub(crate) struct UsbGate {
    active: AtomicBool,
    changed: Mutex<Option<Instant>>,
}

impl UsbGate {
    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub(crate) fn set(&self, active: bool, withdraw: impl FnOnce()) -> bool {
        let mut changed = lock(&self.changed);
        if self.active.swap(active, Ordering::AcqRel) == active {
            return false;
        }
        *changed = Some(Instant::now());
        if active {
            withdraw();
        }
        true
    }

    pub(crate) fn admit(&self, accepted_at: Instant, offer: impl FnOnce() -> bool) -> bool {
        let changed = lock(&self.changed);
        !self.is_active() && changed.is_none_or(|changed| accepted_at > changed) && offer()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        net::{SocketAddr, TcpListener},
    };

    use super::*;

    const PIXEL: &str = "10:2B:41:7C:00:9E";
    const TABLET: &str = "00:11:22:33:44:55";

    fn connected_pair() -> (TcpStream, TcpStream, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (server, peer) = listener.accept().expect("accept");
        (server, client, peer)
    }

    fn owned(owner: &str) -> WirelessPhones<u8> {
        let phones = WirelessPhones::default();
        assert!(phones.offer_from(0, "peer".to_owned(), Some(owner.to_owned()), None));
        phones
    }

    #[test]
    fn a_claimed_phone_stays_listed_until_its_lease_drops() {
        let phones = WirelessPhones::<u8>::default();
        assert!(phones.offer(1, "first".to_owned()));
        let listed = phones.snapshot();
        assert_eq!(listed.len(), 1);

        let (_connection, lease) = listed[0].claim().expect("claim");
        assert!(listed[0].claim().is_none());
        assert_eq!(phones.snapshot().len(), 1);
        assert!(
            !phones.offer(2, "second".to_owned()),
            "a running session keeps its slot"
        );

        drop(lease);
        assert!(phones.snapshot().is_empty());
    }

    #[test]
    fn an_unclaimed_connection_is_replaced_and_its_old_handle_dies() {
        let phones = WirelessPhones::<u8>::default();
        assert!(phones.offer(1, "first".to_owned()));
        let stale = phones.snapshot().remove(0);
        assert!(phones.offer(2, "second".to_owned()));
        assert!(stale.claim().is_none());
        assert_ne!(phones.snapshot()[0], stale);
        assert_eq!(phones.snapshot()[0].claim().expect("claim").0, 2);
    }

    #[test]
    fn a_claim_racing_a_retry_never_leaves_two_owners() {
        for _ in 0..200 {
            let phones = WirelessPhones::<u8>::default();
            assert!(phones.offer(1, "first".to_owned()));
            let first = phones.snapshot().remove(0);
            let (claimed, replaced) = std::thread::scope(|scope| {
                let claim = scope.spawn(|| first.claim());
                let retry = scope.spawn(|| phones.offer(2, "second".to_owned()));
                (claim.join().expect("claim"), retry.join().expect("retry"))
            });
            assert_ne!(claimed.is_some(), replaced);
            assert_eq!(phones.snapshot().len(), 1);
        }
    }

    #[test]
    fn an_ended_session_is_reported_once_with_its_owner_and_reason() {
        for clean in [true, false] {
            let phones = owned(PIXEL);
            let (_connection, lease) = phones.snapshot()[0].claim().expect("claim");
            if clean {
                lease.ended_by_phone();
            }
            assert!(phones.take_ended().is_empty());
            drop(lease);
            let ended = phones.take_ended();
            assert_eq!(ended.len(), 1);
            assert_eq!(ended[0].owner.as_deref(), Some(PIXEL));
            assert_eq!(ended[0].clean, clean);
            assert!(phones.take_ended().is_empty());
        }
    }

    #[test]
    fn withdrawing_a_queued_phone_spares_other_owners_and_running_sessions() {
        let phones = owned(PIXEL);
        phones.withdraw_queued(|owner| owner == Some(TABLET));
        assert!(phones.belongs_to(PIXEL));
        phones.withdraw_queued(|owner| owner == Some(PIXEL));
        assert!(phones.is_empty());
        assert!(phones.take_ended().is_empty());

        let phones = owned(PIXEL);
        let _claimed = phones.snapshot()[0].claim().expect("claim");
        phones.withdraw_queued(|_| true);
        assert_eq!(phones.active_owner().as_deref(), Some(PIXEL));
    }

    #[test]
    fn a_closed_offer_is_retired_even_with_unread_data() {
        let phones = WirelessPhones::<TcpStream>::default();
        let (server, mut client, peer) = connected_pair();
        assert!(phones.offer(server, peer.to_string()));
        client.write_all(b"unread").expect("data");
        phones.retire_closed();
        assert!(!phones.is_empty());

        drop(client);
        let deadline = Instant::now() + Duration::from_secs(5);
        while cfg!(target_os = "linux") && !phones.is_empty() && Instant::now() < deadline {
            phones.retire_closed();
        }
        if cfg!(target_os = "linux") {
            assert!(phones.is_empty());
            assert_eq!(phones.take_ended().len(), 1);
        }
    }

    #[test]
    fn user_actions_outrank_only_older_sessions() {
        let actions = UserActions::default();
        let before = Instant::now();
        assert!(!actions.supersedes(PIXEL, before));
        actions.record(PIXEL, UserAction::Connect);
        assert!(actions.supersedes(PIXEL, before));
        assert!(!actions.forgotten_since(PIXEL, before));
        actions.record(PIXEL, UserAction::Forget);
        assert!(actions.forgotten_since(PIXEL, before));
        assert_eq!(actions.unless_forgotten(PIXEL, before, || 1), None);
        assert_eq!(actions.unless_forgotten(TABLET, before, || 1), Some(1));

        let paired_again = Instant::now() + Duration::from_nanos(1);
        assert!(!actions.supersedes(PIXEL, paired_again));
        assert_eq!(actions.unless_forgotten(PIXEL, paired_again, || 1), Some(1));
    }

    fn owner(ledger: &BootstrapLedger, station: &str) -> Option<String> {
        ledger
            .owner_of(Some(station), Duration::ZERO)
            .map(|owner| owner.address)
    }

    #[test]
    fn an_unaccepted_bootstrap_cannot_steal_another_phones_first_station() {
        let ledger = BootstrapLedger::default();
        assert!(ledger.accepted(ledger.begin(PIXEL)));
        let tablet = ledger.begin(TABLET);
        assert_eq!(owner(&ledger, "tablet-mac"), None);
        assert_eq!(ledger.station_of(PIXEL), None);
        ledger.abandon(tablet);
        assert_eq!(owner(&ledger, "pixel-mac").as_deref(), Some(PIXEL));
        ledger.forget(TABLET);
        assert!(!ledger.accepted(tablet));
        assert_eq!(ledger.station_of(TABLET), None);
        assert_eq!(ledger.station_of(PIXEL).as_deref(), Some("pixel-mac"));
        assert_eq!(owner(&ledger, "pixel-mac").as_deref(), Some(PIXEL));
    }

    #[test]
    fn a_bootstrap_is_in_progress_until_its_session_connects() {
        let ledger = BootstrapLedger::default();
        assert!(!ledger.in_progress(PIXEL));
        let attempt = ledger.begin(PIXEL);
        assert!(ledger.in_progress(PIXEL));
        assert!(!ledger.in_progress(TABLET));
        assert!(ledger.accepted(attempt));
        assert!(ledger.in_progress(PIXEL));
        assert_eq!(owner(&ledger, "pixel-mac").as_deref(), Some(PIXEL));
        assert!(!ledger.in_progress(PIXEL));
        ledger.abandon(ledger.begin(PIXEL));
        assert!(!ledger.in_progress(PIXEL));
    }

    #[test]
    fn a_slow_but_open_bluetooth_attempt_still_makes_the_station_ambiguous() {
        let ledger = BootstrapLedger::default();
        let slow = ledger.begin(TABLET);
        assert!(ledger.accepted(ledger.begin(PIXEL)));
        assert_eq!(owner(&ledger, "tablet-mac"), None);
        assert!(ledger.accepted(slow));
        assert_eq!(owner(&ledger, "pixel-mac"), None);
        assert_eq!(ledger.station_of(TABLET), None);
        assert_eq!(ledger.station_of(PIXEL), None);
    }

    #[test]
    fn early_tcp_can_wait_for_a_successful_bootstrap() {
        let ledger = BootstrapLedger::default();
        let pixel = ledger.begin(PIXEL);
        assert_eq!(owner(&ledger, "mac"), None);
        assert_eq!(ledger.station_of(PIXEL), None);
        std::thread::scope(|scope| {
            let connection = scope.spawn(|| ledger.owner_of(Some("mac"), Duration::from_secs(1)));
            assert!(ledger.accepted(pixel));
            let phone = connection.join().expect("listener").expect("accepted");
            assert_eq!(phone.address, PIXEL);
        });
        assert_eq!(ledger.station_of(PIXEL).as_deref(), Some("mac"));
    }

    #[test]
    fn a_second_acceptance_during_the_tcp_handshake_prevents_a_guess() {
        let ledger = BootstrapLedger::default();
        assert!(ledger.accepted(ledger.begin(PIXEL)));
        let tablet = ledger.begin(TABLET);
        std::thread::scope(|scope| {
            let connection = scope.spawn(|| ledger.owner_of(Some("mac"), Duration::from_secs(1)));
            assert!(ledger.accepted(tablet));
            assert_eq!(connection.join().expect("listener"), None);
        });
        assert_eq!(ledger.station_of(PIXEL), None);
        assert_eq!(ledger.station_of(TABLET), None);
    }

    #[test]
    fn a_station_keeps_its_phone_when_another_one_bootstraps() {
        let ledger = BootstrapLedger::default();
        assert!(ledger.accepted(ledger.begin(PIXEL)));
        assert_eq!(owner(&ledger, "pixel-mac").as_deref(), Some(PIXEL));
        let tablet = ledger.begin(TABLET);
        assert_eq!(owner(&ledger, "pixel-mac").as_deref(), Some(PIXEL));
        assert_eq!(owner(&ledger, "tablet-mac"), None);
        assert!(ledger.accepted(tablet));
        assert_eq!(owner(&ledger, "pixel-mac").as_deref(), Some(PIXEL));
        assert_eq!(owner(&ledger, "tablet-mac").as_deref(), Some(TABLET));
        assert_eq!(ledger.station_of(PIXEL).as_deref(), Some("pixel-mac"));
        assert_eq!(ledger.station_of(TABLET).as_deref(), Some("tablet-mac"));
    }

    #[test]
    fn ambiguous_connections_do_not_consume_either_acceptance() {
        let ledger = BootstrapLedger::default();
        assert!(ledger.accepted(ledger.begin(PIXEL)));
        assert_eq!(owner(&ledger, "pixel-mac").as_deref(), Some(PIXEL));
        let tablet = ledger.begin(TABLET);
        let pixel = ledger.begin(PIXEL);
        assert!(ledger.accepted(pixel));
        assert!(ledger.accepted(tablet));
        assert_eq!(owner(&ledger, "new-mac"), None);
        assert_eq!(ledger.owner_of(None, Duration::ZERO), None);
        assert_eq!(ledger.station_of(TABLET), None);
        assert_eq!(owner(&ledger, "pixel-mac").as_deref(), Some(PIXEL));
        assert_eq!(owner(&ledger, "new-mac").as_deref(), Some(TABLET));
    }

    #[test]
    fn a_forgotten_station_needs_a_new_acceptance() {
        let ledger = BootstrapLedger::default();
        let actions = UserActions::default();
        assert!(ledger.accepted(ledger.begin(PIXEL)));
        let station = || {
            ledger
                .owner_of(Some("mac"), Duration::ZERO)
                .expect("known station")
        };
        let old = station();
        let pending = ledger.begin(PIXEL);
        actions.record(PIXEL, UserAction::Forget);
        ledger.forget(PIXEL);
        assert!(!ledger.accepted(pending));
        let fresh = ledger.begin(PIXEL);
        assert_eq!(station(), old);
        assert!(actions.forgotten_since(PIXEL, station().since));
        assert!(ledger.accepted(fresh));
        assert!(!actions.forgotten_since(PIXEL, station().since));
    }

    #[test]
    fn a_failed_join_revokes_only_its_own_unconsumed_acceptance() {
        let ledger = BootstrapLedger::default();
        let failed = ledger.begin(PIXEL);
        assert!(ledger.accepted(failed));
        ledger.failed(failed);
        assert!(ledger.accepted(ledger.begin(TABLET)));
        assert_eq!(owner(&ledger, "tablet-mac").as_deref(), Some(TABLET));

        let old = ledger.begin(PIXEL);
        assert!(ledger.accepted(old));
        assert!(ledger.accepted(ledger.begin(PIXEL)));
        ledger.failed(old);
        assert_eq!(owner(&ledger, "pixel-mac").as_deref(), Some(PIXEL));
    }

    #[test]
    fn an_early_connection_after_forgetting_waits_for_the_new_acceptance() {
        let ledger = BootstrapLedger::default();
        assert!(ledger.accepted(ledger.begin(PIXEL)));
        let old = ledger.owner_of(Some("mac"), Duration::ZERO).expect("owner");
        ledger.forget(PIXEL);
        let fresh = ledger.begin(PIXEL);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                assert!(ledger.accepted(fresh));
            });
            let owner = ledger
                .owner_of(Some("mac"), Duration::from_secs(1))
                .expect("new owner");
            assert_eq!(owner.address, PIXEL);
            assert!(owner.since > old.since);
        });
    }

    #[test]
    fn a_bootstrap_attempt_is_used_once_and_expires_or_fails() {
        let ledger = BootstrapLedger::default();
        let failed = ledger.begin(PIXEL);
        let current = ledger.begin(TABLET);
        ledger.abandon(failed);
        assert!(!ledger.accepted(failed));
        assert_eq!(ledger.owner_of(None, Duration::ZERO), None);
        assert!(ledger.accepted(current));
        let owner = ledger.owner_of(None, Duration::ZERO).expect("accepted");
        assert_eq!(owner.address, TABLET);
        assert!(!ledger.accepted(current));
        assert_eq!(ledger.owner_of(None, Duration::ZERO), None);

        assert!(ledger.accepted(ledger.begin(PIXEL)));
        lock(&ledger.state).accepted[0].since = Instant::now()
            .checked_sub(BOOTSTRAP_WINDOW)
            .expect("monotonic clock");
        assert_eq!(ledger.owner_of(Some("mac"), Duration::ZERO), None);
    }

    #[test]
    fn offers_from_before_a_usb_change_are_refused() {
        let gate = UsbGate::default();
        let early = Instant::now();
        assert!(gate.admit(early, || true));
        let phones = owned(PIXEL);
        assert!(gate.set(true, || phones.withdraw_queued(|_| true)));
        assert!(phones.is_empty());
        assert!(!gate.set(true, || panic!("no second transition")));
        assert!(!gate.admit(Instant::now(), || panic!("offered during USB")));
        assert!(gate.set(false, || panic!("nothing to withdraw")));
        assert!(!gate.admit(early, || panic!("stale offer")));
        assert!(gate.admit(Instant::now() + Duration::from_nanos(1), || true));
    }

    #[test]
    fn a_usb_change_keeps_an_active_lease() {
        let gate = UsbGate::default();
        let phones = owned(PIXEL);
        let (_connection, lease) = phones.snapshot()[0].claim().expect("claim");
        gate.set(true, || phones.withdraw_queued(|_| true));
        assert!(!phones.is_empty());
        drop(lease);
        assert!(phones.is_empty());
    }
}
