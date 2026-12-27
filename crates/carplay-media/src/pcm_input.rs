use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::{gst_error, make, set_checked, set_enum_checked};
use crate::{Error, Result};

pub const PCM_INPUT_SAMPLE_RATE: u32 = 48_000;
pub const PCM_INPUT_CHANNELS: u32 = 2;
const PCM_INPUT_QUEUE_BYTES: u64 = (PCM_INPUT_SAMPLE_RATE * PCM_INPUT_CHANNELS * 2) as u64;
const MIXER_INPUT_QUEUE_NS: u64 = 200_000_000;
const FALLBACK_OUTPUT_LATENCY: Duration = Duration::from_millis(120);
const DEVICE_BUFFER_ALLOWANCE: Duration = Duration::from_millis(40);

pub struct PcmInput {
    _branch: PcmBranch,
    source: gst_app::AppSrc,
    output_latency: Duration,
}

impl std::fmt::Debug for PcmInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PcmInput")
            .field("output_latency", &self.output_latency)
            .finish_non_exhaustive()
    }
}

impl PcmInput {
    pub(super) fn attach(pipeline: &gst::Pipeline) -> Result<Self> {
        let mixer = pipeline
            .by_name("carplay-mixer")
            .ok_or_else(|| Error::Backend("the audio mixer has no mixer element".to_owned()))?;
        let mix_caps = pipeline
            .by_name("float-mixer-output")
            .ok_or_else(|| Error::Backend("the audio mixer has no mix caps".to_owned()))?
            .property::<gst::Caps>("caps");
        let source_element = make("appsrc", "video-pcm-source")?;
        let source = source_element
            .clone()
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| Error::Backend("video PCM appsrc has the wrong type".to_owned()))?;
        source.set_caps(Some(
            &gst::Caps::builder("audio/x-raw")
                .field("format", "S16LE")
                .field("rate", PCM_INPUT_SAMPLE_RATE as i32)
                .field("channels", PCM_INPUT_CHANNELS as i32)
                .field("layout", "interleaved")
                .build(),
        ));
        source.set_format(gst::Format::Time);
        source.set_is_live(true);
        source.set_do_timestamp(true);
        source.set_block(false);
        source.set_max_bytes(PCM_INPUT_QUEUE_BYTES);
        set_enum_checked(&source, "leaky-type", "downstream")?;
        let input_queue = make("queue", "video-pcm-input-queue")?;
        set_checked(&input_queue, "max-size-time", 2_000_000_000_u64)?;
        set_checked(&input_queue, "max-size-bytes", 0_u32)?;
        set_checked(&input_queue, "max-size-buffers", 0_u32)?;
        let convert = make("audioconvert", "video-pcm-converter")?;
        let resample = make("audioresample", "video-pcm-resampler")?;
        let caps = make("capsfilter", "video-pcm-mix-caps")?;
        set_checked(&caps, "caps", mix_caps)?;
        let mixer_queue = make("queue", "video-pcm-mixer-queue")?;
        set_checked(&mixer_queue, "max-size-time", MIXER_INPUT_QUEUE_NS)?;
        set_checked(&mixer_queue, "max-size-bytes", 0_u32)?;
        set_checked(&mixer_queue, "max-size-buffers", 0_u32)?;
        let elements = vec![
            source_element,
            input_queue,
            convert,
            resample,
            caps,
            mixer_queue,
        ];
        let mut branch = PcmBranch::new(pipeline, mixer);
        for element in elements {
            branch.add(element)?;
        }
        branch.connect()?;
        Ok(Self {
            output_latency: output_latency(pipeline),
            _branch: branch,
            source,
        })
    }

    pub fn push(&self, samples: &[u8]) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        self.source
            .push_buffer(gst::Buffer::from_slice(samples.to_vec()))
            .map(|_| ())
            .map_err(|error| Error::Backend(format!("the audio mixer refused video PCM: {error}")))
    }

    pub fn output_latency(&self) -> Duration {
        self.output_latency
    }
}

#[derive(Debug, Clone)]
pub struct PcmRoute {
    input: Arc<Mutex<Option<PcmInput>>>,
    output_latency: Duration,
}

impl PcmRoute {
    pub fn new(input: PcmInput) -> Self {
        Self {
            output_latency: input.output_latency,
            input: Arc::new(Mutex::new(Some(input))),
        }
    }

    pub fn connect(&self, input: PcmInput) {
        let replaced = self.input().replace(input);
        drop(replaced);
    }

    pub fn disconnect(&self) {
        let removed = self.input().take();
        drop(removed);
    }

    pub fn push(&self, samples: &[u8]) -> Result<()> {
        self.input()
            .as_ref()
            .map_or(Ok(()), |input| input.push(samples))
    }

    pub fn output_latency(&self) -> Duration {
        self.output_latency
    }

    fn input(&self) -> MutexGuard<'_, Option<PcmInput>> {
        self.input.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct PcmBranch {
    pipeline: gst::Pipeline,
    mixer: gst::Element,
    elements: Vec<gst::Element>,
    mixer_pad: Option<gst::Pad>,
}

impl PcmBranch {
    fn new(pipeline: &gst::Pipeline, mixer: gst::Element) -> Self {
        Self {
            pipeline: pipeline.clone(),
            mixer,
            elements: Vec::new(),
            mixer_pad: None,
        }
    }

    fn add(&mut self, element: gst::Element) -> Result<()> {
        self.pipeline
            .add(&element)
            .map_err(gst_error("cannot add the video PCM branch"))?;
        self.elements.push(element);
        Ok(())
    }

    fn connect(&mut self) -> Result<()> {
        gst::Element::link_many(&self.elements)
            .map_err(gst_error("cannot link the video PCM branch"))?;
        let source_pad = self
            .source_pad()
            .ok_or_else(|| Error::Backend("video PCM branch has no source pad".to_owned()))?;
        let mixer_pad = self.mixer.request_pad_simple("sink_%u").ok_or_else(|| {
            Error::Backend("audiomixer did not allocate a video PCM pad".to_owned())
        })?;
        let mixer_pad = self.mixer_pad.insert(mixer_pad);
        source_pad.link(mixer_pad).map_err(|error| {
            Error::Backend(format!("cannot link the video PCM mixer pad: {error:?}"))
        })?;
        for element in &self.elements {
            element
                .sync_state_with_parent()
                .map_err(gst_error("cannot start the video PCM branch"))?;
        }
        Ok(())
    }

    fn source_pad(&self) -> Option<gst::Pad> {
        self.elements.last()?.static_pad("src")
    }
}

impl Drop for PcmBranch {
    fn drop(&mut self) {
        if let Some(mixer_pad) = self.mixer_pad.take() {
            if let Some(source_pad) = self.source_pad() {
                let _ = source_pad.unlink(&mixer_pad);
            }
            self.mixer.release_request_pad(&mixer_pad);
        }
        for element in &self.elements {
            element.set_locked_state(true);
            let _ = element.set_state(gst::State::Null);
            let _ = self.pipeline.remove(element);
        }
    }
}

fn output_latency(pipeline: &gst::Pipeline) -> Duration {
    let mut query = gst::query::Latency::new();
    if !pipeline.query(&mut query) {
        return FALLBACK_OUTPUT_LATENCY;
    }
    let (_, minimum, _) = query.result();
    Duration::from_nanos(minimum.nseconds()) + DEVICE_BUFFER_ALLOWANCE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(factory: &str) -> gst::Element {
        gst::ElementFactory::make(factory).build().expect(factory)
    }

    fn mixer_pipeline(mixer: &str) -> (gst::Pipeline, gst::Element) {
        gst::init().expect("GStreamer");
        let pipeline = gst::Pipeline::new();
        let mixer = element(mixer);
        pipeline.add(&mixer).expect("mixer");
        (pipeline, mixer)
    }

    #[test]
    fn a_dropped_branch_leaves_no_elements_or_pads() {
        let (pipeline, mixer) = mixer_pipeline("funnel");
        for _ in 0..2 {
            let mut branch = PcmBranch::new(&pipeline, mixer.clone());
            branch.add(element("appsrc")).expect("source");
            branch.add(element("queue")).expect("queue");
            branch.connect().expect("connected");
            assert_eq!(mixer.num_sink_pads(), 1);
            drop(branch);
            assert_eq!(mixer.num_sink_pads(), 0);
            assert_eq!(pipeline.children().len(), 1);
        }
    }

    #[test]
    fn a_failed_attachment_removes_only_its_own_parts() {
        let (pipeline, mixer) = mixer_pipeline("funnel");
        let owner = gst::Bin::new();
        let foreign = element("queue");
        owner.add(&foreign).expect("foreign element");
        let mut partial = PcmBranch::new(&pipeline, mixer.clone());
        partial.add(element("appsrc")).expect("source");
        assert!(partial.add(foreign.clone()).is_err());
        drop(partial);
        assert_eq!(pipeline.children().len(), 1);
        assert!(foreign.parent().is_some());

        let mut unlinked = PcmBranch::new(&pipeline, mixer.clone());
        unlinked.add(element("appsrc")).expect("source");
        let queue = element("queue");
        unlinked.add(queue.clone()).expect("queue");
        let taken = element("fakesink");
        pipeline.add(&taken).expect("sink");
        queue.link(&taken).expect("occupied source pad");
        assert!(unlinked.connect().is_err());
        assert!(unlinked.mixer_pad.is_some());
        drop(unlinked);
        assert_eq!(mixer.num_sink_pads(), 0);
        assert_eq!(pipeline.children().len(), 2);

        let (pipeline, padless) = mixer_pipeline("fakesink");
        let mut refused = PcmBranch::new(&pipeline, padless);
        refused.add(element("appsrc")).expect("source");
        assert!(refused.connect().is_err());
        drop(refused);
        assert_eq!(pipeline.children().len(), 1);
    }
}
