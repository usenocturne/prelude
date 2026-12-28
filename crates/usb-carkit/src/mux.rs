use std::{
    collections::{HashMap, VecDeque},
    io::{ErrorKind, Read, Write},
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, AtomicU16, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rusb::{DeviceHandle, Direction, GlobalContext, TransferType};

use crate::{Error, IphoneCandidate, Result, discovery::normalize_apple_usb_serial};

const MUX_OUTGOING_MAGIC: u32 = 0xfeed_face;
const MUX_INCOMING_MAGIC: u32 = 0xface_face;
const PROTOCOL_VERSION: u32 = 0;
const SUPPORTED_MAJOR_VERSION: u32 = 2;
const VERSION_RESPONSE_LEN: usize = 20;
const PROTOCOL_SETUP: u32 = 2;
const PROTOCOL_TCP: u32 = 6;
const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_ACK: u8 = 0x10;
const TCP_WINDOW: u16 = 512;
const TCP_HEADER_LEN: usize = 20;
const MUX_HEADER_LEN: usize = 16;
const MAX_TCP_PAYLOAD: usize = 16_384;
const MAX_MUX_PACKET: usize = 1024 * 1024;
const MAX_STALE_HANDSHAKE_FRAMES: usize = 32;
const CONFIGURATION: u8 = 6;
const MUX_INTERFACE: u8 = 1;
const READER_POLL: Duration = Duration::from_millis(250);
const MIN_LIBUSB_TIMEOUT: Duration = Duration::from_millis(1);
const MIN_TRANSFER_BUDGET: Duration = Duration::from_millis(250);

pub trait BulkTransport: std::fmt::Debug + Send + Sync + 'static {
    fn write(&self, bytes: &[u8], timeout: Duration) -> Result<()>;
    fn read(&self, maximum: usize, timeout: Duration) -> Result<Vec<u8>>;
}

pub struct RusbBulkTransport {
    handle: DeviceHandle<GlobalContext>,
    interface_number: u8,
    endpoint_in: u8,
    endpoint_out: u8,
}

impl std::fmt::Debug for RusbBulkTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RusbBulkTransport")
            .field("interface_number", &self.interface_number)
            .field("endpoint_in", &format_args!("0x{:02x}", self.endpoint_in))
            .field("endpoint_out", &format_args!("0x{:02x}", self.endpoint_out))
            .finish_non_exhaustive()
    }
}

impl RusbBulkTransport {
    pub fn open(candidate: &IphoneCandidate) -> Result<Self> {
        if candidate.active_configuration != Some(CONFIGURATION) {
            return Err(Error::NotReady {
                component: "usbmux USB transport",
                state: "configuration_6_inactive",
            });
        }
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
                stage: "opening the configuration-6 usbmux transport",
            });
        }
        let handle = device.open()?;
        if let Some(expected) = candidate.identity.serial_number.as_deref() {
            let observed = handle.read_serial_number_string_ascii(&descriptor)?;
            if normalize_apple_usb_serial(&observed)? != expected {
                return Err(Error::IdentityChanged {
                    stage: "validating the configuration-6 USB serial",
                });
            }
        }
        match handle.set_auto_detach_kernel_driver(true) {
            Ok(()) | Err(rusb::Error::NotSupported) => {}
            Err(error) => return Err(error.into()),
        }

        let mut configuration = None;
        for index in 0..descriptor.num_configurations() {
            let candidate_configuration = device.config_descriptor(index)?;
            if candidate_configuration.number() == CONFIGURATION {
                configuration = Some(candidate_configuration);
                break;
            }
        }
        let configuration = configuration.ok_or_else(|| {
            Error::InvalidDescriptor("USB configuration 6 disappeared before claim".to_owned())
        })?;
        let mut endpoints = None;
        for interface in configuration.interfaces() {
            if interface.number() != MUX_INTERFACE {
                continue;
            }
            for descriptor in interface.descriptors() {
                let mut endpoint_in = None;
                let mut endpoint_out = None;
                for endpoint in descriptor.endpoint_descriptors() {
                    if endpoint.transfer_type() != TransferType::Bulk {
                        continue;
                    }
                    match endpoint.direction() {
                        Direction::In => endpoint_in = Some(endpoint.address()),
                        Direction::Out => endpoint_out = Some(endpoint.address()),
                    }
                }
                if let (Some(endpoint_in), Some(endpoint_out)) = (endpoint_in, endpoint_out) {
                    endpoints = Some((descriptor.setting_number(), endpoint_in, endpoint_out));
                    break;
                }
            }
        }
        let (alternate_setting, endpoint_in, endpoint_out) = endpoints.ok_or_else(|| {
            Error::InvalidDescriptor(
                "configuration 6 interface 1 has no bulk IN/OUT pair".to_owned(),
            )
        })?;
        handle.claim_interface(MUX_INTERFACE)?;
        if alternate_setting != 0 {
            handle.set_alternate_setting(MUX_INTERFACE, alternate_setting)?;
        }
        Ok(Self {
            handle,
            interface_number: MUX_INTERFACE,
            endpoint_in,
            endpoint_out,
        })
    }

    pub fn interface_number(&self) -> u8 {
        self.interface_number
    }
}

impl BulkTransport for RusbBulkTransport {
    fn write(&self, bytes: &[u8], timeout: Duration) -> Result<()> {
        let started = Instant::now();
        let mut remaining = timeout;
        let mut offset = 0;
        while offset < bytes.len() {
            if offset != 0 {
                remaining = timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(Error::Timeout {
                        operation: "writing usbmux bulk endpoint",
                        timeout,
                    });
                }
            }
            let written = match self.handle.write_bulk(
                self.endpoint_out,
                &bytes[offset..],
                remaining.max(MIN_LIBUSB_TIMEOUT),
            ) {
                Ok(written) => written,
                Err(rusb::Error::Timeout) => {
                    return Err(Error::Timeout {
                        operation: "writing usbmux bulk endpoint",
                        timeout,
                    });
                }
                Err(rusb::Error::NoDevice) => return Err(Error::Disconnected),
                Err(error) => return Err(error.into()),
            };
            if written == 0 {
                return Err(Error::Disconnected);
            }
            offset += written;
        }
        Ok(())
    }

    fn read(&self, maximum: usize, timeout: Duration) -> Result<Vec<u8>> {
        let mut bytes = vec![0; maximum];
        match self.handle.read_bulk(
            self.endpoint_in,
            &mut bytes,
            timeout.max(MIN_LIBUSB_TIMEOUT),
        ) {
            Ok(read) => {
                bytes.truncate(read);
                Ok(bytes)
            }
            Err(rusb::Error::Timeout) => Err(Error::Timeout {
                operation: "reading usbmux bulk endpoint",
                timeout,
            }),
            Err(rusb::Error::NoDevice) => Err(Error::Disconnected),
            Err(error) => Err(error.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxPacket {
    pub protocol: u32,
    pub transmit_sequence: u16,
    pub receive_sequence: u16,
    pub payload: Vec<u8>,
}

impl MuxPacket {
    fn encode(&self) -> Result<Vec<u8>> {
        self.encode_with_magic(MUX_OUTGOING_MAGIC)
    }

    fn encode_with_magic(&self, magic: u32) -> Result<Vec<u8>> {
        let length = MUX_HEADER_LEN
            .checked_add(self.payload.len())
            .ok_or_else(|| Error::InvalidMux("packet length overflow".to_owned()))?;
        let length = u32::try_from(length)
            .map_err(|_| Error::InvalidMux("packet exceeds 32-bit length".to_owned()))?;
        let mut encoded = Vec::with_capacity(length as usize);
        encoded.extend_from_slice(&self.protocol.to_be_bytes());
        encoded.extend_from_slice(&length.to_be_bytes());
        encoded.extend_from_slice(&magic.to_be_bytes());
        encoded.extend_from_slice(&self.transmit_sequence.to_be_bytes());
        encoded.extend_from_slice(&self.receive_sequence.to_be_bytes());
        encoded.extend_from_slice(&self.payload);
        Ok(encoded)
    }
}

#[derive(Debug, Default)]
pub struct MuxPacketCodec {
    buffer: Vec<u8>,
}

impl MuxPacketCodec {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<MuxPacket>> {
        if self.buffer.len().saturating_add(bytes.len()) > MAX_MUX_PACKET * 2 {
            return Err(Error::InvalidMux(
                "receive buffer limit exceeded".to_owned(),
            ));
        }
        self.buffer.extend_from_slice(bytes);
        let mut packets = Vec::new();
        loop {
            if self.buffer.len() < MUX_HEADER_LEN {
                break;
            }
            let protocol = read_u32(&self.buffer, 0)?;
            let length = usize::try_from(read_u32(&self.buffer, 4)?)
                .map_err(|_| Error::InvalidMux("packet length is not representable".to_owned()))?;
            if !(MUX_HEADER_LEN..=MAX_MUX_PACKET).contains(&length) {
                return Err(Error::InvalidMux(format!(
                    "declared packet length {length} is outside {MUX_HEADER_LEN}..={MAX_MUX_PACKET}"
                )));
            }
            if read_u32(&self.buffer, 8)? != MUX_INCOMING_MAGIC {
                return Err(Error::InvalidMux("invalid mux magic".to_owned()));
            }
            if self.buffer.len() < length {
                break;
            }
            packets.push(MuxPacket {
                protocol,
                transmit_sequence: read_u16(&self.buffer, 12)?,
                receive_sequence: read_u16(&self.buffer, 14)?,
                payload: self.buffer[MUX_HEADER_LEN..length].to_vec(),
            });
            self.buffer.drain(..length);
        }
        Ok(packets)
    }
}

#[derive(Debug)]
enum MuxEvent {
    Tcp(TcpPacket),
    Failed(String),
}

#[derive(Debug, Default)]
struct Transmitter {
    sequence: u16,
    busy: bool,
}

#[derive(Debug)]
struct Route {
    remote_port: u16,
    sender: Sender<MuxEvent>,
}

#[derive(Debug)]
struct TcpPacket {
    source_port: u16,
    destination_port: u16,
    sequence: u32,
    acknowledgement: u32,
    flags: u8,
    window: u16,
    payload: Vec<u8>,
}

struct HostInner<B> {
    transport: B,
    transmitter: Mutex<Transmitter>,
    transmitter_free: Condvar,
    receive_sequence: AtomicU16,
    next_source_port: AtomicU16,
    connections: Mutex<HashMap<u16, Route>>,
    alive: AtomicBool,
    io_timeout: Duration,
    reader: Mutex<Option<JoinHandle<()>>>,
}

impl<B> std::fmt::Debug for HostInner<B> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostInner")
            .field("alive", &self.alive.load(Ordering::Relaxed))
            .field("io_timeout", &self.io_timeout)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct MuxHost<B> {
    inner: Arc<HostInner<B>>,
}

impl<B> Clone for MuxHost<B> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<B: BulkTransport> MuxHost<B> {
    pub fn start(transport: B, handshake_timeout: Duration, io_timeout: Duration) -> Result<Self> {
        if handshake_timeout.is_zero() || io_timeout.is_zero() {
            return Err(Error::InvalidMux(
                "mux timeouts must be non-zero".to_owned(),
            ));
        }
        let mut version = Vec::with_capacity(20);
        version.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        version.extend_from_slice(&20_u32.to_be_bytes());
        version.extend_from_slice(&SUPPORTED_MAJOR_VERSION.to_be_bytes());
        version.extend_from_slice(&0_u32.to_be_bytes());
        version.extend_from_slice(&0_u32.to_be_bytes());
        transport.write(&version, handshake_timeout)?;
        let response = read_version_response(&transport, handshake_timeout)?;
        validate_version_response(&response)?;

        let inner = Arc::new(HostInner {
            transport,
            transmitter: Mutex::default(),
            transmitter_free: Condvar::new(),
            receive_sequence: AtomicU16::new(0),
            next_source_port: AtomicU16::new(1),
            connections: Mutex::new(HashMap::new()),
            alive: AtomicBool::new(true),
            io_timeout,
            reader: Mutex::new(None),
        });
        send_mux_packet(&inner, PROTOCOL_SETUP, &[7], io_timeout, io_timeout)?;
        let reader = start_reader(Arc::downgrade(&inner));
        if let Ok(mut slot) = inner.reader.lock() {
            *slot = Some(reader);
        }
        Ok(Self { inner })
    }

    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::Acquire)
    }

    pub(crate) fn take_reader(&self) -> Option<JoinHandle<()>> {
        self.inner.reader.lock().ok()?.take()
    }

    pub fn connect(&self, destination_port: u16, timeout: Duration) -> Result<MuxConnection<B>> {
        if !self.is_alive() {
            return Err(Error::Disconnected);
        }
        let source_port = self.inner.next_source_port.fetch_add(1, Ordering::Relaxed);
        if source_port == 0 {
            return Err(Error::InvalidMux("source port space exhausted".to_owned()));
        }
        let (sender, receiver) = mpsc::channel();
        {
            let mut connections =
                self.inner.connections.lock().map_err(|_| {
                    Error::InvalidMux("connection registry lock poisoned".to_owned())
                })?;
            if !self.is_alive() {
                return Err(Error::Disconnected);
            }
            connections.insert(
                source_port,
                Route {
                    remote_port: destination_port,
                    sender,
                },
            );
        }
        let mut connection = MuxConnection {
            host: self.clone(),
            source_port,
            destination_port,
            local_sequence: 0,
            remote_sequence: 0,
            receiver,
            pending: VecDeque::new(),
            read_timeout: timeout,
            write_timeout: timeout,
            default_read_timeout: timeout,
            default_write_timeout: timeout,
            deadline: None,
            acknowledgement_owed: false,
            failure: None,
            closed: false,
        };
        connection.send_tcp(TCP_SYN, &[])?;
        match connection.receiver.recv_timeout(timeout) {
            Ok(MuxEvent::Tcp(packet))
                if packet.flags & (TCP_SYN | TCP_ACK) == (TCP_SYN | TCP_ACK)
                    && packet.acknowledgement == 1 =>
            {
                connection.local_sequence = 1;
                connection.remote_sequence = packet.sequence.wrapping_add(1);
                connection.send_tcp(TCP_ACK, &[])?;
                Ok(connection)
            }
            Ok(MuxEvent::Tcp(packet)) => Err(Error::InvalidMux(format!(
                "unexpected connect response flags=0x{:02x} ack={} window={}",
                packet.flags, packet.acknowledgement, packet.window
            ))),
            Ok(MuxEvent::Failed(reason)) => Err(Error::InvalidMux(reason)),
            Err(RecvTimeoutError::Timeout) => Err(Error::Timeout {
                operation: "connecting usbmux TCP stream",
                timeout,
            }),
            Err(RecvTimeoutError::Disconnected) => Err(Error::Disconnected),
        }
    }
}

pub struct MuxConnection<B: BulkTransport> {
    host: MuxHost<B>,
    source_port: u16,
    destination_port: u16,
    local_sequence: u32,
    remote_sequence: u32,
    receiver: Receiver<MuxEvent>,
    pending: VecDeque<u8>,
    read_timeout: Duration,
    write_timeout: Duration,
    default_read_timeout: Duration,
    default_write_timeout: Duration,
    deadline: Option<Instant>,
    acknowledgement_owed: bool,
    failure: Option<String>,
    closed: bool,
}

impl<B: BulkTransport> std::fmt::Debug for MuxConnection<B> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MuxConnection")
            .field("source_port", &self.source_port)
            .field("destination_port", &self.destination_port)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl<B: BulkTransport> MuxConnection<B> {
    pub fn set_read_timeout(&mut self, timeout: Duration) -> Result<()> {
        if timeout.is_zero() {
            return Err(Error::InvalidMux(
                "usbmux TCP read timeout must be non-zero".to_owned(),
            ));
        }
        self.read_timeout = timeout;
        Ok(())
    }

    pub fn set_write_timeout(&mut self, timeout: Duration) -> Result<()> {
        if timeout.is_zero() {
            return Err(Error::InvalidMux(
                "usbmux TCP write timeout must be non-zero".to_owned(),
            ));
        }
        self.write_timeout = timeout;
        Ok(())
    }

    pub fn read_timeout(&self) -> Duration {
        self.read_timeout
    }

    pub fn write_timeout(&self) -> Duration {
        self.write_timeout
    }

    pub fn reset_read_timeout(&mut self) {
        self.read_timeout = self.default_read_timeout;
    }

    pub fn reset_write_timeout(&mut self) {
        self.write_timeout = self.default_write_timeout;
    }

    pub(crate) fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    fn within_deadline(&self, timeout: Duration) -> Duration {
        self.deadline.map_or(timeout, |deadline| {
            timeout.min(deadline.saturating_duration_since(Instant::now()))
        })
    }

    pub fn is_alive(&self) -> bool {
        !self.closed && self.host.is_alive()
    }

    pub fn close(&mut self) -> Result<()> {
        if !self.closed && self.host.is_alive() {
            self.send_tcp(TCP_FIN | TCP_ACK, &[])?;
            self.local_sequence = self.local_sequence.wrapping_add(1);
        }
        self.closed = true;
        if let Ok(mut connections) = self.host.inner.connections.lock() {
            connections.remove(&self.source_port);
        }
        Ok(())
    }

    fn read_carrier(&mut self, output: &mut [u8]) -> Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let started = Instant::now();
        let timeout = self.within_deadline(self.read_timeout);
        if self.acknowledgement_owed {
            self.acknowledge(timeout);
        }
        let mut polled = false;
        loop {
            if !self.pending.is_empty() {
                let count = output.len().min(self.pending.len());
                for byte in &mut output[..count] {
                    *byte = self
                        .pending
                        .pop_front()
                        .ok_or_else(|| Error::InvalidMux("pending payload underflow".to_owned()))?;
                }
                return Ok(count);
            }
            if let Some(reason) = &self.failure {
                return Err(Error::InvalidMux(reason.clone()));
            }
            if self.closed {
                return Ok(0);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if polled && remaining.is_zero() {
                return Err(Error::Timeout {
                    operation: "reading usbmux TCP stream",
                    timeout: self.read_timeout,
                });
            }
            polled = true;
            match self.receiver.recv_timeout(remaining) {
                Ok(MuxEvent::Tcp(packet)) => {
                    if packet.flags & TCP_RST != 0 {
                        self.closed = true;
                        return Err(Error::Disconnected);
                    }
                    if !packet.payload.is_empty() {
                        if packet.sequence != self.remote_sequence {
                            return Err(Error::InvalidMux(format!(
                                "out-of-order TCP payload: received {}, expected {}",
                                packet.sequence, self.remote_sequence
                            )));
                        }
                        self.remote_sequence = self.remote_sequence.wrapping_add(
                            u32::try_from(packet.payload.len()).map_err(|_| {
                                Error::InvalidMux("TCP payload length overflow".to_owned())
                            })?,
                        );
                        self.pending.extend(packet.payload);
                        self.acknowledge(timeout.saturating_sub(started.elapsed()));
                    }
                    if packet.flags & TCP_FIN != 0 {
                        self.remote_sequence = self.remote_sequence.wrapping_add(1);
                        self.acknowledge(timeout.saturating_sub(started.elapsed()));
                        self.closed = true;
                    }
                }
                Ok(MuxEvent::Failed(reason)) => {
                    self.failure = Some(reason.clone());
                    return Err(Error::InvalidMux(reason));
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(Error::Timeout {
                        operation: "reading usbmux TCP stream",
                        timeout: self.read_timeout,
                    });
                }
                Err(RecvTimeoutError::Disconnected) => return Err(Error::Disconnected),
            }
        }
    }

    fn acknowledge(&mut self, budget: Duration) {
        let sent = self.send_tcp_within(TCP_ACK, &[], budget.min(self.write_timeout));
        self.acknowledgement_owed = sent.is_err() && self.host.is_alive();
    }

    fn write_carrier(&mut self, bytes: &[u8]) -> Result<usize> {
        if self.closed || !self.host.is_alive() {
            return Err(Error::Disconnected);
        }
        let chunk = &bytes[..bytes.len().min(MAX_TCP_PAYLOAD)];
        if chunk.is_empty() {
            return Ok(0);
        }
        self.send_tcp(TCP_ACK, chunk)?;
        self.local_sequence = self.local_sequence.wrapping_add(
            u32::try_from(chunk.len())
                .map_err(|_| Error::InvalidMux("TCP payload length overflow".to_owned()))?,
        );
        self.acknowledgement_owed = false;
        Ok(chunk.len())
    }

    fn send_tcp(&self, flags: u8, payload: &[u8]) -> Result<()> {
        self.send_tcp_within(flags, payload, self.write_timeout)
    }

    fn send_tcp_within(&self, flags: u8, payload: &[u8], budget: Duration) -> Result<()> {
        let budget = self.within_deadline(budget);
        let limit = self.within_deadline(self.write_timeout);
        if limit.is_zero() {
            return Err(Error::Timeout {
                operation: "writing usbmux TCP stream",
                timeout: self.write_timeout,
            });
        }
        let mut packet = Vec::with_capacity(TCP_HEADER_LEN + payload.len());
        packet.extend_from_slice(&self.source_port.to_be_bytes());
        packet.extend_from_slice(&self.destination_port.to_be_bytes());
        packet.extend_from_slice(&self.local_sequence.to_be_bytes());
        packet.extend_from_slice(&self.remote_sequence.to_be_bytes());
        packet.push(0x50);
        packet.push(flags);
        packet.extend_from_slice(&TCP_WINDOW.to_be_bytes());
        packet.extend_from_slice(&0_u16.to_be_bytes());
        packet.extend_from_slice(&0_u16.to_be_bytes());
        packet.extend_from_slice(payload);
        send_mux_packet(&self.host.inner, PROTOCOL_TCP, &packet, budget, limit)
    }
}

impl<B: BulkTransport> Read for MuxConnection<B> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        // OpenSSL treats WouldBlock as a retryable read and TimedOut as fatal.
        self.read_carrier(output)
            .map_err(|error| carrier_io_error(error, ErrorKind::WouldBlock))
    }
}

impl<B: BulkTransport> Write for MuxConnection<B> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.write_carrier(bytes)
            .map_err(|error| carrier_io_error(error, ErrorKind::TimedOut))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<B: BulkTransport> Drop for MuxConnection<B> {
    fn drop(&mut self) {
        if !self.closed && self.host.is_alive() {
            let _ = self.send_tcp(TCP_FIN | TCP_ACK, &[]);
        }
        self.closed = true;
        if let Ok(mut connections) = self.host.inner.connections.lock() {
            connections.remove(&self.source_port);
        }
    }
}

fn start_reader<B: BulkTransport>(host: Weak<HostInner<B>>) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut codec = MuxPacketCodec::default();
        loop {
            let Some(inner) = host.upgrade() else {
                return;
            };
            if !inner.alive.load(Ordering::Acquire) {
                return;
            }
            let read = inner
                .transport
                .read(64 * 1024, inner.io_timeout.min(READER_POLL));
            let bytes = match read {
                Ok(bytes) => bytes,
                Err(Error::Timeout { .. }) => continue,
                Err(error) => {
                    fail_host(&inner, error.to_string());
                    return;
                }
            };
            if bytes.is_empty() {
                continue;
            }
            let packets = match codec.push(&bytes) {
                Ok(packets) => packets,
                Err(error) => {
                    fail_host(&inner, error.to_string());
                    return;
                }
            };
            for packet in packets {
                inner
                    .receive_sequence
                    .store(packet.transmit_sequence, Ordering::Release);
                if packet.protocol != PROTOCOL_TCP {
                    continue;
                }
                let tcp = match parse_tcp(&packet.payload) {
                    Ok(tcp) => tcp,
                    Err(error) => {
                        fail_host(&inner, error.to_string());
                        return;
                    }
                };
                if let Ok(connections) = inner.connections.lock() {
                    if let Some(route) = connections
                        .get(&tcp.destination_port)
                        .filter(|route| route.remote_port == tcp.source_port)
                    {
                        let _ = route.sender.send(MuxEvent::Tcp(tcp));
                    }
                }
            }
        }
    })
}

struct TransmitSlot<'a, B> {
    inner: &'a HostInner<B>,
    sequence: u16,
    sent: bool,
}

impl<'a, B> TransmitSlot<'a, B> {
    fn acquire(inner: &'a HostInner<B>, budget: Duration) -> Result<Self> {
        let poisoned = || Error::InvalidMux("transmitter lock poisoned".to_owned());
        let transmitter = inner.transmitter.lock().map_err(|_| poisoned())?;
        let (mut transmitter, _) = inner
            .transmitter_free
            .wait_timeout_while(transmitter, budget, |transmitter| transmitter.busy)
            .map_err(|_| poisoned())?;
        if transmitter.busy {
            return Err(Error::Timeout {
                operation: "waiting for the usbmux transmitter",
                timeout: budget,
            });
        }
        transmitter.busy = true;
        Ok(Self {
            inner,
            sequence: transmitter.sequence,
            sent: false,
        })
    }
}

impl<B> Drop for TransmitSlot<'_, B> {
    fn drop(&mut self) {
        if let Ok(mut transmitter) = self.inner.transmitter.lock() {
            if self.sent {
                transmitter.sequence = transmitter.sequence.wrapping_add(1);
            }
            transmitter.busy = false;
        }
        self.inner.transmitter_free.notify_one();
    }
}

fn send_mux_packet<B: BulkTransport>(
    inner: &HostInner<B>,
    protocol: u32,
    payload: &[u8],
    budget: Duration,
    limit: Duration,
) -> Result<()> {
    let started = Instant::now();
    let mut slot = TransmitSlot::acquire(inner, budget)?;
    if !inner.alive.load(Ordering::Acquire) {
        return Err(Error::Disconnected);
    }
    let packet = MuxPacket {
        protocol,
        transmit_sequence: slot.sequence,
        receive_sequence: inner.receive_sequence.load(Ordering::Acquire),
        payload: payload.to_vec(),
    }
    .encode()?;
    let transfer = budget
        .saturating_sub(started.elapsed())
        .max(MIN_TRANSFER_BUDGET)
        .min(limit);
    if let Err(error) = inner.transport.write(&packet, transfer) {
        fail_host(inner, error.to_string());
        return Err(error);
    }
    slot.sent = true;
    Ok(())
}

fn carrier_io_error(error: Error, timeout_kind: ErrorKind) -> std::io::Error {
    let kind = match &error {
        Error::Timeout { .. } => timeout_kind,
        Error::Disconnected => ErrorKind::UnexpectedEof,
        Error::InvalidMux(_) => ErrorKind::InvalidData,
        _ => ErrorKind::Other,
    };
    std::io::Error::new(kind, error.to_string())
}

fn parse_tcp(payload: &[u8]) -> Result<TcpPacket> {
    if payload.len() < TCP_HEADER_LEN {
        return Err(Error::InvalidMux("truncated TCP header".to_owned()));
    }
    let data_offset = usize::from(payload[12] >> 4) * 4;
    if data_offset < TCP_HEADER_LEN || data_offset > payload.len() {
        return Err(Error::InvalidMux("invalid TCP data offset".to_owned()));
    }
    Ok(TcpPacket {
        source_port: read_u16(payload, 0)?,
        destination_port: read_u16(payload, 2)?,
        sequence: read_u32(payload, 4)?,
        acknowledgement: read_u32(payload, 8)?,
        flags: payload[13],
        window: read_u16(payload, 14)?,
        payload: payload[data_offset..].to_vec(),
    })
}

fn fail_host<B>(inner: &HostInner<B>, reason: String) {
    let mut connections = inner
        .connections
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    inner.alive.store(false, Ordering::Release);
    for (_, route) in connections.drain() {
        let _ = route.sender.send(MuxEvent::Failed(reason.clone()));
    }
}

fn validate_version_response(response: &[u8]) -> Result<()> {
    if response.len() < VERSION_RESPONSE_LEN {
        return Err(Error::InvalidMux("truncated version response".to_owned()));
    }
    if read_u32(response, 0)? != PROTOCOL_VERSION {
        return Err(Error::InvalidMux("unexpected version protocol".to_owned()));
    }
    let length = usize::try_from(read_u32(response, 4)?)
        .map_err(|_| Error::InvalidMux("version length is not representable".to_owned()))?;
    if length < VERSION_RESPONSE_LEN || length > response.len() {
        return Err(Error::InvalidMux(
            "invalid version response length".to_owned(),
        ));
    }
    let major = read_u32(response, 8)?;
    if major != SUPPORTED_MAJOR_VERSION {
        return Err(Error::InvalidMux(format!(
            "usbmux protocol version {major} is unsupported"
        )));
    }
    Ok(())
}

fn read_version_response<B: BulkTransport>(
    transport: &B,
    handshake_timeout: Duration,
) -> Result<Vec<u8>> {
    let started = Instant::now();
    let mut response = Vec::new();
    let mut stale_frames = 0_usize;
    loop {
        while response.len() >= 8 {
            let protocol = read_u32(&response, 0)?;
            let length = usize::try_from(read_u32(&response, 4)?)
                .map_err(|_| Error::InvalidMux("version length is not representable".to_owned()))?;
            if !(8..=MAX_MUX_PACKET).contains(&length) {
                return Err(Error::InvalidMux(format!(
                    "version response length {length} is outside 8..={MAX_MUX_PACKET}"
                )));
            }
            if response.len() < length {
                break;
            }
            if protocol == PROTOCOL_VERSION {
                response.truncate(length);
                return Ok(response);
            }

            if length < MUX_HEADER_LEN {
                return Err(Error::InvalidMux(format!(
                    "stale handshake frame length {length} is shorter than the mux header"
                )));
            }
            if read_u32(&response, 8)? != MUX_INCOMING_MAGIC {
                return Err(Error::InvalidMux(
                    "stale handshake frame has invalid inbound magic".to_owned(),
                ));
            }
            stale_frames = stale_frames.saturating_add(1);
            if stale_frames > MAX_STALE_HANDSHAKE_FRAMES {
                return Err(Error::InvalidMux(
                    "too many stale frames before usbmux version response".to_owned(),
                ));
            }
            response.drain(..length);
        }

        let remaining = handshake_timeout
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
            .ok_or(Error::Timeout {
                operation: "reading usbmux version response",
                timeout: handshake_timeout,
            })?;
        let bytes = match transport.read(64 * 1024, remaining) {
            Ok(bytes) => bytes,
            Err(Error::Timeout { .. }) => {
                return Err(Error::Timeout {
                    operation: "reading usbmux version response",
                    timeout: handshake_timeout,
                });
            }
            Err(error) => return Err(error),
        };
        if response.len().saturating_add(bytes.len()) > MAX_MUX_PACKET {
            return Err(Error::InvalidMux(
                "version response exceeds framing limit".to_owned(),
            ));
        }
        response.extend_from_slice(&bytes);
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16> {
    let value = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| Error::InvalidMux("truncated 16-bit field".to_owned()))?;
    Ok(u16::from_be_bytes([value[0], value[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let value = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| Error::InvalidMux("truncated 32-bit field".to_owned()))?;
    Ok(u32::from_be_bytes([value[0], value[1], value[2], value[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[derive(Debug)]
    struct MockBulk {
        reads: Mutex<VecDeque<Result<Vec<u8>>>>,
        writes: Arc<Mutex<Vec<Vec<u8>>>>,
        write_timeouts: Arc<Mutex<Vec<Duration>>>,
    }

    impl BulkTransport for MockBulk {
        fn write(&self, bytes: &[u8], timeout: Duration) -> Result<()> {
            self.writes.lock().expect("writes").push(bytes.to_vec());
            self.write_timeouts
                .lock()
                .expect("write timeouts")
                .push(timeout);
            Ok(())
        }

        fn read(&self, _maximum: usize, timeout: Duration) -> Result<Vec<u8>> {
            self.reads
                .lock()
                .expect("reads")
                .pop_front()
                .unwrap_or(Err(Error::Timeout {
                    operation: "mock bulk read",
                    timeout,
                }))
        }
    }

    fn version_response() -> Vec<u8> {
        [
            PROTOCOL_VERSION.to_be_bytes(),
            20_u32.to_be_bytes(),
            2_u32.to_be_bytes(),
            0_u32.to_be_bytes(),
            0_u32.to_be_bytes(),
        ]
        .concat()
    }

    #[test]
    fn packet_codec_handles_fragmented_multiple_packets() {
        let first = MuxPacket {
            protocol: 2,
            transmit_sequence: 1,
            receive_sequence: 0,
            payload: vec![7],
        }
        .encode_with_magic(MUX_INCOMING_MAGIC)
        .expect("first");
        let second = MuxPacket {
            protocol: 6,
            transmit_sequence: 2,
            receive_sequence: 1,
            payload: vec![0; TCP_HEADER_LEN],
        }
        .encode_with_magic(MUX_INCOMING_MAGIC)
        .expect("second");
        let split = first.len() - 2;
        let mut codec = MuxPacketCodec::default();
        assert!(codec.push(&first[..split]).expect("fragment").is_empty());
        let packets = codec
            .push(&[&first[split..], &second].concat())
            .expect("packets");
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].payload, [7]);
    }

    #[test]
    fn connect_timeout_is_bounded() {
        let host = MuxHost::start(
            MockBulk {
                reads: Mutex::new(VecDeque::from([Ok(version_response())])),
                writes: Arc::new(Mutex::new(Vec::new())),
                write_timeouts: Arc::new(Mutex::new(Vec::new())),
            },
            Duration::from_millis(5),
            Duration::from_millis(1),
        )
        .expect("host");
        assert!(matches!(
            host.connect(62_078, Duration::from_millis(5)),
            Err(Error::Timeout {
                operation: "connecting usbmux TCP stream",
                ..
            })
        ));
    }

    #[test]
    fn version_handshake_accepts_fragmented_response() {
        let response = version_response();
        let host = MuxHost::start(
            MockBulk {
                reads: Mutex::new(VecDeque::from([
                    Ok(response[..5].to_vec()),
                    Ok(response[5..].to_vec()),
                ])),
                writes: Arc::new(Mutex::new(Vec::new())),
                write_timeouts: Arc::new(Mutex::new(Vec::new())),
            },
            Duration::from_millis(10),
            Duration::from_millis(1),
        )
        .expect("host");
        assert!(host.is_alive());
    }

    #[test]
    fn version_handshake_discards_captured_stale_tcp_syn_ack() {
        let stale_syn_ack = [
            0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x24, 0xfa, 0xce, 0xfa, 0xce, 0x00, 0x00,
            0x00, 0x01, 0xf2, 0x7e, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
            0x50, 0x12, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let response = version_response();
        let host = MuxHost::start(
            MockBulk {
                reads: Mutex::new(VecDeque::from([Ok(stale_syn_ack.to_vec()), Ok(response)])),
                writes: Arc::new(Mutex::new(Vec::new())),
                write_timeouts: Arc::new(Mutex::new(Vec::new())),
            },
            Duration::from_millis(10),
            Duration::from_millis(1),
        )
        .expect("host must resynchronize after the captured stale iPhone frame");
        assert!(host.is_alive());
    }

    #[test]
    fn version_handshake_rejects_stale_frame_with_bad_magic() {
        let mut stale = MuxPacket {
            protocol: PROTOCOL_TCP,
            transmit_sequence: 0,
            receive_sequence: 1,
            payload: vec![0; TCP_HEADER_LEN],
        }
        .encode_with_magic(MUX_INCOMING_MAGIC)
        .expect("stale packet");
        stale[8] ^= 0xff;
        let error = MuxHost::start(
            MockBulk {
                reads: Mutex::new(VecDeque::from([Ok(stale), Ok(version_response())])),
                writes: Arc::new(Mutex::new(Vec::new())),
                write_timeouts: Arc::new(Mutex::new(Vec::new())),
            },
            Duration::from_millis(10),
            Duration::from_millis(1),
        )
        .expect_err("malformed stale frame must fail closed");
        assert!(matches!(error, Error::InvalidMux(_)));
    }

    #[test]
    fn version_handshake_timeout_is_reported_at_protocol_boundary() {
        let error = MuxHost::start(
            MockBulk {
                reads: Mutex::new(VecDeque::new()),
                writes: Arc::new(Mutex::new(Vec::new())),
                write_timeouts: Arc::new(Mutex::new(Vec::new())),
            },
            Duration::from_millis(1),
            Duration::from_millis(1),
        )
        .expect_err("version handshake must time out");
        assert!(matches!(
            error,
            Error::Timeout {
                operation: "reading usbmux version response",
                ..
            }
        ));
    }

    #[test]
    fn connection_timeouts_are_validated_and_applied() {
        let write_timeouts = Arc::new(Mutex::new(Vec::new()));
        let host = MuxHost::start(
            MockBulk {
                reads: Mutex::new(VecDeque::from([Ok(version_response())])),
                writes: Arc::new(Mutex::new(Vec::new())),
                write_timeouts: Arc::clone(&write_timeouts),
            },
            Duration::from_millis(5),
            Duration::from_millis(1),
        )
        .expect("host");
        let (_sender, receiver) = mpsc::channel();
        let mut connection = MuxConnection {
            host,
            source_port: 1,
            destination_port: 2,
            local_sequence: 1,
            remote_sequence: 1,
            receiver,
            pending: VecDeque::new(),
            read_timeout: Duration::from_secs(1),
            write_timeout: Duration::from_secs(1),
            default_read_timeout: Duration::from_secs(1),
            default_write_timeout: Duration::from_secs(1),
            deadline: None,
            acknowledgement_owed: false,
            failure: None,
            closed: false,
        };
        assert!(connection.set_read_timeout(Duration::ZERO).is_err());
        assert!(connection.set_write_timeout(Duration::ZERO).is_err());
        connection
            .set_read_timeout(Duration::from_millis(2))
            .expect("read timeout");
        connection
            .set_write_timeout(Duration::from_millis(17))
            .expect("write timeout");
        connection.write_all(b"payload").expect("write");
        assert_eq!(connection.read_timeout(), Duration::from_millis(2));
        assert_eq!(connection.write_timeout(), Duration::from_millis(17));
        assert_eq!(
            write_timeouts
                .lock()
                .expect("write timeouts")
                .last()
                .copied(),
            Some(Duration::from_millis(17))
        );
        let error = connection
            .read(&mut [0; 1])
            .expect_err("read must be bounded");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        connection.reset_read_timeout();
        connection.reset_write_timeout();
        assert_eq!(connection.read_timeout(), Duration::from_secs(1));
        assert_eq!(connection.write_timeout(), Duration::from_secs(1));
    }

    #[test]
    fn bad_magic_is_rejected() {
        let mut packet = MuxPacket {
            protocol: 2,
            transmit_sequence: 0,
            receive_sequence: 0,
            payload: vec![7],
        }
        .encode_with_magic(MUX_INCOMING_MAGIC)
        .expect("packet");
        packet[8] ^= 0xff;
        assert!(matches!(
            MuxPacketCodec::default().push(&packet),
            Err(Error::InvalidMux(_))
        ));
    }

    #[test]
    fn mux_magic_is_directional() {
        let packet = MuxPacket {
            protocol: PROTOCOL_SETUP,
            transmit_sequence: 0,
            receive_sequence: 0,
            payload: vec![7],
        };
        let outgoing = packet.encode().expect("outgoing packet");
        assert_eq!(&outgoing[8..12], &MUX_OUTGOING_MAGIC.to_be_bytes());
        assert!(matches!(
            MuxPacketCodec::default().push(&outgoing),
            Err(Error::InvalidMux(_))
        ));

        let incoming = packet
            .encode_with_magic(MUX_INCOMING_MAGIC)
            .expect("incoming packet");
        assert_eq!(&incoming[8..12], &MUX_INCOMING_MAGIC.to_be_bytes());
        assert_eq!(
            MuxPacketCodec::default()
                .push(&incoming)
                .expect("incoming magic")
                .as_slice(),
            &[packet]
        );
    }

    proptest! {
        #[test]
        fn packet_parser_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = MuxPacketCodec::default().push(&bytes);
        }
    }

    #[derive(Debug, Default)]
    struct WireState {
        inbound: VecDeque<Vec<u8>>,
        writes: Vec<Vec<u8>>,
        fail_write_after: Option<usize>,
        block_writes: bool,
        read_failure: bool,
    }

    #[derive(Debug, Clone, Default)]
    struct LiveBulk(Arc<(Mutex<WireState>, Condvar)>);

    impl LiveBulk {
        fn update<T>(&self, change: impl FnOnce(&mut WireState) -> T) -> T {
            let result = change(&mut self.0.0.lock().expect("wire state"));
            self.0.1.notify_all();
            result
        }

        fn tcp_writes(&self) -> Vec<(u16, TcpPacket)> {
            self.update(|state| {
                state
                    .writes
                    .iter()
                    .filter(|frame| read_u32(frame, 0).expect("protocol") == PROTOCOL_TCP)
                    .map(|frame| {
                        (
                            read_u16(frame, 12).expect("sequence"),
                            parse_tcp(&frame[MUX_HEADER_LEN..]).expect("TCP"),
                        )
                    })
                    .collect()
            })
        }

        fn deliver(&self, remote_port: u16, sequence: u32, flags: u8, payload: &[u8]) {
            let mut tcp = Vec::new();
            tcp.extend(remote_port.to_be_bytes());
            tcp.extend(1_u16.to_be_bytes());
            tcp.extend(sequence.to_be_bytes());
            tcp.extend(1_u32.to_be_bytes());
            tcp.extend([0x50, flags, 2, 0, 0, 0, 0, 0]);
            tcp.extend(payload);
            let frame = MuxPacket {
                protocol: PROTOCOL_TCP,
                transmit_sequence: 0,
                receive_sequence: 0,
                payload: tcp,
            }
            .encode_with_magic(MUX_INCOMING_MAGIC)
            .expect("inbound frame");
            self.update(|state| state.inbound.push_back(frame));
        }
    }

    impl BulkTransport for LiveBulk {
        fn write(&self, bytes: &[u8], _timeout: Duration) -> Result<()> {
            let mut state = self.0.0.lock().expect("wire state");
            while state.block_writes {
                state = self.0.1.wait(state).expect("wire state");
            }
            if let Some(left) = state.fail_write_after.as_mut() {
                if *left == 0 {
                    return Err(Error::Timeout {
                        operation: "test write",
                        timeout: Duration::ZERO,
                    });
                }
                *left -= 1;
            }
            state.writes.push(bytes.to_vec());
            Ok(())
        }

        fn read(&self, _maximum: usize, timeout: Duration) -> Result<Vec<u8>> {
            let state = self.0.0.lock().expect("wire state");
            let (mut state, _) = self
                .0
                .1
                .wait_timeout_while(state, timeout, |state| {
                    state.inbound.is_empty() && !state.read_failure
                })
                .expect("wire state");
            if let Some(frame) = state.inbound.pop_front() {
                return Ok(frame);
            }
            if state.read_failure {
                return Err(Error::Disconnected);
            }
            Err(Error::Timeout {
                operation: "test read",
                timeout,
            })
        }
    }

    const REMOTE_PORT: u16 = 62_078;

    fn live_host() -> (LiveBulk, MuxHost<LiveBulk>) {
        let wire = LiveBulk::default();
        wire.update(|state| state.inbound.push_back(version_response()));
        let host = MuxHost::start(
            wire.clone(),
            Duration::from_secs(5),
            Duration::from_millis(5),
        )
        .expect("host");
        (wire, host)
    }

    fn live_connection() -> (LiveBulk, MuxConnection<LiveBulk>) {
        let (wire, host) = live_host();
        wire.deliver(REMOTE_PORT, 0, TCP_SYN | TCP_ACK, &[]);
        let connecting = {
            let host = host.clone();
            thread::spawn(move || host.connect(REMOTE_PORT, Duration::from_secs(5)))
        };
        while !connecting.is_finished() {
            wire.deliver(REMOTE_PORT, 0, TCP_SYN | TCP_ACK, &[]);
            thread::sleep(Duration::from_millis(1));
        }
        let connection = connecting.join().expect("connect").expect("connection");
        while wire.update(|state| !state.inbound.is_empty()) {
            thread::sleep(Duration::from_millis(1));
        }
        while connection.receiver.try_recv().is_ok() {}
        (wire, connection)
    }

    #[test]
    fn idle_mux_reads_leave_openssl_waiting_for_input() {
        use openssl::ssl::{ErrorCode, Ssl, SslContext, SslMethod, SslStream};

        let (_wire, mut connection) = live_connection();
        connection
            .set_read_timeout(Duration::from_millis(5))
            .expect("read timeout");
        let context = SslContext::builder(SslMethod::tls_client())
            .expect("TLS context")
            .build();
        let ssl = Ssl::new(&context).expect("TLS client");
        let mut tls = SslStream::new(ssl, connection).expect("TLS stream");
        for _ in 0..2 {
            let error = tls.connect().expect_err("no handshake response");
            assert_eq!(error.code(), ErrorCode::WANT_READ);
        }
    }

    #[test]
    fn write_reports_one_payload_and_a_failed_frame_retires_the_host() {
        let (wire, mut connection) = live_connection();
        let bytes = vec![7; MAX_TCP_PAYLOAD + 1];
        wire.update(|state| state.fail_write_after = Some(1));
        assert_eq!(connection.write(&bytes).expect("first"), MAX_TCP_PAYLOAD);
        let written = wire.tcp_writes().len();
        assert!(connection.write(&bytes[MAX_TCP_PAYLOAD..]).is_err());
        wire.update(|state| state.fail_write_after = None);
        assert!(!connection.is_alive());
        assert!(connection.write(&bytes[MAX_TCP_PAYLOAD..]).is_err());
        assert_eq!(wire.tcp_writes().len(), written);
    }

    #[test]
    fn host_failure_follows_queued_bytes_and_is_not_a_clean_end() {
        let (wire, mut connection) = live_connection();
        wire.deliver(REMOTE_PORT, 1, TCP_ACK, b"last");
        wire.update(|state| state.read_failure = true);
        while connection.host.is_alive() {
            thread::sleep(Duration::from_millis(1));
        }
        let mut output = [0; 8];
        assert_eq!(connection.read(&mut output).expect("queued bytes"), 4);
        for _ in 0..2 {
            connection.read(&mut output).expect_err("host failure");
        }
        assert!(
            connection
                .host
                .inner
                .connections
                .lock()
                .expect("registry")
                .is_empty()
        );
    }

    #[test]
    fn a_clean_fin_still_reads_as_end_of_stream() {
        let (wire, mut connection) = live_connection();
        wire.deliver(REMOTE_PORT, 1, TCP_ACK | TCP_FIN, b"bye");
        let mut output = [0; 8];
        assert_eq!(connection.read(&mut output).expect("payload"), 3);
        assert_eq!(connection.read(&mut output).expect("end"), 0);
    }

    #[test]
    fn acknowledgement_floods_do_not_extend_a_read() {
        let (wire, mut connection) = live_connection();
        connection
            .set_read_timeout(Duration::from_millis(50))
            .expect("read timeout");
        let stop = Arc::new(AtomicBool::new(false));
        let flood = {
            let (wire, stop) = (wire.clone(), Arc::clone(&stop));
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    wire.deliver(REMOTE_PORT, 1, TCP_ACK, &[]);
                    thread::sleep(Duration::from_millis(1));
                }
            })
        };
        let started = Instant::now();
        let error = connection.read(&mut [0; 1]).expect_err("no payload");
        stop.store(true, Ordering::Release);
        flood.join().expect("flood");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn an_unsent_acknowledgement_is_retried_after_the_payload_is_delivered() {
        let (wire, mut connection) = live_connection();
        connection
            .set_read_timeout(Duration::from_millis(20))
            .expect("read timeout");
        let slot = Arc::clone(&connection.host.inner);
        let held = TransmitSlot::acquire(&slot, Duration::from_secs(1)).expect("held transmitter");
        wire.deliver(REMOTE_PORT, 1, TCP_ACK, b"data");
        let mut output = [0; 8];
        assert_eq!(connection.read(&mut output).expect("payload"), 4);
        let before = wire.tcp_writes().len();
        drop(held);
        connection.read(&mut output).expect_err("no more payload");
        let writes = wire.tcp_writes();
        assert_eq!(writes.len(), before + 1);
        assert_eq!(writes[before].1.acknowledgement, 5);
    }

    #[test]
    fn concurrent_writers_keep_sequence_order_and_a_timed_out_writer_uses_none() {
        let (wire, connection) = live_connection();
        let inner = Arc::clone(&connection.host.inner);
        let first = inner.transmitter.lock().expect("transmitter").sequence;
        wire.update(|state| state.block_writes = true);
        let writers = (0..4)
            .map(|_| {
                let inner = Arc::clone(&inner);
                thread::spawn(move || {
                    let budget = Duration::from_secs(10);
                    send_mux_packet(&inner, PROTOCOL_TCP, &[0x50; 20], budget, budget)
                })
            })
            .collect::<Vec<_>>();
        while !inner.transmitter.lock().expect("transmitter").busy {
            thread::sleep(Duration::from_millis(1));
        }
        let budget = Duration::from_millis(5);
        assert!(matches!(
            send_mux_packet(&inner, PROTOCOL_TCP, &[0x50; 20], budget, budget),
            Err(Error::Timeout { .. })
        ));
        assert!(inner.connections.try_lock().is_ok());
        wire.update(|state| state.block_writes = false);
        for writer in writers {
            writer.join().expect("writer").expect("sent");
        }
        let sequences = wire
            .tcp_writes()
            .into_iter()
            .map(|(sequence, _)| sequence)
            .filter(|&sequence| sequence >= first)
            .collect::<Vec<_>>();
        assert_eq!(sequences, (first..first + 4).collect::<Vec<_>>());
    }

    #[test]
    fn frames_from_another_remote_port_are_ignored() {
        let (wire, host) = live_host();
        let connecting = {
            let host = host.clone();
            thread::spawn(move || host.connect(REMOTE_PORT, Duration::from_millis(100)))
        };
        while !connecting.is_finished() {
            wire.deliver(REMOTE_PORT + 1, 0, TCP_SYN | TCP_ACK, &[]);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(matches!(
            connecting.join().expect("connect"),
            Err(Error::Timeout { .. })
        ));

        let (wire, mut connection) = live_connection();
        wire.deliver(REMOTE_PORT + 1, 1, TCP_ACK, b"wrong");
        wire.deliver(REMOTE_PORT, 1, TCP_ACK, b"right");
        let mut output = [0; 8];
        assert_eq!(connection.read(&mut output).expect("payload"), 5);
        assert_eq!(&output[..5], b"right");
    }

    #[test]
    fn unsupported_versions_are_rejected_before_setup() {
        let mut old = version_response();
        old[8..12].copy_from_slice(&1_u32.to_be_bytes());
        let mut truncated = version_response();
        truncated.truncate(8);
        truncated[4..8].copy_from_slice(&8_u32.to_be_bytes());
        let mut longer = version_response();
        longer.extend([0; 4]);
        longer[4..8].copy_from_slice(&24_u32.to_be_bytes());
        for (response, accepted) in [(old, false), (truncated, false), (longer, true)] {
            let wire = LiveBulk::default();
            wire.update(|state| state.inbound.push_back(response));
            let result = MuxHost::start(
                wire.clone(),
                Duration::from_millis(50),
                Duration::from_millis(5),
            );
            assert_eq!(result.is_ok(), accepted);
            let writes = wire.update(|state| state.writes.len());
            assert_eq!(writes, if accepted { 2 } else { 1 });
        }
    }
}
