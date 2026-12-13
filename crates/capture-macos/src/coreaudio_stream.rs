#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::core::{
    StorageLimits,
    manager::{NativeTreeMixTopology, StorageBudget, StorageReservation},
    measurements::Trace,
    ordering::{self, ControlHandle, Failure, Overflow, Producer, Stop},
    reads::{Cancellation, ReadError, ReadResult, ReadStream},
    schema::{
        ByteOrder, CaptureTarget, Channel, Format, Header, Layout, Loss, OnRootExit,
        ProcessIdentity, ProcessScope, Provenance, SampleType, Stamp, TargetKind,
    },
    storage::Pool,
    stream_runtime::{
        EndReason, ReadySignal, StreamReadContext, WorkerLifecycle, endpoint_clock_domain,
        poll_read_stream, poll_read_stream_into, signal_stream_stop,
    },
    traits::{AudioStreamBackend, CapabilityError, TimingRequirement, TopologyControllerBackend},
};
use crate::discovery::collect_targeted_coreaudio_process_objects;
use crate::proc_info::pid_belongs_to_target;
use std::collections::BTreeSet;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(crate) const POOL_SLOTS: usize = 8;
pub(crate) const QUEUE_SLOTS: usize = 4;
pub(crate) const MAX_FRAMES_PER_SLOT: usize = 4096;
pub(crate) const SESSION_METADATA_BYTES: usize = 16_384;
pub(crate) const MAX_MACOS_NATIVE_CHANNELS: u32 = 32;
pub(crate) const MIN_MACOS_SAMPLE_RATE_HZ: u32 = 8_000;
pub(crate) const MAX_MACOS_SAMPLE_RATE_HZ: u32 = 384_000;

/// Validate native macOS float32 LPCM `(rate_hz, channels)` without clamping.
pub fn validate_macos_native_f32_format(
    rate_hz: u32,
    channels: u32,
) -> Result<Arc<Format>, CapabilityError> {
    if !(1..=MAX_MACOS_NATIVE_CHANNELS).contains(&channels)
        || !(MIN_MACOS_SAMPLE_RATE_HZ..=MAX_MACOS_SAMPLE_RATE_HZ).contains(&rate_hz)
    {
        return Err(CapabilityError::UnsupportedFormat);
    }
    let ch_u16 = u16::try_from(channels).map_err(|_| CapabilityError::UnsupportedFormat)?;
    let layout = match ch_u16 {
        1 => Layout::Known(Arc::from([Channel::Mono])),
        2 => Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
        _ => Layout::Unknown,
    };
    Format::new(SampleType::F32, ByteOrder::Little, rate_hz, ch_u16, layout)
        .map(Arc::new)
        .map_err(|_| CapabilityError::UnsupportedFormat)
}

/// Advance packet timestamps monotonically across `> MAX_FRAMES_PER_SLOT` sub-chunks.
#[inline]
pub fn advance_split_chunk_timestamp_ns(
    base_timestamp_ns: Option<u64>,
    frame_offset: usize,
    rate_hz: u32,
) -> Option<u64> {
    let base = base_timestamp_ns?;
    if frame_offset == 0 {
        return Some(base);
    }
    let delta_ns = ((frame_offset as u128) * 1_000_000_000u128) / u128::from(rate_hz.max(1));
    Some(base.saturating_add(delta_ns.min(u128::from(u64::MAX)) as u64))
}

/// Pack planar or interleaved samples into interleaved bytes without heap allocation.
pub fn pack_planar_or_interleaved_f32_into_bytes(
    channel_planes: &[(&[f32], usize)],
    frames: usize,
    total_channels: usize,
    dst_interleaved_bytes: &mut [u8],
) -> Result<usize, CapabilityError> {
    if frames == 0 || total_channels == 0 {
        return Ok(0);
    }
    let total_samples = frames
        .checked_mul(total_channels)
        .ok_or(CapabilityError::InvalidTarget)?;
    let required_bytes = total_samples
        .checked_mul(4)
        .ok_or(CapabilityError::InvalidTarget)?;
    if dst_interleaved_bytes.len() < required_bytes {
        return Err(CapabilityError::CapacityExceeded);
    }

    if channel_planes.len() == 1 && channel_planes[0].1 == total_channels {
        let plane = channel_planes[0].0;
        if plane.len() < total_samples {
            return Err(CapabilityError::InvalidTarget);
        }
        for (i, &sample) in plane[..total_samples].iter().enumerate() {
            let clean = if sample.is_finite() { sample } else { 0.0 };
            dst_interleaved_bytes[i * 4..(i + 1) * 4].copy_from_slice(&clean.to_le_bytes());
        }
        return Ok(required_bytes);
    }

    let mut ch_sum = 0usize;
    for &(plane, chs) in channel_planes {
        if chs == 0 || plane.len() < frames.saturating_mul(chs) {
            return Err(CapabilityError::InvalidTarget);
        }
        ch_sum += chs;
    }
    if ch_sum != total_channels {
        return Err(CapabilityError::InvalidTarget);
    }

    for frame in 0..frames {
        let mut out_ch = 0usize;
        for &(plane, chs) in channel_planes {
            let base = frame * chs;
            for c in 0..chs {
                let sample = plane[base + c];
                let clean = if sample.is_finite() { sample } else { 0.0 };
                let byte_idx = (frame * total_channels + out_ch) * 4;
                dst_interleaved_bytes[byte_idx..byte_idx + 4].copy_from_slice(&clean.to_le_bytes());
                out_ch += 1;
            }
        }
    }
    Ok(required_bytes)
}

pub fn mac_input_clock_domain(device_uid: &str) -> u64 {
    endpoint_clock_domain(device_uid, 3)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_macos_packet(
    producer: &mut Producer,
    bytes: &[u8],
    silent: bool,
    discontinuity: bool,
    frames: usize,
    timestamp_ns: Option<u64>,
    clock_domain: u64,
    sequence: &mut u64,
    segment: &mut u64,
    frame_cursor: &mut u64,
    policy: Overflow,
    acquired: Option<Instant>,
) {
    if discontinuity {
        *sequence = sequence.saturating_add(1);
        *segment = segment.saturating_add(1);
        let _ = producer.gap(
            *sequence,
            *segment,
            Loss {
                frames: None,
                rate_hz: producer.pool().format().rate(),
            },
        );
    }
    *sequence = sequence.saturating_add(1);
    if let Some(acq) = acquired
        && let Some(trace) = producer.trace()
    {
        trace.record_at(crate::core::measurements::Stage::Acquired, *sequence, acq);
    }
    let pos = *frame_cursor;
    *frame_cursor = frame_cursor.saturating_add(frames as u64);
    let header = Header {
        sequence: *sequence,
        segment: *segment,
        generation: producer.pool().generation(),
        frames,
        sample_position: Some(pos),
        timestamp: timestamp_ns.filter(|&ns| ns > 0).map(|ns| Stamp {
            ticks: ns,
            ticks_per_second: 1_000_000_000,
            clock_domain,
            provenance: Provenance::Native,
            uncertainty_ns: None,
        }),
    };
    if silent {
        let _ = producer.offer_silence(header, policy);
    } else {
        let _ = producer.offer(bytes, header, policy);
    }
}

/// Manager-owned Core Audio native graph topology controller.
pub struct PlatformTopologyController {
    targets: Vec<CaptureTarget>,
    shared_targets: Arc<Mutex<Vec<CaptureTarget>>>,
    topology: Arc<Mutex<NativeTreeMixTopology>>,
    dirty: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    active_objects_count: Arc<AtomicU64>,
    update_count: Arc<AtomicU64>,
}

impl PlatformTopologyController {
    pub fn active_objects_count(&self) -> u64 {
        self.active_objects_count.load(SeqCst)
    }

    pub fn update_count(&self) -> u64 {
        self.update_count.load(SeqCst)
    }

    pub(crate) fn is_finished(&self) -> bool {
        let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(JoinHandle::is_finished) {
            let _ = guard.take().unwrap().join();
        }
        guard.is_none()
    }

    /// Update the tap's process objects without reopening the stream, preserving shared `AudioObjectID`s.
    pub(crate) fn update_targets_with_stream(
        &mut self,
        new_targets: Vec<CaptureTarget>,
        stream: &CoreAudioTapStream,
    ) -> Result<Vec<Arc<str>>, CapabilityError> {
        if new_targets.is_empty() {
            return Err(CapabilityError::InvalidTarget);
        }
        let mut old_used = vec![false; self.targets.len()];
        let mut mapping = Vec::with_capacity(new_targets.len());
        for target in &new_targets {
            let mut matched = None;
            for (old_idx, old_target) in self.targets.iter().enumerate() {
                if !old_used[old_idx]
                    && old_target.id() == target.id()
                    && old_target.scope() == target.scope()
                {
                    old_used[old_idx] = true;
                    matched = Some(old_idx);
                    break;
                }
            }
            mapping.push(matched);
        }

        let (unlinked, objs) = {
            let mut shared = self
                .shared_targets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut topo = self.topology.lock().unwrap_or_else(|e| e.into_inner());
            let unlinked = topo.reconfigure_targets(&mapping);
            let objs = reconcile_target_audio_objects(&new_targets, &mut topo)?;
            *shared = new_targets.clone();
            self.active_objects_count
                .store(topo.active_link_count() as u64, SeqCst);
            (unlinked, objs)
        };

        #[cfg(target_os = "macos")]
        if stream.update_tap_process_objects(&objs).is_ok() {
            self.update_count.fetch_add(1, SeqCst);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = &objs;
            self.update_count.fetch_add(1, SeqCst);
        }

        let next_root = if new_targets.len() == 1 {
            new_targets[0].process_identity()
        } else {
            None
        };
        stream.set_root_identity(next_root);

        self.dirty.store(true, SeqCst);
        if let Some(ref handle) = *self.worker.lock().unwrap_or_else(|e| e.into_inner()) {
            handle.thread().unpark();
        }
        self.targets = new_targets;
        Ok(unlinked)
    }
}

impl TopologyControllerBackend for PlatformTopologyController {
    #[inline]
    fn targets(&self) -> &[CaptureTarget] {
        &self.targets
    }

    fn active_topology_link_count(&self) -> usize {
        self.topology
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_link_count()
    }

    fn retire_target(&self, target_index: usize) -> Vec<Arc<str>> {
        let removed = self
            .topology
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retire_target(target_index);
        self.active_objects_count.store(
            self.topology
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_link_count() as u64,
            SeqCst,
        );
        self.dirty.store(true, SeqCst);
        if let Some(ref handle) = *self.worker.lock().unwrap_or_else(|e| e.into_inner()) {
            handle.thread().unpark();
        }
        removed
    }

    fn shutdown(&self) {
        self.stop.store(true, SeqCst);
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

impl Drop for PlatformTopologyController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn collect_target_roots_and_scope(
    targets: &[CaptureTarget],
) -> Result<(Vec<u32>, bool), CapabilityError> {
    let mut roots = Vec::with_capacity(targets.len());
    let mut include_tree = false;
    for target in targets {
        if !matches!(target.kind(), TargetKind::Process | TargetKind::Application) {
            continue;
        }
        let root_id = target
            .process_identity()
            .ok_or(CapabilityError::InvalidTarget)?;
        roots.push(root_id.pid);
        if target.scope() != ProcessScope::Exact {
            include_tree = true;
        }
    }
    Ok((roots, include_tree))
}

/// Resolve live Core Audio process objects for the targets and register them in the topology.
pub fn reconcile_target_audio_objects(
    targets: &[CaptureTarget],
    topology: &mut NativeTreeMixTopology,
) -> Result<Vec<u32>, CapabilityError> {
    let (roots, include_tree) = collect_target_roots_and_scope(targets)?;
    let (proc_table, live_objs) = collect_targeted_coreaudio_process_objects(&roots, include_tree)?;
    let mut unique_objs = BTreeSet::new();
    for (target_idx, target) in targets.iter().enumerate() {
        if !matches!(target.kind(), TargetKind::Process | TargetKind::Application) {
            continue;
        }
        let root_id = target
            .process_identity()
            .ok_or(CapabilityError::InvalidTarget)?;
        let exact_only = target.scope() == ProcessScope::Exact;
        let _ = pid_belongs_to_target(&proc_table, root_id, true, root_id.pid)?;

        for &(object_id, obj_pid, _start_us) in &live_objs {
            if pid_belongs_to_target(&proc_table, root_id, exact_only, obj_pid)? {
                let key = format!("ca-obj-{object_id}");
                let _ = topology.attach_source(target_idx, key);
                unique_objs.insert(object_id);
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(direct_obj) = crate::native_bridge::translate_pid_to_process_object(root_id.pid)
            && proc_table.contains_key(&root_id.pid)
        {
            let key = format!("ca-obj-{direct_obj}");
            let _ = topology.attach_source(target_idx, key);
            unique_objs.insert(direct_obj);
        }
    }
    Ok(unique_objs.into_iter().collect())
}

fn reconcile_runtime_target_audio_objects(
    targets: &[CaptureTarget],
    topology: &mut NativeTreeMixTopology,
) -> Result<(Vec<u32>, bool), CapabilityError> {
    let mut roots = Vec::with_capacity(targets.len());
    let mut include_tree = false;
    for target in targets {
        if matches!(target.kind(), TargetKind::Process | TargetKind::Application)
            && let Some(root_id) = target.process_identity()
        {
            roots.push(root_id.pid);
            if target.scope() != ProcessScope::Exact {
                include_tree = true;
            }
        }
    }
    let (proc_table, live_objs) = collect_targeted_coreaudio_process_objects(&roots, include_tree)?;
    let mut unique_objs = BTreeSet::new();
    let mut has_target = false;
    let mut all_stop_roots_exited = true;

    for (target_idx, target) in targets.iter().enumerate() {
        if !matches!(target.kind(), TargetKind::Process | TargetKind::Application) {
            all_stop_roots_exited = false;
            continue;
        }
        has_target = true;
        let Some(root_id) = target.process_identity() else {
            all_stop_roots_exited = false;
            continue;
        };
        let root_alive = pid_belongs_to_target(&proc_table, root_id, true, root_id.pid) == Ok(true);
        if root_alive || target.on_root_exit() != OnRootExit::Stop {
            all_stop_roots_exited = false;
        }
        if !root_alive {
            continue;
        }
        let exact_only = target.scope() == ProcessScope::Exact;
        for &(object_id, obj_pid, _start_us) in &live_objs {
            if pid_belongs_to_target(&proc_table, root_id, exact_only, obj_pid) == Ok(true) {
                let key = format!("ca-obj-{object_id}");
                let _ = topology.attach_source(target_idx, key);
                unique_objs.insert(object_id);
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(direct_obj) = crate::native_bridge::translate_pid_to_process_object(root_id.pid)
            && proc_table.contains_key(&root_id.pid)
        {
            let key = format!("ca-obj-{direct_obj}");
            let _ = topology.attach_source(target_idx, key);
            unique_objs.insert(direct_obj);
        }
    }

    let _ = topology.prune_missing_sources(|src_key| {
        src_key
            .strip_prefix("ca-obj-")
            .and_then(|s| s.parse::<u32>().ok())
            .is_some_and(|id| unique_objs.contains(&id))
    });

    Ok((
        unique_objs.into_iter().collect(),
        has_target && all_stop_roots_exited && topology.active_link_count() == 0,
    ))
}

pub struct CoreAudioTapStream {
    format: Arc<Format>,
    #[cfg_attr(not(any(test, feature = "native-tests")), allow(dead_code))]
    applied_buffer_frames: u32,
    trace: Option<Arc<Trace>>,
    reads: ReadStream,
    control: ControlHandle,
    default_cancel: Cancellation,
    armed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    ready: Arc<ReadySignal>,
    ended: Arc<AtomicU32>,
    root_identity: Arc<Mutex<Option<ProcessIdentity>>>,
    #[cfg(target_os = "macos")]
    tap_handle: Arc<Mutex<Option<crate::native_bridge::NativeCoreAudioTapHandle>>>,
    #[cfg(target_os = "macos")]
    exit_monitor: Option<Arc<crate::native_bridge::NativeProcExitMonitor>>,
    lifecycle: WorkerLifecycle,
    _reservation: StorageReservation,
}

impl CoreAudioTapStream {
    #[cfg(any(test, feature = "native-tests"))]
    pub fn applied_buffer_frames(&self) -> u32 {
        self.applied_buffer_frames
    }

    #[inline]
    pub(crate) fn ready_signal(&self) -> &Arc<ReadySignal> {
        &self.ready
    }

    pub(crate) fn arm(&self) {
        self.armed.store(true, SeqCst);
    }

    pub(crate) fn target_exit_drain_callback(&self) -> Arc<dyn Fn() + Send + Sync> {
        let ended = self.ended.clone();
        let lifecycle = self.lifecycle.clone();
        let control = self.control.clone();
        let stop = self.stop.clone();
        let ready = self.ready.clone();
        #[cfg(target_os = "macos")]
        let exit_mon = self.exit_monitor.clone();
        Arc::new(move || {
            let _ = ended.compare_exchange(0, 2, SeqCst, SeqCst);
            signal_stream_stop(&control, &stop, &ready, Stop::Drain);
            #[cfg(target_os = "macos")]
            if let Some(ref mon) = exit_mon {
                mon.wake();
            }
            lifecycle.request_stop();
        })
    }

    pub(crate) fn set_root_identity(&self, root: Option<ProcessIdentity>) {
        *self.root_identity.lock().unwrap_or_else(|e| e.into_inner()) = root;
        #[cfg(target_os = "macos")]
        if let Some(ref mon) = self.exit_monitor {
            mon.update_pid(root.map_or(0, |r| r.pid));
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn update_tap_process_objects(
        &self,
        objects: &[u32],
    ) -> Result<(), CapabilityError> {
        let guard = self.tap_handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref h) = *guard {
            h.update_processes(objects)
        } else {
            Err(CapabilityError::ServerUnavailable)
        }
    }

    pub(crate) fn poll_read_with_cancel(
        &self,
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        self.arm();
        poll_read_stream(
            StreamReadContext {
                reads: &self.reads,
                ready: &self.ready,
                trace: self.trace.as_ref(),
            },
            frames,
            timeout,
            cancel,
        )
    }

    pub(crate) fn poll_read_into_with_cancel(
        &self,
        destination: &mut [u8],
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        self.arm();
        poll_read_stream_into(
            StreamReadContext {
                reads: &self.reads,
                ready: &self.ready,
                trace: self.trace.as_ref(),
            },
            self.format.clone(),
            destination,
            frames,
            timeout,
            cancel,
        )
    }

    #[cfg(any(test, feature = "native-tests"))]
    pub fn from_synthetic_packets_ext(
        format: Arc<Format>,
        clock_domain: u64,
        packets: Vec<(Vec<u8>, usize, u64)>,
        close_on_exhaust: bool,
        budget: &StorageBudget,
    ) -> Result<Self, CapabilityError> {
        let stride = format.bytes_per_frame();
        let slot_count = (packets.len() + 8).clamp(POOL_SLOTS, 256);
        let limits = StorageLimits::new(
            slot_count,
            MAX_FRAMES_PER_SLOT,
            stride,
            slot_count * MAX_FRAMES_PER_SLOT * stride,
        )
        .map_err(|_| CapabilityError::CapacityExceeded)?;
        let reservation = budget
            .reserve(limits, 6024)
            .map_err(|_| CapabilityError::CapacityExceeded)?;
        let retained_reservation = reservation.retain();
        let pool = Pool::new_reserved(limits, MAX_FRAMES_PER_SLOT, format.clone(), reservation)
            .map_err(|_| CapabilityError::CapacityExceeded)?;
        let (mut producer, reader) =
            ordering::channel(pool, slot_count).map_err(|_| CapabilityError::CapacityExceeded)?;
        let control = reader.control_handle();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let (spawner, exit_guard) = WorkerLifecycle::prepare(stop.clone());
        let ready = Arc::new(ReadySignal::new());
        let ready_bg = ready.clone();
        let ended = Arc::new(AtomicU32::new(0));
        let ended_bg = ended.clone();

        let mut sequence = 0u64;
        let mut segment = 1u64;
        let mut cursor = 0u64;
        let mut pkt_iter = packets.into_iter();
        let mut preloaded_any = false;
        while producer.control_handle().snapshot().queued < slot_count as u64 {
            let Some((bytes, frames, ts_ns)) = pkt_iter.next() else {
                break;
            };
            publish_macos_packet(
                &mut producer,
                &bytes,
                false,
                false,
                frames,
                (ts_ns > 0).then_some(ts_ns),
                clock_domain,
                &mut sequence,
                &mut segment,
                &mut cursor,
                Overflow::DropOldest,
                None,
            );
            preloaded_any = true;
        }
        if preloaded_any {
            ready.notify();
        }

        let has_remaining = pkt_iter.len() > 0;
        if !has_remaining && close_on_exhaust {
            ended.store(1, SeqCst);
            producer.close();
            ready.notify();
        }
        let lifecycle = if !has_remaining && close_on_exhaust {
            drop(exit_guard);
            spawner.bind_completed()
        } else {
            let worker = thread::spawn(move || {
                let _exit_guard = exit_guard;
                for (bytes, frames, ts_ns) in pkt_iter {
                    if stop_bg.load(SeqCst) || producer.control_handle().stopping() {
                        break;
                    }
                    while !stop_bg.load(SeqCst) && !producer.control_handle().stopping() {
                        let snap = producer.control_handle().snapshot();
                        if snap.queued < slot_count as u64 {
                            break;
                        }
                        thread::yield_now();
                    }
                    if stop_bg.load(SeqCst) || producer.control_handle().stopping() {
                        break;
                    }
                    publish_macos_packet(
                        &mut producer,
                        &bytes,
                        false,
                        false,
                        frames,
                        (ts_ns > 0).then_some(ts_ns),
                        clock_domain,
                        &mut sequence,
                        &mut segment,
                        &mut cursor,
                        Overflow::DropOldest,
                        None,
                    );
                    ready_bg.notify();
                }
                if !close_on_exhaust {
                    while !stop_bg.load(SeqCst) && !producer.control_handle().stopping() {
                        thread::park();
                    }
                }
                let _ = ended_bg.compare_exchange(0, 1, SeqCst, SeqCst);
                producer.close();
                ready_bg.notify();
            });
            spawner.bind(worker)
        };

        Ok(Self {
            format,
            applied_buffer_frames: 480,
            trace: None,
            reads: ReadStream::new(reader),
            control,
            default_cancel: Cancellation::default(),
            armed: Arc::new(AtomicBool::new(true)),
            stop,
            ready,
            ended,
            root_identity: Arc::new(Mutex::new(None)),
            #[cfg(target_os = "macos")]
            tap_handle: Arc::new(Mutex::new(None)),
            #[cfg(target_os = "macos")]
            exit_monitor: None,
            lifecycle,
            _reservation: retained_reservation,
        })
    }

    #[cfg(any(test, feature = "native-tests"))]
    pub fn from_synthetic_packets(
        format: Arc<Format>,
        clock_domain: u64,
        packets: Vec<(Vec<u8>, usize, u64)>,
        budget: &StorageBudget,
    ) -> Result<Self, CapabilityError> {
        Self::from_synthetic_packets_ext(format, clock_domain, packets, true, budget)
    }
}

impl AudioStreamBackend for CoreAudioTapStream {
    #[inline]
    fn format(&self) -> &Arc<Format> {
        &self.format
    }

    #[inline]
    fn trace(&self) -> Option<&Arc<Trace>> {
        self.trace.as_ref()
    }

    #[inline]
    fn control_handle(&self) -> ControlHandle {
        self.control.clone()
    }

    #[inline]
    fn default_cancel(&self) -> Cancellation {
        self.default_cancel.clone()
    }

    fn end_reason(&self) -> Option<EndReason> {
        if let Some(failure) = self.control.snapshot().failure {
            return Some(EndReason::Failed(failure));
        }
        match self.ended.load(SeqCst) {
            1 => Some(EndReason::Stopped),
            2 => Some(EndReason::TargetExited),
            3 => Some(EndReason::Failed(Failure::Backend)),
            _ => None,
        }
    }

    #[inline]
    fn read_with_cancel(
        &mut self,
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        self.poll_read_with_cancel(frames, timeout, cancel)
    }

    #[inline]
    fn read_into_with_cancel(
        &mut self,
        destination: &mut [u8],
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        self.poll_read_into_with_cancel(destination, frames, timeout, cancel)
    }

    fn stop(&self, mode: Stop) {
        let _ = self.ended.compare_exchange(0, 1, SeqCst, SeqCst);
        signal_stream_stop(&self.control, &self.stop, &self.ready, mode);
        #[cfg(target_os = "macos")]
        if let Some(ref mon) = self.exit_monitor {
            mon.wake();
        }
        self.lifecycle.request_stop();
    }

    fn resources_done(&self) -> bool {
        let done = self.lifecycle.is_complete();
        if self.lifecycle.panicked() {
            self.control.fail(Failure::Backend);
        }
        done && self.control.resources_done()
    }

    fn wait_cleanup(&self, timeout: Duration) -> bool {
        self.stop.store(true, SeqCst);
        self.ready.notify();
        #[cfg(target_os = "macos")]
        if let Some(ref mon) = self.exit_monitor {
            mon.wake();
        }
        let _ = lifecycle_wait_helper(&self.lifecycle, timeout);
        self.resources_done()
    }

    #[inline]
    fn arm(&self) {
        self.arm();
    }
}

#[inline]
fn lifecycle_wait_helper(lifecycle: &WorkerLifecycle, timeout: Duration) -> bool {
    lifecycle.wait(timeout)
}

impl Drop for CoreAudioTapStream {
    fn drop(&mut self) {
        self.stop(Stop::Abort);
    }
}

/// Core Audio HAL input stream using `AudioDeviceCreateIOProcID` on the input scope.
pub struct CoreAudioInputStream {
    format: Arc<Format>,
    device_uid: Arc<str>,
    clock_domain: u64,
    trace: Option<Arc<Trace>>,
    reads: ReadStream,
    control: ControlHandle,
    default_cancel: Cancellation,
    armed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    ready: Arc<ReadySignal>,
    ended: Arc<AtomicU32>,
    lifecycle: WorkerLifecycle,
    _reservation: StorageReservation,
}

impl CoreAudioInputStream {
    #[inline]
    pub(crate) fn ready_signal(&self) -> &Arc<ReadySignal> {
        &self.ready
    }

    pub(crate) fn arm(&self) {
        self.armed.store(true, SeqCst);
    }

    pub fn device_uid(&self) -> &str {
        &self.device_uid
    }

    pub fn clock_domain(&self) -> u64 {
        self.clock_domain
    }

    pub(crate) fn poll_read_with_cancel(
        &self,
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        self.arm();
        poll_read_stream(
            StreamReadContext {
                reads: &self.reads,
                ready: &self.ready,
                trace: self.trace.as_ref(),
            },
            frames,
            timeout,
            cancel,
        )
    }

    pub(crate) fn poll_read_into_with_cancel(
        &self,
        destination: &mut [u8],
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        self.arm();
        poll_read_stream_into(
            StreamReadContext {
                reads: &self.reads,
                ready: &self.ready,
                trace: self.trace.as_ref(),
            },
            self.format.clone(),
            destination,
            frames,
            timeout,
            cancel,
        )
    }
}

impl AudioStreamBackend for CoreAudioInputStream {
    #[inline]
    fn format(&self) -> &Arc<Format> {
        &self.format
    }

    #[inline]
    fn trace(&self) -> Option<&Arc<Trace>> {
        self.trace.as_ref()
    }

    #[inline]
    fn control_handle(&self) -> ControlHandle {
        self.control.clone()
    }

    #[inline]
    fn default_cancel(&self) -> Cancellation {
        self.default_cancel.clone()
    }

    fn end_reason(&self) -> Option<EndReason> {
        if let Some(failure) = self.control.snapshot().failure {
            return Some(EndReason::Failed(failure));
        }
        match self.ended.load(SeqCst) {
            1 => Some(EndReason::Stopped),
            2 => Some(EndReason::TargetExited),
            3 => Some(EndReason::Failed(Failure::Backend)),
            _ => None,
        }
    }

    #[inline]
    fn read_with_cancel(
        &mut self,
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        self.poll_read_with_cancel(frames, timeout, cancel)
    }

    #[inline]
    fn read_into_with_cancel(
        &mut self,
        destination: &mut [u8],
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        self.poll_read_into_with_cancel(destination, frames, timeout, cancel)
    }

    fn stop(&self, mode: Stop) {
        let _ = self.ended.compare_exchange(0, 1, SeqCst, SeqCst);
        signal_stream_stop(&self.control, &self.stop, &self.ready, mode);
        self.lifecycle.request_stop();
    }

    fn resources_done(&self) -> bool {
        let done = self.lifecycle.is_complete();
        if self.lifecycle.panicked() {
            self.control.fail(Failure::Backend);
        }
        done && self.control.resources_done()
    }

    fn wait_cleanup(&self, timeout: Duration) -> bool {
        self.stop.store(true, SeqCst);
        self.ready.notify();
        let _ = self.lifecycle.wait(timeout);
        self.resources_done()
    }

    #[inline]
    fn arm(&self) {
        self.arm();
    }
}

impl Drop for CoreAudioInputStream {
    fn drop(&mut self) {
        self.stop(Stop::Abort);
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod imp {
    use super::*;
    use crate::native_bridge::{NativeCoreAudioInputHandle, NativeCoreAudioTapHandle};
    use crate::proc_info::inspect_bsd_process;
    use std::ffi::{c_float, c_void};

    struct TapCallbackSlot {
        producer: Producer,
        scratch: Vec<u8>,
        clock_domain: u64,
    }

    pub struct CallbackCtx {
        pub armed: Arc<AtomicBool>,
        slot: Mutex<Option<TapCallbackSlot>>,
        pub policy: Overflow,
        pub ready: Arc<ReadySignal>,
        pub sequence: AtomicU64,
        pub segment: AtomicU64,
        pub frame_cursor: AtomicU64,
    }

    pub unsafe extern "C" fn on_coreaudio_packet(
        user_data: *mut c_void,
        num_buffers: u32,
        buffer_ptrs: *const *const c_float,
        buffer_channels: *const u32,
        frames: u32,
        timestamp_ns: u64,
        timestamp_valid: u32,
    ) {
        // SAFETY: `user_data` points to `CallbackCtx` pinned on the worker until after
        // `AudioDeviceDestroyIOProcID`; `try_lock()` avoids blocking on the RT audio thread, and
        // `slot.scratch` is preallocated (`MAX_FRAMES_PER_SLOT * stride` bytes, `0` heap allocs).
        unsafe {
            if user_data.is_null()
                || buffer_ptrs.is_null()
                || buffer_channels.is_null()
                || frames == 0
            {
                return;
            }
            let ctx = &*(user_data as *const CallbackCtx);
            if !ctx.armed.load(SeqCst) {
                return;
            }
            let Ok(mut guard) = ctx.slot.try_lock() else {
                return;
            };
            let Some(ref mut inner) = *guard else {
                return;
            };
            let acquired = inner.producer.trace().map(|_| Instant::now());
            let fmt = inner.producer.pool().format();
            let total_chans = fmt.channels() as usize;
            let rate_hz = fmt.rate();
            let bpf = fmt.bytes_per_frame();
            let base_ts = (timestamp_valid != 0 && timestamp_ns > 0).then_some(timestamp_ns);
            let clock_domain = inner.clock_domain;

            let nbufs = (num_buffers as usize).min(MAX_MACOS_NATIVE_CHANNELS as usize);
            let mut rem = frames as usize;
            let mut frame_off = 0usize;
            while rem > 0 {
                let chunk_frames = rem.min(MAX_FRAMES_PER_SLOT);
                let chunk_bytes = chunk_frames * bpf;
                let mut planes: [(&[f32], usize); MAX_MACOS_NATIVE_CHANNELS as usize] =
                    [(&[], 0); MAX_MACOS_NATIVE_CHANNELS as usize];
                for (i, slot) in planes.iter_mut().enumerate().take(nbufs) {
                    let ptr = *buffer_ptrs.add(i);
                    let ch = (*buffer_channels.add(i)) as usize;
                    if ptr.is_null() || ch == 0 {
                        return;
                    }
                    let slice =
                        std::slice::from_raw_parts(ptr.add(frame_off * ch), chunk_frames * ch);
                    *slot = (slice, ch);
                }
                if pack_planar_or_interleaved_f32_into_bytes(
                    &planes[..nbufs],
                    chunk_frames,
                    total_chans,
                    &mut inner.scratch[..chunk_bytes],
                )
                .is_ok()
                {
                    let chunk_ts = advance_split_chunk_timestamp_ns(base_ts, frame_off, rate_hz);
                    let mut seq = ctx.sequence.load(SeqCst);
                    let mut seg = ctx.segment.load(SeqCst);
                    let mut cur = ctx.frame_cursor.load(SeqCst);
                    publish_macos_packet(
                        &mut inner.producer,
                        &inner.scratch[..chunk_bytes],
                        false,
                        false,
                        chunk_frames,
                        chunk_ts,
                        clock_domain,
                        &mut seq,
                        &mut seg,
                        &mut cur,
                        ctx.policy,
                        acquired,
                    );
                    ctx.sequence.store(seq, SeqCst);
                    ctx.segment.store(seg, SeqCst);
                    ctx.frame_cursor.store(cur, SeqCst);
                }
                rem -= chunk_frames;
                frame_off += chunk_frames;
            }
            ctx.ready.notify();
        }
    }

    struct InputCallbackSlot {
        producer: Producer,
        scratch: Vec<u8>,
        clock_domain: u64,
    }

    struct InputCallbackCtx {
        armed: Arc<AtomicBool>,
        slot: Mutex<Option<InputCallbackSlot>>,
        policy: Overflow,
        ready: Arc<ReadySignal>,
        sequence: AtomicU64,
        segment: AtomicU64,
        frame_cursor: AtomicU64,
    }

    unsafe extern "C" fn on_coreaudio_input_packet(
        user_data: *mut c_void,
        num_buffers: u32,
        buffer_ptrs: *const *const c_float,
        buffer_channels: *const u32,
        frames: u32,
        timestamp_ns: u64,
        timestamp_valid: u32,
    ) {
        // SAFETY: `user_data` points to `InputCallbackCtx` pinned across the HAL IOProc lifetime;
        // `try_lock()` avoids blocking on the RT audio thread, and `slot` is preallocated (`0` heap allocs).
        unsafe {
            if user_data.is_null()
                || buffer_ptrs.is_null()
                || buffer_channels.is_null()
                || frames == 0
            {
                return;
            }
            let ctx = &*(user_data as *const InputCallbackCtx);
            if !ctx.armed.load(SeqCst) {
                return;
            }
            let Ok(mut guard) = ctx.slot.try_lock() else {
                return;
            };
            let Some(ref mut inner) = *guard else {
                return;
            };
            let acquired = inner.producer.trace().map(|_| Instant::now());
            let fmt = inner.producer.pool().format();
            let total_chans = fmt.channels() as usize;
            let rate_hz = fmt.rate();
            let bpf = fmt.bytes_per_frame();
            let base_ts = (timestamp_valid != 0 && timestamp_ns > 0).then_some(timestamp_ns);
            let clock_domain = inner.clock_domain;

            let nbufs = (num_buffers as usize).min(MAX_MACOS_NATIVE_CHANNELS as usize);
            let mut rem = frames as usize;
            let mut frame_off = 0usize;
            while rem > 0 {
                let chunk_frames = rem.min(MAX_FRAMES_PER_SLOT);
                let chunk_bytes = chunk_frames * bpf;
                let mut planes: [(&[f32], usize); MAX_MACOS_NATIVE_CHANNELS as usize] =
                    [(&[], 0); MAX_MACOS_NATIVE_CHANNELS as usize];
                for (i, slot) in planes.iter_mut().enumerate().take(nbufs) {
                    let ptr = *buffer_ptrs.add(i);
                    let ch = (*buffer_channels.add(i)) as usize;
                    if ptr.is_null() || ch == 0 {
                        return;
                    }
                    let slice =
                        std::slice::from_raw_parts(ptr.add(frame_off * ch), chunk_frames * ch);
                    *slot = (slice, ch);
                }
                if pack_planar_or_interleaved_f32_into_bytes(
                    &planes[..nbufs],
                    chunk_frames,
                    total_chans,
                    &mut inner.scratch[..chunk_bytes],
                )
                .is_ok()
                {
                    let chunk_ts = advance_split_chunk_timestamp_ns(base_ts, frame_off, rate_hz);
                    let mut seq = ctx.sequence.load(SeqCst);
                    let mut seg = ctx.segment.load(SeqCst);
                    let mut cur = ctx.frame_cursor.load(SeqCst);
                    publish_macos_packet(
                        &mut inner.producer,
                        &inner.scratch[..chunk_bytes],
                        false,
                        false,
                        chunk_frames,
                        chunk_ts,
                        clock_domain,
                        &mut seq,
                        &mut seg,
                        &mut cur,
                        ctx.policy,
                        acquired,
                    );
                    ctx.sequence.store(seq, SeqCst);
                    ctx.segment.store(seg, SeqCst);
                    ctx.frame_cursor.store(cur, SeqCst);
                }
                rem -= chunk_frames;
                frame_off += chunk_frames;
            }
            ctx.ready.notify();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_coreaudio_tap_point(
        process_objects: Vec<u32>,
        is_process_tap: bool,
        root_identity: Option<ProcessIdentity>,
        device_uid: Option<String>,
        mute_tap: bool,
        overflow: Overflow,
        timing: TimingRequirement,
        budget: &StorageBudget,
        observed: bool,
    ) -> Result<CoreAudioTapStream, CapabilityError> {
        if timing == TimingRequirement::Precise {
            return Err(CapabilityError::PreciseTimingUnqualified);
        }
        let armed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (spawner, exit_guard) = WorkerLifecycle::prepare(stop.clone());
        let ready = Arc::new(ReadySignal::new());
        let ended = Arc::new(AtomicU32::new(0));
        let is_process_tap =
            is_process_tap || root_identity.is_some() || !process_objects.is_empty();
        let exit_monitor =
            crate::native_bridge::NativeProcExitMonitor::open(root_identity.map_or(0, |r| r.pid))
                .map(Arc::new);
        let shared_root = Arc::new(Mutex::new(root_identity));
        let tap_slot: Arc<Mutex<Option<NativeCoreAudioTapHandle>>> = Arc::new(Mutex::new(None));

        let armed_worker = armed.clone();
        let stop_worker = stop.clone();
        let ready_worker = ready.clone();
        let ended_worker = ended.clone();
        let root_worker = shared_root.clone();
        let tap_slot_worker = tap_slot.clone();
        let exit_mon_worker = exit_monitor.clone();
        let budget_clone = budget.clone();

        type TapInitPayload = (
            Arc<Format>,
            u32,
            Option<Arc<Trace>>,
            ordering::Reader,
            StorageReservation,
        );
        let (init_tx, init_rx) =
            std::sync::mpsc::sync_channel::<Result<TapInitPayload, CapabilityError>>(1);

        let worker = thread::spawn(move || {
            let _exit_guard = exit_guard;
            let cb_ctx = Box::new(CallbackCtx {
                armed: armed_worker,
                slot: Mutex::new(None),
                policy: overflow,
                ready: ready_worker.clone(),
                sequence: AtomicU64::new(0),
                segment: AtomicU64::new(1),
                frame_cursor: AtomicU64::new(0),
            });
            let cb_ptr: *mut c_void = (&*cb_ctx as *const CallbackCtx as *mut CallbackCtx).cast();

            let mut handle = match NativeCoreAudioTapHandle::prepare(
                &process_objects,
                is_process_tap,
                device_uid.as_deref(),
                mute_tap,
                on_coreaudio_packet,
                cb_ptr,
            ) {
                Ok(h) => h,
                Err(err) => {
                    let _ = init_tx.send(Err(err));
                    return;
                }
            };

            let format = match validate_macos_native_f32_format(handle.rate_hz, handle.channels) {
                Ok(f) => f,
                Err(err) => {
                    handle.close();
                    let _ = init_tx.send(Err(err));
                    return;
                }
            };
            let stride = format.bytes_per_frame();
            let limits = match StorageLimits::new(
                POOL_SLOTS,
                MAX_FRAMES_PER_SLOT,
                stride,
                POOL_SLOTS * MAX_FRAMES_PER_SLOT * stride,
            ) {
                Ok(l) => l,
                Err(_) => {
                    handle.close();
                    let _ = init_tx.send(Err(CapabilityError::CapacityExceeded));
                    return;
                }
            };
            let trace = if observed {
                Some(Arc::new(Trace::new_compact()))
            } else {
                None
            };
            let metadata_bytes = trace.as_ref().map_or(6024usize, |t| {
                6024usize
                    .saturating_add(t.storage_bytes())
                    .min(SESSION_METADATA_BYTES)
            });
            let reservation = match budget_clone.reserve(limits, metadata_bytes) {
                Ok(r) => r,
                Err(_) => {
                    handle.close();
                    let _ = init_tx.send(Err(CapabilityError::CapacityExceeded));
                    return;
                }
            };
            let retained_reservation = reservation.retain();
            let pool = match Pool::new_reserved(
                limits,
                MAX_FRAMES_PER_SLOT,
                format.clone(),
                reservation,
            ) {
                Ok(p) => p,
                Err(_) => {
                    handle.close();
                    let _ = init_tx.send(Err(CapabilityError::CapacityExceeded));
                    return;
                }
            };
            let (producer, reader) = match if let Some(ref tr) = trace {
                ordering::channel_observed(pool, QUEUE_SLOTS, tr.clone())
            } else {
                ordering::channel(pool, QUEUE_SLOTS)
            } {
                Ok(pair) => pair,
                Err(_) => {
                    handle.close();
                    let _ = init_tx.send(Err(CapabilityError::CapacityExceeded));
                    return;
                }
            };

            let applied_buffer_frames = handle.buffer_frames;
            let control_for_worker = producer.control_handle();
            // Wire `Pool`, `Producer`, and `scratch` into `cb_ctx.slot` BEFORE starting the
            // aggregate IOProc so callback packet #0 can never race an empty slot.
            *cb_ctx.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(TapCallbackSlot {
                producer,
                scratch: vec![0u8; MAX_FRAMES_PER_SLOT * stride],
                clock_domain: 1,
            });
            if let Err(err) = handle.start() {
                handle.close();
                if let Some(ref mut slot) = *cb_ctx.slot.lock().unwrap_or_else(|e| e.into_inner()) {
                    slot.producer.close();
                }
                let _ = init_tx.send(Err(err));
                return;
            }
            *tap_slot_worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            let _ = init_tx.send(Ok((
                format,
                applied_buffer_frames,
                trace,
                reader,
                retained_reservation,
            )));

            while !stop_worker.load(SeqCst) && !control_for_worker.stopping() {
                let current_root = *root_worker.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(root) = current_root {
                    match inspect_bsd_process(root.pid) {
                        Ok(rec) if root.generation == 0 || rec.start_time_us == root.generation => {
                        }
                        _ => {
                            let _ = ended_worker.compare_exchange(0, 2, SeqCst, SeqCst);
                            break;
                        }
                    }
                }
                if stop_worker.load(SeqCst) || control_for_worker.stopping() {
                    break;
                }
                if let Some(ref mon) = exit_mon_worker {
                    if mon.wait_exit_or_wake() && !stop_worker.load(SeqCst) {
                        let _ = ended_worker.compare_exchange(0, 2, SeqCst, SeqCst);
                        break;
                    }
                } else {
                    thread::park();
                }
            }

            if let Some(mut h) = tap_slot_worker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                h.close();
            }
            let _ = ended_worker.compare_exchange(0, 1, SeqCst, SeqCst);
            if let Some(ref mut slot) = *cb_ctx.slot.lock().unwrap_or_else(|e| e.into_inner()) {
                slot.producer.close();
            }
            ready_worker.notify();
        });

        let lifecycle = spawner.bind(worker);
        match init_rx.recv_timeout(Duration::from_secs(12)) {
            Ok(Ok((format, applied_buffer_frames, trace, reader, retained_reservation))) => {
                let control = reader.control_handle();
                Ok(CoreAudioTapStream {
                    format,
                    applied_buffer_frames,
                    trace,
                    reads: ReadStream::new(reader),
                    control,
                    default_cancel: Cancellation::default(),
                    armed,
                    stop,
                    ready,
                    ended,
                    root_identity: shared_root,
                    tap_handle: tap_slot,
                    exit_monitor,
                    lifecycle,
                    _reservation: retained_reservation,
                })
            }
            Ok(Err(err)) => {
                if let Some(ref mon) = exit_monitor {
                    mon.wake();
                }
                let _ = lifecycle.wait(Duration::from_secs(5));
                Err(err)
            }
            Err(_) => {
                stop.store(true, SeqCst);
                if let Some(ref mon) = exit_monitor {
                    mon.wake();
                }
                let _ = lifecycle.wait(Duration::from_secs(2));
                Err(CapabilityError::ServerUnavailable)
            }
        }
    }

    pub fn open_coreaudio_input_point_with_auth_override(
        device_uid: Option<String>,
        auth_override: Option<i32>,
        allow_prompt: bool,
        overflow: Overflow,
        timing: TimingRequirement,
        budget: &StorageBudget,
        observed: bool,
    ) -> Result<CoreAudioInputStream, CapabilityError> {
        if timing == TimingRequirement::Precise {
            return Err(CapabilityError::PreciseTimingUnqualified);
        }
        let armed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (spawner, exit_guard) = WorkerLifecycle::prepare(stop.clone());
        let ready = Arc::new(ReadySignal::new());
        let ended = Arc::new(AtomicU32::new(0));
        let armed_worker = armed.clone();
        let stop_worker = stop.clone();
        let ready_worker = ready.clone();
        let ended_worker = ended.clone();
        let budget_clone = budget.clone();

        type InitPayload = (
            Arc<Format>,
            Arc<str>,
            u64,
            Option<Arc<Trace>>,
            ordering::Reader,
            StorageReservation,
        );
        let (init_tx, init_rx) =
            std::sync::mpsc::sync_channel::<Result<InitPayload, CapabilityError>>(1);

        let worker = thread::spawn(move || {
            let _exit_guard = exit_guard;
            let cb_ctx = Box::new(InputCallbackCtx {
                armed: armed_worker,
                slot: Mutex::new(None),
                policy: overflow,
                ready: ready_worker.clone(),
                sequence: AtomicU64::new(0),
                segment: AtomicU64::new(1),
                frame_cursor: AtomicU64::new(0),
            });
            let cb_ptr: *mut c_void =
                (&*cb_ctx as *const InputCallbackCtx as *mut InputCallbackCtx).cast();

            let mut handle = match NativeCoreAudioInputHandle::open(
                device_uid.as_deref(),
                auth_override,
                allow_prompt,
                on_coreaudio_input_packet,
                cb_ptr,
            ) {
                Ok(h) => h,
                Err(err) => {
                    let _ = init_tx.send(Err(err));
                    return;
                }
            };

            let format = match validate_macos_native_f32_format(handle.rate_hz, handle.channels) {
                Ok(f) => f,
                Err(err) => {
                    handle.close();
                    let _ = init_tx.send(Err(err));
                    return;
                }
            };

            let stride = format.bytes_per_frame();
            let limits = match StorageLimits::new(
                POOL_SLOTS,
                MAX_FRAMES_PER_SLOT,
                stride,
                POOL_SLOTS * MAX_FRAMES_PER_SLOT * stride,
            ) {
                Ok(l) => l,
                Err(_) => {
                    handle.close();
                    let _ = init_tx.send(Err(CapabilityError::CapacityExceeded));
                    return;
                }
            };
            let trace = if observed {
                Some(Arc::new(Trace::new_compact()))
            } else {
                None
            };
            let metadata_bytes = trace.as_ref().map_or(6024usize, |t| {
                6024usize
                    .saturating_add(t.storage_bytes())
                    .min(SESSION_METADATA_BYTES)
            });
            let reservation = match budget_clone.reserve(limits, metadata_bytes) {
                Ok(r) => r,
                Err(_) => {
                    handle.close();
                    let _ = init_tx.send(Err(CapabilityError::CapacityExceeded));
                    return;
                }
            };
            let retained_reservation = reservation.retain();
            let pool = match Pool::new_reserved(
                limits,
                MAX_FRAMES_PER_SLOT,
                format.clone(),
                reservation,
            ) {
                Ok(p) => p,
                Err(_) => {
                    handle.close();
                    let _ = init_tx.send(Err(CapabilityError::CapacityExceeded));
                    return;
                }
            };
            let (producer, reader) = match if let Some(ref tr) = trace {
                ordering::channel_observed(pool, QUEUE_SLOTS, tr.clone())
            } else {
                ordering::channel(pool, QUEUE_SLOTS)
            } {
                Ok(pair) => pair,
                Err(_) => {
                    handle.close();
                    let _ = init_tx.send(Err(CapabilityError::CapacityExceeded));
                    return;
                }
            };

            let resolved_uid: Arc<str> = handle.resolved_uid.as_str().into();
            let clock_domain = mac_input_clock_domain(&resolved_uid);
            let control_for_worker = producer.control_handle();
            *cb_ctx.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(InputCallbackSlot {
                producer,
                scratch: vec![0u8; MAX_FRAMES_PER_SLOT * stride],
                clock_domain,
            });
            let _ = init_tx.send(Ok((
                format,
                resolved_uid,
                clock_domain,
                trace,
                reader,
                retained_reservation,
            )));

            while !stop_worker.load(SeqCst) && !control_for_worker.stopping() {
                thread::park();
            }

            handle.close();
            let _ = ended_worker.compare_exchange(0, 1, SeqCst, SeqCst);
            if let Some(ref mut slot) = *cb_ctx.slot.lock().unwrap_or_else(|e| e.into_inner()) {
                slot.producer.close();
            }
            ready_worker.notify();
        });

        let lifecycle = spawner.bind(worker);
        match init_rx.recv_timeout(Duration::from_secs(12)) {
            Ok(Ok((format, device_uid, clock_domain, trace, reader, retained_reservation))) => {
                let control = reader.control_handle();
                Ok(CoreAudioInputStream {
                    format,
                    device_uid,
                    clock_domain,
                    trace,
                    reads: ReadStream::new(reader),
                    control,
                    default_cancel: Cancellation::default(),
                    armed,
                    stop,
                    ready,
                    ended,
                    lifecycle,
                    _reservation: retained_reservation,
                })
            }
            Ok(Err(err)) => {
                let _ = lifecycle.wait(Duration::from_secs(5));
                Err(err)
            }
            Err(_) => {
                stop.store(true, SeqCst);
                let _ = lifecycle.wait(Duration::from_secs(2));
                Err(CapabilityError::ServerUnavailable)
            }
        }
    }

    #[cfg(any(test, feature = "native-tests"))]
    pub fn open_coreaudio_input_point(
        device_uid: Option<String>,
        overflow: Overflow,
        timing: TimingRequirement,
        budget: &StorageBudget,
        observed: bool,
    ) -> Result<CoreAudioInputStream, CapabilityError> {
        open_coreaudio_input_point_with_auth_override(
            device_uid, None, true, overflow, timing, budget, observed,
        )
    }
}

#[cfg(all(target_os = "macos", any(test, feature = "native-tests")))]
pub use imp::open_coreaudio_input_point;
#[cfg(target_os = "macos")]
pub use imp::{open_coreaudio_input_point_with_auth_override, open_coreaudio_tap_point};

#[cfg(not(target_os = "macos"))]
#[allow(clippy::too_many_arguments)]
pub fn open_coreaudio_tap_point(
    _process_objects: Vec<u32>,
    _is_process_tap: bool,
    _root_identity: Option<ProcessIdentity>,
    _device_uid: Option<String>,
    _mute_tap: bool,
    _overflow: Overflow,
    _timing: TimingRequirement,
    _budget: &StorageBudget,
    _observed: bool,
) -> Result<CoreAudioTapStream, CapabilityError> {
    let _ = (
        POOL_SLOTS,
        QUEUE_SLOTS,
        MAX_FRAMES_PER_SLOT,
        SESSION_METADATA_BYTES,
        mac_input_clock_domain,
        Channel::Mono,
        ByteOrder::Little,
        Layout::Unknown,
        SampleType::F32,
        StorageLimits::new(8, 4096, 8, 262_144),
        Pool::new_reserved,
        ordering::channel,
        ReadStream::new,
        publish_macos_packet
            as fn(
                &mut Producer,
                &[u8],
                bool,
                bool,
                usize,
                Option<u64>,
                u64,
                &mut u64,
                &mut u64,
                &mut u64,
                Overflow,
                Option<Instant>,
            ),
    );
    Err(CapabilityError::ServerUnavailable)
}

#[cfg(all(not(target_os = "macos"), any(test, feature = "native-tests")))]
pub fn open_coreaudio_input_point(
    _device_uid: Option<String>,
    _overflow: Overflow,
    _timing: TimingRequirement,
    _budget: &StorageBudget,
    _observed: bool,
) -> Result<CoreAudioInputStream, CapabilityError> {
    Err(CapabilityError::ServerUnavailable)
}

#[cfg(not(target_os = "macos"))]
pub fn open_coreaudio_input_point_with_auth_override(
    _device_uid: Option<String>,
    _auth_override: Option<i32>,
    _allow_prompt: bool,
    _overflow: Overflow,
    _timing: TimingRequirement,
    _budget: &StorageBudget,
    _observed: bool,
) -> Result<CoreAudioInputStream, CapabilityError> {
    Err(CapabilityError::ServerUnavailable)
}

#[cfg(target_os = "macos")]
struct PreRegisteredTopologyListener {
    listener: Option<crate::native_bridge::NativeDeviceListenerHandle>,
    _ctx: Box<PreRegisteredListenerCtx>,
}

#[cfg(target_os = "macos")]
struct PreRegisteredListenerCtx {
    dirty: Arc<AtomicBool>,
    wake_thread: Arc<Mutex<Option<thread::Thread>>>,
}

#[cfg(target_os = "macos")]
impl PreRegisteredTopologyListener {
    fn register(dirty: Arc<AtomicBool>, wake_thread: Arc<Mutex<Option<thread::Thread>>>) -> Self {
        #[allow(unsafe_code)]
        unsafe extern "C" fn on_prop_changed(user_data: *mut std::ffi::c_void) {
            if !user_data.is_null() {
                // SAFETY: `user_data` points to `PreRegisteredListenerCtx` kept alive across `listener`.
                let ctx = unsafe { &*(user_data as *const PreRegisteredListenerCtx) };
                ctx.dirty.store(true, SeqCst);
                if let Some(ref th) = *ctx.wake_thread.lock().unwrap_or_else(|e| e.into_inner()) {
                    th.unpark();
                }
            }
        }
        let ctx = Box::new(PreRegisteredListenerCtx { dirty, wake_thread });
        let ctx_ptr = &*ctx as *const PreRegisteredListenerCtx as *mut std::ffi::c_void;
        let listener =
            crate::native_bridge::NativeDeviceListenerHandle::register(on_prop_changed, ctx_ptr);
        Self {
            listener,
            _ctx: ctx,
        }
    }

    #[inline]
    fn is_active(&self) -> bool {
        self.listener.is_some()
    }
}

/// Listener-gated pre-open Core Audio topology snapshot so `open()` executes a single
/// process scan and skips post-start `kAudioTapPropertyDescription` rewrites unless a
/// process/device notification arrived while opening the tap.
pub struct PreparedCoreAudioTopology {
    targets: Vec<CaptureTarget>,
    topo: NativeTreeMixTopology,
    initial_objs: Vec<u32>,
    dirty: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    wake_thread: Arc<Mutex<Option<thread::Thread>>>,
    #[cfg(target_os = "macos")]
    listener_guard: PreRegisteredTopologyListener,
}

impl PreparedCoreAudioTopology {
    pub fn initial_objects(&self) -> &[u32] {
        &self.initial_objs
    }

    pub fn start(self, stream: &CoreAudioTapStream) -> PlatformTopologyController {
        let Self {
            targets,
            topo,
            initial_objs,
            dirty,
            #[cfg(target_os = "macos")]
            wake_thread,
            #[cfg(target_os = "macos")]
            listener_guard,
        } = self;

        let mut exit_cb = Some(stream.target_exit_drain_callback());
        let active_objects_count = Arc::new(AtomicU64::new(topo.active_link_count() as u64));
        let update_count = Arc::new(AtomicU64::new(1));
        let topology = Arc::new(Mutex::new(topo));
        let shared_targets = Arc::new(Mutex::new(targets.clone()));
        let stop = Arc::new(AtomicBool::new(false));

        let dirty_worker = dirty.clone();
        let stop_worker = stop.clone();
        let targets_worker = shared_targets.clone();
        let topo_worker = topology.clone();
        let active_worker = active_objects_count.clone();
        let update_worker = update_count.clone();
        #[cfg(target_os = "macos")]
        let tap_handle_worker = stream.tap_handle.clone();

        let worker = thread::spawn(move || {
            #[cfg(target_os = "macos")]
            let _listener_guard = listener_guard;
            #[cfg(target_os = "macos")]
            {
                *wake_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(thread::current());
            }

            let mut last_objs = initial_objs;
            while !stop_worker.load(SeqCst) {
                if !dirty_worker.load(SeqCst) {
                    #[cfg(target_os = "macos")]
                    let has_listener = _listener_guard.is_active();
                    #[cfg(not(target_os = "macos"))]
                    let has_listener = false;
                    if last_objs.is_empty() && exit_cb.is_some() {
                        thread::park_timeout(Duration::from_millis(50));
                    } else if has_listener {
                        thread::park();
                    } else {
                        thread::park_timeout(Duration::from_millis(500));
                    }
                }
                if stop_worker.load(SeqCst) {
                    break;
                }
                let _ = dirty_worker.swap(false, SeqCst);
                let current_targets = targets_worker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let mut guard = topo_worker.lock().unwrap_or_else(|e| e.into_inner());
                if let Ok((objs, all_stop_exited)) =
                    reconcile_runtime_target_audio_objects(&current_targets, &mut guard)
                {
                    active_worker.store(guard.active_link_count() as u64, SeqCst);
                    drop(guard);
                    if objs != last_objs {
                        #[cfg(target_os = "macos")]
                        if let Some(ref h) =
                            *tap_handle_worker.lock().unwrap_or_else(|e| e.into_inner())
                            && h.update_processes(&objs).is_ok()
                        {
                            update_worker.fetch_add(1, SeqCst);
                        }
                        #[cfg(not(target_os = "macos"))]
                        update_worker.fetch_add(1, SeqCst);
                        last_objs = objs;
                    }
                    if all_stop_exited {
                        if let Some(cb) = exit_cb.take() {
                            cb();
                        }
                        break;
                    }
                }
            }
        });

        PlatformTopologyController {
            targets,
            shared_targets,
            topology,
            dirty,
            stop,
            worker: Mutex::new(Some(worker)),
            active_objects_count,
            update_count,
        }
    }
}

pub fn prepare_coreaudio_topology_open(
    targets: Vec<CaptureTarget>,
    max_native_graph_links: usize,
) -> Result<PreparedCoreAudioTopology, CapabilityError> {
    let mut topo = NativeTreeMixTopology::new(max_native_graph_links.clamp(1, 256))
        .map_err(|_| CapabilityError::CapacityExceeded)?;
    let dirty = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "macos")]
    let wake_thread = Arc::new(Mutex::new(None));
    #[cfg(target_os = "macos")]
    let listener_guard =
        PreRegisteredTopologyListener::register(dirty.clone(), wake_thread.clone());
    // Clear any spurious setup flag prior to the initial scan while keeping notifications that
    // arrive *during* or *after* `reconcile_target_audio_objects` armed.
    dirty.store(false, SeqCst);
    let initial_objs = reconcile_target_audio_objects(&targets, &mut topo)?;
    Ok(PreparedCoreAudioTopology {
        targets,
        topo,
        initial_objs,
        dirty,
        #[cfg(target_os = "macos")]
        wake_thread,
        #[cfg(target_os = "macos")]
        listener_guard,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fused_planar_and_interleaved_packing_writes_single_pass_and_sanitizes_nan() {
        let left = [0.25_f32, -0.5_f32, f32::NAN, 1.0_f32];
        let right = [-0.25_f32, 0.5_f32, f32::INFINITY, -1.0_f32];
        let mut dst = vec![0u8; 4 * 2 * 4];
        let written =
            pack_planar_or_interleaved_f32_into_bytes(&[(&left, 1), (&right, 1)], 4, 2, &mut dst)
                .unwrap();
        assert_eq!(written, 32);
        let samples: Vec<f32> = dst
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        assert_eq!(samples, vec![0.25, -0.25, -0.5, 0.5, 0.0, 0.0, 1.0, -1.0]);
    }

    #[test]
    fn native_format_validator_mono_multichannel_packing_and_split_timestamps() {
        let mono_fmt = validate_macos_native_f32_format(48_000, 1).unwrap();
        assert_eq!(mono_fmt.rate(), 48_000);
        assert_eq!(mono_fmt.channels(), 1);
        assert_eq!(
            mono_fmt.layout(),
            &Layout::Known(Arc::from([Channel::Mono]))
        );

        let stereo_44k = validate_macos_native_f32_format(44_100, 2).unwrap();
        assert_eq!(stereo_44k.rate(), 44_100);
        assert_eq!(stereo_44k.channels(), 2);

        let surround_96k = validate_macos_native_f32_format(96_000, 6).unwrap();
        assert_eq!(surround_96k.rate(), 96_000);
        assert_eq!(surround_96k.channels(), 6);
        assert_eq!(surround_96k.layout(), &Layout::Unknown);

        let max_ch = validate_macos_native_f32_format(192_000, 32).unwrap();
        assert_eq!(max_ch.channels(), 32);

        // Zero silent clamping: out-of-range rates and channel counts reject explicitly.
        for (bad_rate, bad_ch) in [(48_000, 0), (48_000, 33), (0, 2), (7_999, 2), (384_001, 2)] {
            assert_eq!(
                validate_macos_native_f32_format(bad_rate, bad_ch),
                Err(CapabilityError::UnsupportedFormat)
            );
        }

        // Mono and 6-channel planar packing succeed without hardcoding 2 channels.
        let mono_src = [0.125_f32, -0.25_f32, f32::NEG_INFINITY, 0.75_f32];
        let mut mono_dst = vec![0u8; 4 * 4];
        assert_eq!(
            pack_planar_or_interleaved_f32_into_bytes(&[(&mono_src, 1)], 4, 1, &mut mono_dst),
            Ok(16)
        );
        let mono_out: Vec<f32> = mono_dst
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        assert_eq!(mono_out, vec![0.125, -0.25, 0.0, 0.75]);

        let p0 = [1.0_f32, 2.0];
        let p1 = [10.0_f32, 20.0];
        let p2 = [100.0_f32, 200.0];
        let p3 = [-1.0_f32, -2.0];
        let p4 = [-10.0_f32, -20.0];
        let p5 = [0.5_f32, -0.5];
        let mut six_dst = vec![0u8; 2 * 6 * 4];
        assert_eq!(
            pack_planar_or_interleaved_f32_into_bytes(
                &[(&p0, 1), (&p1, 1), (&p2, 1), (&p3, 1), (&p4, 1), (&p5, 1)],
                2,
                6,
                &mut six_dst,
            ),
            Ok(48)
        );
        let six_out: Vec<f32> = six_dst
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        assert_eq!(
            six_out,
            vec![
                1.0, 10.0, 100.0, -1.0, -10.0, 0.5, 2.0, 20.0, 200.0, -2.0, -20.0, -0.5
            ]
        );

        // Split-packet timestamp progression (> 4096 frames) never duplicates chunk 0's timestamp.
        let base_ns = Some(1_000_000_000u64);
        let t0 = advance_split_chunk_timestamp_ns(base_ns, 0, 48_000).unwrap();
        let t1 = advance_split_chunk_timestamp_ns(base_ns, 4096, 48_000).unwrap();
        let t2 = advance_split_chunk_timestamp_ns(base_ns, 8192, 48_000).unwrap();
        assert_eq!(t0, 1_000_000_000);
        assert_eq!(t1, 1_085_333_333);
        assert_eq!(t2, 1_170_666_666);
        assert!(t0 < t1 && t1 < t2);
        assert_eq!(advance_split_chunk_timestamp_ns(None, 4096, 48_000), None);
    }
}
