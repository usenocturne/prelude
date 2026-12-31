#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

mod gateway;
mod http;
mod phone_loader;
mod play_queue;
#[cfg(all(target_os = "linux", feature = "linux-media"))]
mod player;
mod playlist;
mod proxy;

use std::{
    collections::VecDeque,
    io::Cursor,
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
};

use plist::{Dictionary, Value};
use prelude_control::{ControlEvent, ControlEventDecoder};
use prelude_net::ReceiverEvent;

use crate::airplay_runtime::EventWorkerCommand;
pub(crate) use play_queue::PlayerStatus;
#[cfg(all(target_os = "linux", feature = "linux-media"))]
pub(crate) use player::GstPlayerFactory;

use self::{
    gateway::{Gateway, GatewayNotice},
    phone_loader::PhoneLoader,
    play_queue::{
        NS_URL_ERROR_UNKNOWN, NS_URL_ERROR_UNSUPPORTED_URL, PlayQueue, PlaybackState, QueueAction,
    },
    proxy::Proxy,
};

pub(crate) const VIDEO_PLAYBACK_FEATURE: &str = "videoPlayback";
const SCREEN_RESOURCE: u64 = 1;
const TRANSFER_BORROW: u64 = 3;
const TRANSFER_UNBORROW: u64 = 4;
const PRIORITY_USER_INITIATED: u64 = 500;
const BORROW_ID: &str = "VideoPlayback";
const NOTICE_CAPACITY: usize = 8;

pub(crate) trait PlayerFactory: Send {
    fn start(&self, url: &str, start_seconds: f64, muted: bool) -> Result<Box<dyn Player>, String>;
}

pub(crate) trait Player: Send {
    fn set_rate(&mut self, rate: f64);
    fn set_muted(&mut self, muted: bool);
    fn has_failed(&self) -> bool;
    fn status(&self) -> PlayerStatus;
}

pub(crate) fn info_entries(features: u64) -> Dictionary {
    let mut info = Dictionary::new();
    info.insert("videoPlaybackAllowed".to_owned(), Value::Boolean(true));
    info.insert(
        "featuresEx".to_owned(),
        Value::String(features_ex(features)),
    );
    let mut capabilities = Dictionary::new();
    capabilities.insert("supportsFPSSecureStop".to_owned(), Value::Boolean(false));
    capabilities.insert(
        "supportsUIForAudioOnlyContent".to_owned(),
        Value::Boolean(false),
    );
    let mut entries = Dictionary::new();
    entries.insert("videoPlaybackInfo".to_owned(), Value::Dictionary(info));
    entries.insert(
        "playbackCapabilities".to_owned(),
        Value::Dictionary(capabilities),
    );
    entries
}

fn features_ex(features: u64) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = features.to_le_bytes();
    let length = bytes
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |index| index + 1);
    let mut encoded = String::new();
    for chunk in bytes[..length].chunks(3) {
        let value = chunk
            .iter()
            .enumerate()
            .fold(0_u32, |value, (index, byte)| {
                value | u32::from(*byte) << (16 - 8 * index)
            });
        for index in 0..=chunk.len() {
            encoded.push(char::from(
                ALPHABET[(value >> (18 - 6 * index) & 0x3f) as usize],
            ));
        }
    }
    encoded
}

pub(crate) struct VideoSession {
    events: SyncSender<EventWorkerCommand>,
    factory: Option<Box<dyn PlayerFactory>>,
    scope_id: u32,
    decoder: ControlEventDecoder,
    enabled: bool,
    proxy: Option<Arc<Proxy>>,
    loader: Arc<PhoneLoader>,
    queue: PlayQueue,
    gateway: Option<Gateway>,
    player: Option<Box<dyn Player>>,
    current: Option<(String, bool)>,
    screen_wanted: bool,
    screen_borrowed: bool,
    showing_video: bool,
    unsent_status: Option<bool>,
    stream_id: Option<u64>,
    outbox: VecDeque<Value>,
    reported: Option<PlaybackState>,
    notice_sender: SyncSender<GatewayNotice>,
    notices: Receiver<GatewayNotice>,
}

impl std::fmt::Debug for VideoSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VideoSession")
            .field("enabled", &self.enabled)
            .field("proxy", &self.proxy)
            .field("playing", &self.player.is_some())
            .field("screen_borrowed", &self.screen_borrowed)
            .finish_non_exhaustive()
    }
}

impl VideoSession {
    pub(crate) fn new(
        events: SyncSender<EventWorkerCommand>,
        factory: Option<Box<dyn PlayerFactory>>,
        scope_id: u32,
    ) -> Self {
        let (notice_sender, notices) = mpsc::sync_channel(NOTICE_CAPACITY);
        let loader = Arc::new(PhoneLoader::new(events.clone()));
        Self {
            events,
            factory,
            scope_id,
            decoder: ControlEventDecoder::default(),
            enabled: false,
            proxy: None,
            loader,
            queue: PlayQueue::default(),
            gateway: None,
            player: None,
            current: None,
            screen_wanted: false,
            screen_borrowed: false,
            showing_video: false,
            unsent_status: None,
            stream_id: None,
            outbox: VecDeque::new(),
            reported: None,
            notice_sender,
            notices,
        }
    }

    pub(crate) fn handle(&mut self, events: &[ReceiverEvent]) {
        for event in events {
            match event {
                ReceiverEvent::SessionNegotiated { timing, .. } => {
                    self.enabled = self.factory.is_some()
                        && timing
                            .offered_features
                            .iter()
                            .any(|feature| feature == VIDEO_PLAYBACK_FEATURE);
                    if self.enabled {
                        tracing::info!("the iPhone accepted CarPlay video playback");
                    }
                }
                ReceiverEvent::CommandReceived(body) if self.enabled => self.command(body),
                ReceiverEvent::StreamMessage { stream_id, payload } if self.enabled => {
                    self.stream_message(*stream_id, payload);
                }
                ReceiverEvent::SessionTornDown | ReceiverEvent::Reset { .. } => self.stop(false),
                _ => {}
            }
        }
        self.poll();
    }

    pub(crate) fn poll(&mut self) {
        while let Ok(notice) = self.notices.try_recv() {
            match notice {
                GatewayNotice::FairPlayProtected => {
                    tracing::warn!(
                        "this video is DRM protected; only unprotected AirPlay video can play on Prelude"
                    );
                }
            }
        }
        if self
            .player
            .as_ref()
            .is_some_and(|player| player.has_failed())
        {
            self.abandon(NS_URL_ERROR_UNKNOWN);
        }
        self.report_progress();
        self.announce();
    }

    fn status(&self) -> Option<PlayerStatus> {
        let mut status = self.player.as_ref()?.status();
        if let Some(gateway) = &self.gateway {
            let offset = gateway.offset_seconds();
            status.position = status.position.map(|position| position + offset);
            status.duration = status.duration.map(|duration| duration + offset);
            status.live = gateway.is_live();
        }
        Some(status)
    }

    fn report_progress(&mut self) {
        let Some(status) = self.status() else {
            return;
        };
        let state = PlaybackState::of(&status, self.queue.rate());
        if self.reported.replace(state) == Some(state) {
            return;
        }
        if state == PlaybackState::Ended {
            let before = self.queue.uuid().map(str::to_owned);
            self.outbox
                .push_back(play_queue::played_to_end_message(before.as_deref()));
            if let Some(action) = self.queue.advance() {
                tracing::info!("CarPlay video continues with the next one");
                self.outbox.push_back(play_queue::item_changed_message(
                    before.as_deref(),
                    self.queue.uuid(),
                ));
                self.apply(action);
                if let Some(player) = self.player.as_mut() {
                    player.set_rate(1.0);
                }
                return;
            }
        }
        self.outbox.push_back(state.message());
    }

    fn command(&mut self, body: &[u8]) {
        if let Ok(Value::Dictionary(command)) = Value::from_reader(Cursor::new(body)) {
            tracing::debug!(
                kind = command.get("type").and_then(plist::Value::as_string),
                "CarPlay command from the iPhone"
            );
        }
        match self.decoder.decode(body) {
            Ok(Some(ControlEvent::VideoProxyOffered(offer))) => {
                self.proxy = Proxy::from_offer(&offer, self.scope_id).map(Arc::new);
                match &self.proxy {
                    Some(proxy) => {
                        tracing::info!(address = %proxy.address(), "the iPhone offered its video proxy");
                    }
                    None => tracing::warn!("the iPhone offered an unusable video proxy"),
                }
            }
            Ok(Some(ControlEvent::VideoPlaybackRequested)) => {
                tracing::info!("the iPhone asked to show video");
                self.screen_wanted = true;
                self.announce();
            }
            Ok(Some(ControlEvent::VideoMovedToAudioOnly)) => {
                tracing::info!("the iPhone moved the video to audio only");
            }
            Ok(_) => {}
            Err(error) => tracing::debug!(%error, "ignoring an undecodable command for video"),
        }
    }

    fn stream_message(&mut self, stream_id: u64, payload: &[u8]) {
        let message = match Value::from_reader(Cursor::new(payload)) {
            Ok(Value::Dictionary(message)) => message,
            Ok(_) | Err(_) => {
                tracing::debug!(
                    stream_id,
                    bytes = payload.len(),
                    "ignoring a non-dictionary video stream message"
                );
                return;
            }
        };
        let polling = message.get("type").and_then(Value::as_string) == Some("playbackInfo");
        if !polling {
            tracing::info!(stream_id, message = %play_queue::describe(&message), "CarPlay video message");
        }
        self.loader.use_stream(stream_id);
        self.stream_id = Some(stream_id);
        if PhoneLoader::is_answer(&message) {
            self.loader.answer(&message);
            return;
        }
        let status = self.status().unwrap_or_default();
        let handled = self.queue.handle(&message, &status);
        if let Some(reply) = handled.reply {
            self.reply(stream_id, &reply);
        }
        if let Some(action) = handled.action {
            self.apply(action);
        }
        if handled.started {
            self.showing_video = self.player.is_some();
            self.unsent_status = Some(self.showing_video);
            self.screen_wanted |= self.showing_video;
            self.announce();
        }
    }

    fn apply(&mut self, action: QueueAction) {
        match action {
            QueueAction::Load {
                url,
                start_seconds,
                muted,
            } => self.load(&url, start_seconds, muted),
            QueueAction::RejectItem => self.abandon(NS_URL_ERROR_UNSUPPORTED_URL),
            QueueAction::SetRate(rate) => {
                if let Some(player) = self.player.as_mut() {
                    player.set_rate(rate);
                }
            }
            QueueAction::Seek(seconds) => {
                let Some((url, muted)) = self.current.clone() else {
                    return;
                };
                tracing::info!(seconds, "CarPlay video restarts at a new position");
                self.load(&url, seconds, muted);
                let rate = self.queue.rate();
                if let Some(player) = self.player.as_mut() {
                    player.set_rate(rate);
                }
            }
            QueueAction::SetMuted(muted) => {
                if let Some((_, current)) = self.current.as_mut() {
                    *current = muted;
                }
                if let Some(player) = self.player.as_mut() {
                    player.set_muted(muted);
                }
            }
            QueueAction::Stop => self.stop(true),
        }
    }

    fn load(&mut self, url: &str, start_seconds: f64, muted: bool) {
        self.close_player();
        self.current = Some((url.to_owned(), muted));
        if let Err(error) = self.open(url, start_seconds, muted) {
            tracing::warn!(error, "CarPlay video could not start");
            self.abandon(NS_URL_ERROR_UNKNOWN);
        }
    }

    fn open(&mut self, url: &str, start_seconds: f64, muted: bool) -> Result<(), String> {
        let factory = self
            .factory
            .as_ref()
            .ok_or_else(|| "no video player is available".to_owned())?;
        let proxy = self
            .proxy
            .clone()
            .ok_or_else(|| "the iPhone sent a video before offering its proxy".to_owned())?;
        let gateway = Gateway::open(
            proxy,
            Arc::clone(&self.loader),
            self.notice_sender.clone(),
            start_seconds,
        )
        .map_err(|error| format!("starting the video gateway failed: {error}"))?;
        let local = gateway
            .local_url(url)
            .ok_or_else(|| "the iPhone sent a video URL that Prelude cannot open".to_owned())?;
        self.player = Some(factory.start(&local, start_seconds, muted)?);
        self.gateway = Some(gateway);
        tracing::info!("CarPlay video loading");
        Ok(())
    }

    fn close_player(&mut self) -> bool {
        self.loader.cancel();
        self.reported = None;
        let was_playing = self.player.take().is_some();
        self.gateway = None;
        was_playing
    }

    fn abandon(&mut self, code: i64) {
        self.close_player();
        self.outbox.push_back(play_queue::error_message(code));
        self.outbox.push_back(PlaybackState::Ended.message());
        self.current = None;
        self.queue = PlayQueue::default();
        self.screen_wanted = false;
        if std::mem::take(&mut self.showing_video) {
            self.unsent_status = Some(false);
        }
        self.announce();
    }

    fn stop(&mut self, tell_phone: bool) {
        let was_playing = self.close_player();
        self.current = None;
        self.queue = PlayQueue::default();
        if was_playing {
            tracing::info!("CarPlay video stopped");
        }
        self.screen_wanted = false;
        self.showing_video = false;
        self.unsent_status = None;
        self.outbox.clear();
        self.screen_borrowed &= tell_phone;
        self.announce();
    }

    fn announce(&mut self) {
        if let Some(video) = self.unsent_status {
            if !self.queue_event(allowed_command(video), None) {
                return;
            }
            self.unsent_status = None;
        }
        if self.screen_borrowed != self.screen_wanted
            && self.queue_event(change_screen_command(self.screen_wanted), None)
        {
            self.screen_borrowed = self.screen_wanted;
        }
        while let Some(message) = self.outbox.front() {
            match stream_body(message) {
                Ok(body) => {
                    if !self.queue_event(body, self.stream_id) {
                        return;
                    }
                }
                Err(error) => tracing::warn!(%error, "encoding a CarPlay video update failed"),
            }
            self.outbox.pop_front();
        }
    }

    fn reply(&self, stream_id: u64, reply: &Value) {
        let body = match stream_body(reply) {
            Ok(body) => body,
            Err(error) => {
                tracing::warn!(%error, "encoding a CarPlay video reply failed");
                return;
            }
        };
        if !self.queue_event(body, Some(stream_id)) {
            tracing::warn!("CarPlay event channel is busy; dropped a video reply");
        }
    }

    fn queue_event(&self, body: Value, stream_id: Option<u64>) -> bool {
        !matches!(
            self.events
                .try_send(EventWorkerCommand::Command { body, stream_id }),
            Err(TrySendError::Full(_))
        )
    }
}

fn stream_body(message: &Value) -> Result<Value, plist::Error> {
    let mut encoded = Vec::new();
    message.to_writer_binary(&mut encoded)?;
    let mut params = Dictionary::new();
    params.insert("data".to_owned(), Value::Data(encoded));
    let mut body = Dictionary::new();
    body.insert("params".to_owned(), Value::Dictionary(params));
    Ok(Value::Dictionary(body))
}

fn allowed_command(video: bool) -> Value {
    let mut params = Dictionary::new();
    params.insert("videoPlaybackAllowed".to_owned(), Value::Boolean(true));
    params.insert(
        "playbackStatus".to_owned(),
        Value::String(if video { "video" } else { "idle" }.to_owned()),
    );
    command("setVideoPlaybackAllowed", params)
}

fn change_screen_command(borrow: bool) -> Value {
    let mut screen = Dictionary::new();
    screen.insert("resourceID".to_owned(), Value::from(SCREEN_RESOURCE));
    screen.insert(
        "transferType".to_owned(),
        Value::from(if borrow {
            TRANSFER_BORROW
        } else {
            TRANSFER_UNBORROW
        }),
    );
    screen.insert("borrowID".to_owned(), Value::String(BORROW_ID.to_owned()));
    if borrow {
        screen.insert(
            "transferPriority".to_owned(),
            Value::from(PRIORITY_USER_INITIATED),
        );
        screen.insert(
            "unborrowConstraint".to_owned(),
            Value::from(PRIORITY_USER_INITIATED),
        );
    }
    let mut params = Dictionary::new();
    params.insert(
        "resources".to_owned(),
        Value::Array(vec![Value::Dictionary(screen)]),
    );
    command("changeModes", params)
}

fn command(name: &str, params: Dictionary) -> Value {
    let mut body = Dictionary::new();
    body.insert("type".to_owned(), Value::String(name.to_owned()));
    body.insert("params".to_owned(), Value::Dictionary(params));
    Value::Dictionary(body)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use prelude_net::{PeerIdentity, SessionPorts, TimingDescriptor};

    use super::*;
    use crate::carplay_video::proxy::tests::{FakePhone, fake_phone, response};

    #[derive(Default)]
    struct Recorded {
        started: Vec<(String, f64, bool)>,
        rates: Vec<f64>,
        refuse: bool,
        failed: bool,
        ended: bool,
    }

    struct FakeFactory(Arc<Mutex<Recorded>>);

    struct FakePlayer(Arc<Mutex<Recorded>>);

    impl PlayerFactory for FakeFactory {
        fn start(
            &self,
            url: &str,
            start_seconds: f64,
            muted: bool,
        ) -> Result<Box<dyn Player>, String> {
            let mut recorded = self.0.lock().map_err(|_| "poisoned".to_owned())?;
            if recorded.refuse {
                return Err("refused".to_owned());
            }
            recorded
                .started
                .push((url.to_owned(), start_seconds, muted));
            Ok(Box::new(FakePlayer(Arc::clone(&self.0))))
        }
    }

    impl Player for FakePlayer {
        fn set_rate(&mut self, rate: f64) {
            if let Ok(mut recorded) = self.0.lock() {
                recorded.rates.push(rate);
            }
        }

        fn set_muted(&mut self, _muted: bool) {}

        fn has_failed(&self) -> bool {
            self.0.lock().is_ok_and(|recorded| recorded.failed)
        }

        fn status(&self) -> PlayerStatus {
            PlayerStatus {
                ready: true,
                playing: true,
                ended: self.0.lock().is_ok_and(|recorded| recorded.ended),
                position: Some(5.0),
                duration: Some(4.0),
                ..PlayerStatus::default()
            }
        }
    }

    fn negotiated(offered: &[&str]) -> ReceiverEvent {
        let port = std::num::NonZeroU16::new(7_000).expect("port");
        ReceiverEvent::SessionNegotiated {
            timing: TimingDescriptor {
                peer_timing_port: None,
                low_power_keepalive: false,
                peer: PeerIdentity {
                    name: None,
                    device_id: None,
                    wifi_mac_address: None,
                    model: None,
                },
                offered_features: offered
                    .iter()
                    .map(|feature| (*feature).to_owned())
                    .collect(),
            },
            ports: SessionPorts {
                timing_port: port,
                event_port: port,
                keep_alive_port: None,
            },
        }
    }

    fn plist_bytes(value: Value) -> Vec<u8> {
        let mut encoded = Vec::new();
        value.to_writer_binary(&mut encoded).expect("plist");
        encoded
    }

    fn command_body(name: &str, params: Dictionary) -> Vec<u8> {
        plist_bytes(command(name, params))
    }

    fn stream_message(entries: &[(&str, Value)]) -> ReceiverEvent {
        let message: Dictionary = entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect();
        ReceiverEvent::StreamMessage {
            stream_id: 2,
            payload: plist_bytes(Value::Dictionary(message)),
        }
    }

    fn proxy_offer(phone: &FakePhone) -> ReceiverEvent {
        let mut proxy = Dictionary::new();
        proxy.insert(
            "proxyUrl".to_owned(),
            Value::String(phone.offer.url.clone()),
        );
        proxy.insert(
            "proxyPort".to_owned(),
            Value::from(u64::from(phone.offer.port)),
        );
        proxy.insert("proxyPsk".to_owned(), Value::Data(phone.offer.psk.clone()));
        proxy.insert(
            "proxyPskIdentity".to_owned(),
            Value::Data(phone.offer.identity.clone()),
        );
        proxy.insert(
            "proxyAuthorization".to_owned(),
            Value::String(phone.offer.authorization.clone()),
        );
        ReceiverEvent::CommandReceived(command_body("setProxyParameters", proxy))
    }

    fn insert(url: &str) -> ReceiverEvent {
        let mut item = Dictionary::new();
        item.insert("Content-Location".to_owned(), Value::String(url.to_owned()));
        stream_message(&[
            ("type", Value::String("insertPlayQueueItem".to_owned())),
            ("item", Value::Dictionary(item)),
        ])
    }

    fn set_rate(rate: f64) -> ReceiverEvent {
        stream_message(&[
            ("type", Value::String("setRate".to_owned())),
            ("rate", Value::Real(rate)),
        ])
    }

    fn session(
        capacity: usize,
    ) -> (
        VideoSession,
        Receiver<EventWorkerCommand>,
        Arc<Mutex<Recorded>>,
    ) {
        let (events, received) = mpsc::sync_channel(capacity);
        let recorded = Arc::new(Mutex::new(Recorded::default()));
        let session = VideoSession::new(
            events,
            Some(Box::new(FakeFactory(Arc::clone(&recorded)))),
            0,
        );
        (session, received, recorded)
    }

    fn names(receiver: &Receiver<EventWorkerCommand>) -> Vec<String> {
        drain(receiver)
            .into_iter()
            .filter_map(|(name, _)| name)
            .collect()
    }

    fn drain(receiver: &Receiver<EventWorkerCommand>) -> Vec<(Option<String>, Option<u64>)> {
        let mut sent = Vec::new();
        while let Ok(EventWorkerCommand::Command { body, stream_id }) = receiver.try_recv() {
            let name = body
                .as_dictionary()
                .and_then(|body| body.get("type"))
                .and_then(Value::as_string)
                .map(str::to_owned);
            sent.push((name, stream_id));
        }
        sent
    }

    #[test]
    fn features_ex_is_little_endian_base64_without_padding() {
        assert_eq!(features_ex(0x0061_5653_aee2), "4q5TVmE");
        assert_eq!(features_ex(0x80), "gA");
        assert_eq!(features_ex(0), "");
    }

    #[test]
    fn video_stays_off_unless_the_phone_offers_it() {
        let (events, received) = mpsc::sync_channel(16);
        let recorded = Arc::new(Mutex::new(Recorded::default()));
        let mut session = VideoSession::new(
            events,
            Some(Box::new(FakeFactory(Arc::clone(&recorded)))),
            0,
        );
        session.handle(&[
            negotiated(&["hevc"]),
            stream_message(&[
                ("type", Value::String("playbackInfo".to_owned())),
                ("kind", Value::String("request".to_owned())),
            ]),
        ]);
        assert!(drain(&received).is_empty());
    }

    #[test]
    fn play_queue_drives_the_player_and_the_screen() {
        let phone = fake_phone(|_, _| response("application/vnd.apple.mpegurl", "#EXTM3U\n"));
        let (events, received) = mpsc::sync_channel(16);
        let recorded = Arc::new(Mutex::new(Recorded::default()));
        let mut session = VideoSession::new(
            events,
            Some(Box::new(FakeFactory(Arc::clone(&recorded)))),
            0,
        );
        let mut item = Dictionary::new();
        item.insert(
            "Content-Location".to_owned(),
            Value::String("http://127.0.0.1:58539/master.m3u8".to_owned()),
        );
        item.insert("Start-Position".to_owned(), Value::Real(3.0));
        session.handle(&[
            negotiated(&["videoPlayback"]),
            proxy_offer(&phone),
            stream_message(&[
                ("type", Value::String("insertPlayQueueItem".to_owned())),
                ("kind", Value::String("request".to_owned())),
                ("messageID", Value::from(1_u64)),
                ("item", Value::Dictionary(item)),
            ]),
            stream_message(&[
                ("type", Value::String("setRate".to_owned())),
                ("rate", Value::Real(1.0)),
            ]),
        ]);
        {
            let recorded = recorded.lock().expect("recorded");
            assert_eq!(recorded.started.len(), 1);
            let (url, start, muted) = &recorded.started[0];
            assert!(url.starts_with("http://127.0.0.1:"));
            assert!(url.ends_with("/~/http/127.0.0.1:58539/master.m3u8"));
            assert_eq!((*start, *muted), (3.0, false));
            assert_eq!(recorded.rates, vec![1.0]);
        }
        assert_eq!(
            drain(&received),
            vec![
                (None, Some(2)),
                (Some("setVideoPlaybackAllowed".to_owned()), None),
                (Some("changeModes".to_owned()), None),
                (None, Some(2)),
            ]
        );
        session.handle(&[stream_message(&[(
            "type",
            Value::String("stop".to_owned()),
        )])]);
        assert_eq!(
            drain(&received),
            vec![(Some("changeModes".to_owned()), None)]
        );
    }

    #[test]
    fn youtube_videos_load_their_playlist_over_the_video_stream() {
        let phone = fake_phone(|_, _| response("text/plain", "never"));
        let (mut session, received, recorded) = session(16);
        session.handle(&[
            negotiated(&["videoPlayback"]),
            proxy_offer(&phone),
            insert("mlhls://localhost/master.m3u8"),
        ]);
        let url = recorded.lock().expect("recorded").started[0].0.clone();
        let (authority, path) = url["http://".len()..].split_once('/').expect("path");
        let mut stream = std::net::TcpStream::connect(authority).expect("gateway");
        std::io::Write::write_all(
            &mut stream,
            format!("GET /{path} HTTP/1.1\r\n\r\n").as_bytes(),
        )
        .expect("request");
        let (request, stream_id) =
            phone_loader::tests::sent_message(&received).expect("playlist request");
        assert_eq!(stream_id, Some(2));
        let answer = phone_loader::tests::answer_to(&request, 200, "#EXTM3U\n#EXTINF:5,\na.ts\n");
        let entries: Vec<(&str, Value)> = answer
            .iter()
            .map(|(key, value)| (key.as_str(), value.clone()))
            .collect();
        session.handle(&[stream_message(&entries)]);
        let mut playlist = String::new();
        std::io::Read::read_to_string(&mut stream, &mut playlist).expect("playlist");
        assert!(playlist.ends_with("#EXTINF:5,\na.ts\n"));
        assert!(names(&received).is_empty());
    }

    const ALLOWED: &str = "setVideoPlaybackAllowed";
    const SCREEN: &str = "changeModes";

    #[test]
    fn an_unsupported_replacement_cannot_resume_the_paused_video() {
        let phone = fake_phone(|_, _| response("application/vnd.apple.mpegurl", "#EXTM3U\n"));
        let (mut session, received, recorded) = session(16);
        session.handle(&[
            negotiated(&["videoPlayback"]),
            proxy_offer(&phone),
            insert("http://127.0.0.1:1/first.m3u8"),
            set_rate(1.0),
            set_rate(0.0),
        ]);
        assert_eq!(names(&received), [ALLOWED, SCREEN]);

        session.handle(&[
            insert("file:///unsupported.mp4"),
            set_rate(1.0),
            stream_message(&[
                ("type", Value::String("seek".to_owned())),
                ("time", Value::Real(30.0)),
            ]),
        ]);
        {
            let recorded = recorded.lock().expect("recorded");
            assert_eq!(recorded.rates, [1.0, 0.0]);
            assert_eq!(recorded.started.len(), 1);
        }
        assert!(session.player.is_none() && session.gateway.is_none() && session.current.is_none());
        assert_eq!(session.queue.rate(), 0.0);
        assert_eq!(session.queue.position(), 0.0);
        assert!(!session.screen_borrowed);
        assert_eq!(names(&received), [ALLOWED, SCREEN]);

        session.handle(&[insert("https://cdn.example/next.m3u8"), set_rate(1.0)]);
        let recorded = recorded.lock().expect("recorded");
        assert_eq!(recorded.started.len(), 2);
        assert!(
            recorded.started[1]
                .0
                .ends_with("/~/https/cdn.example/next.m3u8")
        );
        assert_eq!(recorded.rates, [1.0, 0.0, 1.0]);
        assert_eq!(names(&received), [ALLOWED, SCREEN]);
    }

    #[test]
    fn failed_videos_give_the_screen_back() {
        let phone = fake_phone(|_, _| response("application/vnd.apple.mpegurl", "#EXTM3U\n"));
        let (mut session, received, recorded) = session(16);
        recorded.lock().expect("recorded").refuse = true;
        session.handle(&[
            negotiated(&["videoPlayback"]),
            proxy_offer(&phone),
            ReceiverEvent::CommandReceived(command_body("requestVideoPlayback", Dictionary::new())),
        ]);
        session.screen_wanted = true;
        session.poll();
        assert_eq!(names(&received), [SCREEN]);
        session.handle(&[insert("http://127.0.0.1:1/x.m3u8")]);
        assert_eq!(names(&received), [SCREEN]);
        assert!(!session.screen_borrowed);

        recorded.lock().expect("recorded").refuse = false;
        session.handle(&[insert("http://127.0.0.1:1/x.m3u8"), set_rate(1.0)]);
        assert_eq!(names(&received), [ALLOWED, SCREEN]);
        assert!(session.screen_borrowed);
        recorded.lock().expect("recorded").failed = true;
        session.poll();
        assert_eq!(names(&received), [ALLOWED, SCREEN]);
        assert!(!session.screen_borrowed && session.player.is_none() && session.current.is_none());
        session.poll();
        assert!(names(&received).is_empty());
    }

    #[test]
    fn the_end_of_a_video_is_announced_and_starts_the_queued_one() {
        let phone = fake_phone(|_, _| response("application/vnd.apple.mpegurl", "#EXTM3U\n"));
        let (mut session, received, recorded) = session(32);
        let queued = |uuid: &str, after: Option<&str>| {
            let reference = |uuid: &str| {
                let mut item = Dictionary::new();
                item.insert("uuid".to_owned(), Value::String(uuid.to_owned()));
                item
            };
            let mut item = reference(uuid);
            item.insert(
                "Content-Location".to_owned(),
                Value::String(format!("http://127.0.0.1:1/{uuid}.m3u8")),
            );
            let mut entries = vec![
                ("type", Value::String("insertPlayQueueItem".to_owned())),
                ("item", Value::Dictionary(item)),
            ];
            if let Some(after) = after {
                entries.push(("itemAfter", Value::Dictionary(reference(after))));
            }
            stream_message(&entries)
        };
        let reported = |received: &Receiver<EventWorkerCommand>| {
            let mut names = Vec::new();
            while let Ok(EventWorkerCommand::Command { body, .. }) = received.try_recv() {
                let name = body
                    .as_dictionary()
                    .and_then(|body| body.get("params")?.as_dictionary()?.get("data")?.as_data())
                    .and_then(|data| Value::from_reader(Cursor::new(data.to_vec())).ok())
                    .and_then(|message| {
                        Some(
                            message
                                .as_dictionary()?
                                .get("name")?
                                .as_string()?
                                .to_owned(),
                        )
                    });
                names.extend(name);
            }
            names
        };
        session.handle(&[
            negotiated(&["videoPlayback"]),
            proxy_offer(&phone),
            queued("a", None),
            set_rate(1.0),
            queued("b", Some("a")),
        ]);
        assert_eq!(reported(&received), ["playing"]);
        assert_eq!(recorded.lock().expect("recorded").started.len(), 1);

        recorded.lock().expect("recorded").ended = true;
        session.poll();
        assert_eq!(
            reported(&received),
            ["itemPlayedToEnd", "currentItemChanged"]
        );
        recorded.lock().expect("recorded").ended = false;
        session.poll();
        assert_eq!(reported(&received), ["playing"]);
        assert!(
            recorded.lock().expect("recorded").started[1]
                .0
                .ends_with("/b.m3u8")
        );
        assert!(session.screen_borrowed);

        recorded.lock().expect("recorded").ended = true;
        session.poll();
        session.poll();
        assert_eq!(reported(&received), ["itemPlayedToEnd", "stopped"]);
        assert!(session.player.is_some(), "the last picture stays up");
    }

    #[test]
    fn a_busy_event_channel_delays_screen_changes() {
        let phone = fake_phone(|_, _| response("application/vnd.apple.mpegurl", "#EXTM3U\n"));
        let (mut session, received, _) = session(1);
        session.handle(&[
            negotiated(&["videoPlayback"]),
            proxy_offer(&phone),
            insert("http://127.0.0.1:1/x.m3u8"),
            set_rate(1.0),
        ]);
        assert_eq!(names(&received), [ALLOWED]);
        assert!(!session.screen_borrowed);
        session.poll();
        assert_eq!(names(&received), [SCREEN]);
        session.poll();
        assert!(names(&received).is_empty());

        session.queue_event(Value::Boolean(true), None);
        session.stop(true);
        assert!(session.screen_borrowed, "the release is still owed");
        drain(&received);
        session.poll();
        assert_eq!(names(&received), [SCREEN]);

        session.screen_wanted = true;
        session.queue_event(Value::Boolean(true), None);
        session.poll();
        session.stop(false);
        drain(&received);
        session.poll();
        assert!(names(&received).is_empty(), "a closed session stays quiet");
    }

    #[test]
    fn a_seek_reopens_the_same_video_at_the_new_time() {
        let phone = fake_phone(|_, _| response("application/vnd.apple.mpegurl", "#EXTM3U\n"));
        let (mut session, _received, recorded) = session(16);
        session.handle(&[
            negotiated(&["videoPlayback"]),
            proxy_offer(&phone),
            insert("http://127.0.0.1:1/x.mp4"),
            set_rate(1.0),
            stream_message(&[
                ("type", Value::String("seek".to_owned())),
                ("time", Value::Real(60.0)),
            ]),
        ]);
        let recorded = recorded.lock().expect("recorded");
        let starts: Vec<f64> = recorded
            .started
            .iter()
            .map(|(_, start, _)| *start)
            .collect();
        assert_eq!(starts, [0.0, 60.0]);
        assert_eq!(recorded.rates, [1.0, 1.0]);
    }

    #[test]
    fn trimmed_videos_report_the_full_timeline() {
        let playlist =
            "#EXTM3U\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n#EXT-X-ENDLIST\n";
        let phone = fake_phone(move |_, _| response("application/vnd.apple.mpegurl", playlist));
        let (mut session, received, recorded) = session(16);
        session.handle(&[
            negotiated(&["videoPlayback"]),
            proxy_offer(&phone),
            insert("http://127.0.0.1:1/x.m3u8"),
            stream_message(&[
                ("type", Value::String("seek".to_owned())),
                ("time", Value::Real(9.0)),
            ]),
        ]);
        let url = recorded.lock().expect("recorded").started[1].0.clone();
        let (authority, path) = url["http://".len()..].split_once('/').expect("path");
        let mut stream = std::net::TcpStream::connect(authority).expect("gateway");
        std::io::Write::write_all(
            &mut stream,
            format!("GET /{path} HTTP/1.1\r\n\r\n").as_bytes(),
        )
        .expect("request");
        std::io::Read::read_to_end(&mut stream, &mut Vec::new()).expect("playlist");
        drain(&received);
        session.handle(&[stream_message(&[
            ("type", Value::String("playbackInfo".to_owned())),
            ("kind", Value::String("request".to_owned())),
        ])]);
        let Ok(EventWorkerCommand::Command { body, .. }) = received.try_recv() else {
            panic!("a reply was sent");
        };
        let reply = body
            .as_dictionary()
            .and_then(|body| body.get("params")?.as_dictionary()?.get("data")?.as_data())
            .and_then(|data| Value::from_reader(Cursor::new(data.to_vec())).ok())
            .expect("reply");
        let info = reply
            .as_dictionary()
            .and_then(|reply| reply.get("info")?.as_dictionary())
            .expect("info");
        let seconds = |key: &str| {
            info.get(key)?
                .as_dictionary()?
                .get("value")?
                .as_unsigned_integer()
        };
        assert_eq!(seconds("position"), Some(13_000));
        assert_eq!(seconds("duration"), Some(12_000));
    }
}
