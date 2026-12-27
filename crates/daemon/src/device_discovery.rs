use std::time::{Duration, Instant};

use prelude_android_auto::{AoapCandidate, CancellationToken, RusbBackend};
use prelude_usb_carkit::{DeviceDiscovery, IphoneCandidate, LibUsbDiscovery};

use std::net::TcpStream;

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

#[derive(Debug, Default)]
struct TransportPreference {
    wireless_chosen: bool,
    returning_until: Option<Instant>,
}

impl TransportPreference {
    fn choose_wireless(&mut self, released_usb: bool, now: Instant) {
        self.wireless_chosen = true;
        self.returning_until = released_usb.then(|| now + REENUMERATION_GRACE);
    }

    fn observe(&mut self, wired_present: bool, now: Instant) -> (bool, bool) {
        if !wired_present && self.returning_until.is_none_or(|until| now >= until) {
            self.wireless_chosen = false;
        }
        if self.wireless_chosen {
            (false, true)
        } else {
            (true, !wired_present)
        }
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
        let (show_wired, show_wireless) =
            self.preference.observe(!devices.is_empty(), Instant::now());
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

    #[test]
    fn a_wired_phone_hides_wireless_phones() {
        let mut preference = TransportPreference::default();
        let now = Instant::now();
        assert_eq!(preference.observe(false, now), (true, true));
        assert_eq!(preference.observe(true, now), (true, false));
    }

    #[test]
    fn choosing_a_wireless_phone_hides_wired_phones_until_they_are_unplugged() {
        let mut preference = TransportPreference::default();
        let now = Instant::now();
        assert_eq!(preference.observe(true, now), (true, false));
        preference.choose_wireless(true, now);
        assert_eq!(preference.observe(true, now), (false, true));
        let unplugged = now + REENUMERATION_GRACE;
        assert_eq!(preference.observe(false, unplugged), (true, true));
        assert_eq!(preference.observe(true, unplugged), (true, false));
    }

    #[test]
    fn a_released_usb_phone_may_return_within_the_grace_period_only() {
        let now = Instant::now();
        let mut returning = TransportPreference::default();
        returning.choose_wireless(true, now);
        assert_eq!(returning.observe(false, now), (false, true));
        assert_eq!(returning.observe(true, now), (false, true));

        let mut expired = TransportPreference::default();
        expired.choose_wireless(true, now);
        let later = now + REENUMERATION_GRACE;
        assert_eq!(expired.observe(false, later), (true, true));
        assert_eq!(expired.observe(true, later), (true, false));

        let mut new_plug = TransportPreference::default();
        new_plug.choose_wireless(false, now);
        assert_eq!(new_plug.observe(false, now), (true, true));
        assert_eq!(new_plug.observe(true, now), (true, false));
    }
}
