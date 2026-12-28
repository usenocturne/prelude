use std::{
    fs,
    net::TcpStream,
    path::Path,
    time::{Duration, Instant},
};

use prelude_android_auto::{AoapCandidate, CancellationToken, RusbBackend, UsbTopology};
use prelude_usb_carkit::{
    DeviceDiscovery, DeviceIdentity, IphoneCandidate, LibUsbDiscovery, UsbAddress,
};

use prelude_wireless::bluez::RfcommConnection;

use crate::{Error, Result, WirelessAndroidAutoPhone, WirelessCarPlayPhone, WirelessPhones};

const REENUMERATION_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectionDevice {
    CarPlay(IphoneCandidate),
    AndroidAuto(AoapCandidate),
    WirelessAndroidAuto(WirelessAndroidAutoPhone),
    WirelessCarPlay(WirelessCarPlayPhone),
}

impl ProjectionDevice {
    pub const fn protocol_name(&self) -> &'static str {
        match self {
            Self::CarPlay(_) | Self::WirelessCarPlay(_) => "CarPlay",
            Self::AndroidAuto(_) | Self::WirelessAndroidAuto(_) => "Android Auto",
        }
    }

    pub const fn is_wireless(&self) -> bool {
        matches!(
            self,
            Self::WirelessAndroidAuto(_) | Self::WirelessCarPlay(_)
        )
    }

    fn sort_key(&self) -> (u8, u8, u8) {
        match self {
            Self::WirelessCarPlay(_) => (u8::MAX, u8::MAX, 2),
            Self::WirelessAndroidAuto(_) => (u8::MAX, u8::MAX, 3),
            Self::CarPlay(candidate) => (
                candidate.identity.address.bus,
                candidate.identity.address.address,
                0,
            ),
            Self::AndroidAuto(candidate) => {
                (candidate.device.topology.bus, candidate.device.address, 1)
            }
        }
    }
}

pub trait ProjectionDeviceDiscovery: std::fmt::Debug + Send {
    fn scan(&mut self) -> Result<Vec<ProjectionDevice>>;
    fn choose_wireless(&mut self, _released_usb: bool) {}
}

#[derive(Debug)]
struct WirelessDiscovery {
    android_auto: WirelessPhones<TcpStream>,
    carplay: WirelessPhones<RfcommConnection>,
}

#[derive(Debug)]
pub struct CombinedDeviceDiscovery {
    carplay: LibUsbDiscovery,
    android_auto: RusbBackend,
    android_probe_timeout: Duration,
    android_auto_enabled: bool,
    android_vendor_ids: Vec<u16>,
    wireless: Option<WirelessDiscovery>,
    preference: TransportPreference,
}

#[derive(Debug, PartialEq, Eq)]
struct WiredPhone {
    identity: DeviceIdentity,
    android_port: Option<UsbTopology>,
}

impl WiredPhone {
    fn same_phone(&self, other: &Self) -> Option<bool> {
        if self.android_port != other.android_port {
            return Some(false);
        }
        let serial = self.identity.serial_number.as_ref()?;
        Some(serial == other.identity.serial_number.as_ref()?)
    }

    fn same_attachment(&self, other: &Self) -> bool {
        self.identity.address == other.identity.address
            && self.identity.vendor_id == other.identity.vendor_id
            && self.identity.product_id == other.identity.product_id
    }
}

// Linux caches the USB serial. Reading it here avoids opening an accessory
// that's already in use by the projection worker.
fn android_serial(root: &Path, port: &UsbTopology, address: u8) -> Option<String> {
    let ports = port
        .port_path
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(".");
    let device = root.join(format!("{}-{ports}", port.bus));
    let serial = fs::read_to_string(device.join("serial")).ok()?;
    let serial = serial.trim();
    let devnum = fs::read_to_string(device.join("devnum")).ok()?;
    (!serial.is_empty() && devnum.trim().parse::<u8>().ok()? == address).then(|| serial.to_owned())
}

#[derive(Debug, Default)]
struct TransportPreference {
    wired: Option<WiredPhone>,
    returning_until: Option<Instant>,
    saw_gap: bool,
}

impl TransportPreference {
    fn choose_wireless(&mut self, released_usb: bool, now: Instant) {
        if released_usb {
            self.returning_until = Some(now + REENUMERATION_GRACE);
            self.saw_gap = self.wired.is_none();
        }
    }

    fn observe_scan(&mut self, devices: &[ProjectionDevice], now: Instant) -> (bool, bool) {
        let wired = match devices {
            [] => None,
            [ProjectionDevice::CarPlay(phone)] => Some(WiredPhone {
                identity: phone.identity.clone(),
                android_port: None,
            }),
            [ProjectionDevice::AndroidAuto(phone)] => {
                let device = &phone.device;
                Some(WiredPhone {
                    identity: DeviceIdentity {
                        address: UsbAddress {
                            bus: device.topology.bus,
                            address: device.address,
                        },
                        vendor_id: device.vendor_id,
                        product_id: device.product_id,
                        serial_number: android_serial(
                            Path::new("/sys/bus/usb/devices"),
                            &device.topology,
                            device.address,
                        ),
                    },
                    android_port: Some(device.topology.clone()),
                })
            }
            _ => {
                // A preference for one phone must never hide another USB candidate.
                *self = Self::default();
                return (true, false);
            }
        };
        self.observe(wired, now)
    }

    fn observe(&mut self, wired: Option<WiredPhone>, now: Instant) -> (bool, bool) {
        if let Some(until) = self.returning_until {
            self.saw_gap |= wired.is_none();
            let pair = self.wired.as_ref().zip(wired.as_ref());
            let same_phone = pair.and_then(|(a, b)| a.same_phone(b));
            if same_phone != Some(false) {
                if now < until {
                    // A reset can change the USB address. Only adopt the new
                    // attachment when the serial confirms it is the released phone.
                    if same_phone == Some(true) {
                        self.wired = wired;
                        self.saw_gap = false;
                    }
                    return (false, true);
                }
                if !self.saw_gap && pair.is_some_and(|(a, b)| a.same_attachment(b)) {
                    return (false, true);
                }
            }
            self.returning_until = None;
        }
        self.wired = wired;
        (true, self.wired.is_none())
    }
}

impl CombinedDeviceDiscovery {
    pub fn new(
        android_probe_timeout: Duration,
        android_auto_enabled: bool,
        android_vendor_ids: Vec<u16>,
    ) -> Self {
        Self {
            carplay: LibUsbDiscovery,
            android_auto: RusbBackend,
            android_probe_timeout,
            android_auto_enabled,
            android_vendor_ids,
            wireless: None,
            preference: TransportPreference::default(),
        }
    }

    #[must_use]
    pub fn with_wireless(
        mut self,
        android_auto: WirelessPhones<TcpStream>,
        carplay: WirelessPhones<RfcommConnection>,
    ) -> Self {
        self.wireless = Some(WirelessDiscovery {
            android_auto,
            carplay,
        });
        self
    }
}

impl ProjectionDeviceDiscovery for CombinedDeviceDiscovery {
    fn scan(&mut self) -> Result<Vec<ProjectionDevice>> {
        let mut devices = self
            .carplay
            .scan()?
            .into_iter()
            .map(ProjectionDevice::CarPlay)
            .collect::<Vec<_>>();
        if self.android_auto_enabled {
            let cancellation = CancellationToken::default();
            devices.extend(
                prelude_android_auto::discover_with_vendor_ids(
                    &mut self.android_auto,
                    self.android_probe_timeout,
                    &cancellation,
                    &self.android_vendor_ids,
                )
                .map_err(|error| {
                    Error::Runtime(format!("Android Open Accessory discovery failed: {error}"))
                })?
                .into_iter()
                .map(ProjectionDevice::AndroidAuto),
            );
        }
        let (show_wired, show_wireless) = self.preference.observe_scan(&devices, Instant::now());
        if !show_wired {
            devices.clear();
        }
        if let Some(wireless) = &self.wireless
            && show_wireless
        {
            wireless.carplay.retire_closed();
            wireless.android_auto.retire_closed();
            devices.extend(
                wireless
                    .carplay
                    .snapshot()
                    .into_iter()
                    .map(ProjectionDevice::WirelessCarPlay),
            );
            devices.extend(
                wireless
                    .android_auto
                    .snapshot()
                    .into_iter()
                    .map(ProjectionDevice::WirelessAndroidAuto),
            );
        }
        devices.sort_by_key(ProjectionDevice::sort_key);
        Ok(devices)
    }

    fn choose_wireless(&mut self, released_usb: bool) {
        self.preference
            .choose_wireless(released_usb, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iphone(serial: &str, address: u8) -> Option<WiredPhone> {
        Some(WiredPhone {
            android_port: None,
            identity: DeviceIdentity {
                address: UsbAddress { bus: 1, address },
                vendor_id: prelude_usb_carkit::APPLE_VENDOR_ID,
                product_id: 0x12a8,
                serial_number: Some(serial.to_owned()),
            },
        })
    }

    #[test]
    fn a_replacement_phone_wins_even_during_reenumeration() {
        for gap in [false, true] {
            let mut preference = TransportPreference::default();
            let now = Instant::now();
            preference.observe(iphone("A", 2), now);
            preference.choose_wireless(true, now);
            if gap {
                assert_eq!(preference.observe(None, now), (false, true));
            }
            assert_eq!(preference.observe(iphone("B", 3), now), (true, false));
        }
    }

    #[test]
    fn replugging_the_same_iphone_between_scans_reclaims_usb_after_grace() {
        let mut preference = TransportPreference::default();
        let now = Instant::now();
        preference.observe(iphone("A", 2), now);
        preference.choose_wireless(true, now);
        assert_eq!(preference.observe(iphone("A", 3), now), (false, true));
        let later = now + REENUMERATION_GRACE;
        assert_eq!(preference.observe(iphone("A", 3), later), (false, true));
        assert_eq!(preference.observe(iphone("A", 4), later), (true, false));
    }

    fn android(serial: Option<&str>, address: u8) -> Option<WiredPhone> {
        Some(WiredPhone {
            identity: DeviceIdentity {
                address: UsbAddress { bus: 1, address },
                vendor_id: prelude_android_auto::GOOGLE_VENDOR_ID,
                product_id: if address == 2 { 0x2d00 } else { 0x4ee1 },
                serial_number: serial.map(str::to_owned),
            },
            android_port: Some(UsbTopology {
                bus: 1,
                port_path: vec![1],
            }),
        })
    }

    #[test]
    fn android_reset_keeps_wireless_but_a_different_phone_reclaims_usb() {
        let now = Instant::now();
        for gap in [false, true] {
            let mut preference = TransportPreference::default();
            preference.observe(android(Some("A"), 2), now);
            preference.choose_wireless(true, now);
            if gap {
                preference.observe(None, now);
            }
            assert_eq!(
                preference.observe(android(Some("A"), 3), now),
                (false, true)
            );
            assert_eq!(
                preference.observe(android(Some("A"), 3), now + REENUMERATION_GRACE),
                (false, true)
            );
            assert_eq!(
                preference.observe(android(Some("B"), 4), now + REENUMERATION_GRACE),
                (true, false)
            );
        }
    }

    #[test]
    fn a_missing_serial_read_does_not_interrupt_wireless() {
        let mut preference = TransportPreference::default();
        let now = Instant::now();
        preference.observe(android(Some("A"), 2), now);
        preference.choose_wireless(true, now);
        let later = now + REENUMERATION_GRACE;
        assert_eq!(preference.observe(android(None, 2), later), (false, true));
        assert_eq!(
            preference.observe(android(Some("B"), 2), later),
            (true, false)
        );
    }

    #[test]
    fn android_serial_must_belong_to_the_scanned_usb_address() {
        let root = tempfile::tempdir().expect("sysfs root");
        let path = root.path().join("1-2.3");
        fs::create_dir(&path).expect("device directory");
        fs::write(path.join("serial"), "device-A\n").expect("serial");
        fs::write(path.join("devnum"), "7\n").expect("device address");
        let port = UsbTopology {
            bus: 1,
            port_path: vec![2, 3],
        };
        assert_eq!(
            android_serial(root.path(), &port, 7).as_deref(),
            Some("device-A")
        );
        assert_eq!(android_serial(root.path(), &port, 8), None);
    }

    #[test]
    fn a_phone_without_a_serial_cannot_stay_hidden_after_a_gap() {
        let mut preference = TransportPreference::default();
        let now = Instant::now();
        preference.observe(android(None, 2), now);
        preference.choose_wireless(true, now);
        assert_eq!(preference.observe(None, now), (false, true));
        assert_eq!(preference.observe(android(None, 2), now), (false, true));
        assert_eq!(
            preference.observe(android(None, 2), now + REENUMERATION_GRACE),
            (true, false)
        );
    }

    #[test]
    fn a_wired_phone_hides_wireless_phones() {
        let mut preference = TransportPreference::default();
        let now = Instant::now();
        assert_eq!(preference.observe(None, now), (true, true));
        assert_eq!(preference.observe(iphone("A", 2), now), (true, false));
    }

    #[test]
    fn choosing_a_wireless_phone_hides_wired_phones_until_they_are_unplugged() {
        let mut preference = TransportPreference::default();
        let now = Instant::now();
        assert_eq!(preference.observe(iphone("A", 2), now), (true, false));
        preference.choose_wireless(true, now);
        assert_eq!(preference.observe(iphone("A", 2), now), (false, true));
        let unplugged = now + REENUMERATION_GRACE;
        assert_eq!(preference.observe(None, unplugged), (true, true));
        assert_eq!(preference.observe(iphone("A", 2), unplugged), (true, false));
    }

    #[test]
    fn a_released_usb_phone_may_return_within_the_grace_period_only() {
        let now = Instant::now();
        let mut returning = TransportPreference::default();
        returning.observe(iphone("A", 1), now);
        returning.choose_wireless(true, now);
        assert_eq!(returning.observe(None, now), (false, true));
        assert_eq!(returning.observe(iphone("A", 2), now), (false, true));

        assert_eq!(
            returning.observe(iphone("A", 2), now + REENUMERATION_GRACE),
            (false, true)
        );

        let mut expired = TransportPreference::default();
        expired.choose_wireless(true, now);
        let later = now + REENUMERATION_GRACE;
        assert_eq!(expired.observe(None, later), (true, true));
        assert_eq!(expired.observe(iphone("A", 2), later), (true, false));

        let mut new_plug = TransportPreference::default();
        new_plug.choose_wireless(false, now);
        assert_eq!(new_plug.observe(None, now), (true, true));
        assert_eq!(new_plug.observe(iphone("A", 2), now), (true, false));
    }
}
