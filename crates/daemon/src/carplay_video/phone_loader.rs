use std::{
    collections::BTreeMap,
    io,
    sync::{
        Mutex, MutexGuard, PoisonError,
        mpsc::{self, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

use plist::{Dictionary, Value};

use super::play_queue::field_names;
use crate::airplay_runtime::EventWorkerCommand;

const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
const BUSY_RETRY: Duration = Duration::from_millis(20);
const MESSAGE_TYPE: &str = "unhandledURL";
const USER_AGENT: &str =
    "AppleCoreMedia/1.0.0.1015.8.1 (Apple TV; U; CPU OS 12_0 like Mac OS X; en_us)";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Loaded {
    Body(Vec<u8>),
    Redirect(String),
}

#[derive(Debug, Default)]
struct Requests {
    stream_id: Option<u64>,
    last_id: u64,
    pending: BTreeMap<u64, SyncSender<Result<Loaded, String>>>,
}

#[derive(Debug)]
pub(crate) struct PhoneLoader {
    events: SyncSender<EventWorkerCommand>,
    requests: Mutex<Requests>,
}

impl PhoneLoader {
    pub(crate) fn new(events: SyncSender<EventWorkerCommand>) -> Self {
        Self {
            events,
            requests: Mutex::default(),
        }
    }

    pub(crate) fn use_stream(&self, stream_id: u64) {
        self.requests().stream_id = Some(stream_id);
    }

    pub(crate) fn cancel(&self) {
        self.requests().pending.clear();
    }

    pub(crate) fn is_answer(message: &Dictionary) -> bool {
        message.get("type").and_then(Value::as_string) == Some(MESSAGE_TYPE)
            && message.get("kind").and_then(Value::as_string) != Some("request")
    }

    pub(crate) fn answer(&self, message: &Dictionary) {
        let response = message.get("response").and_then(Value::as_dictionary);
        let id = response
            .and_then(|response| response.get("FCUP_Response_RequestID"))
            .or_else(|| message.get("messageID"))
            .and_then(Value::as_unsigned_integer);
        let waiting = id.and_then(|id| self.requests().pending.remove(&id));
        let Some(waiting) = waiting else {
            tracing::warn!(
                ?id,
                fields = ?field_names(message),
                "the iPhone answered a video request that is not waiting"
            );
            return;
        };
        let _ = waiting.try_send(decode(message, response));
    }

    pub(crate) fn fetch(&self, url: &str) -> io::Result<Loaded> {
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        let (sender, answer) = mpsc::sync_channel(1);
        let (id, stream_id) = {
            let mut requests = self.requests();
            let stream_id = requests
                .stream_id
                .ok_or_else(|| io::Error::other("the iPhone opened no video stream"))?;
            requests.last_id += 1;
            let id = requests.last_id;
            requests.pending.insert(id, sender);
            (id, stream_id)
        };
        let loaded = self
            .send(&request(url, id), stream_id, deadline)
            .and_then(|()| {
                match answer.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(loaded) => loaded.map_err(io::Error::other),
                    Err(RecvTimeoutError::Timeout) => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the iPhone did not answer a video request",
                    )),
                    Err(RecvTimeoutError::Disconnected) => {
                        Err(io::Error::other("the video request was cancelled"))
                    }
                }
            });
        self.requests().pending.remove(&id);
        loaded
    }

    fn send(&self, message: &Value, stream_id: u64, deadline: Instant) -> io::Result<()> {
        let mut command = EventWorkerCommand::Command {
            body: super::stream_body(message).map_err(io::Error::other)?,
            stream_id: Some(stream_id),
        };
        loop {
            command = match self.events.try_send(command) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(command)) if Instant::now() < deadline => command,
                Err(TrySendError::Full(_)) => {
                    return Err(io::Error::other("the CarPlay event channel is busy"));
                }
                Err(TrySendError::Disconnected(_)) => {
                    return Err(io::Error::other("the CarPlay event channel closed"));
                }
            };
            thread::sleep(BUSY_RETRY);
        }
    }

    fn requests(&self) -> MutexGuard<'_, Requests> {
        self.requests.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn request(url: &str, id: u64) -> Value {
    let mut headers = Dictionary::new();
    headers.insert(
        "User-Agent".to_owned(),
        Value::String(USER_AGENT.to_owned()),
    );
    let mut request = Dictionary::new();
    request.insert(
        "FCUP_Response_Headers".to_owned(),
        Value::Dictionary(headers),
    );
    request.insert(
        "FCUP_Response_IsContentKeyRequest".to_owned(),
        Value::Boolean(false),
    );
    request.insert("FCUP_Response_RequestID".to_owned(), Value::from(id));
    request.insert(
        "FCUP_Response_URL".to_owned(),
        Value::String(url.to_owned()),
    );
    let mut message = Dictionary::new();
    message.insert("type".to_owned(), Value::String(MESSAGE_TYPE.to_owned()));
    message.insert("kind".to_owned(), Value::String("request".to_owned()));
    message.insert("messageID".to_owned(), Value::from(id));
    message.insert("request".to_owned(), Value::Dictionary(request));
    Value::Dictionary(message)
}

fn decode(message: &Dictionary, response: Option<&Dictionary>) -> Result<Loaded, String> {
    let Some(response) = response else {
        return Err(format!(
            "the iPhone's video answer has no response, fields={:?}",
            field_names(message)
        ));
    };
    let status = response
        .get("FCUP_Response_StatusCode")
        .and_then(Value::as_signed_integer);
    if status.is_some_and(|status| (300..400).contains(&status)) {
        let location = response
            .get("FCUP_Response_Headers")
            .and_then(Value::as_dictionary)
            .and_then(|headers| {
                headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("location"))
            })
            .and_then(|(_, location)| location.as_string());
        if let Some(location) = location {
            return Ok(Loaded::Redirect(location.to_owned()));
        }
    }
    match response.get("FCUP_Response_Data").and_then(Value::as_data) {
        Some(body)
            if !body.is_empty()
                && status.is_none_or(|status| status == 0 || (200..300).contains(&status)) =>
        {
            Ok(Loaded::Body(body.to_vec()))
        }
        _ => Err(format!(
            "the iPhone refused a video request, status={status:?} fields={:?}",
            field_names(response)
        )),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        io::Cursor,
        sync::{Arc, mpsc::Receiver},
    };

    use super::*;

    pub(crate) fn sent_message(
        received: &Receiver<EventWorkerCommand>,
    ) -> Option<(Dictionary, Option<u64>)> {
        loop {
            let Ok(EventWorkerCommand::Command { body, stream_id }) =
                received.recv_timeout(Duration::from_secs(5))
            else {
                return None;
            };
            let data = body
                .as_dictionary()?
                .get("params")?
                .as_dictionary()?
                .get("data")?
                .as_data()?
                .to_vec();
            let message = Value::from_reader(Cursor::new(data))
                .ok()?
                .into_dictionary()?;
            if message.contains_key("request") {
                return Some((message, stream_id));
            }
        }
    }

    pub(crate) fn answer_to(message: &Dictionary, status: i64, body: &str) -> Dictionary {
        let request = message["request"].as_dictionary().expect("request");
        let mut response = Dictionary::new();
        response.insert(
            "FCUP_Response_RequestID".to_owned(),
            request["FCUP_Response_RequestID"].clone(),
        );
        response.insert("FCUP_Response_StatusCode".to_owned(), Value::from(status));
        response.insert(
            "FCUP_Response_Data".to_owned(),
            Value::Data(body.as_bytes().to_vec()),
        );
        let mut answer = Dictionary::new();
        answer.insert("type".to_owned(), Value::String(MESSAGE_TYPE.to_owned()));
        answer.insert("kind".to_owned(), Value::String("response".to_owned()));
        answer.insert("response".to_owned(), Value::Dictionary(response));
        answer
    }

    fn start(
        url: &'static str,
    ) -> (
        Arc<PhoneLoader>,
        Receiver<EventWorkerCommand>,
        thread::JoinHandle<io::Result<Loaded>>,
    ) {
        let (events, received) = mpsc::sync_channel(4);
        let loader = Arc::new(PhoneLoader::new(events));
        loader.use_stream(3);
        let fetching = Arc::clone(&loader);
        let worker = thread::spawn(move || fetching.fetch(url));
        (loader, received, worker)
    }

    #[test]
    fn the_phone_is_asked_for_the_address_and_its_answer_is_returned() {
        let (loader, received, worker) = start("mlhls://localhost/master.m3u8");
        let (message, stream_id) = sent_message(&received).expect("request");
        assert_eq!(stream_id, Some(3));
        assert_eq!(message["type"].as_string(), Some("unhandledURL"));
        assert_eq!(message["kind"].as_string(), Some("request"));
        let request = message["request"].as_dictionary().expect("request");
        assert_eq!(
            request["FCUP_Response_URL"].as_string(),
            Some("mlhls://localhost/master.m3u8")
        );
        let mut answer = answer_to(&message, 200, "#EXTM3U\n");
        assert!(PhoneLoader::is_answer(&answer));
        assert!(!PhoneLoader::is_answer(&message));
        loader.answer(&answer);
        assert_eq!(
            worker.join().expect("worker").expect("loaded"),
            Loaded::Body(b"#EXTM3U\n".to_vec())
        );
        answer.remove("response");
        loader.answer(&answer);
        assert!(loader.requests().pending.is_empty());
    }

    #[test]
    fn playlists_supplied_by_an_app_carry_no_http_status() {
        let (loader, received, worker) = start("mlhls://localhost/master.m3u8");
        let (message, _) = sent_message(&received).expect("request");
        loader.answer(&answer_to(&message, 0, "#EXTM3U\n"));
        assert_eq!(
            worker.join().expect("worker").expect("loaded"),
            Loaded::Body(b"#EXTM3U\n".to_vec())
        );

        let (loader, received, worker) = start("mlhls://localhost/empty");
        let (message, _) = sent_message(&received).expect("request");
        loader.answer(&answer_to(&message, 0, ""));
        assert!(worker.join().expect("worker").is_err());
    }

    #[test]
    fn refusals_redirects_and_cancellation_end_the_wait() {
        let (loader, received, worker) = start("mlhls://localhost/a");
        let (message, _) = sent_message(&received).expect("request");
        loader.answer(&answer_to(&message, 404, "no"));
        let error = worker.join().expect("worker").expect_err("refused");
        assert!(error.to_string().contains("404"));

        let (loader, received, worker) = start("mlhls://localhost/b");
        let (message, _) = sent_message(&received).expect("request");
        let mut answer = answer_to(&message, 302, "");
        let mut headers = Dictionary::new();
        headers.insert(
            "Location".to_owned(),
            Value::String("https://cdn/x".to_owned()),
        );
        answer
            .get_mut("response")
            .and_then(Value::as_dictionary_mut)
            .expect("response")
            .insert(
                "FCUP_Response_Headers".to_owned(),
                Value::Dictionary(headers),
            );
        loader.answer(&answer);
        assert_eq!(
            worker.join().expect("worker").expect("redirect"),
            Loaded::Redirect("https://cdn/x".to_owned())
        );

        let (loader, received, worker) = start("mlhls://localhost/c");
        sent_message(&received).expect("request");
        loader.cancel();
        assert!(worker.join().expect("worker").is_err());
    }
}
