use std::{
    collections::{HashMap, HashSet},
    fmt, fs,
    io::{self, Read},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc::RecvTimeoutError,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use platform_superbird::{AccessoryIdentitySource, SuperbirdIdentitySource, write_private_file};
use prelude_bluetooth_sco::ScoListener;
use prelude_wireless::{
    access_point::{self, AccessPoint, AccessPointConfig, ChannelWidth, StationControl},
    bluez::{
        self, BluetoothConfig, BluetoothControl, BluetoothService, PairingPasskeys, PhoneKind,
        RfcommConnection, RfcommProfile,
    },
    hfp, wpp,
};

use crate::{
    DaemonConfig, DisplayPlatform, Error, Result, WirelessConfig,
    hands_free::HandsFree,
    known_phones::{self, KnownPhone},
    load_last_display_platform,
    wireless_phones::{
        BootstrapLedger, EndedPhone, UsbGate, UserAction, UserActions, WirelessPhone,
        WirelessPhones,
    },
};

const SUPERVISOR_POLL: Duration = Duration::from_millis(100);
const ACCESS_POINT_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const ACCESS_POINT_RETRY: Duration = Duration::from_secs(5);
const BLUETOOTH_RETRY: Duration = Duration::from_secs(5);
const BLUETOOTH_START_RETRY: Duration = Duration::from_secs(1);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(20);
const MINIMUM_PAGE_GAP: Duration = Duration::from_secs(5);
const HAND_BACK_FOCUS: Duration = Duration::from_secs(20);
pub(crate) const FOCUS_WINDOW: Duration = Duration::from_secs(60);
const ACCESS_POINT_WAIT: Duration = Duration::from_secs(20);
const BOOTSTRAP_ACCEPT_WAIT: Duration = Duration::from_millis(500);
const RFCOMM_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const PROJECTION_WRITE_TIMEOUT: Duration = Duration::from_secs(4);
const CALL_AUDIO_ACCEPT_POLL: Duration = Duration::from_millis(500);
const PASSPHRASE_LEN: usize = 16;
const PASSPHRASE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";

#[derive(Clone, PartialEq, Eq)]
pub struct AccessPointInfo {
    pub ssid: String,
    pub passphrase: String,
    pub bssid: String,
    pub channel: u8,
    pub frequency_mhz: u32,
    pub ipv4: Ipv4Addr,
    pub ipv6_link_local: Option<Ipv6Addr>,
    pub interface: String,
    pub interface_index: u32,
    pub stations: StationControl,
}

impl fmt::Debug for AccessPointInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccessPointInfo")
            .field("ssid", &self.ssid)
            .field("passphrase", &"[redacted]")
            .field("bssid", &self.bssid)
            .field("channel", &self.channel)
            .field("ipv4", &self.ipv4)
            .field("ipv6_link_local", &self.ipv6_link_local)
            .field("interface", &self.interface)
            .finish()
    }
}

pub(crate) type SharedAccessPoint = Arc<RwLock<Option<AccessPointInfo>>>;

pub(crate) type SharedBluetoothAddress = Arc<RwLock<Option<[u8; 6]>>>;
pub(crate) type SharedBluetoothControl = Arc<RwLock<Option<BluetoothControl>>>;
type SharedFocus = Arc<Mutex<Option<(String, Instant)>>>;
type SharedDismissed = Arc<Mutex<HashSet<String>>>;
type SharedStation = Arc<Mutex<Option<String>>>;
type SharedDenied = Arc<Mutex<HashMap<String, String>>>;
type SharedRadio = Arc<RwLock<(u8, u16)>>;

#[derive(Debug, Clone)]
pub struct WirelessPhoneDirectory {
    state_dir: PathBuf,
    android_auto: WirelessPhones<TcpStream>,
    carplay: WirelessPhones<RfcommConnection>,
    bootstraps: Arc<BootstrapLedger>,
    actions: UserActions,
    bluetooth_control: SharedBluetoothControl,
    focus: SharedFocus,
    dismissed: SharedDismissed,
    access_point: SharedAccessPoint,
    android_auto_station: SharedStation,
    denied: SharedDenied,
}

impl WirelessPhoneDirectory {
    pub fn phones(&self) -> Vec<KnownPhone> {
        known_phones::load(&self.state_dir)
    }

    pub fn active(&self) -> Option<String> {
        active_peer(&self.carplay, &self.android_auto)
    }

    pub fn has_session(&self) -> bool {
        [
            self.carplay.snapshot().iter().any(WirelessPhone::is_in_use),
            self.android_auto
                .snapshot()
                .iter()
                .any(WirelessPhone::is_in_use),
        ]
        .contains(&true)
    }

    pub fn android_auto_station(&self) -> Option<String> {
        self.android_auto_station.lock().ok()?.clone()
    }

    pub fn connect(&self, address: &str) -> io::Result<()> {
        let phone = known_phones::promote(&self.state_dir, address)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown phone"))?;
        self.actions.record(&phone.address, UserAction::Connect);
        set_dismissed(&self.dismissed, &phone.address, false);
        self.admit_station(&phone.address);
        if let Ok(mut focus) = self.focus.lock() {
            *focus = Some((phone.address.clone(), Instant::now() + FOCUS_WINDOW));
        }
        let other_phone = |owner: Option<&str>| owner != Some(phone.address.as_str());
        self.carplay.withdraw_queued(other_phone);
        self.android_auto.withdraw_queued(other_phone);
        if phone.kind == PhoneKind::AndroidAuto
            && self.android_auto.is_empty()
            && self.bootstraps.station_of(&phone.address) != self.android_auto_station()
        {
            self.kick_android_auto_station("settings connect");
        }
        if let Some(control) = current_control(&self.bluetooth_control) {
            control.connect(&phone.address, phone.kind);
        }
        Ok(())
    }

    pub fn disconnect(&self, address: &str) {
        if let Some(control) = current_control(&self.bluetooth_control) {
            control.disconnect(address);
        }
    }

    pub fn dismiss(&self, address: &str) {
        self.actions.record(address, UserAction::Dismiss);
        set_dismissed(&self.dismissed, address, true);
        self.bootstraps.forget(address);
        if let Ok(mut focus) = self.focus.lock()
            && focus.as_ref().is_some_and(|(target, _)| target == address)
        {
            *focus = None;
        }
        self.withdraw(address);
        self.disconnect(address);
        self.deny_station(address);
    }

    fn withdraw(&self, address: &str) {
        self.carplay.withdraw_queued(|owner| owner == Some(address));
        self.android_auto
            .withdraw_queued(|owner| owner == Some(address));
    }

    pub fn forget(&self, address: &str) -> io::Result<()> {
        self.actions.record(address, UserAction::Forget);
        self.bootstraps.forget(address);
        self.withdraw(address);
        known_phones::forget(&self.state_dir, address)?;
        set_dismissed(&self.dismissed, address, false);
        self.admit_station(address);
        if let Ok(mut focus) = self.focus.lock()
            && focus.as_ref().is_some_and(|(target, _)| target == address)
        {
            *focus = None;
        }
        if let Some(control) = current_control(&self.bluetooth_control) {
            control.remove(address);
        }
        Ok(())
    }

    fn deny_station(&self, address: &str) {
        let Some(station) = self.bootstraps.station_of(address) else {
            return;
        };
        if let Ok(mut denied) = self.denied.lock() {
            denied.insert(address.to_owned(), station.clone());
        }
        let Some(stations) = current_stations(&self.access_point) else {
            return;
        };
        match stations.deny(&station) {
            Ok(()) => tracing::info!(peer = address, station, "kicked the phone off Wi-Fi"),
            Err(error) => {
                tracing::warn!(peer = address, station, %error, "kicking the phone off Wi-Fi failed");
            }
        }
    }

    pub(crate) fn kick_android_auto_station(&self, reason: &str) -> bool {
        let station = self.android_auto_station();
        let Some(station) = station else {
            tracing::debug!(reason, "no Android Auto Wi-Fi station to deauthenticate");
            return false;
        };
        let Some(stations) = current_stations(&self.access_point) else {
            tracing::warn!(
                reason,
                station,
                "access point is down; cannot deauthenticate"
            );
            return false;
        };
        match stations.deauthenticate(&station) {
            Ok(()) => {
                if let Ok(mut current) = self.android_auto_station.lock() {
                    *current = None;
                }
                tracing::info!(
                    station,
                    reason,
                    "deauthenticated the phone from Wi-Fi to restart wireless Android Auto"
                );
                true
            }
            Err(error) => {
                tracing::warn!(
                    station,
                    reason,
                    %error,
                    "deauthenticating the phone from Wi-Fi failed"
                );
                false
            }
        }
    }

    fn admit_station(&self, address: &str) {
        admit_station(&self.denied, address, |station| {
            current_stations(&self.access_point).map_or(Ok(()), |stations| stations.admit(station))
        });
    }
}

fn admit_station<E: fmt::Display>(
    denied: &SharedDenied,
    address: &str,
    admit: impl FnOnce(&str) -> std::result::Result<(), E>,
) {
    let station = denied
        .lock()
        .ok()
        .and_then(|denied| denied.get(address).cloned());
    let Some(station) = station else {
        return;
    };
    match admit(&station) {
        Ok(()) => {
            if let Ok(mut denied) = denied.lock()
                && denied.get(address) == Some(&station)
            {
                denied.remove(address);
            }
        }
        Err(error) => {
            tracing::warn!(peer = address, station, %error, "readmitting the phone to Wi-Fi failed");
        }
    }
}

fn page_target(
    phones: Vec<KnownPhone>,
    last_platform: Option<DisplayPlatform>,
) -> Option<KnownPhone> {
    let kind = last_platform.map(|platform| match platform {
        DisplayPlatform::CarPlay => PhoneKind::CarPlay,
        DisplayPlatform::AndroidAuto => PhoneKind::AndroidAuto,
    });
    let preferred = kind.and_then(|kind| phones.iter().position(|phone| phone.kind == kind));
    let mut phones = phones;
    match preferred {
        Some(index) => Some(phones.swap_remove(index)),
        None => phones.into_iter().next(),
    }
}

fn current_stations(access_point: &SharedAccessPoint) -> Option<StationControl> {
    access_point
        .read()
        .ok()?
        .as_ref()
        .map(|info| info.stations.clone())
}

fn active_peer(
    carplay: &WirelessPhones<RfcommConnection>,
    android_auto: &WirelessPhones<TcpStream>,
) -> Option<String> {
    carplay
        .active_owner()
        .or_else(|| android_auto.active_owner())
}

fn current_control(control: &SharedBluetoothControl) -> Option<BluetoothControl> {
    control.read().ok().and_then(|control| control.clone())
}

fn set_dismissed(dismissed: &SharedDismissed, address: &str, value: bool) {
    let Ok(mut dismissed) = dismissed.lock() else {
        return;
    };
    if value {
        dismissed.insert(address.to_owned());
    } else {
        dismissed.remove(address);
    }
}

fn is_dismissed(dismissed: &SharedDismissed, address: &str) -> bool {
    dismissed
        .lock()
        .is_ok_and(|dismissed| dismissed.contains(address))
}

fn focus_allows(focus: &SharedFocus, peer: &str) -> bool {
    let Ok(mut focus) = focus.lock() else {
        return true;
    };
    match focus.as_ref() {
        Some((_, until)) if Instant::now() >= *until => {
            *focus = None;
            true
        }
        Some((target, _)) => target == peer,
        None => true,
    }
}

#[derive(Debug)]
pub struct WirelessService {
    android_auto: WirelessPhones<TcpStream>,
    carplay: WirelessPhones<RfcommConnection>,
    access_point: SharedAccessPoint,
    bluetooth_address: SharedBluetoothAddress,
    bluetooth_control: SharedBluetoothControl,
    directory: WirelessPhoneDirectory,
    radio: SharedRadio,
    phone_audio: Arc<AtomicBool>,
    hands_free: HandsFree,
    #[cfg_attr(
        not(all(target_os = "linux", feature = "linux-media")),
        allow(dead_code)
    )]
    passkeys: PairingPasskeys,
    page_now: Arc<AtomicBool>,
    hand_back: Arc<AtomicBool>,
    reset_bluetooth: Arc<AtomicBool>,
    usb_projection: Arc<UsbGate>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl WirelessService {
    pub fn start(config: &DaemonConfig) -> Result<Option<Self>> {
        let wireless = &config.wireless;
        if !wireless.enabled {
            return Ok(None);
        }
        let android_auto = WirelessPhones::default();
        let carplay = WirelessPhones::default();
        let access_point = SharedAccessPoint::default();
        let bluetooth_address = SharedBluetoothAddress::default();
        let bluetooth_control = SharedBluetoothControl::default();
        let radio = Arc::new(RwLock::new((wireless.channel, wireless.channel_width_mhz)));
        let phone_audio = Arc::new(AtomicBool::new(config.android_auto.disable_audio_output));
        let wifi_present = Arc::new(AtomicBool::new(wifi_interface(wireless).is_some()));
        let passkeys = PairingPasskeys::default();
        let page_now = Arc::new(AtomicBool::new(false));
        let usb_projection = Arc::new(UsbGate::default());
        let actions = UserActions::default();
        let hand_back = Arc::new(AtomicBool::new(false));
        let reset_bluetooth = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let state_dir = wireless_state_dir(&config.state_dir);
        let hands_free = HandsFree::new(
            Arc::clone(&bluetooth_address),
            Arc::clone(&bluetooth_control),
            passkeys.clone(),
            state_dir.clone(),
        )
        .with_user_actions(actions.clone());
        let directory = WirelessPhoneDirectory {
            state_dir: state_dir.clone(),
            android_auto: android_auto.clone(),
            carplay: carplay.clone(),
            bootstraps: Arc::default(),
            actions,
            bluetooth_control: Arc::clone(&bluetooth_control),
            focus: SharedFocus::default(),
            dismissed: SharedDismissed::default(),
            access_point: Arc::clone(&access_point),
            android_auto_station: SharedStation::default(),
            denied: SharedDenied::default(),
        };
        let mut threads = vec![spawn_named("prelude-wifi-ap", {
            let state_dir = state_dir.clone();
            let wireless = wireless.clone();
            let projection = ProjectionListener {
                phones: android_auto.clone(),
                bootstraps: Arc::clone(&directory.bootstraps),
                actions: directory.actions.clone(),
                dismissed: Arc::clone(&directory.dismissed),
                station: Arc::clone(&directory.android_auto_station),
                denied: Arc::clone(&directory.denied),
                read_timeout: Duration::from_millis(config.android_auto.session_io_timeout_ms),
                usb_projection: Arc::clone(&usb_projection),
            };
            let access_point = Arc::clone(&access_point);
            let radio = Arc::clone(&radio);
            let wifi_present = Arc::clone(&wifi_present);
            let stop = Arc::clone(&stop);
            move || {
                supervise_access_point(
                    &wireless,
                    &state_dir,
                    &projection,
                    &access_point,
                    &radio,
                    &wifi_present,
                    &stop,
                );
            }
        })?];
        threads.push(spawn_named("prelude-bluetooth", {
            let bluetooth = BluetoothConfig {
                adapter: wireless.bluetooth_adapter.clone(),
                alias: config.android_auto.head_unit_name.clone(),
                discoverable: wireless.discoverable,
                pairable: wireless.discoverable,
                projection: true,
                android_auto: wireless.android_auto,
                carplay: wireless.carplay,
                wideband_calls: hands_free.call_codecs().wideband(),
            };
            let dispatch = BluetoothDispatch {
                wireless: wireless.clone(),
                access_point: Arc::clone(&access_point),
                android_auto: android_auto.clone(),
                carplay: carplay.clone(),
                bluetooth_address: Arc::clone(&bluetooth_address),
                bluetooth_control: Arc::clone(&bluetooth_control),
                focus: Arc::clone(&directory.focus),
                dismissed: Arc::clone(&directory.dismissed),
                directory: directory.clone(),
                phone_audio: Arc::clone(&phone_audio),
                wifi_present,
                passkeys: passkeys.clone(),
                hands_free: hands_free.clone(),
                state_dir,
                platform_state_dir: config.state_dir.clone(),
                page_now: Arc::clone(&page_now),
                hand_back: Arc::clone(&hand_back),
                reset_bluetooth: Arc::clone(&reset_bluetooth),
                usb_projection: Arc::clone(&usb_projection),
                stop: Arc::clone(&stop),
            };
            move || dispatch.run(&bluetooth)
        })?);
        if wireless.android_auto {
            threads.push(spawn_named("prelude-call-audio", {
                let hands_free = hands_free.clone();
                let stop = Arc::clone(&stop);
                move || serve_call_audio(&hands_free, &stop)
            })?);
        }
        Ok(Some(Self {
            android_auto,
            carplay,
            access_point,
            bluetooth_address,
            bluetooth_control,
            directory,
            radio,
            phone_audio,
            hands_free,
            passkeys,
            page_now,
            hand_back,
            reset_bluetooth,
            usb_projection,
            stop,
            threads,
        }))
    }

    #[cfg(all(target_os = "linux", feature = "linux-media"))]
    pub fn show_pairing_codes(
        &mut self,
        display: prelude_media::LinuxDisplayHandle,
        state_dir: PathBuf,
    ) -> Result<()> {
        let passkeys = self.passkeys.clone();
        let control = Arc::clone(&self.bluetooth_control);
        let stop = Arc::clone(&self.stop);
        self.threads
            .push(spawn_named("prelude-pairing-code", move || {
                crate::pairing_code::show_pairing_codes(
                    &display, &passkeys, &control, &state_dir, &stop,
                );
            })?);
        Ok(())
    }

    pub fn set_radio(&self, channel: u8, width: ChannelWidth) {
        if let Ok(mut radio) = self.radio.write() {
            *radio = (channel, width.mhz());
        }
    }

    pub fn reconnect_last_phone(&self) {
        self.directory
            .kick_android_auto_station("reconnect last phone");
        self.page_now.store(true, Ordering::Release);
    }

    pub fn set_usb_projection(&self, active: bool) {
        let changed = self.usb_projection.set(active, || {
            self.android_auto.take_ended();
            self.carplay.withdraw_queued(|_| true);
            self.android_auto.withdraw_queued(|_| true);
        });
        if !changed {
            return;
        }
        if active {
            tracing::info!("a phone is projecting over USB; taking the wireless hotspot down");
        } else {
            tracing::info!("USB projection ended; restoring the wireless hotspot");
            self.reset_bluetooth.store(true, Ordering::Release);
            self.hand_back.store(true, Ordering::Release);
            self.page_now.store(true, Ordering::Release);
        }
    }

    pub fn set_phone_audio(&self, enabled: bool) {
        self.phone_audio.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn hands_free(&self) -> HandsFree {
        self.hands_free.clone()
    }

    pub fn directory(&self) -> WirelessPhoneDirectory {
        self.directory.clone()
    }

    pub fn android_auto_phones(&self) -> WirelessPhones<TcpStream> {
        self.android_auto.clone()
    }

    pub fn carplay_phones(&self) -> WirelessPhones<RfcommConnection> {
        self.carplay.clone()
    }

    pub(crate) fn shared_access_point(&self) -> SharedAccessPoint {
        Arc::clone(&self.access_point)
    }

    pub(crate) fn shared_bluetooth_address(&self) -> SharedBluetoothAddress {
        Arc::clone(&self.bluetooth_address)
    }

    pub(crate) fn shared_bluetooth_control(&self) -> SharedBluetoothControl {
        Arc::clone(&self.bluetooth_control)
    }

    pub(crate) fn user_actions(&self) -> UserActions {
        self.directory.actions.clone()
    }

    pub(crate) fn shared_page_now(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.page_now)
    }

    pub fn access_point(&self) -> Option<AccessPointInfo> {
        self.access_point.read().ok()?.clone()
    }
}

impl Drop for WirelessService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndedSessionResponse {
    Ignore,
    Dismiss,
    Rebootstrap,
}

fn response_to_ended_session(
    ended: &EndedPhone,
    actions: &UserActions,
    replaced: bool,
    usb_projection: bool,
) -> EndedSessionResponse {
    let superseded = ended
        .owner
        .as_deref()
        .is_some_and(|owner| actions.supersedes(owner, ended.at));
    if superseded || replaced {
        EndedSessionResponse::Ignore
    } else if ended.clean {
        EndedSessionResponse::Dismiss
    } else if usb_projection {
        EndedSessionResponse::Ignore
    } else {
        EndedSessionResponse::Rebootstrap
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BluetoothReset {
    NotNeeded,
    Deferred,
    Now,
}

const fn bluetooth_reset(requested: bool, first_page: bool, bootstrapping: bool) -> BluetoothReset {
    if !requested {
        BluetoothReset::NotNeeded
    } else if first_page && bootstrapping {
        BluetoothReset::Deferred
    } else {
        BluetoothReset::Now
    }
}

fn spawn_named(name: &str, body: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>> {
    thread::Builder::new()
        .name(name.to_owned())
        .spawn(body)
        .map_err(|error| Error::Runtime(format!("spawning {name} failed: {error}")))
}

fn sleep_unless_stopped(stop: &AtomicBool, duration: Duration) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        thread::sleep(SUPERVISOR_POLL);
    }
}

fn serve_call_audio(hands_free: &HandsFree, stop: &AtomicBool) {
    const WARN_AFTER_FAILURES: u32 = 3;
    let mut consecutive_failures = 0_u32;
    while !stop.load(Ordering::Relaxed) {
        let listener = match ScoListener::bind() {
            Ok(listener) => listener,
            Err(error) if error.kind() == io::ErrorKind::Unsupported => return,
            Err(error) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                if consecutive_failures >= WARN_AFTER_FAILURES {
                    tracing::warn!(%error, consecutive_failures, "listening for Bluetooth call audio failed; retrying");
                } else {
                    tracing::debug!(%error, consecutive_failures, "listening for Bluetooth call audio failed; retrying");
                }
                sleep_unless_stopped(stop, BLUETOOTH_RETRY);
                continue;
            }
        };
        consecutive_failures = 0;
        while !stop.load(Ordering::Relaxed) {
            match listener.accept(CALL_AUDIO_ACCEPT_POLL) {
                Ok(Some(link)) => hands_free.offer_call(link),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "accepting Bluetooth call audio failed");
                    sleep_unless_stopped(stop, BLUETOOTH_RETRY);
                    break;
                }
            }
        }
    }
}

struct ProjectionListener {
    phones: WirelessPhones<TcpStream>,
    bootstraps: Arc<BootstrapLedger>,
    actions: UserActions,
    dismissed: SharedDismissed,
    station: SharedStation,
    denied: SharedDenied,
    read_timeout: Duration,
    usb_projection: Arc<UsbGate>,
}

fn supervise_access_point(
    wireless: &WirelessConfig,
    state_dir: &Path,
    projection: &ProjectionListener,
    shared: &SharedAccessPoint,
    radio: &SharedRadio,
    wifi_present: &AtomicBool,
    stop: &AtomicBool,
) {
    let usb_projection = &projection.usb_projection;
    let mut waiting_logged = false;
    crate::usb_monitor::start();
    while !stop.load(Ordering::Relaxed) {
        if usb_projection.is_active() {
            sleep_unless_stopped(stop, SUPERVISOR_POLL);
            continue;
        }
        let (channel, channel_width_mhz) = current_radio(radio, wireless);
        let wireless = WirelessConfig {
            channel,
            channel_width_mhz,
            ..wireless.clone()
        };
        let interface = wifi_interface(&wireless);
        wifi_present.store(interface.is_some(), Ordering::Relaxed);
        let Some(interface) = interface else {
            if !waiting_logged {
                tracing::info!("waiting for a USB Wi-Fi adapter");
                waiting_logged = true;
            }
            sleep_unless_stopped(stop, Duration::from_secs(1));
            continue;
        };
        waiting_logged = false;
        if let Err(error) = run_access_point(
            &wireless, &interface, state_dir, projection, shared, radio, stop,
        ) {
            tracing::warn!(interface, %error, "wireless access point stopped");
        }
        if let Ok(mut shared) = shared.write() {
            *shared = None;
        }
        let (channel, channel_width_mhz) = current_radio(radio, &wireless);
        if (channel, channel_width_mhz) != (wireless.channel, wireless.channel_width_mhz) {
            tracing::info!(
                channel,
                channel_width_mhz,
                "restarting the access point with the new Wi-Fi settings"
            );
            continue;
        }
        if usb_projection.is_active() {
            continue;
        }
        sleep_unless_stopped(stop, ACCESS_POINT_RETRY);
    }
}

fn wifi_interface(wireless: &WirelessConfig) -> Option<String> {
    match &wireless.wifi_interface {
        Some(interface) => Some(interface.clone())
            .filter(|interface| Path::new("/sys/class/net").join(interface).exists()),
        None => access_point::detect_interface(),
    }
}

fn run_access_point(
    wireless: &WirelessConfig,
    interface: &str,
    state_dir: &Path,
    projection: &ProjectionListener,
    shared: &SharedAccessPoint,
    radio: &SharedRadio,
    stop: &AtomicBool,
) -> Result<()> {
    let config = resolve_access_point(wireless, interface, state_dir)?;
    let mut access_point = AccessPoint::start(config)
        .map_err(|error| Error::Runtime(format!("starting the access point failed: {error}")))?;
    let listener = android_auto_listener(wireless)?;
    publish(shared, &mut access_point);
    deny_stations(&access_point.stations(), projection);

    let mut next_check = Instant::now() + ACCESS_POINT_CHECK_INTERVAL;
    while !stop.load(Ordering::Relaxed)
        && !projection.usb_projection.is_active()
        && current_radio(radio, wireless) == (wireless.channel, wireless.channel_width_mhz)
    {
        match listener.as_ref().map(TcpListener::accept) {
            Some(Ok((stream, peer))) => {
                accept_projection(wireless, interface, projection, stream, peer);
            }
            Some(Err(error)) if error.kind() != io::ErrorKind::WouldBlock => {
                tracing::warn!(%error, "accepting a projection connection failed");
                thread::sleep(SUPERVISOR_POLL);
            }
            Some(Err(_)) | None => thread::sleep(SUPERVISOR_POLL),
        }
        if Instant::now() >= next_check {
            access_point
                .check()
                .map_err(|error| Error::Runtime(error.to_string()))?;
            if shared.read().is_ok_and(|info| {
                info.as_ref()
                    .is_some_and(|info| info.ipv6_link_local.is_none())
            }) {
                publish(shared, &mut access_point);
            }
            next_check = Instant::now() + ACCESS_POINT_CHECK_INTERVAL;
        }
    }
    Ok(())
}

fn android_auto_listener(wireless: &WirelessConfig) -> Result<Option<TcpListener>> {
    if !wireless.android_auto {
        return Ok(None);
    }
    TcpListener::bind(SocketAddrV4::new(
        wireless.access_point_address,
        wireless.android_auto_port,
    ))
    .and_then(|listener| listener.set_nonblocking(true).map(|()| Some(listener)))
    .map_err(|error| {
        Error::Runtime(format!(
            "binding the Android Auto projection listener failed: {error}"
        ))
    })
}

fn deny_stations(stations: &StationControl, projection: &ProjectionListener) {
    let denied: Vec<String> = projection
        .denied
        .lock()
        .map(|mut denied| {
            denied.retain(|address, _| is_dismissed(&projection.dismissed, address));
            denied.values().cloned().collect()
        })
        .unwrap_or_default();
    for station in denied {
        if let Err(error) = stations.deny(&station) {
            tracing::warn!(station, %error, "keeping a disconnected phone off Wi-Fi failed");
        }
    }
}

fn current_radio(radio: &SharedRadio, wireless: &WirelessConfig) -> (u8, u16) {
    radio
        .read()
        .map_or((wireless.channel, wireless.channel_width_mhz), |radio| {
            *radio
        })
}

fn publish(shared: &SharedAccessPoint, access_point: &mut AccessPoint) {
    let ipv6_link_local = access_point.refresh_link_local();
    let config = access_point.config();
    let status = access_point.status();
    let info = AccessPointInfo {
        ssid: config.ssid.clone(),
        passphrase: config.passphrase.clone(),
        bssid: status.bssid.clone(),
        channel: config.channel,
        frequency_mhz: config.frequency_mhz(),
        ipv4: status.ipv4,
        ipv6_link_local,
        interface: config.interface.clone(),
        interface_index: status.interface_index,
        stations: access_point.stations(),
    };
    if let Ok(mut shared) = shared.write() {
        *shared = Some(info);
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::incompatible_msrv)]
pub(crate) fn set_tcp_quickack(stream: &std::net::TcpStream) {
    use std::os::linux::net::TcpStreamExt;
    let _ = stream.set_quickack(true);
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn set_tcp_quickack(_stream: &std::net::TcpStream) {}

fn accept_projection(
    wireless: &WirelessConfig,
    interface: &str,
    projection: &ProjectionListener,
    stream: TcpStream,
    peer: SocketAddr,
) {
    let accepted_at = Instant::now();
    let address = match peer {
        SocketAddr::V4(peer)
            if peer.ip().octets()[..3] == wireless.access_point_address.octets()[..3] =>
        {
            Some(*peer.ip())
        }
        _ => None,
    };
    let Some(address) = address else {
        tracing::warn!(%peer, "rejecting a projection connection from outside the access point");
        return;
    };
    let configured = stream
        .set_nonblocking(false)
        .and_then(|()| stream.set_nodelay(true))
        .and_then(|()| stream.set_read_timeout(Some(projection.read_timeout)))
        .and_then(|()| stream.set_write_timeout(Some(PROJECTION_WRITE_TIMEOUT)));
    if let Err(error) = configured {
        tracing::warn!(%peer, %error, "configuring the projection connection failed");
        return;
    }
    set_tcp_quickack(&stream);
    let station = access_point::station_for(interface, address);
    projection.offer(accepted_at, stream, peer, station);
}

impl ProjectionListener {
    fn offer(
        &self,
        accepted_at: Instant,
        stream: TcpStream,
        peer: SocketAddr,
        station: Option<String>,
    ) {
        let Some(owner) = self
            .bootstraps
            .owner_of(station.as_deref(), BOOTSTRAP_ACCEPT_WAIT)
        else {
            tracing::info!(%peer, station, "ignoring a projection connection without a unique Android Auto phone");
            return;
        };
        let offered = self
            .actions
            .unless_forgotten(&owner.address, owner.since, || {
                if is_dismissed(&self.dismissed, &owner.address) {
                    return false;
                }
                self.usb_projection.admit(accepted_at, || {
                    self.phones.offer_from(
                        stream,
                        peer.to_string(),
                        Some(owner.address.clone()),
                        station.clone(),
                    )
                })
            })
            .unwrap_or(false);
        if offered {
            tracing::info!(%peer, station, "wireless Android Auto phone connected");
            if let Ok(mut current) = self.station.lock() {
                *current = station;
            }
        } else {
            tracing::info!(%peer, phone = owner.address, "declined the Android Auto projection connection");
        }
    }
}

fn resolve_access_point(
    wireless: &WirelessConfig,
    interface: &str,
    state_dir: &Path,
) -> Result<AccessPointConfig> {
    let ssid = match &wireless.ssid {
        Some(ssid) => ssid.clone(),
        None => default_ssid(interface)?,
    };
    let passphrase = match &wireless.passphrase {
        Some(passphrase) => passphrase.clone(),
        None => match device_serial_passphrase() {
            Some(serial) => serial,
            None => persisted_passphrase(state_dir)?,
        },
    };
    wireless.access_point(
        interface.to_owned(),
        ssid,
        passphrase,
        PathBuf::from("/run/prelude/wireless"),
    )
}

fn default_ssid(interface: &str) -> Result<String> {
    let address = fs::read_to_string(Path::new("/sys/class/net").join(interface).join("address"))
        .map_err(|error| {
        Error::Runtime(format!("reading the Wi-Fi adapter MAC failed: {error}"))
    })?;
    let suffix: String = address
        .trim()
        .split(':')
        .skip(4)
        .collect::<String>()
        .to_ascii_uppercase();
    Ok(format!("Prelude-{suffix}"))
}

pub(crate) fn wireless_state_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("wireless")
}

pub(crate) fn remember_phone(
    state_dir: &Path,
    control: &SharedBluetoothControl,
    actions: &UserActions,
    kind: PhoneKind,
    peer: &str,
    since: Instant,
) -> io::Result<()> {
    let name = current_control(control).and_then(|control| control.name(peer));
    actions
        .unless_forgotten(peer, since, || {
            known_phones::remember(state_dir, kind, peer, name.as_deref())
        })
        .unwrap_or(Ok(()))
}

fn device_serial_passphrase() -> Option<String> {
    let serial = match SuperbirdIdentitySource::new(env!("CARGO_PKG_VERSION")).load() {
        Ok(identity) => identity.serial_number,
        Err(error) => {
            tracing::warn!(%error, "the Car Thing serial is unavailable; using a generated Wi-Fi passphrase");
            return None;
        }
    };
    let passphrase = wpa_passphrase(&serial);
    if passphrase.is_none() {
        tracing::warn!(
            "the Car Thing serial is not a valid WPA2 passphrase; using a generated one"
        );
    }
    passphrase
}

fn wpa_passphrase(serial: &str) -> Option<String> {
    let passphrase: String = serial.chars().filter(char::is_ascii_alphanumeric).collect();
    (8..=63).contains(&passphrase.len()).then_some(passphrase)
}

fn is_wpa_passphrase(text: &str) -> bool {
    (8..=63).contains(&text.len()) && text.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

fn persisted_passphrase(state_dir: &Path) -> Result<String> {
    let path = state_dir.join("passphrase");
    match fs::read_to_string(&path) {
        Ok(passphrase) if is_wpa_passphrase(passphrase.trim()) => {
            return Ok(passphrase.trim().to_owned());
        }
        Ok(_) => {
            tracing::warn!(path = %path.display(), "regenerating an invalid stored passphrase")
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            tracing::warn!(path = %path.display(), "regenerating an unreadable stored passphrase")
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(Error::Runtime(format!(
                "reading {} failed: {error}",
                path.display()
            )));
        }
    }
    let passphrase = generate_passphrase()?;
    fs::create_dir_all(state_dir).map_err(|error| {
        Error::Runtime(format!("creating {} failed: {error}", state_dir.display()))
    })?;
    write_private_file(&path, passphrase.as_bytes())
        .map_err(|error| Error::Runtime(format!("writing {} failed: {error}", path.display())))?;
    Ok(passphrase)
}

fn generate_passphrase() -> Result<String> {
    let mut random = [0_u8; PASSPHRASE_LEN * 2];
    fs::File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut random))
        .map_err(|error| Error::Runtime(format!("reading /dev/urandom failed: {error}")))?;
    let limit = u8::MAX - u8::MAX % PASSPHRASE_ALPHABET.len() as u8;
    let passphrase: String = random
        .iter()
        .filter(|&&byte| byte < limit)
        .take(PASSPHRASE_LEN)
        .map(|&byte| char::from(PASSPHRASE_ALPHABET[usize::from(byte) % PASSPHRASE_ALPHABET.len()]))
        .collect();
    if passphrase.len() == PASSPHRASE_LEN {
        Ok(passphrase)
    } else {
        generate_passphrase()
    }
}

struct BluetoothDispatch {
    wireless: WirelessConfig,
    access_point: SharedAccessPoint,
    android_auto: WirelessPhones<TcpStream>,
    carplay: WirelessPhones<RfcommConnection>,
    bluetooth_address: SharedBluetoothAddress,
    bluetooth_control: SharedBluetoothControl,
    focus: SharedFocus,
    dismissed: SharedDismissed,
    directory: WirelessPhoneDirectory,
    phone_audio: Arc<AtomicBool>,
    wifi_present: Arc<AtomicBool>,
    passkeys: PairingPasskeys,
    hands_free: HandsFree,
    state_dir: PathBuf,
    platform_state_dir: PathBuf,
    page_now: Arc<AtomicBool>,
    hand_back: Arc<AtomicBool>,
    reset_bluetooth: Arc<AtomicBool>,
    usb_projection: Arc<UsbGate>,
    stop: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BluetoothMode {
    Projection,
    HandsFreeOnly,
}

impl BluetoothDispatch {
    fn run(&self, base: &BluetoothConfig) {
        let mut bluetooth_start_failures = 0_u32;
        while !self.stop.load(Ordering::Relaxed) {
            let mode = self.mode();
            self.hands_free.set_bluetooth_expected(mode.is_some());
            let Some(mode) = mode else {
                self.power_off_while_unneeded(&base.adapter);
                continue;
            };
            let bluetooth = self.bluetooth_config(base, mode);
            let (service, incoming) = match BluetoothService::start(
                bluetooth,
                self.passkeys.clone(),
            ) {
                Ok(started) => {
                    bluetooth_start_failures = 0;
                    started
                }
                Err(error) => {
                    bluetooth_start_failures = bluetooth_start_failures.saturating_add(1);
                    if bluetooth_start_failures >= 3 {
                        tracing::warn!(%error, bluetooth_start_failures, "Bluetooth is not ready; retrying");
                    } else {
                        tracing::debug!(%error, bluetooth_start_failures, "Bluetooth is not ready; retrying");
                    }
                    sleep_unless_stopped(&self.stop, BLUETOOTH_START_RETRY);
                    continue;
                }
            };
            if let Ok(mut address) = self.bluetooth_address.write() {
                *address = Some(service.address());
            }
            if let Ok(mut control) = self.bluetooth_control.write() {
                *control = Some(service.control());
            }
            let mut next_page = Instant::now() + RECONNECT_DELAY;
            let mut last_page: Option<Instant> = None;
            self.hand_back.store(true, Ordering::Release);
            while !self.stop.load(Ordering::Relaxed)
                && service.is_running()
                && self.mode() == Some(mode)
            {
                match incoming.recv_timeout(Duration::from_millis(500)) {
                    Ok(connection) => self.accept(connection, mode),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                self.reconcile_android_auto_session();
                let now = Instant::now();
                if self.page_now.swap(false, Ordering::AcqRel) {
                    next_page = next_page
                        .min(last_page.map_or(now, |last| (last + MINIMUM_PAGE_GAP).max(now)));
                }
                if now >= next_page {
                    next_page = now + RECONNECT_INTERVAL;
                    last_page = Some(now);
                    let hand_back = self.hand_back.swap(false, Ordering::AcqRel);
                    self.page_last_phone(&service, mode, hand_back);
                }
            }
            if let Ok(mut control) = self.bluetooth_control.write() {
                *control = None;
            }
            drop(service);
        }
    }

    fn has_wifi(&self) -> bool {
        self.wifi_present.load(Ordering::Relaxed)
    }

    fn hands_free_calls(&self) -> bool {
        self.wireless.android_auto && !self.phone_audio.load(Ordering::Relaxed)
    }

    fn mode(&self) -> Option<BluetoothMode> {
        if self.has_wifi() {
            Some(BluetoothMode::Projection)
        } else if self.hands_free_calls() {
            Some(BluetoothMode::HandsFreeOnly)
        } else {
            None
        }
    }

    fn bluetooth_config(&self, base: &BluetoothConfig, mode: BluetoothMode) -> BluetoothConfig {
        let projection = mode == BluetoothMode::Projection;
        if !projection {
            tracing::info!(
                "no Wi-Fi adapter; Bluetooth carries only hands-free calls and stays hidden"
            );
        }
        BluetoothConfig {
            discoverable: base.discoverable && projection,
            pairable: (base.pairable && projection) || self.hands_free_calls(),
            projection,
            carplay: base.carplay && projection,
            wideband_calls: self.hands_free.call_codecs().wideband(),
            ..base.clone()
        }
    }

    fn power_off_while_unneeded(&self, adapter: &str) {
        let mut powered_off = false;
        let mut next_attempt = Instant::now();
        while !self.stop.load(Ordering::Relaxed) && self.mode().is_none() {
            if !powered_off && Instant::now() >= next_attempt {
                match bluez::power_off(adapter) {
                    Ok(()) => {
                        tracing::info!(
                            "no Wi-Fi adapter and calls stay on the phone; Bluetooth is off"
                        );
                        powered_off = true;
                    }
                    Err(error) => {
                        tracing::debug!(%error, "turning Bluetooth off failed; retrying");
                        next_attempt = Instant::now() + BLUETOOTH_RETRY;
                    }
                }
            }
            thread::sleep(SUPERVISOR_POLL);
        }
        if powered_off && !self.stop.load(Ordering::Relaxed) {
            tracing::info!("turning Bluetooth back on");
        }
    }

    fn reconcile_android_auto_session(&self) {
        let usb_projection = self.usb_projection.is_active();
        for ended in self.android_auto.take_ended() {
            let replaced = !self.android_auto.is_empty();
            let actions = &self.directory.actions;
            match response_to_ended_session(&ended, actions, replaced, usb_projection) {
                EndedSessionResponse::Ignore => {}
                EndedSessionResponse::Dismiss => {
                    if let Some(peer) = ended.owner {
                        tracing::info!(
                            peer,
                            "the phone ended Android Auto; disconnecting it until it is chosen in settings"
                        );
                        self.directory.dismiss(&peer);
                    }
                }
                EndedSessionResponse::Rebootstrap => self.rebootstrap_android_auto(&ended),
            }
        }
    }

    fn rebootstrap_android_auto(&self, ended: &EndedPhone) {
        let access_point_up = self
            .access_point
            .read()
            .ok()
            .is_some_and(|access_point| access_point.is_some());
        let kicked = self
            .directory
            .kick_android_auto_station("unexpected Android Auto disconnect");
        self.reset_bluetooth.store(true, Ordering::Release);
        self.hand_back.store(true, Ordering::Release);
        self.page_now.store(true, Ordering::Release);
        tracing::info!(
            peer = ended.owner,
            station = ended.station,
            access_point_up,
            kicked,
            "wireless Android Auto ended unexpectedly; deauthenticating Wi-Fi and paging for a fresh projection bootstrap"
        );
    }

    fn page_last_phone(&self, service: &BluetoothService, mode: BluetoothMode, hand_back: bool) {
        if self.usb_projection.is_active() {
            if hand_back {
                self.hand_back.store(true, Ordering::Release);
            }
            return;
        }
        if !self.carplay.is_empty() || !self.android_auto.is_empty() {
            return;
        }
        let last_platform = load_last_display_platform(&self.platform_state_dir);
        let Some(phone) = page_target(known_phones::load(&self.state_dir), last_platform) else {
            return;
        };
        if is_dismissed(&self.dismissed, &phone.address) {
            return;
        }
        let enabled = match phone.kind {
            PhoneKind::CarPlay => self.wireless.carplay && mode == BluetoothMode::Projection,
            PhoneKind::AndroidAuto => {
                self.wireless.android_auto
                    && (mode == BluetoothMode::Projection || self.hands_free.projecting_over_usb())
            }
        };
        if !enabled {
            return;
        }
        let bluetooth_reset = if phone.kind == PhoneKind::AndroidAuto {
            bluetooth_reset(
                self.reset_bluetooth.load(Ordering::Acquire),
                hand_back,
                self.directory.bootstraps.in_progress(&phone.address),
            )
        } else {
            BluetoothReset::NotNeeded
        };
        if bluetooth_reset == BluetoothReset::Deferred {
            tracing::info!(
                peer = phone.address,
                "the phone is already restarting wireless Android Auto; leaving Bluetooth connected"
            );
            return;
        }
        if hand_back {
            if let Ok(mut focus) = self.focus.lock()
                && focus.is_none()
            {
                *focus = Some((phone.address.clone(), Instant::now() + HAND_BACK_FOCUS));
            }
            tracing::info!(
                peer = phone.address,
                kind = phone.kind.as_str(),
                "calling back the phone that was used last"
            );
        }
        if bluetooth_reset == BluetoothReset::Now {
            self.reset_bluetooth.store(false, Ordering::Release);
            tracing::info!(
                peer = phone.address,
                "reconnecting Bluetooth so the phone starts wireless Android Auto again"
            );
            service.control().disconnect(&phone.address);
        }
        tracing::debug!(
            peer = phone.address,
            kind = phone.kind.as_str(),
            "paging the last phone"
        );
        service.control().connect(&phone.address, phone.kind);
    }

    fn accept(&self, connection: RfcommConnection, mode: BluetoothMode) {
        let peer = connection.peer.clone();
        if let Err(error) = connection
            .set_read_timeout(Some(wpp::poll_interval()))
            .and_then(|()| connection.set_write_timeout(Some(RFCOMM_WRITE_TIMEOUT)))
        {
            tracing::warn!(peer, %error, "configuring the RFCOMM socket failed");
            return;
        }
        if is_dismissed(&self.dismissed, &peer) {
            tracing::info!(
                peer,
                profile = ?connection.profile,
                "turning away a disconnected phone"
            );
            drop(connection);
            if let Some(control) = current_control(&self.bluetooth_control) {
                control.disconnect(&peer);
            }
            return;
        }
        if self
            .directory
            .actions
            .forgotten_since(&peer, connection.accepted_at)
        {
            tracing::info!(peer, "turning away a phone that was just forgotten");
            return;
        }
        if connection.profile != RfcommProfile::HandsFree && !focus_allows(&self.focus, &peer) {
            tracing::info!(
                peer,
                "ignoring a phone while another one was chosen in settings"
            );
            return;
        }
        if connection.profile == RfcommProfile::Iap2 {
            if self.usb_projection.is_active() {
                tracing::info!(
                    peer,
                    "ignoring wireless CarPlay while a phone projects over USB"
                );
                return;
            }
            let offered = self.usb_projection.admit(connection.accepted_at, || {
                self.carplay
                    .offer_from(connection, peer.clone(), Some(peer.clone()), None)
            });
            if offered {
                tracing::info!(peer, "wireless CarPlay phone connected over Bluetooth");
            } else {
                tracing::info!(
                    peer,
                    "ignoring an iAP2 channel while a wireless CarPlay session runs"
                );
            }
            return;
        }
        let links = RfcommLinks {
            wireless: self.wireless.clone(),
            android_auto: self.android_auto.clone(),
            carplay: self.carplay.clone(),
            phone_audio: Arc::clone(&self.phone_audio),
            access_point: Arc::clone(&self.access_point),
            bluetooth_control: Arc::clone(&self.bluetooth_control),
            bootstraps: Arc::clone(&self.directory.bootstraps),
            actions: self.directory.actions.clone(),
            hands_free: self.hands_free.clone(),
            usb_projection: Arc::clone(&self.usb_projection),
            calls_need_usb: mode == BluetoothMode::HandsFreeOnly,
            state_dir: self.state_dir.clone(),
        };
        let stop = Arc::clone(&self.stop);
        let spawned = spawn_named("prelude-rfcomm", move || {
            handle_rfcomm(connection, &links, &stop);
        });
        if let Err(error) = spawned {
            tracing::warn!(peer, %error, "dropping an RFCOMM connection");
        }
    }
}

struct RfcommLinks {
    wireless: WirelessConfig,
    android_auto: WirelessPhones<TcpStream>,
    carplay: WirelessPhones<RfcommConnection>,
    phone_audio: Arc<AtomicBool>,
    access_point: SharedAccessPoint,
    bluetooth_control: SharedBluetoothControl,
    bootstraps: Arc<BootstrapLedger>,
    actions: UserActions,
    hands_free: HandsFree,
    usb_projection: Arc<UsbGate>,
    calls_need_usb: bool,
    state_dir: PathBuf,
}

impl RfcommLinks {
    fn keeps_calls_on_phone(&self, peer: &str) -> bool {
        let projecting = self.phone_audio.load(Ordering::Relaxed)
            && active_peer(&self.carplay, &self.android_auto).as_deref() == Some(peer);
        projecting || (self.calls_need_usb && !self.hands_free.projecting_over_usb())
    }
}

fn handle_rfcomm(mut connection: RfcommConnection, links: &RfcommLinks, stop: &Arc<AtomicBool>) {
    let peer = connection.peer.clone();
    let profile = connection.profile;
    let result = match profile {
        RfcommProfile::AndroidAuto => bootstrap_android_auto(&mut connection, &peer, links, stop),
        RfcommProfile::HandsFree => run_hands_free(&mut connection, &peer, links, stop),
        RfcommProfile::Iap2 => Ok(()),
    };
    match result {
        Ok(()) => tracing::info!(peer, ?profile, "RFCOMM channel closed"),
        Err(error) => tracing::warn!(peer, ?profile, %error, "RFCOMM channel failed"),
    }
}

fn run_hands_free(
    connection: &mut RfcommConnection,
    peer: &str,
    links: &RfcommLinks,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    let codecs = links.hands_free.call_codecs();
    codecs.forget(peer);
    let result = hfp::run_hands_free(
        connection,
        codecs.wideband(),
        || stop.load(Ordering::Relaxed) || links.keeps_calls_on_phone(peer),
        || codecs.take_narrowband_request(peer),
        |event| {
            if let hfp::HandsFreeEvent::CodecSelected(codec) = event {
                codecs.select(peer, codec);
            }
            tracing::info!(peer, ?event, "hands-free");
        },
    );
    codecs.forget(peer);
    result.map_err(|error| Error::Runtime(error.to_string()))?;
    if links.keeps_calls_on_phone(peer)
        && let Some(control) = current_control(&links.bluetooth_control)
    {
        control.release_hands_free(peer);
    }
    Ok(())
}

fn bootstrap_android_auto(
    connection: &mut RfcommConnection,
    peer: &str,
    links: &RfcommLinks,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    let wireless = &links.wireless;
    if !wireless.android_auto {
        return Ok(());
    }
    if links.hands_free.projecting_over_usb() || links.usb_projection.is_active() {
        tracing::info!(
            peer,
            "declining wireless Android Auto while a phone projects over USB"
        );
        return Ok(());
    }
    let info =
        wait_for_access_point(&links.access_point, stop, ACCESS_POINT_WAIT).ok_or_else(|| {
            Error::Runtime(
                "the access point is not up; is the USB Wi-Fi adapter connected?".to_owned(),
            )
        })?;
    let config = wpp::BootstrapConfig {
        endpoint: SocketAddrV4::new(info.ipv4, wireless.android_auto_port),
        access_point: wpp::AccessPointCredentials {
            ssid: info.ssid,
            passphrase: info.passphrase,
            bssid: info.bssid,
            frequency_mhz: info.frequency_mhz,
        },
    };
    let started_at = connection.accepted_at;
    let Some(attempt) = links
        .actions
        .unless_forgotten(peer, started_at, || links.bootstraps.begin(peer))
    else {
        return Ok(());
    };
    tracing::info!(peer, "starting the Android Auto wireless bootstrap");
    let result = wpp::run_bootstrap(connection, config, stop, |event| {
        tracing::info!(peer, ?event, "Android Auto wireless bootstrap");
        if !event.phone_accepted() {
            if matches!(
                event,
                wpp::BootstrapEvent::JoinFailed { .. }
                    | wpp::BootstrapEvent::ProjectionStarting { .. }
            ) {
                links.bootstraps.failed(attempt);
            }
            return;
        }
        if links
            .actions
            .unless_forgotten(peer, started_at, || links.bootstraps.accepted(attempt))
            == Some(true)
        {
            if let Err(error) = remember_phone(
                &links.state_dir,
                &links.bluetooth_control,
                &links.actions,
                PhoneKind::AndroidAuto,
                peer,
                started_at,
            ) {
                tracing::warn!(peer, %error, "remembering the Android Auto phone failed");
            }
        }
    });
    links.bootstraps.abandon(attempt);
    result.map_err(|error| Error::Runtime(error.to_string()))
}

pub(crate) fn wait_for_access_point(
    access_point: &SharedAccessPoint,
    stop: &AtomicBool,
    timeout: Duration,
) -> Option<AccessPointInfo> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(info) = access_point.read().ok().and_then(|info| info.clone()) {
            return Some(info);
        }
        if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return None;
        }
        thread::sleep(SUPERVISOR_POLL);
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn a_chosen_phone_holds_focus_until_it_expires() {
        let focus = SharedFocus::default();
        assert!(focus_allows(&focus, "A8:AB:B5:AB:02:ED"));

        *focus.lock().expect("focus") = Some((
            "A8:AB:B5:AB:02:ED".to_owned(),
            Instant::now() + FOCUS_WINDOW,
        ));
        assert!(focus_allows(&focus, "A8:AB:B5:AB:02:ED"));
        assert!(!focus_allows(&focus, "10:2B:41:7C:00:9E"));

        *focus.lock().expect("focus") = Some(("A8:AB:B5:AB:02:ED".to_owned(), Instant::now()));
        assert!(focus_allows(&focus, "10:2B:41:7C:00:9E"));
        assert!(focus.lock().expect("focus").is_none());
    }

    fn ended(owner: &str, clean: bool, at: Instant) -> EndedPhone {
        EndedPhone {
            owner: Some(owner.to_owned()),
            station: None,
            clean,
            at,
        }
    }

    #[test]
    fn an_ended_session_is_answered_by_its_own_reason() {
        let actions = UserActions::default();
        let at = Instant::now();
        let respond = |clean, replaced, usb| {
            response_to_ended_session(&ended("pixel", clean, at), &actions, replaced, usb)
        };
        assert_eq!(
            respond(false, false, false),
            EndedSessionResponse::Rebootstrap
        );
        assert_eq!(respond(true, false, false), EndedSessionResponse::Dismiss);
        assert_eq!(respond(true, false, true), EndedSessionResponse::Dismiss);
        assert_eq!(respond(false, false, true), EndedSessionResponse::Ignore);
        assert_eq!(respond(true, true, false), EndedSessionResponse::Ignore);
        assert_eq!(respond(false, true, false), EndedSessionResponse::Ignore);
    }

    #[test]
    fn a_restarting_phone_keeps_bluetooth_for_one_page_only() {
        assert_eq!(bluetooth_reset(true, true, false), BluetoothReset::Now);
        assert_eq!(bluetooth_reset(true, true, true), BluetoothReset::Deferred);
        assert_eq!(bluetooth_reset(true, false, true), BluetoothReset::Now);
        assert_eq!(
            bluetooth_reset(false, true, false),
            BluetoothReset::NotNeeded
        );
    }

    #[test]
    fn a_delayed_disconnect_cannot_undo_a_later_choice() {
        for action in [UserAction::Connect, UserAction::Forget] {
            let actions = UserActions::default();
            let old = ended("pixel", true, Instant::now());
            actions.record("pixel", action);
            assert_eq!(
                response_to_ended_session(&old, &actions, false, false),
                EndedSessionResponse::Ignore
            );
            let new = ended("pixel", true, Instant::now() + Duration::from_nanos(1));
            assert_eq!(
                response_to_ended_session(&new, &actions, false, false),
                EndedSessionResponse::Dismiss
            );
        }
    }

    #[test]
    fn a_failed_admission_keeps_the_station_for_a_retry() {
        let denied = SharedDenied::default();
        let deny = |station: &str| {
            denied
                .lock()
                .expect("denied")
                .insert("pixel".to_owned(), station.to_owned());
        };
        let station = || denied.lock().expect("denied").get("pixel").cloned();
        deny("mac");
        admit_station(&denied, "pixel", |_| Err("busy"));
        assert_eq!(station().as_deref(), Some("mac"));
        admit_station(&denied, "pixel", |station| {
            assert_eq!(station, "mac");
            deny("new-mac");
            Ok::<_, String>(())
        });
        assert_eq!(station().as_deref(), Some("new-mac"));
        admit_station(&denied, "pixel", |_| Ok::<_, String>(()));
        assert_eq!(station(), None);
    }

    #[test]
    fn projection_requires_an_unambiguous_phone_that_is_still_allowed() {
        let projection = ProjectionListener {
            phones: WirelessPhones::default(),
            bootstraps: Arc::default(),
            actions: UserActions::default(),
            dismissed: SharedDismissed::default(),
            station: SharedStation::default(),
            denied: SharedDenied::default(),
            read_timeout: Duration::from_secs(1),
            usb_projection: Arc::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let offer = |station: &str| {
            let _client =
                TcpStream::connect(listener.local_addr().expect("address")).expect("connect");
            let (stream, peer) = listener.accept().expect("accept");
            projection.offer(Instant::now(), stream, peer, Some(station.to_owned()));
        };
        let ledger = &projection.bootstraps;
        assert!(ledger.accepted(ledger.begin("pixel")));
        let tablet = ledger.begin("tablet");
        offer("tablet-mac");
        assert!(projection.phones.is_empty());
        ledger.abandon(tablet);
        offer("pixel-mac");
        assert!(projection.phones.belongs_to("pixel"));
        projection.actions.record("tablet", UserAction::Forget);
        ledger.forget("tablet");
        projection.phones.withdraw_queued(|_| true);
        offer("pixel-mac");
        assert!(projection.phones.belongs_to("pixel"));

        projection.phones.withdraw_queued(|_| true);
        set_dismissed(&projection.dismissed, "pixel", true);
        offer("pixel-mac");
        assert!(projection.phones.is_empty());
        projection.actions.record("pixel", UserAction::Forget);
        ledger.forget("pixel");
        set_dismissed(&projection.dismissed, "pixel", false);
        offer("pixel-mac");
        assert!(projection.phones.is_empty());

        assert!(ledger.accepted(ledger.begin("first")));
        assert!(ledger.accepted(ledger.begin("second")));
        offer("unknown-mac");
        assert!(projection.phones.is_empty());
    }

    #[test]
    fn a_carplay_only_configuration_leaves_the_android_auto_port_alone() {
        let occupied = TcpListener::bind("127.0.0.1:0").expect("occupied port");
        let mut wireless = WirelessConfig {
            access_point_address: Ipv4Addr::LOCALHOST,
            android_auto_port: occupied.local_addr().expect("address").port(),
            android_auto: false,
            ..WirelessConfig::default()
        };
        assert!(
            android_auto_listener(&wireless)
                .expect("no listener")
                .is_none()
        );
        wireless.android_auto = true;
        assert!(android_auto_listener(&wireless).is_err());
        drop(occupied);
        assert!(
            android_auto_listener(&wireless)
                .expect("listener")
                .is_some()
        );
    }

    #[test]
    fn the_phone_of_the_platform_used_last_is_called_back_first() {
        let phone = |kind, address: &str| KnownPhone {
            kind,
            address: address.to_owned(),
            name: address.to_owned(),
        };
        let phones = vec![
            phone(PhoneKind::AndroidAuto, "pixel"),
            phone(PhoneKind::CarPlay, "iphone"),
        ];
        let target = |platform| page_target(phones.clone(), platform).map(|phone| phone.address);
        assert_eq!(
            target(Some(DisplayPlatform::CarPlay)).as_deref(),
            Some("iphone")
        );
        assert_eq!(
            target(Some(DisplayPlatform::AndroidAuto)).as_deref(),
            Some("pixel")
        );
        assert_eq!(target(None).as_deref(), Some("pixel"));
        assert_eq!(
            page_target(
                vec![phone(PhoneKind::AndroidAuto, "pixel")],
                Some(DisplayPlatform::CarPlay)
            )
            .map(|phone| phone.address)
            .as_deref(),
            Some("pixel")
        );
        assert!(page_target(Vec::new(), Some(DisplayPlatform::CarPlay)).is_none());
    }

    #[test]
    fn device_serials_become_passphrases_only_when_wpa2_accepts_them() {
        assert_eq!(
            wpa_passphrase("8556-R235-0Q1A\n").as_deref(),
            Some("8556R2350Q1A")
        );
        assert_eq!(wpa_passphrase("12.34_56 78").as_deref(), Some("12345678"));
        assert_eq!(wpa_passphrase("12-34-56"), None);
        assert_eq!(wpa_passphrase(&"A".repeat(64)), None);
    }

    #[test]
    fn passphrases_are_persisted_and_well_formed() {
        let directory = tempfile::tempdir().expect("tempdir");
        let first = persisted_passphrase(directory.path()).expect("generate");
        assert_eq!(first.len(), PASSPHRASE_LEN);
        assert!(
            first
                .bytes()
                .all(|byte| PASSPHRASE_ALPHABET.contains(&byte))
        );
        assert_eq!(
            persisted_passphrase(directory.path()).expect("reload"),
            first
        );
    }

    #[test]
    fn malformed_stored_passphrases_are_regenerated() {
        for stored in [&b"abcd\nefgh"[..], b"abcdefgh\x7f", b"\xff\xfe\xfdabcdef"] {
            let directory = tempfile::tempdir().expect("tempdir");
            fs::write(directory.path().join("passphrase"), stored).expect("stored");
            let regenerated = persisted_passphrase(directory.path()).expect("regenerate");
            assert_eq!(regenerated.len(), PASSPHRASE_LEN);
            assert_eq!(
                persisted_passphrase(directory.path()).expect("reload"),
                regenerated
            );
        }
        let directory = tempfile::tempdir().expect("tempdir");
        fs::write(directory.path().join("passphrase"), "my own pass!\n").expect("stored");
        assert_eq!(
            persisted_passphrase(directory.path()).expect("valid"),
            "my own pass!"
        );
    }

    #[test]
    fn a_forgotten_phone_is_not_remembered_by_an_older_callback() {
        let directory = tempfile::tempdir().expect("tempdir");
        let actions = UserActions::default();
        let control = SharedBluetoothControl::default();
        let address = "10:2B:41:7C:00:9E";
        let remember = |since| {
            remember_phone(
                directory.path(),
                &control,
                &actions,
                PhoneKind::AndroidAuto,
                address,
                since,
            )
            .expect("remember");
            known_phones::load(directory.path()).len()
        };
        let session = Instant::now();
        assert_eq!(remember(session), 1);
        actions.record(address, UserAction::Forget);
        known_phones::forget(directory.path(), address).expect("forget");
        assert_eq!(remember(session), 0);
        assert_eq!(remember(Instant::now() + Duration::from_nanos(1)), 1);
    }
}
