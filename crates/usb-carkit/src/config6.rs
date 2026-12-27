use std::{
    sync::{Condvar, Mutex, PoisonError, mpsc},
    thread,
    time::{Duration, Instant},
};

use rusb::{DeviceHandle, GlobalContext};

use crate::{
    CancellationToken, ConfigurationPolicy, ConfigurationRequest, DeviceDiscovery, Error,
    IphoneCandidate, LibUsbConfigurator, LibUsbDiscovery, Result, UsbConfigurationController,
    discovery::normalize_apple_usb_serial,
};

const CARPLAY_CONFIGURATION: u8 = 6;
const REVEAL_REQUEST_TYPE: u8 = 0xc0;
const REVEAL_REQUEST: u8 = 0x52;
const REVEAL_INDEX: u16 = 4;
const MAX_CONTROL_TIMEOUT: Duration = Duration::from_millis(u32::MAX as u64);

static USB_SCAN: ScanPermit = ScanPermit::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Config6Policy {
    pub allow_private_configuration: bool,
    pub allow_configuration_change: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config6Timeouts {
    pub control_transfer: Duration,
    pub reconnect: Duration,
    pub poll_interval: Duration,
}

impl Default for Config6Timeouts {
    fn default() -> Self {
        Self {
            control_transfer: Duration::from_secs(3),
            reconnect: Duration::from_secs(5),
            poll_interval: Duration::from_millis(200),
        }
    }
}

impl Config6Timeouts {
    fn validate(&self) -> Result<()> {
        if self.reconnect.is_zero()
            || self.poll_interval.is_zero()
            || !(Duration::from_millis(1)..=MAX_CONTROL_TIMEOUT).contains(&self.control_transfer)
        {
            return Err(Error::InvalidDescriptor(
                "configuration 6 timeouts are out of range".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
struct ScanPermit {
    busy: Mutex<bool>,
    free: Condvar,
}

impl ScanPermit {
    const fn new() -> Self {
        Self {
            busy: Mutex::new(false),
            free: Condvar::new(),
        }
    }

    fn run<T: Send + 'static>(
        &'static self,
        timeout: Duration,
        scan: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        const OPERATION: &str = "scanning USB devices";
        let started = Instant::now();
        let busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut busy, _) = self
            .free
            .wait_timeout_while(busy, timeout, |busy| *busy)
            .unwrap_or_else(PoisonError::into_inner);
        if *busy {
            return Err(Error::Timeout {
                operation: OPERATION,
                timeout,
            });
        }
        *busy = true;
        drop(busy);
        let held = HeldScanPermit(self);
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("prelude-usb-scan".to_owned())
            .spawn(move || {
                let result = scan();
                drop(held);
                let _ = sender.send(result);
            })
            .map_err(|source| Error::io("starting the USB scan worker", source))?;
        match receiver.recv_timeout(timeout.saturating_sub(started.elapsed())) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(Error::Timeout {
                operation: OPERATION,
                timeout,
            }),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(Error::Disconnected),
        }
    }
}

struct HeldScanPermit(&'static ScanPermit);

impl Drop for HeldScanPermit {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(PoisonError::into_inner) = false;
        self.0.free.notify_one();
    }
}

pub trait Config6Backend: std::fmt::Debug + Send {
    fn reveal(&mut self, candidate: &IphoneCandidate, timeout: Duration) -> Result<()>;
    fn scan(&mut self, timeout: Duration) -> Result<Vec<IphoneCandidate>>;
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn select(
        &mut self,
        candidate: &IphoneCandidate,
        configuration: u8,
        private_apple_configuration: bool,
        policy: Config6Policy,
    ) -> Result<()>;
    fn sleep(&mut self, duration: Duration);
}

#[derive(Debug, Default)]
pub struct LibUsbConfig6Backend {
    configurator: LibUsbConfigurator,
}

impl Config6Backend for LibUsbConfig6Backend {
    fn reveal(&mut self, candidate: &IphoneCandidate, timeout: Duration) -> Result<()> {
        let handle = open_candidate(candidate)?;
        let mut response = [0];
        let received = handle.read_control(
            REVEAL_REQUEST_TYPE,
            REVEAL_REQUEST,
            0,
            REVEAL_INDEX,
            &mut response,
            timeout,
        )?;
        if received != response.len() {
            return Err(Error::InvalidDescriptor(format!(
                "CarPlay configuration reveal returned {received} bytes; expected {}",
                response.len()
            )));
        }
        Ok(())
    }

    fn scan(&mut self, timeout: Duration) -> Result<Vec<IphoneCandidate>> {
        USB_SCAN.run(timeout, || LibUsbDiscovery.scan())
    }

    fn select(
        &mut self,
        candidate: &IphoneCandidate,
        configuration: u8,
        private_apple_configuration: bool,
        policy: Config6Policy,
    ) -> Result<()> {
        self.configurator.configure(
            candidate,
            ConfigurationRequest {
                value: configuration,
                private_apple_configuration,
            },
            ConfigurationPolicy {
                allow_configuration_changes: policy.allow_configuration_change,
                allow_private_apple_configurations: policy.allow_private_configuration,
            },
        )?;
        Ok(())
    }

    fn sleep(&mut self, duration: Duration) {
        thread::sleep(duration);
    }
}

#[derive(Debug)]
pub struct Config6Activator<B = LibUsbConfig6Backend> {
    backend: B,
    timeouts: Config6Timeouts,
}

impl Default for Config6Activator<LibUsbConfig6Backend> {
    fn default() -> Self {
        Self::new(LibUsbConfig6Backend::default(), Config6Timeouts::default())
    }
}

impl<B: Config6Backend> Config6Activator<B> {
    pub fn new(backend: B, timeouts: Config6Timeouts) -> Self {
        Self { backend, timeouts }
    }

    pub fn activate(
        &mut self,
        candidate: &IphoneCandidate,
        policy: Config6Policy,
    ) -> Result<IphoneCandidate> {
        self.activate_cancellable(candidate, policy, &CancellationToken::default())
    }

    pub fn activate_cancellable(
        &mut self,
        candidate: &IphoneCandidate,
        policy: Config6Policy,
        cancellation: &CancellationToken,
    ) -> Result<IphoneCandidate> {
        if !policy.allow_private_configuration || !policy.allow_configuration_change {
            return Err(Error::Unsupported(
                "configuration 6 requires explicit private-configuration and mutation policy",
            ));
        }
        let serial = candidate
            .identity
            .serial_number
            .as_deref()
            .filter(|serial| !serial.is_empty())
            .ok_or(Error::NotReady {
                component: "configuration 6",
                state: "device_serial_unavailable",
            })?;

        self.timeouts.validate()?;
        cancellation.check("activating configuration 6")?;
        if candidate.active_configuration.is_none() {
            return Err(Error::NotReady {
                component: "configuration 6",
                state: "previous_configuration_unknown",
            });
        }

        let mut current = candidate.clone();
        if !advertises_config6(&current) {
            self.backend
                .reveal(&current, self.timeouts.control_transfer)?;
            current = self.wait_for(
                serial,
                advertises_config6,
                "configuration 6 reveal",
                cancellation,
            )?;
        }
        if current.active_configuration != Some(CARPLAY_CONFIGURATION) {
            cancellation.check("selecting configuration 6")?;
            self.backend
                .select(&current, CARPLAY_CONFIGURATION, true, policy)?;
            let selected = self.wait_for(
                serial,
                |candidate| candidate.active_configuration == Some(CARPLAY_CONFIGURATION),
                "configuration 6 selection",
                cancellation,
            );
            current = match selected {
                Ok(selected) => selected,
                Err(error) => {
                    let still_enumerating = !matches!(error, Error::Timeout { .. });
                    self.roll_back(candidate, policy, still_enumerating);
                    return Err(error);
                }
            };
        }
        Ok(current)
    }

    pub(crate) fn roll_back(
        &mut self,
        original: &IphoneCandidate,
        policy: Config6Policy,
        wait_for_device: bool,
    ) {
        let Some(serial) = original.identity.serial_number.as_deref() else {
            return;
        };
        let same_phone = |candidate: &IphoneCandidate| {
            candidate.identity.vendor_id == original.identity.vendor_id
        };
        let found = if wait_for_device {
            self.wait_for(
                serial,
                same_phone,
                "USB configuration rollback",
                &CancellationToken::default(),
            )
            .map(Some)
        } else {
            self.backend
                .scan(self.timeouts.reconnect)
                .map(|candidates| {
                    candidates.into_iter().find(|candidate| {
                        candidate.identity.serial_number.as_deref() == Some(serial)
                            && same_phone(candidate)
                    })
                })
        };
        let result = match found {
            Ok(Some(current)) if current.active_configuration == original.active_configuration => {
                Ok(())
            }
            Ok(Some(current)) => self
                .restore(&current, original.active_configuration, policy)
                .map(|_| ()),
            Ok(None) => {
                tracing::debug!("the iPhone left before its USB configuration was restored");
                Ok(())
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            tracing::warn!(%error, "restoring the iPhone USB configuration failed");
        }
    }

    pub fn restore(
        &mut self,
        candidate: &IphoneCandidate,
        previous_configuration: Option<u8>,
        policy: Config6Policy,
    ) -> Result<IphoneCandidate> {
        let Some(previous_configuration) = previous_configuration else {
            return Err(Error::NotReady {
                component: "USB configuration restoration",
                state: "previous_configuration_unknown",
            });
        };
        if previous_configuration == CARPLAY_CONFIGURATION {
            return Ok(candidate.clone());
        }
        if !policy.allow_configuration_change {
            return Err(Error::Unsupported(
                "USB configuration restoration requires mutation policy",
            ));
        }
        let serial = candidate
            .identity
            .serial_number
            .as_deref()
            .filter(|serial| !serial.is_empty())
            .ok_or(Error::NotReady {
                component: "USB configuration restoration",
                state: "device_serial_unavailable",
            })?;
        self.backend
            .select(candidate, previous_configuration, false, policy)?;
        self.wait_for(
            serial,
            |candidate| candidate.active_configuration == Some(previous_configuration),
            "USB configuration restoration",
            &CancellationToken::default(),
        )
    }

    fn wait_for(
        &mut self,
        serial: &str,
        predicate: impl Fn(&IphoneCandidate) -> bool,
        operation: &'static str,
        cancellation: &CancellationToken,
    ) -> Result<IphoneCandidate> {
        self.timeouts.validate()?;
        let started = self.backend.now();
        let expired = Error::Timeout {
            operation,
            timeout: self.timeouts.reconnect,
        };
        loop {
            cancellation.check(operation)?;
            let Some(remaining) = self.remaining(started) else {
                return Err(expired);
            };
            let candidates = match self.backend.scan(remaining) {
                Ok(candidates) => candidates,
                Err(Error::Timeout { .. }) => return Err(expired),
                Err(error) => return Err(error),
            };
            let Some(remaining) = self.remaining(started) else {
                return Err(expired);
            };
            if let Some(candidate) = candidates.into_iter().find(|candidate| {
                candidate.identity.serial_number.as_deref() == Some(serial) && predicate(candidate)
            }) {
                return Ok(candidate);
            }
            self.backend
                .sleep(self.timeouts.poll_interval.min(remaining));
        }
    }

    fn remaining(&self, started: Instant) -> Option<Duration> {
        self.timeouts
            .reconnect
            .checked_sub(self.backend.now().saturating_duration_since(started))
            .filter(|remaining| !remaining.is_zero())
    }
}

fn advertises_config6(candidate: &IphoneCandidate) -> bool {
    candidate
        .configurations
        .iter()
        .any(|configuration| configuration.value == CARPLAY_CONFIGURATION)
}

fn open_candidate(candidate: &IphoneCandidate) -> Result<DeviceHandle<GlobalContext>> {
    let devices = rusb::devices()?;
    let device = devices
        .iter()
        .find(|device| {
            device.bus_number() == candidate.identity.address.bus
                && device.address() == candidate.identity.address.address
        })
        .ok_or(Error::DeviceNotFound {
            bus: candidate.identity.address.bus,
            address: candidate.identity.address.address,
        })?;
    let descriptor = device.device_descriptor()?;
    if descriptor.vendor_id() != candidate.identity.vendor_id
        || descriptor.product_id() != candidate.identity.product_id
    {
        return Err(Error::IdentityChanged {
            stage: "opening the selected device for configuration-6 reveal",
        });
    }
    let handle = device.open()?;
    if let Some(expected) = candidate.identity.serial_number.as_deref() {
        let observed = handle
            .read_serial_number_string_ascii(&descriptor)
            .map_err(Error::Usb)?;
        if normalize_apple_usb_serial(&observed)? != expected {
            return Err(Error::IdentityChanged {
                stage: "validating the selected device serial for configuration-6 reveal",
            });
        }
    }
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{APPLE_VENDOR_ID, DeviceIdentity, UsbAddress, UsbConfigurationInfo};

    use super::*;

    #[derive(Debug)]
    struct FakeBackend {
        now: Instant,
        scan_time: Duration,
        cancel_on_reveal: Option<CancellationToken>,
        cancel_on_select: Option<CancellationToken>,
        scans: VecDeque<Vec<IphoneCandidate>>,
        reveal_count: usize,
        select_count: usize,
        selections: Vec<(u8, bool)>,
        sleep_count: usize,
    }

    impl Default for FakeBackend {
        fn default() -> Self {
            Self {
                now: Instant::now(),
                scan_time: Duration::ZERO,
                cancel_on_reveal: None,
                cancel_on_select: None,
                scans: VecDeque::new(),
                reveal_count: 0,
                select_count: 0,
                selections: Vec::new(),
                sleep_count: 0,
            }
        }
    }

    impl Config6Backend for FakeBackend {
        fn reveal(&mut self, _candidate: &IphoneCandidate, _timeout: Duration) -> Result<()> {
            self.reveal_count += 1;
            if let Some(cancellation) = &self.cancel_on_reveal {
                cancellation.cancel();
            }
            Ok(())
        }

        fn now(&self) -> Instant {
            self.now
        }

        fn scan(&mut self, _timeout: Duration) -> Result<Vec<IphoneCandidate>> {
            self.now += self.scan_time;
            Ok(self.scans.pop_front().unwrap_or_default())
        }

        fn select(
            &mut self,
            _candidate: &IphoneCandidate,
            configuration: u8,
            private_apple_configuration: bool,
            _policy: Config6Policy,
        ) -> Result<()> {
            self.select_count += 1;
            self.selections
                .push((configuration, private_apple_configuration));
            if let Some(cancellation) = &self.cancel_on_select {
                cancellation.cancel();
            }
            Ok(())
        }

        fn sleep(&mut self, duration: Duration) {
            self.now += duration;
            self.sleep_count += 1;
        }
    }

    fn candidate(configurations: &[u8], active: Option<u8>) -> IphoneCandidate {
        IphoneCandidate {
            identity: DeviceIdentity {
                address: UsbAddress { bus: 1, address: 2 },
                vendor_id: APPLE_VENDOR_ID,
                product_id: 0x12a8,
                serial_number: Some("device-udid".to_owned()),
            },
            active_configuration: active,
            configurations: configurations
                .iter()
                .map(|&value| UsbConfigurationInfo {
                    value,
                    interfaces: Vec::new(),
                })
                .collect(),
        }
    }

    fn timeouts() -> Config6Timeouts {
        Config6Timeouts {
            control_transfer: Duration::from_millis(1),
            reconnect: Duration::from_millis(3),
            poll_interval: Duration::from_millis(1),
        }
    }

    #[test]
    fn reveal_reconnect_and_select_reconnect_are_both_required() {
        let backend = FakeBackend {
            scans: VecDeque::from([
                Vec::new(),
                vec![candidate(&[1, 6], Some(1))],
                Vec::new(),
                vec![candidate(&[1, 6], Some(6))],
            ]),
            ..FakeBackend::default()
        };
        let mut activator = Config6Activator::new(backend, timeouts());
        let active = activator
            .activate(
                &candidate(&[1], Some(1)),
                Config6Policy {
                    allow_private_configuration: true,
                    allow_configuration_change: true,
                },
            )
            .expect("configuration 6");
        assert_eq!(active.active_configuration, Some(6));
        assert_eq!(activator.backend.reveal_count, 1);
        assert_eq!(activator.backend.select_count, 1);
        assert_eq!(activator.backend.sleep_count, 2);
    }

    #[test]
    fn reconnect_timeout_is_reported_without_fallback() {
        let mut activator = Config6Activator::new(FakeBackend::default(), timeouts());
        assert!(matches!(
            activator.activate(
                &candidate(&[1], Some(1)),
                Config6Policy {
                    allow_private_configuration: true,
                    allow_configuration_change: true,
                },
            ),
            Err(Error::Timeout {
                operation: "configuration 6 reveal",
                ..
            })
        ));
    }

    #[test]
    fn private_configuration_is_fail_closed() {
        let mut activator = Config6Activator::new(FakeBackend::default(), timeouts());
        assert!(matches!(
            activator.activate(&candidate(&[1, 6], Some(6)), Config6Policy::default()),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn restore_selects_the_previous_public_configuration() {
        let backend = FakeBackend {
            scans: VecDeque::from([Vec::new(), vec![candidate(&[1, 6], Some(1))]]),
            ..FakeBackend::default()
        };
        let mut activator = Config6Activator::new(backend, timeouts());
        let restored = activator
            .restore(
                &candidate(&[1, 6], Some(6)),
                Some(1),
                Config6Policy {
                    allow_private_configuration: true,
                    allow_configuration_change: true,
                },
            )
            .expect("restore");
        assert_eq!(restored.active_configuration, Some(1));
        assert_eq!(activator.backend.selections, [(1, false)]);
    }

    fn allowed() -> Config6Policy {
        Config6Policy {
            allow_private_configuration: true,
            allow_configuration_change: true,
        }
    }

    fn at_address(mut candidate: IphoneCandidate, address: u8) -> IphoneCandidate {
        candidate.identity.address.address = address;
        candidate
    }

    #[test]
    fn unknown_configuration_and_invalid_timeouts_block_mutation() {
        let mut activator = Config6Activator::new(FakeBackend::default(), timeouts());
        assert!(matches!(
            activator.activate(&candidate(&[1], None), allowed()),
            Err(Error::NotReady {
                state: "previous_configuration_unknown",
                ..
            })
        ));
        assert_eq!(activator.backend.reveal_count, 0);

        for invalid in [
            Config6Timeouts {
                poll_interval: Duration::ZERO,
                ..timeouts()
            },
            Config6Timeouts {
                reconnect: Duration::ZERO,
                ..timeouts()
            },
            Config6Timeouts {
                control_transfer: Duration::from_micros(1),
                ..timeouts()
            },
        ] {
            let mut activator = Config6Activator::new(FakeBackend::default(), invalid);
            assert!(
                activator
                    .activate(&candidate(&[1, 6], Some(1)), allowed())
                    .is_err()
            );
            assert_eq!(activator.backend.select_count, 0);
        }
    }

    #[test]
    fn failed_selection_rolls_back_only_the_matching_phone() {
        let mut unrelated = candidate(&[1, 6], Some(6));
        unrelated.identity.serial_number = Some("other-udid".to_owned());
        let mut unidentified = candidate(&[1, 6], Some(6));
        unidentified.identity.serial_number = None;
        let returned = at_address(candidate(&[1, 6], Some(4)), 9);

        for (rollback_scan, selections) in [
            (vec![returned], vec![(6, true), (1, false)]),
            (vec![unrelated, unidentified], vec![(6, true)]),
        ] {
            let backend = FakeBackend {
                scans: VecDeque::from([
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    rollback_scan,
                    vec![candidate(&[1, 6], Some(1))],
                ]),
                ..FakeBackend::default()
            };
            let mut activator = Config6Activator::new(backend, timeouts());
            assert!(matches!(
                activator.activate(&candidate(&[1, 6], Some(1)), allowed()),
                Err(Error::Timeout {
                    operation: "configuration 6 selection",
                    ..
                })
            ));
            assert_eq!(activator.backend.selections, selections);
        }
    }

    #[test]
    fn cancellation_stops_setup_and_still_rolls_back_a_selection() {
        let cancelled = CancellationToken::default();
        cancelled.cancel();
        let mut activator = Config6Activator::new(FakeBackend::default(), timeouts());
        assert!(matches!(
            activator.activate_cancellable(&candidate(&[1], Some(1)), allowed(), &cancelled),
            Err(Error::Cancelled { .. })
        ));
        assert_eq!(activator.backend.reveal_count, 0);

        let during_reveal = CancellationToken::default();
        let mut activator = Config6Activator::new(
            FakeBackend {
                cancel_on_reveal: Some(during_reveal.clone()),
                ..FakeBackend::default()
            },
            timeouts(),
        );
        assert!(matches!(
            activator.activate_cancellable(&candidate(&[1], Some(1)), allowed(), &during_reveal),
            Err(Error::Cancelled { .. })
        ));
        assert_eq!(activator.backend.select_count, 0);

        let during_select = CancellationToken::default();
        let mut activator = Config6Activator::new(
            FakeBackend {
                cancel_on_select: Some(during_select.clone()),
                scans: VecDeque::from([
                    vec![candidate(&[1, 6], Some(6))],
                    vec![candidate(&[1, 6], Some(1))],
                ]),
                ..FakeBackend::default()
            },
            timeouts(),
        );
        assert!(matches!(
            activator.activate_cancellable(&candidate(&[1, 6], Some(1)), allowed(), &during_select),
            Err(Error::Cancelled { .. })
        ));
        assert_eq!(activator.backend.selections, [(6, true), (1, false)]);
    }

    #[test]
    fn scan_time_counts_against_the_reconnect_deadline() {
        let backend = FakeBackend {
            scan_time: Duration::from_millis(100),
            ..FakeBackend::default()
        };
        let started = backend.now;
        let mut activator = Config6Activator::new(
            backend,
            Config6Timeouts {
                control_transfer: Duration::from_millis(1),
                reconnect: Duration::from_secs(5),
                poll_interval: Duration::from_millis(200),
            },
        );
        assert!(
            activator
                .activate(&candidate(&[1], Some(1)), allowed())
                .is_err()
        );
        let elapsed = activator.backend.now.duration_since(started);
        assert!(elapsed <= Duration::from_millis(5_100), "took {elapsed:?}");
    }

    #[test]
    fn a_blocked_scan_holds_the_only_permit_until_it_returns() {
        static PERMIT: ScanPermit = ScanPermit::new();
        let (release, blocked) = mpsc::channel::<()>();
        let timeout = Duration::from_millis(20);
        assert!(matches!(
            PERMIT.run(timeout, move || {
                let _ = blocked.recv();
                Ok(())
            }),
            Err(Error::Timeout { .. })
        ));
        assert!(matches!(
            PERMIT.run(timeout, || -> Result<()> {
                panic!("a second scan started")
            }),
            Err(Error::Timeout { .. })
        ));
        release.send(()).expect("release the blocked scan");
        assert_eq!(
            PERMIT
                .run(Duration::from_secs(5), || Ok(7))
                .expect("recovered scan"),
            7
        );
    }
}
