#![cfg_attr(
    not(all(target_os = "linux", feature = "linux-media")),
    allow(dead_code)
)]

use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use prelude_android_auto_protocol::{PhoneIdentity, SessionState, VideoCodec};
use prelude_media::WireVideoCodec;

const H264_PHONES_FILE: &str = "android-auto-h264-phones";
const MAX_REMEMBERED_PHONES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodecChoiceReason {
    DecoderAvailable,
    DecoderMissing,
    FailedBefore,
    SetupInterrupted,
}

impl CodecChoiceReason {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::DecoderAvailable => "hardware HEVC decoder is available",
            Self::DecoderMissing => "hardware HEVC decoder is not available",
            Self::FailedBefore => "an earlier HEVC session with this phone failed",
            Self::SetupInterrupted => "this phone disconnected during HEVC setup",
        }
    }
}

pub(crate) fn phone_key(phone: &PhoneIdentity) -> String {
    if let Some(instance_id) = phone.instance_id.as_deref() {
        return format!("instance:{instance_id}");
    }
    let model = [phone.device_brand.as_deref(), phone.device_name.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    if model.is_empty() {
        "unidentified".to_owned()
    } else {
        format!("model:{model}")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct VideoCodecPolicy {
    phones: PathBuf,
    interrupted: Arc<Mutex<VecDeque<String>>>,
}

impl VideoCodecPolicy {
    pub(crate) fn new(state_dir: &Path) -> Self {
        Self {
            phones: state_dir.join(H264_PHONES_FILE),
            interrupted: Arc::default(),
        }
    }

    fn remembered(&self) -> Vec<(String, String)> {
        fs::read_to_string(&self.phones)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let (key, reason) = line.split_once('\t').unwrap_or((line, ""));
                (!key.is_empty()).then(|| (key.to_owned(), reason.to_owned()))
            })
            .collect()
    }

    pub(crate) fn choose(
        &self,
        phone_key: &str,
        hevc_decoder: bool,
    ) -> (VideoCodec, CodecChoiceReason) {
        if !hevc_decoder {
            (VideoCodec::H264, CodecChoiceReason::DecoderMissing)
        } else if self.remembered().iter().any(|(key, _)| key == phone_key) {
            (VideoCodec::H264, CodecChoiceReason::FailedBefore)
        } else if self
            .interrupted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|key| key == phone_key)
        {
            (VideoCodec::H264, CodecChoiceReason::SetupInterrupted)
        } else {
            (VideoCodec::H265, CodecChoiceReason::DecoderAvailable)
        }
    }

    // Some phones stop responding to the offer or accept it but never send video.
    // A transport failure alone only justifies a temporary retry with H.264.
    pub(crate) fn record_interruption(
        &self,
        phone_key: &str,
        stage: SessionState,
        lost_before_first_frame: bool,
    ) {
        if stage != SessionState::ChannelSetup
            && !(stage == SessionState::Running && lost_before_first_frame)
        {
            return;
        }
        let mut interrupted = self
            .interrupted
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        interrupted.retain(|key| key != phone_key);
        interrupted.push_back(phone_key.to_owned());
        if interrupted.len() > MAX_REMEMBERED_PHONES {
            interrupted.pop_front();
        }
    }

    pub(crate) fn record_hevc_failure(&self, phone_key: &str, reason: &str) {
        tracing::info!(
            phone = phone_key,
            reason,
            path = %self.phones.display(),
            "Android Auto HEVC session failed; advertising H.264 to this phone from now on"
        );
        let mut phones = self.remembered();
        phones.retain(|(key, _)| key != phone_key);
        phones.push((
            phone_key.to_owned(),
            reason.replace(['\t', '\n', '\r'], " "),
        ));
        let excess = phones.len().saturating_sub(MAX_REMEMBERED_PHONES);
        phones.drain(..excess);
        let contents = phones
            .iter()
            .map(|(key, reason)| format!("{key}\t{reason}\n"))
            .collect::<String>();
        let staged = self.phones.with_extension("new");
        let remembered = self
            .phones
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&staged, contents))
            .and_then(|()| fs::rename(&staged, &self.phones));
        if let Err(error) = remembered {
            tracing::warn!(
                %error,
                path = %self.phones.display(),
                "remembering that Android Auto HEVC does not work with this phone failed"
            );
        }
    }
}

pub(crate) const fn wire_codec(codec: VideoCodec) -> WireVideoCodec {
    match codec {
        VideoCodec::H264 => WireVideoCodec::H264,
        VideoCodec::H265 => WireVideoCodec::H265,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(
        instance_id: Option<&str>,
        brand: Option<&str>,
        name: Option<&str>,
    ) -> PhoneIdentity {
        PhoneIdentity {
            instance_id: instance_id.map(str::to_owned),
            device_name: name.map(str::to_owned),
            device_brand: brand.map(str::to_owned),
        }
    }

    #[test]
    fn phones_are_keyed_by_instance_then_model() {
        assert_eq!(
            phone_key(&identity(Some("bde68491"), Some("Google"), Some("Pixel 8"))),
            "instance:bde68491"
        );
        assert_eq!(
            phone_key(&identity(None, Some("Google"), Some("Pixel 8"))),
            "model:Google Pixel 8"
        );
        assert_eq!(
            phone_key(&identity(None, None, Some("Pixel 8"))),
            "model:Pixel 8"
        );
        assert_eq!(phone_key(&identity(None, None, None)), "unidentified");
    }

    #[test]
    fn hevc_falls_back_only_for_the_phone_that_failed() {
        let directory = tempfile::TempDir::new().expect("state directory");
        let policy = VideoCodecPolicy::new(directory.path());
        assert_eq!(
            policy.choose("instance:a", true),
            (VideoCodec::H265, CodecChoiceReason::DecoderAvailable)
        );
        assert_eq!(
            policy.choose("instance:a", false),
            (VideoCodec::H264, CodecChoiceReason::DecoderMissing)
        );

        policy.record_hevc_failure("instance:a", "no video\twithin 15s");
        assert_eq!(
            policy.choose("instance:a", true),
            (VideoCodec::H264, CodecChoiceReason::FailedBefore)
        );
        assert_eq!(
            policy.choose("instance:b", true),
            (VideoCodec::H265, CodecChoiceReason::DecoderAvailable)
        );
        assert_eq!(
            VideoCodecPolicy::new(directory.path()).choose("instance:a", true),
            (VideoCodec::H264, CodecChoiceReason::FailedBefore)
        );

        policy.record_hevc_failure("instance:b", "codec rejected");
        policy.record_hevc_failure("instance:a", "again");
        assert_eq!(
            fs::read_to_string(directory.path().join(H264_PHONES_FILE)).expect("phones"),
            "instance:b\tcodec rejected\ninstance:a\tagain\n"
        );
    }

    #[test]
    fn interrupted_negotiation_falls_back_across_workers_without_blacklisting_the_phone() {
        let directory = tempfile::TempDir::new().expect("state directory");
        let policy = VideoCodecPolicy::new(directory.path());
        let worker = policy.clone();
        worker.record_interruption("a", SessionState::ChannelSetup, false);
        worker.record_interruption("b", SessionState::Running, false);
        worker.record_interruption("c", SessionState::ServiceDiscovery, true);
        assert_eq!(
            policy.choose("a", true),
            (VideoCodec::H264, CodecChoiceReason::SetupInterrupted)
        );
        assert_eq!(policy.choose("b", true).0, VideoCodec::H265);
        assert_eq!(policy.choose("c", true).0, VideoCodec::H265);
        assert_eq!(
            VideoCodecPolicy::new(directory.path()).choose("a", true).0,
            VideoCodec::H265
        );
    }

    #[test]
    fn a_disconnect_after_setup_but_before_video_triggers_a_temporary_retry() {
        let directory = tempfile::TempDir::new().expect("state directory");
        let policy = VideoCodecPolicy::new(directory.path());
        policy.record_interruption("early", SessionState::Running, true);
        assert_eq!(
            policy.choose("early", true),
            (VideoCodec::H264, CodecChoiceReason::SetupInterrupted)
        );
        assert!(!directory.path().join(H264_PHONES_FILE).exists());
    }

    #[test]
    fn only_the_most_recent_failures_are_remembered() {
        let directory = tempfile::TempDir::new().expect("state directory");
        let state = directory.path().join("var/lib/prelude");
        let policy = VideoCodecPolicy::new(&state);
        for index in 0..=MAX_REMEMBERED_PHONES {
            policy.record_hevc_failure(&format!("instance:{index}"), "failed");
        }
        assert_eq!(policy.remembered().len(), MAX_REMEMBERED_PHONES);
        assert_eq!(policy.choose("instance:0", true).0, VideoCodec::H265);
        assert_eq!(
            policy
                .choose(&format!("instance:{MAX_REMEMBERED_PHONES}"), true)
                .0,
            VideoCodec::H264
        );
        assert!(!state.join("android-auto-h264-phones.new").exists());
    }

    #[test]
    fn protocol_codecs_map_to_the_shared_pipeline_codecs() {
        assert_eq!(wire_codec(VideoCodec::H264), WireVideoCodec::H264);
        assert_eq!(wire_codec(VideoCodec::H265), WireVideoCodec::H265);
    }
}
