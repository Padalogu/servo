/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Once};

use glib::subclass::prelude::*;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;
use servo_base::generic_channel::GenericCallback;
use servo_media_player::cenc::{
    self, CencDecryptError, ClearKeyStore, TrackEncryptionInfo,
};
use servo_media_player::{
    MseEndOfStreamError, MseTrackDescriptor, MseTrackKind, PlayerError, PlayerEvent,
};
use url::Url;

const MSE_APPSRC_MAX_BYTES: u64 = 8 * 1024 * 1024; // 8 MiB per SourceBuffer track.

static REGISTER_MSE_SRC: Once = Once::new();
static NEXT_APPEND_PIPELINE_ID: AtomicU64 = AtomicU64::new(1);

fn secs_to_clocktime(secs: f64) -> Option<gstreamer::ClockTime> {
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    gstreamer::ClockTime::try_from_seconds_f64(secs).ok()
}

fn infer_kind_from_mime(mime_type: &str) -> Option<MseTrackKind> {
    let lower = mime_type.trim().to_ascii_lowercase();
    if lower.starts_with("audio/") {
        Some(MseTrackKind::Audio)
    } else if lower.starts_with("video/") {
        Some(MseTrackKind::Video)
    } else if lower.starts_with("text/") {
        Some(MseTrackKind::Text)
    } else {
        None
    }
}

fn infer_kind_from_caps(caps: &gstreamer::CapsRef) -> Option<MseTrackKind> {
    let structure = caps.structure(0)?;
    let name = structure.name().as_str();
    if name.starts_with("video/") {
        Some(MseTrackKind::Video)
    } else if name.starts_with("audio/") {
        Some(MseTrackKind::Audio)
    } else if name.starts_with("text/") || name.starts_with("subpicture/") {
        Some(MseTrackKind::Text)
    } else {
        None
    }
}

fn send_player_event(
    observer: &Mutex<Option<Arc<Mutex<GenericCallback<PlayerEvent>>>>>,
    event: PlayerEvent,
) {
    let cb = observer.lock().unwrap().clone();
    if let Some(cb) = cb {
        let _ = cb.lock().unwrap().send(event);
    }
}

fn contains_top_level_box(bytes: &[u8], target: [u8; 4]) -> bool {
    let mut offset = 0usize;
    while offset + 8 <= bytes.len() {
        let size32 = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as u64;
        let fourcc = [
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ];
        let box_size = if size32 == 1 {
            if offset + 16 > bytes.len() {
                break;
            }
            u64::from_be_bytes([
                bytes[offset + 8],
                bytes[offset + 9],
                bytes[offset + 10],
                bytes[offset + 11],
                bytes[offset + 12],
                bytes[offset + 13],
                bytes[offset + 14],
                bytes[offset + 15],
            ]) as usize
        } else if size32 == 0 {
            bytes.len() - offset
        } else {
            size32 as usize
        };
        if box_size < 8 || offset + box_size > bytes.len() {
            break;
        }
        if fourcc == target {
            return true;
        }
        offset += box_size;
    }
    false
}

struct AppendOutputSlot {
    kind: Option<MseTrackKind>,
    out_appsrc: gstreamer_app::AppSrc,
    need_segment: bool,
    last_caps: Option<gstreamer::Caps>,
    eos_sent: bool,
}

struct AppendInner {
    target_start: gstreamer::ClockTime,
    rate: f64,
    slots: Vec<AppendOutputSlot>,
    eos_requested: bool,
}

struct AppendShared {
    stopping: AtomicBool,
    observer: Arc<Mutex<Option<Arc<Mutex<GenericCallback<PlayerEvent>>>>>>,
    pre_exposure_seek_notify: Arc<Mutex<Option<f64>>>,
    inner: Mutex<AppendInner>,
}

struct TrackAppendPipeline {
    pipeline: gstreamer::Pipeline,
    in_appsrc: gstreamer_app::AppSrc,
    shared: Arc<AppendShared>,
    started: AtomicBool,
    has_pushed_bytes: AtomicBool,
    bus_finished: Arc<AtomicBool>,
}

impl Drop for TrackAppendPipeline {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
        if let Some(bus) = self.pipeline.bus() {
            bus.unset_sync_handler();
        }
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

impl TrackAppendPipeline {
    fn new(
        source_buffer_id: u32,
        epoch: u64,
        target_start: gstreamer::ClockTime,
        rate: f64,
        slots: &[(Option<MseTrackKind>, gstreamer_app::AppSrc)],
        observer: Arc<Mutex<Option<Arc<Mutex<GenericCallback<PlayerEvent>>>>>>,
        pre_exposure_seek_notify: Arc<Mutex<Option<f64>>>,
    ) -> Result<Self, PlayerError> {
        let pipe_id = NEXT_APPEND_PIPELINE_ID.fetch_add(1, Ordering::Relaxed);
        let pipeline = gstreamer::Pipeline::new();

        let in_appsrc = gstreamer::ElementFactory::make("appsrc")
            .name(format!("mse-append-in-{source_buffer_id}-{epoch}-{pipe_id}"))
            .build()
            .map_err(|err| {
                PlayerError::Backend(format!(
                    "Could not create MSE append appsrc {source_buffer_id}: {err:?}"
                ))
            })?
            .downcast::<gstreamer_app::AppSrc>()
            .map_err(|_| PlayerError::Backend("Append input is not an AppSrc".into()))?;
        in_appsrc.set_caps(None::<&gstreamer::Caps>);
        in_appsrc.set_max_bytes(0);
        in_appsrc.set_block(false);
        in_appsrc.set_format(gstreamer::Format::Bytes);
        in_appsrc.set_stream_type(gstreamer_app::AppStreamType::Stream);

        let parsebin = gstreamer::ElementFactory::make("parsebin")
            .name(format!("mse-append-parsebin-{source_buffer_id}-{epoch}-{pipe_id}"))
            .build()
            .map_err(|err| {
                PlayerError::Backend(format!(
                    "Could not create MSE parsebin {source_buffer_id}: {err:?}"
                ))
            })?;

        pipeline
            .add_many([in_appsrc.upcast_ref::<gstreamer::Element>(), &parsebin])
            .map_err(|err| {
                PlayerError::Backend(format!("Could not add MSE append elements: {err:?}"))
            })?;
        in_appsrc.link(&parsebin).map_err(|err| {
            PlayerError::Backend(format!("Could not link MSE append appsrc->parsebin: {err:?}"))
        })?;

        let shared = Arc::new(AppendShared {
            stopping: AtomicBool::new(false),
            observer,
            pre_exposure_seek_notify,
            inner: Mutex::new(AppendInner {
                target_start,
                rate,
                slots: slots
                    .iter()
                    .map(|(kind, appsrc)| AppendOutputSlot {
                        kind: *kind,
                        out_appsrc: appsrc.clone(),
                        need_segment: true,
                        last_caps: None,
                        eos_sent: false,
                    })
                    .collect(),
                eos_requested: false,
            }),
        });
        let bus_finished = Arc::new(AtomicBool::new(false));

        // Pipeline bus aggregates EOS across all appsink children (strictly after all demuxed
        // samples are pushed) and also catches parse errors on non-container test inputs.
        if let Some(bus) = pipeline.bus() {
            let shared_bus = Arc::clone(&shared);
            let bus_finished_cb = Arc::clone(&bus_finished);
            bus.set_sync_handler(move |_, msg| {
                if !shared_bus.stopping.load(Ordering::Acquire) {
                    match msg.view() {
                        gstreamer::MessageView::Eos(_) | gstreamer::MessageView::Error(_) => {
                            bus_finished_cb.store(true, Ordering::Release);
                            let eos_targets: Vec<gstreamer_app::AppSrc> = {
                                let mut inner = shared_bus.inner.lock().unwrap();
                                if inner.eos_requested {
                                    inner
                                        .slots
                                        .iter_mut()
                                        .filter(|s| !s.eos_sent)
                                        .map(|s| {
                                            s.eos_sent = true;
                                            s.out_appsrc.clone()
                                        })
                                        .collect()
                                } else {
                                    Vec::new()
                                }
                            };
                            for appsrc in eos_targets {
                                let _ = appsrc.end_of_stream();
                            }
                        },
                        _ => {},
                    }
                }
                gstreamer::BusSyncReply::Drop
            });
        }

        let pipe_weak = pipeline.downgrade();
        let shared_pad = Arc::clone(&shared);
        parsebin.connect_pad_added(move |_, src_pad| {
            if shared_pad.stopping.load(Ordering::Acquire) {
                return;
            }
            let Some(pipeline) = pipe_weak.upgrade() else {
                return;
            };
            let Ok(sink_elem) = gstreamer::ElementFactory::make("appsink")
                .name(format!("mse-append-sink-{}", src_pad.name()))
                .build()
            else {
                return;
            };
            let Ok(appsink) = sink_elem.downcast::<gstreamer_app::AppSink>() else {
                return;
            };
            appsink.set_property("sync", false);
            appsink.set_property("async", false);
            appsink.set_max_buffers(0);
            appsink.set_drop(false);

            let shared_sample = Arc::clone(&shared_pad);
            appsink.set_callbacks(
                gstreamer_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        if shared_sample.stopping.load(Ordering::Acquire) {
                            return Err(gstreamer::FlowError::Flushing);
                        }
                        let sample = sink.pull_sample().map_err(|_| gstreamer::FlowError::Eos)?;
                        let Some(buffer) = sample.buffer() else {
                            return Ok(gstreamer::FlowSuccess::Ok);
                        };
                        let buf_copy = buffer.copy();
                        let raw_caps = sample
                            .caps()
                            .map(|c| c.to_owned())
                            .or_else(|| sink.static_pad("sink").and_then(|p| p.current_caps()));
                        let sample_kind = raw_caps
                            .as_ref()
                            .and_then(|c| infer_kind_from_caps(c.as_ref()));

                        let push_info = {
                            let inner = shared_sample.inner.lock().unwrap();
                            if shared_sample.stopping.load(Ordering::Acquire) {
                                None
                            } else {
                                let idx = inner
                                    .slots
                                    .iter()
                                    .position(|slot| {
                                        slot.kind.is_some() && slot.kind == sample_kind
                                    })
                                    .or_else(|| if !inner.slots.is_empty() { Some(0) } else { None });
                                idx.map(|i| {
                                    let target_start = inner.target_start;
                                    let rate = inner.rate;
                                    let slot = &inner.slots[i];
                                    let effective_caps = raw_caps
                                        .clone()
                                        .or_else(|| slot.last_caps.clone())
                                        .filter(|c| !c.is_empty() && !c.is_any() && c.is_fixed());
                                    let caps_changed = effective_caps
                                        .as_ref()
                                        .is_some_and(|c| slot.last_caps.as_ref() != Some(c));
                                    let need_sample = slot.need_segment || caps_changed;
                                    let was_first_segment = slot.need_segment;
                                    (
                                        i,
                                        slot.out_appsrc.clone(),
                                        effective_caps,
                                        need_sample.then_some((target_start, rate)),
                                        was_first_segment,
                                    )
                                })
                            }
                        };

                        let Some((slot_idx, out_appsrc, effective_caps, seg_params, was_first_segment)) =
                            push_info
                        else {
                            return Err(gstreamer::FlowError::Flushing);
                        };

                        let Some(caps) = effective_caps else {
                            // Never push a buffer without fixed caps onto an unnegotiated AppSrc.
                            return Ok(gstreamer::FlowSuccess::Ok);
                        };

                        let push_res = if let Some((start, rate)) = seg_params {
                            let mut seg = gstreamer::FormattedSegment::<gstreamer::ClockTime>::new();
                            seg.set_rate(rate);
                            seg.set_start(start);
                            seg.set_time(start);
                            seg.set_position(start);
                            let out_sample = gstreamer::Sample::builder()
                                .buffer(&buf_copy)
                                .caps(&caps)
                                .segment(&seg)
                                .build();
                            out_appsrc.push_sample(&out_sample)
                        } else {
                            out_appsrc.push_buffer(buf_copy)
                        };

                        match push_res {
                            Ok(_) => {
                                {
                                    let mut inner = shared_sample.inner.lock().unwrap();
                                    if let Some(slot) = inner.slots.get_mut(slot_idx) {
                                        slot.last_caps = Some(caps);
                                        slot.need_segment = false;
                                    }
                                }
                                if was_first_segment
                                    && let Some(target_secs) =
                                        shared_sample.pre_exposure_seek_notify.lock().unwrap().take()
                                {
                                    send_player_event(
                                        &shared_sample.observer,
                                        PlayerEvent::SeekDone(target_secs),
                                    );
                                }
                                Ok(gstreamer::FlowSuccess::Ok)
                            },
                            Err(gstreamer::FlowError::Flushing) => {
                                Err(gstreamer::FlowError::Flushing)
                            },
                            Err(_) => Err(gstreamer::FlowError::Eos),
                        }
                    })
                    .build(),
            );

            if pipeline.add(&appsink).is_err() {
                return;
            }
            let _ = appsink.sync_state_with_parent();
            if let Some(sink_pad) = appsink.static_pad("sink") {
                let _ = src_pad.link(&sink_pad);
            }
        });

        Ok(Self {
            pipeline,
            in_appsrc,
            shared,
            started: AtomicBool::new(false),
            has_pushed_bytes: AtomicBool::new(false),
            bus_finished,
        })
    }

    fn start(&self) {
        if !self.shared.stopping.load(Ordering::Acquire) &&
            !self.started.load(Ordering::Acquire) &&
            !self.started.swap(true, Ordering::AcqRel)
        {
            let _ = self.pipeline.set_state(gstreamer::State::Playing);
        }
    }

    fn push_bytes(&self, data: Vec<u8>) -> Result<(), PlayerError> {
        if data.is_empty() || self.shared.stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        self.start();
        self.has_pushed_bytes.store(true, Ordering::Release);
        let buffer = gstreamer::Buffer::from_slice(data);
        match self.in_appsrc.push_buffer(buffer) {
            Ok(_) | Err(gstreamer::FlowError::Flushing) => Ok(()),
            Err(gstreamer::FlowError::Eos) if self.shared.stopping.load(Ordering::Acquire) => {
                Ok(())
            },
            Err(_) => Err(PlayerError::BufferPushFailed),
        }
    }

    fn end_input(&self) -> Vec<gstreamer_app::AppSrc> {
        {
            let mut inner = self.shared.inner.lock().unwrap();
            inner.eos_requested = true;
        }
        let pushed = self.has_pushed_bytes.load(Ordering::Acquire);
        if pushed {
            let _ = self.in_appsrc.end_of_stream();
        }
        if !pushed || self.bus_finished.load(Ordering::Acquire) {
            let mut inner = self.shared.inner.lock().unwrap();
            inner
                .slots
                .iter_mut()
                .filter(|s| !s.eos_sent)
                .map(|s| {
                    s.eos_sent = true;
                    s.out_appsrc.clone()
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    fn stop(&self) {
        self.shared.stopping.store(true, Ordering::Release);
        let _ = self
            .in_appsrc
            .send_event(gstreamer::event::FlushStart::new());
        let _ = self.in_appsrc.end_of_stream();
        if let Some(bus) = self.pipeline.bus() {
            bus.unset_sync_handler();
        }
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

struct TrackOutput {
    slot_idx: usize,
    kind: Option<MseTrackKind>,
    appsrc: gstreamer_app::AppSrc,
    ghost_pad: Option<gstreamer::GhostPad>,
    flushed_epoch: u64,
}

impl TrackOutput {
    fn is_exposed(&self) -> bool {
        self.ghost_pad.is_some()
    }
}

struct TrackEntry {
    id: u32,
    outputs: Vec<TrackOutput>,
    append_pipeline: Option<Arc<TrackAppendPipeline>>,
    pending_buffers: VecDeque<Vec<u8>>,
    has_data: bool,
    dirty_since_flush: bool,
    ended: bool,
    encryption_info: HashMap<u32, TrackEncryptionInfo>,
    pending_encrypted: VecDeque<Vec<u8>>,
    waiting_for_key: bool,
    pending_eos: bool,
}

struct SourceState {
    tracks: BTreeMap<u32, TrackEntry>,
    committed_tracks: BTreeMap<u32, Vec<MseTrackKind>>,
    tracks_committed: bool,
    pads_finalized: bool,
    duration_set: bool,
    duration: Option<f64>,
    live_seekable_range: Option<(f64, f64)>,
    seek_epoch: u64,
    seek_target: gstreamer::ClockTime,
    seek_rate: f64,
    last_seek_seqnum: Option<gstreamer::Seqnum>,
    pending_seek: Option<f64>,
    clearkey_store: Option<ClearKeyStore>,
}

impl Default for SourceState {
    fn default() -> Self {
        Self {
            tracks: BTreeMap::new(),
            committed_tracks: BTreeMap::new(),
            tracks_committed: false,
            pads_finalized: false,
            duration_set: false,
            duration: None,
            live_seekable_range: None,
            seek_epoch: 0,
            seek_target: gstreamer::ClockTime::ZERO,
            seek_rate: 1.0,
            last_seek_seqnum: None,
            pending_seek: None,
            clearkey_store: None,
        }
    }
}

struct ExposedPadSpec {
    id: u32,
    slot_idx: usize,
    kind: Option<MseTrackKind>,
    appsrc: gstreamer_app::AppSrc,
}

mod imp {
    use super::*;

    static AUDIO_SRC_PAD_TEMPLATE: LazyLock<gstreamer::PadTemplate> = LazyLock::new(|| {
        gstreamer::PadTemplate::new(
            "audio_src_%u",
            gstreamer::PadDirection::Src,
            gstreamer::PadPresence::Sometimes,
            &gstreamer::Caps::new_any(),
        )
        .expect("Could not create MSE audio_src_%u pad template")
    });

    static VIDEO_SRC_PAD_TEMPLATE: LazyLock<gstreamer::PadTemplate> = LazyLock::new(|| {
        gstreamer::PadTemplate::new(
            "video_src_%u",
            gstreamer::PadDirection::Src,
            gstreamer::PadPresence::Sometimes,
            &gstreamer::Caps::new_any(),
        )
        .expect("Could not create MSE video_src_%u pad template")
    });

    static TEXT_SRC_PAD_TEMPLATE: LazyLock<gstreamer::PadTemplate> = LazyLock::new(|| {
        gstreamer::PadTemplate::new(
            "text_src_%u",
            gstreamer::PadDirection::Src,
            gstreamer::PadPresence::Sometimes,
            &gstreamer::Caps::new_any(),
        )
        .expect("Could not create MSE text_src_%u pad template")
    });

    static GENERIC_SRC_PAD_TEMPLATE: LazyLock<gstreamer::PadTemplate> = LazyLock::new(|| {
        gstreamer::PadTemplate::new(
            "src_%u",
            gstreamer::PadDirection::Src,
            gstreamer::PadPresence::Sometimes,
            &gstreamer::Caps::new_any(),
        )
        .expect("Could not create MSE src_%u pad template")
    });

    pub struct ServoMediaSourceSrc {
        cat: gstreamer::DebugCategory,
        pipeline_op_lock: Mutex<()>,
        state: Mutex<SourceState>,
        observer: Arc<Mutex<Option<Arc<Mutex<GenericCallback<PlayerEvent>>>>>>,
        pre_exposure_seek_notify: Arc<Mutex<Option<f64>>>,
        stopping: Arc<AtomicBool>,
    }

    fn reset_unnegotiated_appsrc_caps(appsrc: &gstreamer_app::AppSrc) {
        let pad_has_caps = appsrc
            .static_pad("src")
            .and_then(|pad| pad.current_caps())
            .is_some();
        if !pad_has_caps {
            appsrc.set_caps(None::<&gstreamer::Caps>);
        }
    }

    impl ServoMediaSourceSrc {
        fn build_output_appsrc(
            &self,
            id: u32,
            slot_idx: usize,
        ) -> Result<gstreamer_app::AppSrc, PlayerError> {
            let appsrc = gstreamer::ElementFactory::make("appsrc")
                .name(format!("mse-appsrc-{id}-{slot_idx}"))
                .build()
                .map_err(|err| {
                    PlayerError::Backend(format!("Could not create MSE appsrc {id}: {err:?}"))
                })?
                .downcast::<gstreamer_app::AppSrc>()
                .map_err(|_| PlayerError::Backend("Element is not an AppSrc".into()))?;

            appsrc.set_caps(None::<&gstreamer::Caps>);
            appsrc.set_max_bytes(MSE_APPSRC_MAX_BYTES);
            appsrc.set_block(false);
            appsrc.set_format(gstreamer::Format::Time);
            appsrc.set_stream_type(gstreamer_app::AppStreamType::Stream);
            appsrc.set_property("is-live", false);
            appsrc.set_property("handle-segment-change", true);

            let observer_need = self.observer.clone();
            let observer_enough = self.observer.clone();
            let stopping_need = self.stopping.clone();
            let stopping_enough = self.stopping.clone();

            appsrc.set_callbacks(
                gstreamer_app::AppSrcCallbacks::builder()
                    .need_data(move |_, _| {
                        if stopping_need.load(Ordering::Acquire) {
                            return;
                        }
                        send_player_event(&observer_need, PlayerEvent::MseNeedData(id));
                    })
                    .enough_data(move |_| {
                        if stopping_enough.load(Ordering::Acquire) {
                            return;
                        }
                        send_player_event(&observer_enough, PlayerEvent::MseEnoughData(id));
                    })
                    .build(),
            );
            Ok(appsrc)
        }

        fn build_track_append_pipeline(
            &self,
            track: &mut TrackEntry,
            seek_epoch: u64,
            target_start: gstreamer::ClockTime,
            rate: f64,
        ) -> Result<Arc<TrackAppendPipeline>, PlayerError> {
            let slots: Vec<(Option<MseTrackKind>, gstreamer_app::AppSrc)> = track
                .outputs
                .iter()
                .map(|o| (o.kind, o.appsrc.clone()))
                .collect();
            let ap = TrackAppendPipeline::new(
                track.id,
                seek_epoch,
                target_start,
                rate,
                &slots,
                self.observer.clone(),
                self.pre_exposure_seek_notify.clone(),
            )?;
            let arc = Arc::new(ap);
            track.append_pipeline = Some(arc.clone());
            Ok(arc)
        }

        pub fn set_observer(&self, observer: Arc<Mutex<GenericCallback<PlayerEvent>>>) {
            if !self.stopping.load(Ordering::Acquire) {
                *self.observer.lock().unwrap() = Some(observer);
            }
        }

        pub fn duration(&self) -> Option<f64> {
            self.state.lock().unwrap().duration
        }

        pub fn has_explicit_duration(&self) -> bool {
            self.state.lock().unwrap().duration_set
        }

        pub fn prepare_stop(&self) {
            self.stopping.store(true, Ordering::Release);
            *self.observer.lock().unwrap() = None;
            *self.pre_exposure_seek_notify.lock().unwrap() = None;
            let (appsrcs, pipelines): (
                Vec<(gstreamer_app::AppSrc, bool)>,
                Vec<Arc<TrackAppendPipeline>>,
            ) = {
                let mut state = self.state.lock().unwrap();
                let mut list = Vec::with_capacity(state.tracks.len());
                let mut pipe_list = Vec::with_capacity(state.tracks.len());
                for track in state.tracks.values_mut() {
                    track.pending_buffers.clear();
                    track.pending_encrypted.clear();
                    track.waiting_for_key = false;
                    track.pending_eos = false;
                    track.ended = true;
                    if let Some(ap) = track.append_pipeline.take() {
                        pipe_list.push(ap);
                    }
                    for out in &track.outputs {
                        list.push((out.appsrc.clone(), out.ghost_pad.is_some()));
                    }
                }
                (list, pipe_list)
            };
            for (appsrc, _) in &appsrcs {
                appsrc.set_callbacks(gstreamer_app::AppSrcCallbacks::builder().build());
                appsrc.send_event(gstreamer::event::FlushStart::new());
            }
            for ap in pipelines {
                ap.stop();
            }
            for (appsrc, is_exposed) in appsrcs {
                let _ = appsrc.end_of_stream();
                if !is_exposed {
                    let _ = appsrc.set_state(gstreamer::State::Null);
                }
            }
        }

        pub fn live_seekable_range(&self) -> Option<(f64, f64)> {
            self.state.lock().unwrap().live_seekable_range
        }

        pub fn pads_finalized(&self) -> bool {
            self.state.lock().unwrap().pads_finalized
        }

        pub fn notify_seek(&self, target_secs: f64) {
            let target_ct = secs_to_clocktime(target_secs).unwrap_or(gstreamer::ClockTime::ZERO);
            {
                let _op_guard = self.pipeline_op_lock.lock().unwrap();
                let (appsrcs_to_flush, old_pipes): (
                    Vec<gstreamer_app::AppSrc>,
                    Vec<Arc<TrackAppendPipeline>>,
                ) = {
                    let mut state = self.state.lock().unwrap();
                    state.pending_seek = Some(target_secs);
                    state.seek_epoch = state.seek_epoch.wrapping_add(1);
                    state.seek_target = target_ct;
                    let mut flush_appsrcs = Vec::new();
                    let mut pipes = Vec::new();
                    let seek_epoch = state.seek_epoch;
                    for track in state.tracks.values_mut() {
                        track.pending_buffers.clear();
                        track.pending_encrypted.clear();
                        track.waiting_for_key = false;
                        track.pending_eos = false;
                        track.ended = false;
                        track.dirty_since_flush = false;
                        for out in &mut track.outputs {
                            out.flushed_epoch = seek_epoch;
                            if out.is_exposed() {
                                flush_appsrcs.push(out.appsrc.clone());
                            }
                        }
                        if let Some(ap) = track.append_pipeline.take() {
                            pipes.push(ap);
                        }
                    }
                    (flush_appsrcs, pipes)
                };
                *self.pre_exposure_seek_notify.lock().unwrap() = Some(target_secs);
                for appsrc in &appsrcs_to_flush {
                    appsrc.send_event(gstreamer::event::FlushStart::new());
                }
                for ap in old_pipes {
                    ap.stop();
                }
                for appsrc in &appsrcs_to_flush {
                    appsrc.send_event(gstreamer::event::FlushStop::builder(true).build());
                    reset_unnegotiated_appsrc_caps(appsrc);
                }
            }
            send_player_event(&self.observer, PlayerEvent::MseSeek(target_secs));
        }

        pub fn is_seek_in_range(&self, time: f64) -> bool {
            if !time.is_finite() || time < 0.0 {
                return false;
            }
            let state = self.state.lock().unwrap();
            if let Some((start, end)) = state.live_seekable_range {
                return time >= start - 1e-6 && time <= end + 1e-6;
            }
            if let Some(dur) = state.duration {
                return time <= dur + 1e-6;
            }
            true
        }

        pub fn add_source_buffer(&self, id: u32, mime_type: &str) -> Result<(), PlayerError> {
            if self.stopping.load(Ordering::Acquire) {
                return Ok(());
            }
            {
                let state = self.state.lock().unwrap();
                if state.tracks.contains_key(&id) {
                    return Ok(());
                }
            }

            let kind = infer_kind_from_mime(mime_type);
            let appsrc = self.build_output_appsrc(id, 0)?;

            let mut state = self.state.lock().unwrap();
            if state.tracks.contains_key(&id) {
                return Ok(());
            }
            let seek_epoch = state.seek_epoch;
            state.tracks.insert(
                id,
                TrackEntry {
                    id,
                    outputs: vec![TrackOutput {
                        slot_idx: 0,
                        kind,
                        appsrc,
                        ghost_pad: None,
                        flushed_epoch: seek_epoch,
                    }],
                    append_pipeline: None,
                    pending_buffers: VecDeque::new(),
                    has_data: false,
                    dirty_since_flush: false,
                    ended: false,
                    encryption_info: HashMap::new(),
                    pending_encrypted: VecDeque::new(),
                    waiting_for_key: false,
                    pending_eos: false,
                },
            );

            Ok(())
        }

        pub fn remove_source_buffer(&self, id: u32) -> Result<(), PlayerError> {
            let removed = {
                let mut state = self.state.lock().unwrap();
                state.committed_tracks.remove(&id);
                state.tracks.remove(&id)
            };

            let Some(mut entry) = removed else {
                return Ok(());
            };

            for out in &entry.outputs {
                out.appsrc
                    .set_callbacks(gstreamer_app::AppSrcCallbacks::builder().build());
                out.appsrc.send_event(gstreamer::event::FlushStart::new());
            }

            if let Some(ap) = entry.append_pipeline.take() {
                ap.stop();
            }

            for out in entry.outputs {
                if let Some(ref ghost_pad) = out.ghost_pad {
                    let _ = ghost_pad.set_active(false);
                    let _ = self.obj().remove_pad(ghost_pad);
                }

                if out.appsrc.parent().as_ref() == Some(self.obj().upcast_ref::<gstreamer::Object>())
                {
                    let _ = out.appsrc.set_state(gstreamer::State::Null);
                    let _ = self.obj().remove(&out.appsrc);
                }
            }

            self.maybe_expose_pads_and_finalize(false);
            Ok(())
        }

        pub fn commit_tracks(&self, tracks: &[MseTrackDescriptor]) -> Result<(), PlayerError> {
            if self.stopping.load(Ordering::Acquire) {
                return Ok(());
            }
            let mut extra_outputs_needed: Vec<(u32, usize, MseTrackKind)> = Vec::new();
            let mut single_kind_updates: Vec<(u32, MseTrackKind)> = Vec::new();
            let mut kinds_per_sb: BTreeMap<u32, Vec<MseTrackKind>> = BTreeMap::new();
            {
                let state = self.state.lock().unwrap();
                for desc in tracks {
                    if !state.tracks.contains_key(&desc.source_buffer_id) {
                        return Err(PlayerError::Backend(format!(
                            "mse_commit_tracks referenced unknown SourceBuffer {}",
                            desc.source_buffer_id
                        )));
                    }
                    let list = kinds_per_sb.entry(desc.source_buffer_id).or_default();
                    if !list.contains(&desc.kind) {
                        list.push(desc.kind);
                    }
                }
                for (sb_id, kinds) in &kinds_per_sb {
                    if let Some(first_kind) = kinds.first().copied() {
                        single_kind_updates.push((*sb_id, first_kind));
                    }
                    if kinds.len() > 1
                        && let Some(track) = state.tracks.get(sb_id)
                    {
                        for (slot_idx, kind) in kinds.iter().enumerate().skip(track.outputs.len()) {
                            extra_outputs_needed.push((*sb_id, slot_idx, *kind));
                        }
                    }
                }
            }

            let mut built_extra: Vec<(u32, usize, MseTrackKind, gstreamer_app::AppSrc)> =
                Vec::with_capacity(extra_outputs_needed.len());
            for (sb_id, slot_idx, kind) in extra_outputs_needed {
                let appsrc = self.build_output_appsrc(sb_id, slot_idx)?;
                built_extra.push((sb_id, slot_idx, kind, appsrc));
            }

            {
                let mut state = self.state.lock().unwrap();
                let seek_epoch = state.seek_epoch;
                state.tracks_committed = true;
                state.committed_tracks = kinds_per_sb;

                for (sb_id, first_kind) in single_kind_updates {
                    if let Some(track) = state.tracks.get_mut(&sb_id)
                        && let Some(slot0) = track.outputs.first_mut()
                    {
                        slot0.kind = Some(first_kind);
                    }
                }
                for (sb_id, slot_idx, kind, appsrc) in built_extra {
                    if let Some(track) = state.tracks.get_mut(&sb_id)
                        && track.outputs.len() == slot_idx
                    {
                        track.outputs.push(TrackOutput {
                            slot_idx,
                            kind: Some(kind),
                            appsrc,
                            ghost_pad: None,
                            flushed_epoch: seek_epoch,
                        });
                    }
                }
            }

            self.maybe_expose_pads_and_finalize(false);
            Ok(())
        }

        pub fn set_clearkey_store(&self, store: Option<ClearKeyStore>) -> Result<(), PlayerError> {
            {
                let mut state = self.state.lock().unwrap();
                state.clearkey_store = store;
            }
            self.drain_encrypted_tracks()
        }

        pub fn notify_keys_updated(&self) -> Result<(), PlayerError> {
            self.drain_encrypted_tracks()
        }

        fn drain_encrypted_tracks(&self) -> Result<(), PlayerError> {
            if self.stopping.load(Ordering::Acquire) {
                return Ok(());
            }

            let (need_expose, mut eos_pipelines, decode_error, emit_waiting_for_key) = {
                let _op_guard = self.pipeline_op_lock.lock().unwrap();
                let mut ready_to_push: Vec<(Arc<TrackAppendPipeline>, Vec<u8>)> = Vec::new();
                let mut need_expose = false;
                let mut eos_pipelines: Vec<Arc<TrackAppendPipeline>> = Vec::new();
                let mut decode_error: Option<String> = None;
                let mut emit_waiting_for_key = false;

                {
                    let mut state = self.state.lock().unwrap();
                    let store = state.clearkey_store.clone();
                    let seek_epoch = state.seek_epoch;
                    let seek_target = state.seek_target;
                    let seek_rate = state.seek_rate;
                    for track in state.tracks.values_mut() {
                        while let Some(enc_seg) = track.pending_encrypted.front() {
                            let Some(ref store_ref) = store else {
                                if !track.waiting_for_key {
                                    track.waiting_for_key = true;
                                    emit_waiting_for_key = true;
                                }
                                break;
                            };
                            match cenc::decrypt_media_segment(
                                enc_seg,
                                &track.encryption_info,
                                store_ref,
                            ) {
                                Ok(clear_bytes) => {
                                    track.pending_encrypted.pop_front();
                                    track.waiting_for_key = false;
                                    track.has_data = true;
                                    track.dirty_since_flush = true;
                                    track.ended = false;
                                    if track.outputs.iter().all(|o| !o.is_exposed()) {
                                        track.pending_buffers.push_back(clear_bytes);
                                        need_expose = true;
                                    } else {
                                        let ap = if let Some(ref existing) = track.append_pipeline {
                                            existing.clone()
                                        } else {
                                            self.build_track_append_pipeline(
                                                track,
                                                seek_epoch,
                                                seek_target,
                                                seek_rate,
                                            )?
                                        };
                                        ready_to_push.push((ap, clear_bytes));
                                    }
                                },
                                Err(CencDecryptError::MissingKey(_)) => {
                                    if !track.waiting_for_key {
                                        track.waiting_for_key = true;
                                        emit_waiting_for_key = true;
                                    }
                                    break;
                                },
                                Err(CencDecryptError::InvalidData(msg)) => {
                                    track.pending_encrypted.pop_front();
                                    decode_error = Some(msg);
                                    break;
                                },
                            }
                        }

                        if track.pending_encrypted.is_empty() &&
                            track.pending_eos &&
                            track.outputs.iter().any(|o| o.is_exposed()) &&
                            !track.ended
                        {
                            track.pending_eos = false;
                            track.ended = true;
                            if let Some(ref ap) = track.append_pipeline {
                                eos_pipelines.push(ap.clone());
                            }
                        }
                    }
                }

                for (ap, bytes) in ready_to_push {
                    ap.push_bytes(bytes)?;
                }

                (need_expose, eos_pipelines, decode_error, emit_waiting_for_key)
            };

            if need_expose {
                self.maybe_expose_pads_and_finalize(false);
                let newly_eos: Vec<Arc<TrackAppendPipeline>> = {
                    let mut state = self.state.lock().unwrap();
                    let mut list = Vec::new();
                    for track in state.tracks.values_mut() {
                        if track.pending_encrypted.is_empty() &&
                            track.pending_eos &&
                            track.outputs.iter().any(|o| o.is_exposed()) &&
                            !track.ended
                        {
                            track.pending_eos = false;
                            track.ended = true;
                            if let Some(ref ap) = track.append_pipeline {
                                list.push(ap.clone());
                            }
                        }
                    }
                    list
                };
                eos_pipelines.extend(newly_eos);
            }

            for ap in eos_pipelines {
                let imm = ap.end_input();
                for appsrc in imm {
                    let _ = appsrc.end_of_stream();
                }
            }

            if emit_waiting_for_key {
                send_player_event(&self.observer, PlayerEvent::WaitingForKey);
            }

            if let Some(msg) = decode_error {
                send_player_event(
                    &self.observer,
                    PlayerEvent::Error(format!("CENC decryption error: {msg}")),
                );
                return Err(PlayerError::BufferPushFailed);
            }

            Ok(())
        }

        pub fn push_data(&self, source_buffer_id: u32, mut data: Vec<u8>) -> Result<(), PlayerError> {
            if data.is_empty() || self.stopping.load(Ordering::Acquire) {
                return Ok(());
            }

            let has_moov = contains_top_level_box(&data, *b"moov");
            let has_moof = contains_top_level_box(&data, *b"moof");
            let rewritten_init = if has_moov {
                cenc::rewrite_init_segment_to_clear(&data)
            } else {
                None
            };

            enum PushAction {
                Push(Option<(Arc<TrackAppendPipeline>, Vec<u8>)>),
                DrainEncrypted { emit_waiting: bool },
                InvalidData(String),
            }

            let post_action = {
                let _op_guard = self.pipeline_op_lock.lock().unwrap();
                let action = {
                    let mut state = self.state.lock().unwrap();
                    let store = state.clearkey_store.clone();
                    let seek_epoch = state.seek_epoch;
                    let seek_target = state.seek_target;
                    let seek_rate = state.seek_rate;
                    let Some(track) = state.tracks.get_mut(&source_buffer_id) else {
                        return Err(PlayerError::BufferPushFailed);
                    };

                    if let Some((clear_init, enc_map)) = rewritten_init {
                        track.encryption_info = enc_map;
                        data = clear_init;
                    } else if has_moov {
                        track.encryption_info.clear();
                    }

                    let exposed = track.outputs.iter().all(|o| o.is_exposed());

                    if !track.encryption_info.is_empty() && has_moof {
                        if !track.pending_encrypted.is_empty() {
                            track.pending_encrypted.push_back(data);
                            track.has_data = true;
                            PushAction::DrainEncrypted {
                                emit_waiting: false,
                            }
                        } else if let Some(ref store_ref) = store {
                            match cenc::decrypt_media_segment(
                                &data,
                                &track.encryption_info,
                                store_ref,
                            ) {
                                Ok(clear_bytes) => {
                                    track.waiting_for_key = false;
                                    track.has_data = true;
                                    track.dirty_since_flush = true;
                                    track.ended = false;
                                    if !exposed {
                                        track.pending_buffers.push_back(clear_bytes);
                                        PushAction::Push(None)
                                    } else {
                                        let ap = if let Some(ref existing) = track.append_pipeline {
                                            existing.clone()
                                        } else {
                                            self.build_track_append_pipeline(
                                                track,
                                                seek_epoch,
                                                seek_target,
                                                seek_rate,
                                            )?
                                        };
                                        PushAction::Push(Some((ap, clear_bytes)))
                                    }
                                },
                                Err(CencDecryptError::MissingKey(_)) => {
                                    let emit_waiting = !track.waiting_for_key;
                                    track.waiting_for_key = true;
                                    track.pending_encrypted.push_back(data);
                                    PushAction::DrainEncrypted { emit_waiting }
                                },
                                Err(CencDecryptError::InvalidData(msg)) => {
                                    PushAction::InvalidData(msg)
                                },
                            }
                        } else {
                            let emit_waiting = !track.waiting_for_key;
                            track.waiting_for_key = true;
                            track.pending_encrypted.push_back(data);
                            PushAction::DrainEncrypted { emit_waiting }
                        }
                    } else {
                        track.has_data = true;
                        track.dirty_since_flush = true;
                        track.ended = false;
                        if !exposed {
                            track.pending_buffers.push_back(data);
                            PushAction::Push(None)
                        } else {
                            let ap = if let Some(ref existing) = track.append_pipeline {
                                existing.clone()
                            } else {
                                self.build_track_append_pipeline(
                                    track,
                                    seek_epoch,
                                    seek_target,
                                    seek_rate,
                                )?
                            };
                            PushAction::Push(Some((ap, data)))
                        }
                    }
                };

                match action {
                    PushAction::Push(Some((ap, bytes))) => {
                        ap.push_bytes(bytes)?;
                        None
                    },
                    other => Some(other),
                }
            };

            if let Some(action) = post_action {
                match action {
                    PushAction::Push(None) => {
                        self.maybe_expose_pads_and_finalize(false);
                    },
                    PushAction::DrainEncrypted { emit_waiting } => {
                        if emit_waiting {
                            send_player_event(&self.observer, PlayerEvent::WaitingForKey);
                        }
                        self.drain_encrypted_tracks()?;
                    },
                    PushAction::InvalidData(msg) => {
                        send_player_event(
                            &self.observer,
                            PlayerEvent::Error(format!("CENC decryption error: {msg}")),
                        );
                        return Err(PlayerError::BufferPushFailed);
                    },
                    PushAction::Push(Some(_)) => unreachable!(),
                }
            }

            Ok(())
        }

        pub fn flush_track(&self, source_buffer_id: u32) -> Result<(), PlayerError> {
            if self.stopping.load(Ordering::Acquire) {
                return Ok(());
            }
            let _op_guard = self.pipeline_op_lock.lock().unwrap();
            let (appsrcs_to_flush, old_ap, flush_meta) = {
                let mut state = self.state.lock().unwrap();
                let seek_epoch = state.seek_epoch;
                let seek_target = state.seek_target;
                let seek_rate = state.seek_rate;
                let seek_seqnum = state.last_seek_seqnum;
                let Some(track) = state.tracks.get_mut(&source_buffer_id) else {
                    return Err(PlayerError::Backend(format!(
                        "Unknown MSE SourceBuffer {}",
                        source_buffer_id
                    )));
                };
                track.pending_buffers.clear();
                track.pending_encrypted.clear();
                track.waiting_for_key = false;
                track.pending_eos = false;
                track.ended = false;
                let needs_flush = track
                    .outputs
                    .iter()
                    .any(|o| o.is_exposed() && (o.flushed_epoch < seek_epoch || track.dirty_since_flush));
                track.dirty_since_flush = false;
                for out in &mut track.outputs {
                    out.flushed_epoch = seek_epoch;
                }
                if needs_flush {
                    let old_ap = track.append_pipeline.take();
                    let appsrcs: Vec<gstreamer_app::AppSrc> = track
                        .outputs
                        .iter()
                        .filter(|o| o.is_exposed())
                        .map(|o| o.appsrc.clone())
                        .collect();
                    (
                        appsrcs,
                        old_ap,
                        Some((seek_epoch, seek_target, seek_rate, seek_seqnum)),
                    )
                } else {
                    (Vec::new(), None, None)
                }
            };

            let Some((seek_epoch, seek_target, seek_rate, seek_seqnum)) = flush_meta else {
                return Ok(());
            };

            for appsrc in &appsrcs_to_flush {
                let ev = match seek_seqnum {
                    Some(seqnum) => gstreamer::event::FlushStart::builder().seqnum(seqnum).build(),
                    None => gstreamer::event::FlushStart::new(),
                };
                appsrc.send_event(ev);
            }
            if let Some(old) = old_ap {
                old.stop();
            }
            for appsrc in &appsrcs_to_flush {
                let ev = match seek_seqnum {
                    Some(seqnum) => {
                        gstreamer::event::FlushStop::builder(true).seqnum(seqnum).build()
                    },
                    None => gstreamer::event::FlushStop::builder(true).build(),
                };
                appsrc.send_event(ev);
                reset_unnegotiated_appsrc_caps(appsrc);
            }

            if self.stopping.load(Ordering::Acquire) {
                return Ok(());
            }

            let new_ap = {
                let mut state = self.state.lock().unwrap();
                if state.seek_epoch == seek_epoch
                    && let Some(track) = state.tracks.get_mut(&source_buffer_id)
                    && track.outputs.iter().any(|o| o.is_exposed())
                {
                    Some(self.build_track_append_pipeline(
                        track,
                        seek_epoch,
                        seek_target,
                        seek_rate,
                    )?)
                } else {
                    None
                }
            };
            if let Some(new_ap) = new_ap {
                new_ap.start();
            }

            Ok(())
        }

        pub fn end_of_stream(
            &self,
            error: Option<MseEndOfStreamError>,
        ) -> Result<(), PlayerError> {
            if self.stopping.load(Ordering::Acquire) {
                return Ok(());
            }
            self.maybe_expose_pads_and_finalize(true);

            {
                let _op_guard = self.pipeline_op_lock.lock().unwrap();
                let (pipelines_to_end, direct_appsrcs_to_end): (
                    Vec<Arc<TrackAppendPipeline>>,
                    Vec<gstreamer_app::AppSrc>,
                ) = {
                    let mut state = self.state.lock().unwrap();
                    let mut pipe_list = Vec::new();
                    let mut direct_list = Vec::new();
                    for track in state.tracks.values_mut() {
                        if !track.pending_encrypted.is_empty() {
                            track.pending_eos = true;
                        } else if track.outputs.iter().any(|o| o.is_exposed()) && !track.ended {
                            track.ended = true;
                            if let Some(ref ap) = track.append_pipeline {
                                pipe_list.push(ap.clone());
                            } else {
                                for out in &track.outputs {
                                    if out.is_exposed() {
                                        direct_list.push(out.appsrc.clone());
                                    }
                                }
                            }
                        }
                    }
                    (pipe_list, direct_list)
                };

                let mut immediate_appsrcs = direct_appsrcs_to_end;
                for ap in pipelines_to_end {
                    immediate_appsrcs.extend(ap.end_input());
                }

                for appsrc in immediate_appsrcs {
                    if let Err(err) = appsrc.end_of_stream() &&
                        !matches!(
                            err,
                            gstreamer::FlowError::Eos | gstreamer::FlowError::Flushing
                        )
                    {
                        return Err(PlayerError::EOSFailed);
                    }
                }
            }

            if let Some(err) = error {
                let msg = match err {
                    MseEndOfStreamError::Network => "MSE endOfStream(network) error",
                    MseEndOfStreamError::Decode => "MSE endOfStream(decode) error",
                };
                send_player_event(&self.observer, PlayerEvent::Error(msg.to_owned()));
            }

            Ok(())
        }

        pub fn set_duration(&self, duration: Option<f64>) -> Result<(), PlayerError> {
            let normalized = match duration {
                Some(d) if d.is_nan() || d < 0.0 => {
                    return Err(PlayerError::Backend(format!(
                        "Invalid MSE duration: {d}"
                    )));
                },
                Some(d) if d.is_finite() && d < 1e12 => Some(d),
                _ => None,
            };

            {
                let mut state = self.state.lock().unwrap();
                state.duration_set = true;
                state.duration = normalized;
            }

            let _ = self.obj().post_message(
                gstreamer::message::DurationChanged::builder()
                    .src(&*self.obj())
                    .build(),
            );
            Ok(())
        }

        pub fn set_live_seekable_range(&self, start: f64, end: f64) -> Result<(), PlayerError> {
            if start.is_nan() || end.is_nan() || !start.is_finite() || !end.is_finite() ||
                start < 0.0 ||
                end < start
            {
                return Err(PlayerError::Backend(format!(
                    "Invalid MSE live seekable range [{start}, {end}]"
                )));
            }

            let range = if start == 0.0 && end == 0.0 {
                None
            } else {
                Some((start, end))
            };
            self.state.lock().unwrap().live_seekable_range = range;
            Ok(())
        }

        fn maybe_expose_pads_and_finalize(&self, force_eos: bool) {
            if self.stopping.load(Ordering::Acquire) {
                return;
            }
            let (specs, fire_no_more_pads) = {
                let mut state = self.state.lock().unwrap();

                let target_ids: Vec<u32> = if !state.committed_tracks.is_empty() {
                    state
                        .committed_tracks
                        .keys()
                        .copied()
                        .filter(|id| state.tracks.contains_key(id))
                        .collect()
                } else if force_eos {
                    state.tracks.keys().copied().collect()
                } else {
                    return;
                };

                if target_ids.is_empty() {
                    return;
                }

                if !force_eos {
                    if !state.tracks_committed {
                        return;
                    }
                    let all_have_init_data = target_ids
                        .iter()
                        .all(|id| state.tracks.get(id).is_some_and(|t| t.has_data));
                    if !all_have_init_data {
                        return;
                    }
                } else if !state.tracks.values().any(|t| t.has_data) && state.pads_finalized {
                    return;
                }

                let mut specs = Vec::new();
                for id in target_ids {
                    if let Some(track) = state.tracks.get(&id) {
                        for out in &track.outputs {
                            if !out.is_exposed() {
                                specs.push(ExposedPadSpec {
                                    id: track.id,
                                    slot_idx: out.slot_idx,
                                    kind: out.kind,
                                    appsrc: out.appsrc.clone(),
                                });
                            }
                        }
                    }
                }

                let fire_no_more_pads = !state.pads_finalized;
                if fire_no_more_pads {
                    state.pads_finalized = true;
                }

                (specs, fire_no_more_pads)
            };

            if specs.is_empty() && !fire_no_more_pads {
                return;
            }

            let bin = self.obj();
            let mut added_pads: Vec<(u32, usize, gstreamer::GhostPad, gstreamer_app::AppSrc)> =
                Vec::with_capacity(specs.len());

            for spec in specs {
                if spec.appsrc.parent().is_none() {
                    if let Err(err) = bin.add(&spec.appsrc) {
                        gstreamer::warning!(
                            self.cat,
                            obj = &*bin,
                            "Could not add MSE appsrc {} to bin: {:?}",
                            spec.id,
                            err
                        );
                        continue;
                    }
                }

                let pad_suffix = if spec.slot_idx == 0 {
                    format!("{}", spec.id)
                } else {
                    format!("{}_{}", spec.id, spec.slot_idx)
                };
                let (template, pad_name) = match spec.kind {
                    Some(MseTrackKind::Audio) => {
                        (&*AUDIO_SRC_PAD_TEMPLATE, format!("audio_src_{pad_suffix}"))
                    },
                    Some(MseTrackKind::Video) => {
                        (&*VIDEO_SRC_PAD_TEMPLATE, format!("video_src_{pad_suffix}"))
                    },
                    Some(MseTrackKind::Text) => {
                        (&*TEXT_SRC_PAD_TEMPLATE, format!("text_src_{pad_suffix}"))
                    },
                    None => (&*GENERIC_SRC_PAD_TEMPLATE, format!("src_{pad_suffix}")),
                };

                let track_id = spec.id;
                let ghost_pad = gstreamer::GhostPad::builder_from_template(template)
                    .name(&pad_name)
                    .query_function(|pad, parent, query| {
                        Self::catch_panic_pad_function(
                            parent,
                            || false,
                            |src| src.handle_pad_query(pad, query),
                        )
                    })
                    .event_function(move |pad, parent, event| {
                        Self::catch_panic_pad_function(
                            parent,
                            || false,
                            |src| src.handle_pad_event(track_id, pad, event),
                        )
                    })
                    .build();

                let target_pad = spec
                    .appsrc
                    .static_pad("src")
                    .expect("AppSrc always has a static src pad");
                if let Err(err) = ghost_pad.set_target(Some(&target_pad)) {
                    gstreamer::warning!(
                        self.cat,
                        obj = &*bin,
                        "Could not set target on GhostPad {}: {:?}",
                        pad_name,
                        err
                    );
                    continue;
                }
                if let Err(err) = ghost_pad.set_active(true) {
                    gstreamer::warning!(
                        self.cat,
                        obj = &*bin,
                        "Could not activate GhostPad {}: {:?}",
                        pad_name,
                        err
                    );
                }
                if let Err(err) = bin.add_pad(&ghost_pad) {
                    gstreamer::warning!(
                        self.cat,
                        obj = &*bin,
                        "Could not add GhostPad {} to bin: {:?}",
                        pad_name,
                        err
                    );
                    continue;
                }

                added_pads.push((spec.id, spec.slot_idx, ghost_pad, spec.appsrc));
            }

            if fire_no_more_pads {
                bin.no_more_pads();
            }

            // Now that urisourcebin/decodebin3 have linked the GhostPads, serialize under
            // pipeline_op_lock while syncing AppSrc states with the parent bin, marking
            // outputs exposed, and draining pre-exposure chunks (init segments first) so
            // concurrent push_data/seek calls cannot race ahead of init segments or state sync.
            let _op_guard = self.pipeline_op_lock.lock().unwrap();
            for (_, _, _, appsrc) in &added_pads {
                let _ = appsrc.sync_state_with_parent();
            }

            let mut drained_chunks: Vec<(Arc<TrackAppendPipeline>, VecDeque<Vec<u8>>)> =
                Vec::with_capacity(added_pads.len());
            {
                let mut state = self.state.lock().unwrap();
                let seek_epoch = state.seek_epoch;
                let seek_target = state.seek_target;
                let seek_rate = state.seek_rate;
                for (id, slot_idx, ghost_pad, _) in &added_pads {
                    if let Some(track) = state.tracks.get_mut(id) {
                        if let Some(out) = track.outputs.get_mut(*slot_idx) {
                            out.ghost_pad = Some(ghost_pad.clone());
                        }
                        if track.outputs.iter().all(|o| o.is_exposed()) {
                            let pending = std::mem::take(&mut track.pending_buffers);
                            if !pending.is_empty() {
                                let ap = if let Some(ref existing) = track.append_pipeline {
                                    Ok(existing.clone())
                                } else {
                                    self.build_track_append_pipeline(
                                        track,
                                        seek_epoch,
                                        seek_target,
                                        seek_rate,
                                    )
                                };
                                if let Ok(ap) = ap {
                                    drained_chunks.push((ap, pending));
                                }
                            }
                        }
                    }
                }
            }

            for (ap, chunks) in drained_chunks {
                ap.start();
                for chunk in chunks {
                    if self.stopping.load(Ordering::Acquire) {
                        return;
                    }
                    let _ = ap.push_bytes(chunk);
                }
            }
        }

        fn handle_pad_query(&self, pad: &gstreamer::GhostPad, query: &mut gstreamer::QueryRef) -> bool {
            match query.view_mut() {
                gstreamer::QueryViewMut::Duration(ref mut q) => {
                    if q.format() == gstreamer::Format::Time {
                        let dur = self.state.lock().unwrap().duration;
                        match dur.and_then(secs_to_clocktime) {
                            Some(ct) => q.set(ct),
                            None => q.set(gstreamer::ClockTime::NONE),
                        }
                        return true;
                    }
                    gstreamer::Pad::query_default(pad, Some(&*self.obj()), query)
                },
                gstreamer::QueryViewMut::Seeking(ref mut q) => {
                    if q.format() == gstreamer::Format::Time {
                        let state = self.state.lock().unwrap();
                        if let Some((start_s, end_s)) = state.live_seekable_range {
                            let start_ct =
                                secs_to_clocktime(start_s).unwrap_or(gstreamer::ClockTime::ZERO);
                            let end_ct = secs_to_clocktime(end_s);
                            q.set(true, Some(start_ct), end_ct);
                        } else if let Some(dur_s) = state.duration {
                            let end_ct = secs_to_clocktime(dur_s);
                            q.set(true, Some(gstreamer::ClockTime::ZERO), end_ct);
                        } else {
                            q.set(
                                true,
                                Some(gstreamer::ClockTime::ZERO),
                                gstreamer::ClockTime::NONE,
                            );
                        }
                        return true;
                    }
                    gstreamer::Pad::query_default(pad, Some(&*self.obj()), query)
                },
                _ => gstreamer::Pad::query_default(pad, Some(&*self.obj()), query),
            }
        }

        fn handle_pad_event(
            &self,
            _track_id: u32,
            pad: &gstreamer::GhostPad,
            event: gstreamer::Event,
        ) -> bool {
            if self.stopping.load(Ordering::Acquire) {
                return gstreamer::Pad::event_default(pad, Some(&*self.obj()), event);
            }
            if let gstreamer::EventView::Seek(seek_ev) = event.view() {
                if let gstreamer::GenericFormattedValue::Time(Some(start_time)) = seek_ev.start() {
                    let target_secs = start_time.seconds_f64();
                    let raw_rate = seek_ev.rate();
                    let seek_rate = if raw_rate.is_finite() && raw_rate != 0.0 {
                        raw_rate
                    } else {
                        1.0
                    };
                    let seqnum = event.seqnum();

                    let emit_seek = {
                        let _op_guard = self.pipeline_op_lock.lock().unwrap();
                        let (emit_seek, current_epoch, appsrcs_to_flush, old_pipes, exposed_track_ids) = {
                            let mut state = self.state.lock().unwrap();
                            let emit = state.last_seek_seqnum != Some(seqnum);
                            let mut flush_appsrcs = Vec::new();
                            let mut stopped_pipes = Vec::new();
                            let mut exposed_ids = Vec::new();
                            let mut epoch = state.seek_epoch;

                            if emit {
                                state.last_seek_seqnum = Some(seqnum);
                                state.seek_epoch = state.seek_epoch.wrapping_add(1);
                                state.seek_target = start_time;
                                state.seek_rate = seek_rate;
                                state.pending_seek = Some(target_secs);
                                epoch = state.seek_epoch;

                                // Playbin3/decodebin3 often delivers GST_EVENT_SEEK to a single
                                // upstream GhostPad; flush all exposed MSE tracks together on each
                                // new seek seqnum so audio and video remain synchronized.
                                let ids: Vec<u32> = state.tracks.keys().copied().collect();
                                for id in ids {
                                    if let Some(track) = state.tracks.get_mut(&id) {
                                        track.ended = false;
                                        track.pending_buffers.clear();
                                        track.pending_encrypted.clear();
                                        track.waiting_for_key = false;
                                        track.pending_eos = false;
                                        track.dirty_since_flush = false;
                                        if let Some(old_ap) = track.append_pipeline.take() {
                                            stopped_pipes.push(old_ap);
                                        }
                                        let mut track_exposed = false;
                                        for out in &mut track.outputs {
                                            out.flushed_epoch = epoch;
                                            if out.is_exposed() {
                                                track_exposed = true;
                                                flush_appsrcs.push(out.appsrc.clone());
                                            }
                                        }
                                        if track_exposed {
                                            exposed_ids.push(id);
                                        }
                                    }
                                }
                            }

                            (emit, epoch, flush_appsrcs, stopped_pipes, exposed_ids)
                        };

                        if emit_seek {
                            *self.pre_exposure_seek_notify.lock().unwrap() = None;
                            for appsrc in &appsrcs_to_flush {
                                appsrc.send_event(
                                    gstreamer::event::FlushStart::builder()
                                        .seqnum(seqnum)
                                        .build(),
                                );
                            }
                            for old_ap in old_pipes {
                                old_ap.stop();
                            }
                            for appsrc in &appsrcs_to_flush {
                                appsrc.send_event(
                                    gstreamer::event::FlushStop::builder(true)
                                        .seqnum(seqnum)
                                        .build(),
                                );
                                reset_unnegotiated_appsrc_caps(appsrc);
                            }

                            if !self.stopping.load(Ordering::Acquire) {
                                let new_pipes: Vec<Arc<TrackAppendPipeline>> = {
                                    let mut state = self.state.lock().unwrap();
                                    let mut pipes = Vec::with_capacity(exposed_track_ids.len());
                                    if state.seek_epoch == current_epoch {
                                        for id in exposed_track_ids {
                                            if let Some(track) = state.tracks.get_mut(&id)
                                                && track.outputs.iter().any(|o| o.is_exposed())
                                                && let Ok(new_ap) = self.build_track_append_pipeline(
                                                    track,
                                                    current_epoch,
                                                    start_time,
                                                    seek_rate,
                                                )
                                            {
                                                pipes.push(new_ap);
                                            }
                                        }
                                    }
                                    pipes
                                };
                                for new_ap in new_pipes {
                                    new_ap.start();
                                }
                            }
                        }

                        emit_seek
                    };

                    if emit_seek {
                        send_player_event(&self.observer, PlayerEvent::MseSeek(target_secs));
                    }
                    return true;
                }
            }

            gstreamer::Pad::event_default(pad, Some(&*self.obj()), event)
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ServoMediaSourceSrc {
        const NAME: &'static str = "ServoMediaSourceSrc";
        type Type = super::ServoMediaSourceSrc;
        type ParentType = gstreamer::Bin;
        type Interfaces = (gstreamer::URIHandler,);

        fn with_class(_klass: &Self::Class) -> Self {
            Self {
                cat: gstreamer::DebugCategory::new(
                    "servomediasourcesrc",
                    gstreamer::DebugColorFlags::empty(),
                    Some("Servo MediaSource source"),
                ),
                pipeline_op_lock: Mutex::new(()),
                state: Mutex::new(SourceState::default()),
                observer: Arc::new(Mutex::new(None)),
                pre_exposure_seek_notify: Arc::new(Mutex::new(None)),
                stopping: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    impl ObjectImpl for ServoMediaSourceSrc {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj()
                .set_element_flags(gstreamer::ElementFlags::SOURCE);
        }
    }

    impl GstObjectImpl for ServoMediaSourceSrc {}

    impl ElementImpl for ServoMediaSourceSrc {
        fn metadata() -> Option<&'static gstreamer::subclass::ElementMetadata> {
            static ELEMENT_METADATA: LazyLock<gstreamer::subclass::ElementMetadata> =
                LazyLock::new(|| {
                    gstreamer::subclass::ElementMetadata::new(
                        "Servo MediaSource Source",
                        "Source/Audio/Video",
                        "Feed player with Media Source Extensions (MSE) container segments",
                        "Servo developers",
                    )
                });
            Some(&*ELEMENT_METADATA)
        }

        fn pad_templates() -> &'static [gstreamer::PadTemplate] {
            static PAD_TEMPLATES: LazyLock<Vec<gstreamer::PadTemplate>> = LazyLock::new(|| {
                vec![
                    AUDIO_SRC_PAD_TEMPLATE.clone(),
                    VIDEO_SRC_PAD_TEMPLATE.clone(),
                    TEXT_SRC_PAD_TEMPLATE.clone(),
                    GENERIC_SRC_PAD_TEMPLATE.clone(),
                ]
            });
            PAD_TEMPLATES.as_ref()
        }
    }

    impl BinImpl for ServoMediaSourceSrc {}

    impl URIHandlerImpl for ServoMediaSourceSrc {
        const URI_TYPE: gstreamer::URIType = gstreamer::URIType::Src;

        fn protocols() -> &'static [&'static str] {
            &["mediasource"]
        }

        fn uri(&self) -> Option<String> {
            Some("mediasource://".to_string())
        }

        fn set_uri(&self, uri: &str) -> Result<(), glib::Error> {
            if let Ok(parsed) = Url::parse(uri) &&
                parsed.scheme() == "mediasource"
            {
                return Ok(());
            }
            Err(glib::Error::new(
                gstreamer::URIError::BadUri,
                &format!("Invalid MediaSource URI '{uri}'"),
            ))
        }
    }
}

glib::wrapper! {
    pub struct ServoMediaSourceSrc(ObjectSubclass<imp::ServoMediaSourceSrc>)
        @extends gstreamer::Bin, gstreamer::Element, gstreamer::Object, @implements gstreamer::URIHandler;
}

unsafe impl Send for ServoMediaSourceSrc {}
unsafe impl Sync for ServoMediaSourceSrc {}

impl ServoMediaSourceSrc {
    pub fn set_observer(&self, observer: Arc<Mutex<GenericCallback<PlayerEvent>>>) {
        self.imp().set_observer(observer);
    }

    pub fn duration(&self) -> Option<f64> {
        self.imp().duration()
    }

    pub fn has_explicit_duration(&self) -> bool {
        self.imp().has_explicit_duration()
    }

    pub fn prepare_stop(&self) {
        self.imp().prepare_stop();
    }

    pub fn live_seekable_range(&self) -> Option<(f64, f64)> {
        self.imp().live_seekable_range()
    }

    pub fn pads_finalized(&self) -> bool {
        self.imp().pads_finalized()
    }

    pub fn notify_seek(&self, target_secs: f64) {
        self.imp().notify_seek(target_secs);
    }

    pub fn is_seek_in_range(&self, time: f64) -> bool {
        self.imp().is_seek_in_range(time)
    }

    pub fn add_source_buffer(&self, id: u32, mime_type: &str) -> Result<(), PlayerError> {
        self.imp().add_source_buffer(id, mime_type)
    }

    pub fn remove_source_buffer(&self, id: u32) -> Result<(), PlayerError> {
        self.imp().remove_source_buffer(id)
    }

    pub fn commit_tracks(&self, tracks: &[MseTrackDescriptor]) -> Result<(), PlayerError> {
        self.imp().commit_tracks(tracks)
    }

    pub fn push_data(&self, source_buffer_id: u32, data: Vec<u8>) -> Result<(), PlayerError> {
        self.imp().push_data(source_buffer_id, data)
    }

    pub fn flush_track(&self, source_buffer_id: u32) -> Result<(), PlayerError> {
        self.imp().flush_track(source_buffer_id)
    }

    pub fn end_of_stream(&self, error: Option<MseEndOfStreamError>) -> Result<(), PlayerError> {
        self.imp().end_of_stream(error)
    }

    pub fn set_duration(&self, duration: Option<f64>) -> Result<(), PlayerError> {
        self.imp().set_duration(duration)
    }

    pub fn set_live_seekable_range(&self, start: f64, end: f64) -> Result<(), PlayerError> {
        self.imp().set_live_seekable_range(start, end)
    }

    pub fn set_clearkey_store(&self, store: Option<ClearKeyStore>) -> Result<(), PlayerError> {
        self.imp().set_clearkey_store(store)
    }

    pub fn notify_keys_updated(&self) -> Result<(), PlayerError> {
        self.imp().notify_keys_updated()
    }
}

pub fn register_servo_media_source_src() -> Result<(), glib::BoolError> {
    let mut err_out: Option<glib::BoolError> = None;
    REGISTER_MSE_SRC.call_once(|| {
        if let Err(err) = gstreamer::Element::register(
            None,
            "servomediasourcesrc",
            gstreamer::Rank::NONE,
            ServoMediaSourceSrc::static_type(),
        ) {
            err_out = Some(err);
        }
    });
    match err_out {
        Some(err) => Err(err),
        None => Ok(()),
    }
}
