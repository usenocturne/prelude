use std::time::Instant;

use plist::{Dictionary, Value};

use super::playlist::Remote;

const UNKNOWN_DURATION_SECONDS: f64 = 4.0 * 3600.0;
const MAXIMUM_MEDIA_SECONDS: f64 = 1e9;
const NS_URL_ERROR_UNSUPPORTED_URL: i64 = -1002;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct PlayerStatus {
    pub(crate) ready: bool,
    pub(crate) playing: bool,
    pub(crate) ended: bool,
    pub(crate) failed: bool,
    pub(crate) position: Option<f64>,
    pub(crate) duration: Option<f64>,
    pub(crate) buffered_percent: Option<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum QueueAction {
    Load {
        url: String,
        start_seconds: f64,
        muted: bool,
    },
    RejectItem,
    SetRate(f64),
    Seek(f64),
    SetMuted(bool),
    Stop,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Handled {
    pub(crate) reply: Option<Value>,
    pub(crate) action: Option<QueueAction>,
    pub(crate) started: bool,
}

#[derive(Debug, Default)]
pub(crate) struct PlayQueue {
    item: Option<QueueItem>,
}

#[derive(Debug)]
struct QueueItem {
    uuid: Option<String>,
    start_seconds: f64,
    rate: f64,
    since: Instant,
}

impl QueueItem {
    fn position(&self) -> f64 {
        (self.start_seconds + self.since.elapsed().as_secs_f64() * self.rate)
            .min(UNKNOWN_DURATION_SECONDS)
    }
}

impl PlayQueue {
    pub(crate) fn rate(&self) -> f64 {
        self.item.as_ref().map_or(0.0, |item| item.rate)
    }

    pub(crate) fn position(&self) -> f64 {
        self.item.as_ref().map_or(0.0, QueueItem::position)
    }

    pub(crate) fn handle(&mut self, message: &Dictionary, status: &PlayerStatus) -> Handled {
        let mut handled = Handled::default();
        match string(message, "type") {
            Some("insertPlayQueueItem") => {
                handled.action = Some(self.replace_item(message));
            }
            Some("setRate") => {
                if let Some(item) = &mut self.item {
                    let playing = seconds(message.get("rate")).is_some_and(|rate| rate > 0.0);
                    item.start_seconds = item.position();
                    handled.started = playing && item.rate == 0.0;
                    item.rate = if playing { 1.0 } else { 0.0 };
                    item.since = Instant::now();
                    handled.action = Some(QueueAction::SetRate(item.rate));
                }
            }
            Some("seek") => {
                if let Some(item) = &mut self.item
                    && let Some(to) = seconds(message.get("time"))
                {
                    item.start_seconds = to.max(0.0);
                    item.since = Instant::now();
                    handled.action = Some(QueueAction::Seek(item.start_seconds));
                }
            }
            Some("stop") => {
                *self = Self::default();
                handled.action = Some(QueueAction::Stop);
            }
            Some("setProperty") if string(message, "property") == Some("muted") => {
                handled.action = message
                    .get("value")
                    .and_then(Value::as_boolean)
                    .map(QueueAction::SetMuted);
            }
            _ => {}
        }
        if string(message, "kind") == Some("request") {
            handled.reply = Some(self.reply(message, status, handled.action.as_ref()));
        }
        handled
    }

    fn replace_item(&mut self, message: &Dictionary) -> QueueAction {
        let item = message.get("item").and_then(Value::as_dictionary);
        let url = item
            .and_then(|item| string(item, "Content-Location"))
            .filter(|url| Remote::parse(url).is_some());
        let (Some(item), Some(url)) = (item, url) else {
            tracing::warn!("the iPhone queued a video without a usable location");
            self.item = None;
            return QueueAction::RejectItem;
        };
        let start_seconds = seconds(item.get("Start-Position")).unwrap_or(0.0).max(0.0);
        self.item = Some(QueueItem {
            uuid: string(item, "uuid").map(str::to_owned),
            start_seconds,
            rate: 0.0,
            since: Instant::now(),
        });
        QueueAction::Load {
            url: url.to_owned(),
            start_seconds,
            muted: item
                .get("muted")
                .and_then(Value::as_boolean)
                .unwrap_or(false),
        }
    }

    fn reply(
        &self,
        message: &Dictionary,
        status: &PlayerStatus,
        action: Option<&QueueAction>,
    ) -> Value {
        let mut reply = Dictionary::new();
        reply.insert("kind".to_owned(), Value::String("response".to_owned()));
        for key in ["type", "controlMessage", "property", "messageID"] {
            if let Some(value) = message.get(key) {
                reply.insert(key.to_owned(), value.clone());
            }
        }
        if matches!(action, Some(QueueAction::RejectItem)) {
            let mut error = Dictionary::new();
            error.insert(
                "domain".to_owned(),
                Value::String("NSURLErrorDomain".to_owned()),
            );
            error.insert("code".to_owned(), Value::from(NS_URL_ERROR_UNSUPPORTED_URL));
            reply.insert("error".to_owned(), Value::Dictionary(error));
        } else if string(message, "type") == Some("playbackInfo") {
            reply.insert("value".to_owned(), self.playback_info(status));
        }
        Value::Dictionary(reply)
    }

    fn playback_info(&self, status: &PlayerStatus) -> Value {
        let duration = status
            .duration
            .filter(|duration| *duration > 0.0)
            .unwrap_or(UNKNOWN_DURATION_SECONDS);
        let position = if status.ended {
            duration
        } else {
            status.position.unwrap_or_else(|| self.position())
        };
        let ready = status.ready && !status.failed;
        let running = status.playing && !status.ended && !status.failed;
        let (empty, full) = match status.buffered_percent {
            Some(percent) => (percent == 0, percent >= 100),
            None => (!ready, ready),
        };
        let range = || {
            let mut range = Dictionary::new();
            range.insert("start".to_owned(), Value::Real(0.0));
            range.insert("duration".to_owned(), Value::Real(duration));
            Value::Array(vec![Value::Dictionary(range)])
        };
        let mut info = Dictionary::new();
        info.insert("duration".to_owned(), Value::Real(duration));
        info.insert("position".to_owned(), Value::Real(position));
        info.insert(
            "rate".to_owned(),
            Value::Real(if running { self.rate() } else { 0.0 }),
        );
        info.insert("readyToPlay".to_owned(), Value::Boolean(ready));
        info.insert("playbackBufferEmpty".to_owned(), Value::Boolean(empty));
        info.insert("playbackBufferFull".to_owned(), Value::Boolean(full));
        info.insert(
            "playbackLikelyToKeepUp".to_owned(),
            Value::Boolean(ready && !empty),
        );
        info.insert("loadedTimeRanges".to_owned(), range());
        info.insert("seekableTimeRanges".to_owned(), range());
        if let Some(uuid) = self.item.as_ref().and_then(|item| item.uuid.as_ref()) {
            info.insert("uuid".to_owned(), Value::String(uuid.clone()));
        }
        Value::Dictionary(info)
    }
}

pub(crate) fn describe(message: &Dictionary) -> String {
    let mut parts = Vec::new();
    for key in ["type", "kind", "property"] {
        if let Some(value) = string(message, key) {
            parts.push(format!("{key}={value}"));
        }
    }
    if let Some(rate) = seconds(message.get("rate")) {
        parts.push(format!("rate={rate}"));
    }
    if let Some(time) = seconds(message.get("time")) {
        parts.push(format!("time={time:.3}"));
    }
    if parts.is_empty() {
        "untyped".to_owned()
    } else {
        parts.join(" ")
    }
}

fn string<'a>(dictionary: &'a Dictionary, key: &str) -> Option<&'a str> {
    dictionary.get(key).and_then(Value::as_string)
}

fn seconds(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let seconds = match value {
        Value::Real(seconds) => *seconds,
        Value::Integer(integer) => integer
            .as_signed()
            .map(|seconds| seconds as f64)
            .or_else(|| integer.as_unsigned().map(|seconds| seconds as f64))?,
        Value::Dictionary(time) => {
            let value = time.get("value").and_then(number)?;
            let timescale = time
                .get("timescale")
                .and_then(number)
                .filter(|scale| *scale > 0.0)?;
            value / timescale
        }
        _ => return None,
    };
    (seconds.abs() <= MAXIMUM_MEDIA_SECONDS).then_some(seconds)
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_real()
        .or_else(|| value.as_signed_integer().map(|number| number as f64))
        .or_else(|| value.as_unsigned_integer().map(|number| number as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(entries: &[(&str, Value)]) -> Dictionary {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect()
    }

    fn item(url: &str, start: Value) -> Value {
        Value::Dictionary(message(&[
            ("Content-Location", Value::String(url.to_owned())),
            ("uuid", Value::String("item-1".to_owned())),
            ("Start-Position", start),
        ]))
    }

    fn loaded_queue() -> PlayQueue {
        let mut queue = PlayQueue::default();
        queue.handle(
            &message(&[
                ("type", Value::String("insertPlayQueueItem".to_owned())),
                ("item", item("http://x/y.m3u8", Value::Real(5.0))),
            ]),
            &PlayerStatus::default(),
        );
        queue
    }

    #[test]
    fn insert_loads_the_item_and_answers_the_request() {
        let mut queue = PlayQueue::default();
        let handled = queue.handle(
            &message(&[
                ("type", Value::String("insertPlayQueueItem".to_owned())),
                ("kind", Value::String("request".to_owned())),
                ("messageID", Value::from(7_u64)),
                (
                    "item",
                    item("http://127.0.0.1:5000/master.m3u8", Value::Real(12.5)),
                ),
            ]),
            &PlayerStatus::default(),
        );
        assert_eq!(
            handled.action,
            Some(QueueAction::Load {
                url: "http://127.0.0.1:5000/master.m3u8".to_owned(),
                start_seconds: 12.5,
                muted: false,
            })
        );
        let reply = handled.reply.expect("reply");
        let reply = reply.as_dictionary().expect("dictionary");
        assert_eq!(
            reply.get("kind"),
            Some(&Value::String("response".to_owned()))
        );
        assert_eq!(reply.get("messageID"), Some(&Value::from(7_u64)));
        assert!(!reply.contains_key("value"));
        assert!(!reply.contains_key("error"));
    }

    #[test]
    fn rate_change_reports_the_start_of_playback_once() {
        let mut queue = loaded_queue();
        let play = message(&[
            ("type", Value::String("setRate".to_owned())),
            ("rate", Value::Real(1.0)),
        ]);
        let first = queue.handle(&play, &PlayerStatus::default());
        assert!(first.started);
        assert_eq!(first.action, Some(QueueAction::SetRate(1.0)));
        assert!(!queue.handle(&play, &PlayerStatus::default()).started);
        assert_eq!(queue.rate(), 1.0);
    }

    #[test]
    fn playback_info_reflects_the_player() {
        let mut queue = loaded_queue();
        queue.handle(
            &message(&[
                ("type", Value::String("setRate".to_owned())),
                ("rate", Value::Real(1.0)),
            ]),
            &PlayerStatus::default(),
        );
        let status = PlayerStatus {
            ready: true,
            playing: true,
            position: Some(30.0),
            duration: Some(600.0),
            buffered_percent: Some(100),
            ..PlayerStatus::default()
        };
        let reply = queue
            .handle(
                &message(&[
                    ("type", Value::String("playbackInfo".to_owned())),
                    ("kind", Value::String("request".to_owned())),
                    ("messageID", Value::from(3_u64)),
                ]),
                &status,
            )
            .reply
            .expect("reply");
        let info = reply
            .as_dictionary()
            .and_then(|reply| reply.get("value"))
            .and_then(Value::as_dictionary)
            .expect("info");
        assert_eq!(info.get("position"), Some(&Value::Real(30.0)));
        assert_eq!(info.get("duration"), Some(&Value::Real(600.0)));
        assert_eq!(info.get("rate"), Some(&Value::Real(1.0)));
        assert_eq!(info.get("readyToPlay"), Some(&Value::Boolean(true)));
        assert_eq!(info.get("playbackBufferFull"), Some(&Value::Boolean(true)));
        assert_eq!(info.get("uuid"), Some(&Value::String("item-1".to_owned())));
    }

    #[test]
    fn media_times_decode_from_seconds_and_cmtime() {
        let mut cm = Dictionary::new();
        cm.insert("value".to_owned(), Value::from(90_000_u64));
        cm.insert("timescale".to_owned(), Value::from(600_u64));
        assert_eq!(seconds(Some(&Value::Dictionary(cm))), Some(150.0));
        assert_eq!(seconds(Some(&Value::Real(2.5))), Some(2.5));
        assert_eq!(seconds(Some(&Value::String("x".to_owned()))), None);
    }

    #[test]
    fn stop_resets_the_queue() {
        let mut queue = loaded_queue();
        queue.handle(
            &message(&[
                ("type", Value::String("setRate".to_owned())),
                ("rate", Value::Real(1.0)),
            ]),
            &PlayerStatus::default(),
        );
        let handled = queue.handle(
            &message(&[("type", Value::String("stop".to_owned()))]),
            &PlayerStatus::default(),
        );
        assert_eq!(handled.action, Some(QueueAction::Stop));
        assert_eq!(queue.rate(), 0.0);
    }

    #[test]
    fn unsupported_rates_are_reported_as_the_rate_that_plays() {
        let mut queue = loaded_queue();
        let mut set = |rate: f64| {
            queue
                .handle(
                    &message(&[
                        ("type", Value::String("setRate".to_owned())),
                        ("rate", Value::Real(rate)),
                    ]),
                    &PlayerStatus::default(),
                )
                .action
        };
        for (requested, played) in [(2.0, 1.0), (0.0, 0.0), (0.5, 1.0), (-1.0, 0.0)] {
            assert_eq!(set(requested), Some(QueueAction::SetRate(played)));
        }
    }

    #[test]
    fn unusable_replacements_clear_the_queue_and_report_an_error() {
        let without_location =
            Value::Dictionary(message(&[("uuid", Value::String("item-2".to_owned()))]));
        for unusable in [without_location, item("file:///x", Value::Real(1.0))] {
            let mut queue = loaded_queue();
            let handled = queue.handle(
                &message(&[
                    ("type", Value::String("insertPlayQueueItem".to_owned())),
                    ("kind", Value::String("request".to_owned())),
                    ("messageID", Value::from(9_u64)),
                    ("item", unusable),
                ]),
                &PlayerStatus::default(),
            );
            assert_eq!(handled.action, Some(QueueAction::RejectItem));
            let reply = handled.reply.expect("reply");
            let reply = reply.as_dictionary().expect("dictionary");
            assert_eq!(reply.get("messageID"), Some(&Value::from(9_u64)));
            let error = reply
                .get("error")
                .and_then(Value::as_dictionary)
                .expect("error");
            assert_eq!(error.get("code"), Some(&Value::from(-1002_i64)));
            assert!(queue.item.is_none());
            assert_eq!(queue.position(), 0.0);
        }
    }

    #[test]
    fn invalid_seek_times_leave_the_current_item_alone() {
        let mut queue = loaded_queue();
        let mut seek = |time: f64| {
            queue
                .handle(
                    &message(&[
                        ("type", Value::String("seek".to_owned())),
                        ("time", Value::Real(time)),
                    ]),
                    &PlayerStatus::default(),
                )
                .action
        };
        assert_eq!(seek(f64::NAN), None);
        assert_eq!(seek(f64::INFINITY), None);
        assert_eq!(seek(1e30), None);
        assert_eq!(seek(-3.0), Some(QueueAction::Seek(0.0)));
        assert_eq!(seek(60.0), Some(QueueAction::Seek(60.0)));
    }
}
