#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use crate::core::{
    StorageLimits,
    manager::{NativeTreeMixTopology, StorageBudget, StorageReservation},
    measurements::Trace,
    ordering::{self, ControlHandle, Failure, Overflow, Producer, Stop},
    reads::{Cancellation, ReadError, ReadResult, ReadStream},
    schema::{
        BackendId, ByteOrder, CaptureTarget, Format, Header, Layout, Loss, OnRootExit,
        ProcessIdentity, ProcessScope, Provenance, SampleType, Stamp, TargetKind,
    },
    storage::Pool,
    stream_runtime::{
        EndReason, ReadySignal, StreamReadContext, WorkerLifecycle, endpoint_clock_domain,
        poll_read_stream, poll_read_stream_into, signal_stream_stop,
    },
    traits::{AudioStreamBackend, CapabilityError, TimingRequirement, TopologyControllerBackend},
};
use crate::loader::LinuxClientPaths;
use crate::procfs::{
    ProcStatRecord, inspect_process_stat_only_in_proc_root, pid_belongs_to_target,
    populate_ancestry_chain_in_proc_root, root_exit_confirmed,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst},
};
use std::thread;
use std::time::{Duration, Instant};

const POOL_SLOTS: usize = 8;
const QUEUE_SLOTS: usize = 4;
const MAX_FRAMES_PER_SLOT: usize = 4096;
const SESSION_METADATA_BYTES: usize = 16_384;

static MIX_SINK_COUNTER: AtomicU64 = AtomicU64::new(1);

pub(crate) type TopologyExitCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct RootExitWatchEntry {
    shared_targets: Arc<Mutex<Vec<Option<CaptureTarget>>>>,
    active_links: Arc<AtomicU64>,
    exit_callback: Arc<Mutex<Option<TopologyExitCallback>>>,
}

struct RootExitWatchRegistry {
    next_id: u64,
    entries: BTreeMap<u64, RootExitWatchEntry>,
    worker_thread: Option<thread::Thread>,
}

static ROOT_EXIT_WATCH: std::sync::OnceLock<Mutex<RootExitWatchRegistry>> =
    std::sync::OnceLock::new();

fn check_stop_roots_exited(
    current_targets: &[Option<CaptureTarget>],
    exit_callback: &Mutex<Option<TopologyExitCallback>>,
) {
    if exit_callback
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_none()
    {
        return;
    }
    let mut has_target = false;
    let mut all_stop_roots_exited = true;
    for target_opt in current_targets {
        let Some(target) = target_opt else {
            continue;
        };
        has_target = true;
        if target.on_root_exit() != OnRootExit::Stop {
            all_stop_roots_exited = false;
            break;
        }
        let Some(root_pid) = target.pid() else {
            all_stop_roots_exited = false;
            break;
        };
        let expected_gen = target.process_start_time().unwrap_or(0);
        let stat = inspect_process_stat_only_in_proc_root(Path::new("/proc"), root_pid);
        if !root_exit_confirmed(stat, expected_gen) {
            all_stop_roots_exited = false;
            break;
        }
    }
    if has_target && all_stop_roots_exited {
        let cb = exit_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(cb) = cb {
            cb();
        }
    }
}

fn register_root_exit_watch(entry: RootExitWatchEntry) -> u64 {
    let reg_mutex = ROOT_EXIT_WATCH.get_or_init(|| {
        Mutex::new(RootExitWatchRegistry {
            next_id: 1,
            entries: BTreeMap::new(),
            worker_thread: None,
        })
    });
    let mut guard = reg_mutex.lock().unwrap_or_else(|e| e.into_inner());
    let was_empty = guard.entries.is_empty();
    let id = guard.next_id;
    guard.next_id = guard.next_id.saturating_add(1);
    guard.entries.insert(id, entry);
    if let Some(ref th) = guard.worker_thread {
        if was_empty {
            th.unpark();
        }
    } else {
        let handle = thread::spawn(|| {
            loop {
                let is_empty = {
                    let Some(m) = ROOT_EXIT_WATCH.get() else {
                        break;
                    };
                    m.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .entries
                        .is_empty()
                };
                if is_empty {
                    thread::park();
                    continue;
                }
                thread::park_timeout(Duration::from_millis(50));
                let snapshot: Vec<RootExitWatchEntry> = {
                    let Some(m) = ROOT_EXIT_WATCH.get() else {
                        break;
                    };
                    let g = m.lock().unwrap_or_else(|e| e.into_inner());
                    g.entries.values().cloned().collect()
                };
                for entry in snapshot {
                    if entry.active_links.load(SeqCst) == 0 {
                        let current = entry
                            .shared_targets
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        check_stop_roots_exited(&current, &entry.exit_callback);
                    }
                }
            }
        });
        guard.worker_thread = Some(handle.thread().clone());
    }
    id
}

fn unregister_root_exit_watch(id: u64) {
    if id == 0 {
        return;
    }
    if let Some(m) = ROOT_EXIT_WATCH.get() {
        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
        g.entries.remove(&id);
    }
}

/// Manager-owned PipeWire fan-in link and process membership controller; streams do not own it.
pub struct PlatformTopologyController {
    sink_name: String,
    targets: Vec<CaptureTarget>,
    shared_targets: Arc<Mutex<Vec<Option<CaptureTarget>>>>,
    topology: Arc<Mutex<NativeTreeMixTopology>>,
    exit_callback: Arc<Mutex<Option<TopologyExitCallback>>>,
    reconcile_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    shutdown_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    watch_id: AtomicU64,
    created_links_count: Arc<AtomicU64>,
    active_links_count: Arc<AtomicU64>,
}

impl PlatformTopologyController {
    fn trigger_reconcile(&self) {
        if let Some(ref hook) = self.reconcile_hook {
            hook();
        }
    }

    pub(crate) fn set_exit_callback(&self, cb: TopologyExitCallback) {
        *self.exit_callback.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    pub fn sink_name(&self) -> &str {
        &self.sink_name
    }

    pub fn created_links_count(&self) -> u64 {
        self.created_links_count.load(SeqCst)
    }

    pub fn active_links_count(&self) -> u64 {
        self.active_links_count.load(SeqCst)
    }

    pub fn is_finished(&self) -> bool {
        self.shutdown_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
    }

    /// Update targets without reopening the stream, retaining shared links and unlinking retired ones.
    pub fn update_targets(
        &mut self,
        new_targets: Vec<CaptureTarget>,
    ) -> Result<Vec<Arc<str>>, CapabilityError> {
        if new_targets.is_empty() {
            return Err(CapabilityError::InvalidTarget);
        }
        for target in &new_targets {
            if matches!(target.kind(), TargetKind::Process | TargetKind::Application) {
                let pid = target.pid().ok_or(CapabilityError::InvalidTarget)?;
                let expected_gen = target
                    .process_start_time()
                    .ok_or(CapabilityError::InvalidTarget)?;
                let stat = inspect_process_stat_only_in_proc_root(Path::new("/proc"), pid)?;
                if expected_gen != 0 && stat.starttime_ticks != expected_gen {
                    return Err(CapabilityError::PidReused);
                }
            }
        }

        let mut old_used = vec![false; self.targets.len()];
        let mut mapping = Vec::with_capacity(new_targets.len());
        for target in &new_targets {
            let mut matched = None;
            for (old_idx, old_target) in self.targets.iter().enumerate() {
                if !old_used[old_idx]
                    && old_target.logical_id() == target.logical_id()
                    && old_target.scope() == target.scope()
                {
                    old_used[old_idx] = true;
                    matched = Some(old_idx);
                    break;
                }
            }
            mapping.push(matched);
        }

        let unlinked = {
            let mut shared = self
                .shared_targets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut topo = self.topology.lock().unwrap_or_else(|e| e.into_inner());
            let unlinked = topo.reconfigure_targets(&mapping);
            *shared = new_targets.iter().cloned().map(Some).collect();
            self.active_links_count
                .store(topo.active_link_count() as u64, SeqCst);
            unlinked
        };
        self.trigger_reconcile();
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
        if let Some(slot) = self
            .shared_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(target_index)
        {
            *slot = None;
        }
        let removed = self
            .topology
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retire_target(target_index);
        self.active_links_count.store(
            self.topology
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_link_count() as u64,
            SeqCst,
        );
        self.trigger_reconcile();
        removed
    }

    fn shutdown(&self) {
        let wid = self.watch_id.swap(0, SeqCst);
        unregister_root_exit_watch(wid);
        if let Some(hook) = self
            .shutdown_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            hook();
        }
    }
}

impl Drop for PlatformTopologyController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct PipeWireStream {
    format: Arc<Format>,
    trace: Option<Arc<Trace>>,
    reads: ReadStream,
    control: ControlHandle,
    default_cancel: Cancellation,
    armed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    ready: Arc<ReadySignal>,
    ended: Arc<AtomicU32>,
    lifecycle: WorkerLifecycle,
    disconnect_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    _reservation: StorageReservation,
}

impl PipeWireStream {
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
        let disconnect_hook = self.disconnect_hook.clone();
        Arc::new(move || {
            let _ = ended.compare_exchange(0, 2, SeqCst, SeqCst);
            lifecycle.request_stop();
            signal_stream_stop(&control, &stop, &ready, Stop::Drain);
            if let Some(ref hook) = disconnect_hook {
                hook();
            }
        })
    }

    pub(crate) fn poll_read_with_cancel(
        &self,
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        self.arm();
        let ctx = StreamReadContext {
            reads: &self.reads,
            ready: &self.ready,
            trace: self.trace.as_ref(),
        };
        poll_read_stream(ctx, frames, timeout, cancel)
    }

    pub(crate) fn poll_read_into_with_cancel(
        &self,
        destination: &mut [u8],
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        self.arm();
        let ctx = StreamReadContext {
            reads: &self.reads,
            ready: &self.ready,
            trace: self.trace.as_ref(),
        };
        poll_read_stream_into(
            ctx,
            self.format.clone(),
            destination,
            frames,
            timeout,
            cancel,
        )
    }

    #[cfg(test)]
    pub(crate) fn from_synthetic_packets_ext(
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
            publish_linux_packet(
                &mut producer,
                &bytes,
                false,
                false,
                frames,
                Some(ts_ns),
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
                    publish_linux_packet(
                        &mut producer,
                        &bytes,
                        false,
                        false,
                        frames,
                        Some(ts_ns),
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
            trace: None,
            reads: ReadStream::new(reader),
            control,
            default_cancel: Cancellation::default(),
            armed: Arc::new(AtomicBool::new(true)),
            stop,
            ready,
            ended,
            lifecycle,
            disconnect_hook: None,
            _reservation: retained_reservation,
        })
    }

    #[cfg(test)]
    pub(crate) fn from_synthetic_packets(
        format: Arc<Format>,
        clock_domain: u64,
        packets: Vec<(Vec<u8>, usize, u64)>,
        budget: &StorageBudget,
    ) -> Result<Self, CapabilityError> {
        Self::from_synthetic_packets_ext(format, clock_domain, packets, true, budget)
    }
}

impl AudioStreamBackend for PipeWireStream {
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

    fn read_with_cancel(
        &mut self,
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        self.poll_read_with_cancel(frames, timeout, cancel)
    }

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
        self.lifecycle.request_stop();
        signal_stream_stop(&self.control, &self.stop, &self.ready, mode);
        if let Some(ref hook) = self.disconnect_hook {
            hook();
        }
    }

    fn resources_done(&self) -> bool {
        self.lifecycle.is_complete() && self.control.resources_done()
    }

    fn wait_cleanup(&self, timeout: Duration) -> bool {
        self.stop.store(true, SeqCst);
        self.ready.notify();
        if let Some(ref hook) = self.disconnect_hook {
            hook();
        }
        let _ = self.lifecycle.wait(timeout);
        self.resources_done()
    }
}

impl Drop for PipeWireStream {
    fn drop(&mut self) {
        self.stop(Stop::Abort);
    }
}

pub(crate) fn linux_endpoint_clock_domain(name: &str) -> u64 {
    endpoint_clock_domain(name, 2)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_linux_packet(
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

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod imp {
    use super::*;
    use crate::loader::{
        PA_SAMPLE_FLOAT32LE, PA_SAMPLE_S16LE, PA_SAMPLE_S24LE, PA_SAMPLE_S32LE, PipeWireLibrary,
        PwBuffer, PwClientEvents, PwClientInfo, PwCoreEvents, PwNodeEvents, PwNodeInfo,
        PwRegistryEvents, PwStreamEvents, PwTime, SpaDict, SpaHook, build_spa_audio_raw_pod,
    };
    use std::collections::BTreeSet;
    use std::ffi::{CStr, c_char, c_int, c_uint, c_void};

    const PW_DIRECTION_INPUT: c_uint = 0;
    const PW_ID_ANY: u32 = 0xffff_ffff;
    const PW_STREAM_FLAG_AUTOCONNECT: c_uint = 1 << 0;
    const PW_STREAM_FLAG_MAP_BUFFERS: c_uint = 1 << 2;
    const PW_STREAM_FLAG_RT_PROCESS: c_uint = 1 << 4;
    const PW_STREAM_STATE_ERROR: c_int = -1;
    const PW_STREAM_STATE_PAUSED: c_int = 2;
    const PW_STREAM_STATE_STREAMING: c_int = 3;
    const SPA_CHUNK_FLAG_CORRUPTED: i32 = 1 << 0;
    const SPA_CHUNK_FLAG_EMPTY: i32 = 1 << 1;

    pub fn open_pipewire_point(
        paths: &LinuxClientPaths,
        target_object: Option<&str>,
        capture_sink: bool,
        overflow: Overflow,
        timing: TimingRequirement,
        budget: &StorageBudget,
        observed: bool,
    ) -> Result<PipeWireStream, CapabilityError> {
        open_pipewire_point_validated(
            paths,
            target_object,
            capture_sink,
            false,
            overflow,
            timing,
            budget,
            observed,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_pipewire_point_validated(
        paths: &LinuxClientPaths,
        target_object: Option<&str>,
        capture_sink: bool,
        pre_validated_sink: bool,
        overflow: Overflow,
        timing: TimingRequirement,
        budget: &StorageBudget,
        observed: bool,
    ) -> Result<PipeWireStream, CapabilityError> {
        let format = Format::new(
            SampleType::F32,
            ByteOrder::Little,
            48_000,
            2,
            Layout::Known(Arc::from([
                crate::core::schema::Channel::FrontLeft,
                crate::core::schema::Channel::FrontRight,
            ])),
        )
        .map_err(|_| CapabilityError::InvalidTarget)?;
        let clock_domain = if capture_sink {
            1
        } else {
            linux_endpoint_clock_domain(target_object.unwrap_or("pw-default-source"))
        };
        open_pipewire_point_with_format_ext(
            paths,
            target_object,
            capture_sink,
            pre_validated_sink,
            format,
            clock_domain,
            overflow,
            timing,
            budget,
            observed,
        )
    }

    pub fn open_pipewire_source_point(
        paths: &LinuxClientPaths,
        source_name: Option<&str>,
        format_override: Option<Format>,
        overflow: Overflow,
        timing: TimingRequirement,
        budget: &StorageBudget,
        observed: bool,
    ) -> Result<PipeWireStream, CapabilityError> {
        if timing == TimingRequirement::Precise {
            return Err(CapabilityError::PreciseTimingUnqualified);
        }
        if source_name.is_some_and(|s| s.is_empty() || s.ends_with(".monitor")) {
            return Err(CapabilityError::InvalidTarget);
        }
        let graph = crate::discovery::collect_pipewire_graph(paths)?;
        let resolved_name = match source_name {
            Some(explicit) => {
                if !graph.sources.iter().any(|(_, n, _)| n == explicit) {
                    return Err(CapabilityError::InvalidTarget);
                }
                explicit.to_owned()
            }
            None => graph
                .default_source_name
                .ok_or(CapabilityError::ServerUnavailable)?,
        };

        let resolved_format = match format_override {
            Some(fmt) => fmt,
            None => {
                let pa_match = crate::discovery::collect_pulse_full_state(paths)
                    .ok()
                    .and_then(|(_, sources, _, _)| {
                        sources
                            .into_iter()
                            .find(|s| !s.is_monitor && s.name == resolved_name)
                    });
                if let Some(src) = pa_match {
                    let sample = match src.sample_format {
                        PA_SAMPLE_S16LE => SampleType::I16,
                        PA_SAMPLE_S24LE => SampleType::I24,
                        PA_SAMPLE_S32LE => SampleType::I32,
                        PA_SAMPLE_FLOAT32LE => SampleType::F32,
                        _ => SampleType::F32,
                    };
                    let (ch, layout) = if src.channels == 1 {
                        (
                            1u16,
                            Layout::Known(Arc::from([crate::core::schema::Channel::Mono])),
                        )
                    } else {
                        (
                            2u16,
                            Layout::Known(Arc::from([
                                crate::core::schema::Channel::FrontLeft,
                                crate::core::schema::Channel::FrontRight,
                            ])),
                        )
                    };
                    let rate = if (8_000..=192_000).contains(&src.rate_hz) {
                        src.rate_hz
                    } else {
                        48_000
                    };
                    Format::new(sample, ByteOrder::Little, rate, ch, layout)
                        .map_err(|_| CapabilityError::InvalidTarget)?
                } else {
                    Format::new(
                        SampleType::F32,
                        ByteOrder::Little,
                        48_000,
                        2,
                        Layout::Known(Arc::from([
                            crate::core::schema::Channel::FrontLeft,
                            crate::core::schema::Channel::FrontRight,
                        ])),
                    )
                    .map_err(|_| CapabilityError::InvalidTarget)?
                }
            }
        };

        open_pipewire_point_with_format_ext(
            paths,
            Some(&resolved_name),
            false,
            true,
            resolved_format,
            linux_endpoint_clock_domain(&resolved_name),
            overflow,
            timing,
            budget,
            observed,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn open_pipewire_point_with_format_ext(
        paths: &LinuxClientPaths,
        target_object: Option<&str>,
        capture_sink: bool,
        pre_validated_sink: bool,
        format: Format,
        clock_domain: u64,
        overflow: Overflow,
        timing: TimingRequirement,
        budget: &StorageBudget,
        observed: bool,
    ) -> Result<PipeWireStream, CapabilityError> {
        if timing == TimingRequirement::Precise {
            return Err(CapabilityError::PreciseTimingUnqualified);
        }
        if !capture_sink && target_object.is_some_and(|t| t.ends_with(".monitor")) {
            return Err(CapabilityError::InvalidTarget);
        }
        if capture_sink
            && !pre_validated_sink
            && let Some(explicit_sink) = target_object
            && !explicit_sink.starts_with("cspa-mix-")
            && let Ok(graph) = crate::discovery::collect_pipewire_graph(paths)
            && !graph.sinks.iter().any(|(_, n, _)| n == explicit_sink)
        {
            return Err(CapabilityError::InvalidTarget);
        }
        let pod = build_spa_audio_raw_pod(format.sample(), format.rate(), format.channels())?;
        let lib = PipeWireLibrary::load_shared(paths).map_err(|err| {
            err.into_capability_error(BackendId::PipeWire, paths.pipewire_min_version)
        })?;
        let format = Arc::new(format);
        let stride = format.bytes_per_frame();
        let limits = StorageLimits::new(
            POOL_SLOTS,
            MAX_FRAMES_PER_SLOT,
            stride,
            POOL_SLOTS * MAX_FRAMES_PER_SLOT * stride,
        )
        .map_err(|_| CapabilityError::CapacityExceeded)?;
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
        let reservation = budget
            .reserve(limits, metadata_bytes)
            .map_err(|_| CapabilityError::CapacityExceeded)?;
        let retained_reservation = reservation.retain();
        let pool = Pool::new_reserved(limits, MAX_FRAMES_PER_SLOT, format.clone(), reservation)
            .map_err(|_| CapabilityError::CapacityExceeded)?;
        let (producer, reader) = if let Some(ref tr) = trace {
            ordering::channel_observed(pool, QUEUE_SLOTS, tr.clone())
        } else {
            ordering::channel(pool, QUEUE_SLOTS)
        }
        .map_err(|_| CapabilityError::CapacityExceeded)?;

        let armed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (spawner, exit_guard) = WorkerLifecycle::prepare(stop.clone());
        let ready = Arc::new(ReadySignal::default());
        let ended = Arc::new(AtomicU32::new(0));
        let armed_worker = armed.clone();
        let stop_worker = stop.clone();
        let ready_worker = ready.clone();
        let ended_worker = ended.clone();
        let target_str = target_object.map(str::to_owned);
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), CapabilityError>>(1);

        let worker = thread::spawn(move || {
            let _exit_guard = exit_guard;
            struct RtContext {
                stream: *mut c_void,
                dequeue_fn: unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer,
                queue_fn: unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int,
                get_time_fn: unsafe extern "C" fn(*mut c_void, *mut PwTime, usize) -> c_int,
                producer: Producer,
                policy: Overflow,
                armed: Arc<AtomicBool>,
                ready: Arc<ReadySignal>,
                worker_thread: thread::Thread,
                clock_domain: u64,
                sequence: u64,
                segment: u64,
                frame_cursor: u64,
                failed: AtomicBool,
                streaming: AtomicBool,
            }

            unsafe extern "C" fn on_state_changed(
                data: *mut c_void,
                _old: c_int,
                state: c_int,
                _error: *const c_char,
            ) {
                // SAFETY: `data` points to `RtContext`.
                unsafe {
                    let ctx = &*(data as *const RtContext);
                    if state == PW_STREAM_STATE_STREAMING {
                        ctx.streaming.store(true, SeqCst);
                        ctx.worker_thread.unpark();
                    } else if state == PW_STREAM_STATE_ERROR {
                        ctx.failed.store(true, SeqCst);
                        ctx.worker_thread.unpark();
                    }
                }
            }

            unsafe extern "C" fn on_process(data: *mut c_void) {
                // SAFETY: `data` points to `RtContext` pinned for the stream's lifetime;
                // no heap allocations occur inside this RT callback.
                unsafe {
                    let ctx = &mut *(data as *mut RtContext);
                    if !ctx.streaming.swap(true, SeqCst) {
                        ctx.worker_thread.unpark();
                    }
                    let buf = (ctx.dequeue_fn)(ctx.stream);
                    if buf.is_null() {
                        return;
                    }
                    if !ctx.armed.load(SeqCst) {
                        let _ = (ctx.queue_fn)(ctx.stream, buf);
                        return;
                    }
                    let acquired = ctx.producer.trace().map(|_| Instant::now());
                    let pw_buf = &*buf;
                    if !pw_buf.buffer.is_null() {
                        let spa_buf = &*pw_buf.buffer;
                        if spa_buf.n_datas >= 1 && !spa_buf.datas.is_null() {
                            let plane = &*spa_buf.datas;
                            if !plane.chunk.is_null() {
                                let chunk = &*plane.chunk;
                                let bytes = chunk.size as usize;
                                let offset = chunk.offset as usize;
                                let bpf = ctx.producer.pool().format().bytes_per_frame();
                                if bytes > 0 && bytes.is_multiple_of(bpf) {
                                    let total_frames = bytes / bpf;
                                    let mut time_info = PwTime::default();
                                    let ts_ns = if (ctx.get_time_fn)(
                                        ctx.stream,
                                        &mut time_info,
                                        std::mem::size_of::<PwTime>(),
                                    ) == 0
                                        && time_info.now > 0
                                    {
                                        Some(time_info.now as u64)
                                    } else {
                                        None
                                    };
                                    let is_empty = (chunk.flags & SPA_CHUNK_FLAG_EMPTY) != 0
                                        || plane.data.is_null();
                                    let is_corrupt = (chunk.flags & SPA_CHUNK_FLAG_CORRUPTED) != 0;
                                    let mut rem = total_frames;
                                    let mut byte_off = offset;
                                    let mut first = true;
                                    while rem > 0 {
                                        let chunk_frames = rem.min(MAX_FRAMES_PER_SLOT);
                                        let chunk_bytes = chunk_frames * bpf;
                                        if is_empty {
                                            publish_linux_packet(
                                                &mut ctx.producer,
                                                &[],
                                                true,
                                                first && is_corrupt,
                                                chunk_frames,
                                                ts_ns,
                                                ctx.clock_domain,
                                                &mut ctx.sequence,
                                                &mut ctx.segment,
                                                &mut ctx.frame_cursor,
                                                ctx.policy,
                                                acquired,
                                            );
                                        } else if byte_off
                                            .checked_add(chunk_bytes)
                                            .is_some_and(|end| end <= plane.maxsize as usize)
                                        {
                                            let src_ptr = (plane.data as *const u8).add(byte_off);
                                            let slice =
                                                std::slice::from_raw_parts(src_ptr, chunk_bytes);
                                            publish_linux_packet(
                                                &mut ctx.producer,
                                                slice,
                                                false,
                                                first && is_corrupt,
                                                chunk_frames,
                                                ts_ns,
                                                ctx.clock_domain,
                                                &mut ctx.sequence,
                                                &mut ctx.segment,
                                                &mut ctx.frame_cursor,
                                                ctx.policy,
                                                acquired,
                                            );
                                        }
                                        first = false;
                                        rem -= chunk_frames;
                                        byte_off += chunk_bytes;
                                    }
                                    ctx.ready.notify();
                                }
                            }
                        }
                    }
                    let _ = (ctx.queue_fn)(ctx.stream, buf);
                }
            }

            // SAFETY: owns `pw_thread_loop`, `pw_context`, `pw_core`, and `pw_stream` for this session.
            unsafe {
                let tloop = (lib.pw_thread_loop_new)(c"cspa-pw-stream".as_ptr(), std::ptr::null());
                if tloop.is_null() {
                    let _ = init_tx.send(Err(CapabilityError::ServerUnavailable));
                    return;
                }
                let loop_obj = (lib.pw_thread_loop_get_loop)(tloop);
                let context = (lib.pw_context_new)(loop_obj, std::ptr::null_mut(), 0);
                if context.is_null() || (lib.pw_thread_loop_start)(tloop) < 0 {
                    if !context.is_null() {
                        (lib.pw_context_destroy)(context);
                    }
                    (lib.pw_thread_loop_destroy)(tloop);
                    let _ = init_tx.send(Err(CapabilityError::ServerUnavailable));
                    return;
                }
                (lib.pw_thread_loop_lock)(tloop);
                let core = (lib.pw_context_connect)(context, std::ptr::null_mut(), 0);
                if core.is_null() {
                    (lib.pw_thread_loop_unlock)(tloop);
                    (lib.pw_thread_loop_stop)(tloop);
                    (lib.pw_context_destroy)(context);
                    (lib.pw_thread_loop_destroy)(tloop);
                    let _ = init_tx.send(Err(CapabilityError::ServerUnavailable));
                    return;
                }

                let mut prop_pairs = vec![
                    ("media.type", "Audio"),
                    ("media.category", "Capture"),
                    ("node.want-driver", "false"),
                    ("node.dont-reconnect", "true"),
                    ("node.latency", "256/48000"),
                ];
                if capture_sink {
                    prop_pairs.push(("stream.capture.sink", "true"));
                }
                if let Some(ref target) = target_str {
                    prop_pairs.push(("target.object", target.as_str()));
                }
                let props = lib.new_properties(&prop_pairs);
                let stream = (lib.pw_stream_new)(core, c"cspa-capture".as_ptr(), props);
                if stream.is_null() {
                    (lib.pw_core_disconnect)(core);
                    (lib.pw_thread_loop_unlock)(tloop);
                    (lib.pw_thread_loop_stop)(tloop);
                    (lib.pw_context_destroy)(context);
                    (lib.pw_thread_loop_destroy)(tloop);
                    let _ = init_tx.send(Err(CapabilityError::ServerUnavailable));
                    return;
                }

                let mut rt_ctx = Box::new(RtContext {
                    stream,
                    dequeue_fn: lib.pw_stream_dequeue_buffer,
                    queue_fn: lib.pw_stream_queue_buffer,
                    get_time_fn: lib.pw_stream_get_time_n,
                    producer,
                    policy: overflow,
                    armed: armed_worker,
                    ready: ready_worker.clone(),
                    worker_thread: thread::current(),
                    clock_domain,
                    sequence: 0,
                    segment: 1,
                    frame_cursor: 0,
                    failed: AtomicBool::new(false),
                    streaming: AtomicBool::new(false),
                });
                static STREAM_EVENTS: PwStreamEvents = PwStreamEvents {
                    version: 2,
                    destroy: None,
                    state_changed: Some(on_state_changed),
                    control_info: None,
                    io_changed: None,
                    param_changed: None,
                    add_buffer: None,
                    remove_buffer: None,
                    process: Some(on_process),
                    drained: None,
                    command: None,
                    trigger_done: None,
                };
                let mut stream_hook = Box::new(SpaHook::default());
                let rt_ptr: *mut c_void = (&mut *rt_ctx as *mut RtContext).cast();
                (lib.pw_stream_add_listener)(stream, &mut *stream_hook, &STREAM_EVENTS, rt_ptr);

                let mut params: [*const c_void; 1] = [pod.0.as_ptr().cast()];
                let flags = PW_STREAM_FLAG_AUTOCONNECT
                    | PW_STREAM_FLAG_MAP_BUFFERS
                    | PW_STREAM_FLAG_RT_PROCESS;
                let conn_rc = (lib.pw_stream_connect)(
                    stream,
                    PW_DIRECTION_INPUT,
                    PW_ID_ANY,
                    flags,
                    params.as_mut_ptr(),
                    1,
                );
                (lib.pw_thread_loop_unlock)(tloop);

                if conn_rc < 0 {
                    (lib.pw_thread_loop_stop)(tloop);
                    (lib.pw_stream_destroy)(stream);
                    (lib.pw_core_disconnect)(core);
                    (lib.pw_context_destroy)(context);
                    (lib.pw_thread_loop_destroy)(tloop);
                    let _ = init_tx.send(Err(CapabilityError::ServerUnavailable));
                    return;
                }

                let start_wait = Instant::now();
                let startup_budget = Duration::from_secs(3);
                while !rt_ctx.streaming.load(SeqCst)
                    && !rt_ctx.failed.load(SeqCst)
                    && !stop_worker.load(SeqCst)
                    && start_wait.elapsed() < startup_budget
                {
                    let rem = startup_budget.saturating_sub(start_wait.elapsed());
                    if !rem.is_zero() {
                        thread::park_timeout(rem);
                    }
                }
                if rt_ctx.failed.load(SeqCst) {
                    (lib.pw_thread_loop_stop)(tloop);
                    (lib.pw_stream_destroy)(stream);
                    (lib.pw_core_disconnect)(core);
                    (lib.pw_context_destroy)(context);
                    (lib.pw_thread_loop_destroy)(tloop);
                    let _ = init_tx.send(Err(CapabilityError::ServerUnavailable));
                    return;
                }

                let _ = init_tx.send(Ok(()));

                while !stop_worker.load(SeqCst)
                    && !rt_ctx.producer.control_handle().stopping()
                    && !rt_ctx.failed.load(SeqCst)
                {
                    thread::park();
                }

                (lib.pw_thread_loop_lock)(tloop);
                let _ = (lib.pw_stream_disconnect)(stream);
                (lib.pw_thread_loop_unlock)(tloop);
                (lib.pw_thread_loop_stop)(tloop);

                if rt_ctx.failed.load(SeqCst) {
                    let _ = ended_worker.compare_exchange(0, 3, SeqCst, SeqCst);
                    rt_ctx.producer.fail_capture(Failure::Backend);
                } else {
                    let _ = ended_worker.compare_exchange(0, 1, SeqCst, SeqCst);
                }
                rt_ctx.producer.close();
                ready_worker.notify();

                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(tloop);
            }
        });

        let lifecycle = spawner.bind(worker);
        match init_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                let control = reader.control_handle();
                Ok(PipeWireStream {
                    format,
                    trace,
                    reads: ReadStream::new(reader),
                    control,
                    default_cancel: Cancellation::default(),
                    armed,
                    stop,
                    ready,
                    ended,
                    lifecycle,
                    disconnect_hook: None,
                    _reservation: retained_reservation,
                })
            }
            Ok(Err(err)) => {
                let _ = lifecycle.wait(Duration::from_secs(5));
                Err(err)
            }
            Err(_) => {
                let _ = lifecycle.wait(Duration::from_millis(500));
                Err(CapabilityError::ServerUnavailable)
            }
        }
    }

    const FANIN_POOL_SLOTS: usize = 32;
    const FANIN_QUEUE_SLOTS: usize = 32;
    const FANIN_MAX_FRAMES_PER_SLOT: usize = 512;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum FaninPortCh {
        Fl,
        Fr,
        Mono,
    }

    struct FaninBoundObj {
        proxy: *mut c_void,
        _hook: Box<SpaHook>,
    }

    struct FaninRtContext {
        tloop: *mut c_void,
        signal_fn: unsafe extern "C" fn(*mut c_void, bool),
        gs_ptr: AtomicU64,
        stream: *mut c_void,
        dequeue_fn: unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer,
        queue_fn: unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int,
        get_time_fn: unsafe extern "C" fn(*mut c_void, *mut PwTime, usize) -> c_int,
        producer: Mutex<Option<Producer>>,
        policy: Overflow,
        armed: Arc<AtomicBool>,
        active_links: Arc<AtomicU64>,
        ready: Arc<ReadySignal>,
        ended: Arc<AtomicU32>,
        clock_domain: u64,
        sequence: u64,
        segment: u64,
        frame_cursor: u64,
        state: AtomicU32,
        failed: AtomicBool,
    }

    struct FaninGraphState {
        lib: Arc<PipeWireLibrary>,
        tloop: *mut c_void,
        core: *mut c_void,
        stream: *mut c_void,
        registry: *mut c_void,
        stream_node_name: String,
        stream_node_id: Option<u32>,
        stream_in_fl: Option<u32>,
        stream_in_fr: Option<u32>,
        input_ports_by_node: BTreeMap<u32, (Option<u32>, Option<u32>)>,
        sync1_seq: c_int,
        sync1_done: bool,
        core_failed: bool,
        known_clients: BTreeSet<u32>,
        client_app_pids: BTreeMap<u32, u32>,
        client_sec_pids: BTreeMap<u32, u32>,
        output_nodes: BTreeMap<u32, (Option<u32>, Option<u32>)>,
        output_ports: BTreeMap<u32, (u32, FaninPortCh)>,
        bound_objs: BTreeMap<u32, FaninBoundObj>,
        link_proxies: BTreeMap<Arc<str>, *mut c_void>,
        cached_proc_map: Option<BTreeMap<u32, ProcStatRecord>>,
        shared_targets: Arc<Mutex<Vec<Option<CaptureTarget>>>>,
        topology: Arc<Mutex<NativeTreeMixTopology>>,
        exit_callback: Arc<Mutex<Option<TopologyExitCallback>>>,
        created_links_count: Arc<AtomicU64>,
        active_links_count: Arc<AtomicU64>,
    }

    struct PwFaninTeardown {
        lib: Arc<PipeWireLibrary>,
        tloop: *mut c_void,
        context: *mut c_void,
        core: *mut c_void,
        stream: *mut c_void,
        rt_ctx: Box<FaninRtContext>,
        graph_state: Box<std::cell::UnsafeCell<FaninGraphState>>,
        _hooks: Box<(SpaHook, SpaHook, SpaHook)>,
    }

    // SAFETY: PipeWire session pointers inside `PwFaninTeardown` are synchronized via
    // `pw_thread_loop_lock`/`pw_thread_loop_unlock`, `FaninRtContext::producer` is guarded by a
    // `Mutex` (`try_lock` on the RT data-loop, `lock` after `pw_stream_disconnect`), and `Drop`
    // halts `tloop` before freeing any C handle or pinned callback state.
    unsafe impl Send for PwFaninTeardown {}
    // SAFETY: Shared references to `PwFaninTeardown` only access `lib`, `tloop`/`core`/`stream`
    // under `pw_thread_loop_lock`, or atomic/mutex-guarded fields on `rt_ctx`.
    unsafe impl Sync for PwFaninTeardown {}

    impl Drop for PwFaninTeardown {
        fn drop(&mut self) {
            // SAFETY: runs only after both `stream_worker` and `topo_worker` have disconnected
            // `stream`, destroyed all registry/link proxies, and exited. Stopping `tloop` halts
            // all PipeWire callbacks before destroying C objects and dropping pinned hooks/contexts.
            unsafe {
                if !self.tloop.is_null() {
                    (self.lib.pw_thread_loop_stop)(self.tloop);
                }
                if !self.stream.is_null() {
                    (self.lib.pw_stream_destroy)(self.stream);
                }
                if !self.core.is_null() {
                    (self.lib.pw_core_disconnect)(self.core);
                }
                if !self.context.is_null() {
                    (self.lib.pw_context_destroy)(self.context);
                }
                if !self.tloop.is_null() {
                    (self.lib.pw_thread_loop_destroy)(self.tloop);
                }
            }
        }
    }

    /// Open a coordinated single-`pw_thread_loop` direct `pw_stream` input-port fan-in session
    /// (`0` virtual `support.null-audio-sink` nodes, `"node.autoconnect" = "false"`,
    /// `"node.latency" = "256/48000"`), returning the strictly separated `(PipeWireStream,
    /// PlatformTopologyController)` pair.
    pub fn open_pipewire_fanin_session(
        paths: &LinuxClientPaths,
        targets: Vec<CaptureTarget>,
        max_links: usize,
        overflow: Overflow,
        timing: TimingRequirement,
        budget: &StorageBudget,
        observed: bool,
    ) -> Result<(PipeWireStream, PlatformTopologyController), CapabilityError> {
        if timing == TimingRequirement::Precise {
            return Err(CapabilityError::PreciseTimingUnqualified);
        }
        if targets.is_empty() {
            return Err(CapabilityError::InvalidTarget);
        }
        let mut target_root_stats: BTreeMap<u32, ProcStatRecord> = BTreeMap::new();
        for target in &targets {
            if matches!(target.kind(), TargetKind::Process | TargetKind::Application) {
                let pid = target.pid().ok_or(CapabilityError::InvalidTarget)?;
                let expected_gen = target
                    .process_start_time()
                    .ok_or(CapabilityError::InvalidTarget)?;
                let stat = inspect_process_stat_only_in_proc_root(Path::new("/proc"), pid)?;
                if expected_gen != 0 && stat.starttime_ticks != expected_gen {
                    return Err(CapabilityError::PidReused);
                }
                target_root_stats.insert(pid, stat);
            }
        }

        let format = Format::new(
            SampleType::F32,
            ByteOrder::Little,
            48_000,
            2,
            Layout::Known(Arc::from([
                crate::core::schema::Channel::FrontLeft,
                crate::core::schema::Channel::FrontRight,
            ])),
        )
        .map_err(|_| CapabilityError::InvalidTarget)?;
        let pod = build_spa_audio_raw_pod(format.sample(), format.rate(), format.channels())?;
        let lib = PipeWireLibrary::load_shared(paths).map_err(|err| {
            err.into_capability_error(BackendId::PipeWire, paths.pipewire_min_version)
        })?;

        let format = Arc::new(format);
        let stride = format.bytes_per_frame();
        let limits = StorageLimits::new(
            FANIN_POOL_SLOTS,
            FANIN_MAX_FRAMES_PER_SLOT,
            stride,
            FANIN_POOL_SLOTS * FANIN_MAX_FRAMES_PER_SLOT * stride,
        )
        .map_err(|_| CapabilityError::CapacityExceeded)?;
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
        let reservation = budget
            .reserve(limits, metadata_bytes)
            .map_err(|_| CapabilityError::CapacityExceeded)?;
        let retained_reservation = reservation.retain();
        let pool = Pool::new_reserved(
            limits,
            FANIN_MAX_FRAMES_PER_SLOT,
            format.clone(),
            reservation,
        )
        .map_err(|_| CapabilityError::CapacityExceeded)?;
        let (producer, reader) = if let Some(ref tr) = trace {
            ordering::channel_observed(pool, FANIN_QUEUE_SLOTS, tr.clone())
        } else {
            ordering::channel(pool, FANIN_QUEUE_SLOTS)
        }
        .map_err(|_| CapabilityError::CapacityExceeded)?;

        let topology = Arc::new(Mutex::new(
            NativeTreeMixTopology::new(max_links.clamp(1, 256))
                .map_err(|_| CapabilityError::CapacityExceeded)?,
        ));
        let seq = MIX_SINK_COUNTER.fetch_add(1, SeqCst);
        let stream_node_name = format!("cspa-mix-{}-{seq}", std::process::id());

        static FANIN_STREAM_EVENTS: PwStreamEvents = PwStreamEvents {
            version: 2,
            destroy: None,
            state_changed: Some(on_fanin_state_changed),
            control_info: None,
            io_changed: None,
            param_changed: None,
            add_buffer: None,
            remove_buffer: None,
            process: Some(on_fanin_process),
            drained: None,
            command: None,
            trigger_done: None,
        };

        static FANIN_CORE_EVENTS: PwCoreEvents = PwCoreEvents {
            version: 0,
            info: None,
            done: Some(on_fanin_core_done),
            ping: None,
            error: Some(on_fanin_core_error),
            remove_id: None,
            bound_id: None,
            add_mem: None,
            remove_mem: None,
            bound_props: None,
        };

        static FANIN_REGISTRY_EVENTS: PwRegistryEvents = PwRegistryEvents {
            version: 0,
            global: Some(on_fanin_global),
            global_remove: Some(on_fanin_global_remove),
        };

        static FANIN_NODE_EVENTS: PwNodeEvents = PwNodeEvents {
            version: 0,
            info: Some(on_fanin_node_info),
            param: None,
        };

        static FANIN_CLIENT_EVENTS: PwClientEvents = PwClientEvents {
            version: 0,
            info: Some(on_fanin_client_info),
            permissions: None,
        };

        unsafe extern "C" fn on_fanin_state_changed(
            data: *mut c_void,
            _old: c_int,
            state: c_int,
            _error: *const c_char,
        ) {
            // SAFETY: `data` points to `FaninRtContext` pinned inside `PwFaninTeardown`.
            unsafe {
                let ctx = &*(data as *const FaninRtContext);
                if state == PW_STREAM_STATE_ERROR {
                    ctx.failed.store(true, SeqCst);
                    let _ = ctx.ended.compare_exchange(0, 3, SeqCst, SeqCst);
                    if let Ok(mut guard) = ctx.producer.try_lock()
                        && let Some(mut prod) = guard.take()
                    {
                        prod.fail_capture(Failure::Backend);
                        prod.close();
                    }
                    ctx.ready.notify();
                    (ctx.signal_fn)(ctx.tloop, false);
                } else if state >= 0 {
                    ctx.state.store(state as u32, SeqCst);
                    if state >= PW_STREAM_STATE_PAUSED {
                        let gs_addr = ctx.gs_ptr.load(SeqCst) as usize as *mut FaninGraphState;
                        if !gs_addr.is_null() {
                            reconcile_fanin_in_place(&mut *gs_addr);
                        }
                        (ctx.signal_fn)(ctx.tloop, false);
                    }
                }
            }
        }

        unsafe extern "C" fn on_fanin_process(data: *mut c_void) {
            // SAFETY: `data` points to `FaninRtContext` pinned inside `PwFaninTeardown`;
            // uses non-blocking `try_lock` and zero heap allocations on the RT data-loop.
            unsafe {
                let ctx = &mut *(data as *mut FaninRtContext);
                let buf = (ctx.dequeue_fn)(ctx.stream);
                if buf.is_null() {
                    return;
                }
                if !ctx.armed.load(SeqCst) || ctx.active_links.load(SeqCst) == 0 {
                    let _ = (ctx.queue_fn)(ctx.stream, buf);
                    return;
                }
                let Ok(mut prod_guard) = ctx.producer.try_lock() else {
                    let _ = (ctx.queue_fn)(ctx.stream, buf);
                    return;
                };
                let Some(ref mut producer) = *prod_guard else {
                    let _ = (ctx.queue_fn)(ctx.stream, buf);
                    return;
                };
                let acquired = producer.trace().map(|_| Instant::now());
                let pw_buf = &*buf;
                if !pw_buf.buffer.is_null() {
                    let spa_buf = &*pw_buf.buffer;
                    if spa_buf.n_datas >= 1 && !spa_buf.datas.is_null() {
                        let plane = &*spa_buf.datas;
                        if !plane.chunk.is_null() {
                            let chunk = &*plane.chunk;
                            let bytes = chunk.size as usize;
                            let offset = chunk.offset as usize;
                            let bpf = producer.pool().format().bytes_per_frame();
                            if bytes > 0 && bytes.is_multiple_of(bpf) {
                                let total_frames = bytes / bpf;
                                let mut time_info = PwTime::default();
                                let ts_ns = if (ctx.get_time_fn)(
                                    ctx.stream,
                                    &mut time_info,
                                    std::mem::size_of::<PwTime>(),
                                ) == 0
                                    && time_info.now > 0
                                {
                                    Some(time_info.now as u64)
                                } else {
                                    None
                                };
                                let is_empty = (chunk.flags & SPA_CHUNK_FLAG_EMPTY) != 0
                                    || plane.data.is_null();
                                let is_corrupt = (chunk.flags & SPA_CHUNK_FLAG_CORRUPTED) != 0;
                                let mut rem = total_frames;
                                let mut byte_off = offset;
                                let mut first = true;
                                while rem > 0 {
                                    let chunk_frames = rem.min(FANIN_MAX_FRAMES_PER_SLOT);
                                    let chunk_bytes = chunk_frames * bpf;
                                    if is_empty {
                                        publish_linux_packet(
                                            producer,
                                            &[],
                                            true,
                                            first && is_corrupt,
                                            chunk_frames,
                                            ts_ns,
                                            ctx.clock_domain,
                                            &mut ctx.sequence,
                                            &mut ctx.segment,
                                            &mut ctx.frame_cursor,
                                            ctx.policy,
                                            acquired,
                                        );
                                    } else if byte_off
                                        .checked_add(chunk_bytes)
                                        .is_some_and(|end| end <= plane.maxsize as usize)
                                    {
                                        let src_ptr = (plane.data as *const u8).add(byte_off);
                                        let slice =
                                            std::slice::from_raw_parts(src_ptr, chunk_bytes);
                                        publish_linux_packet(
                                            producer,
                                            slice,
                                            false,
                                            first && is_corrupt,
                                            chunk_frames,
                                            ts_ns,
                                            ctx.clock_domain,
                                            &mut ctx.sequence,
                                            &mut ctx.segment,
                                            &mut ctx.frame_cursor,
                                            ctx.policy,
                                            acquired,
                                        );
                                    }
                                    first = false;
                                    rem -= chunk_frames;
                                    byte_off += chunk_bytes;
                                }
                                ctx.ready.notify();
                            }
                        }
                    }
                }
                drop(prod_guard);
                let _ = (ctx.queue_fn)(ctx.stream, buf);
            }
        }

        unsafe extern "C" fn on_fanin_core_done(data: *mut c_void, id: u32, seq: c_int) {
            // SAFETY: `data` points to `FaninGraphState` pinned inside `PwFaninTeardown`.
            unsafe {
                let st = &mut *(data as *mut FaninGraphState);
                if id == 0 && seq == st.sync1_seq {
                    st.sync1_done = true;
                    reconcile_fanin_in_place(st);
                    (st.lib.pw_thread_loop_signal)(st.tloop, false);
                }
            }
        }

        unsafe extern "C" fn on_fanin_core_error(
            data: *mut c_void,
            id: u32,
            _seq: c_int,
            _res: c_int,
            _msg: *const c_char,
        ) {
            // SAFETY: `data` points to `FaninGraphState`; only `PW_ID_CORE` (`0`) is fatal.
            if id == 0 {
                unsafe {
                    let st = &mut *(data as *mut FaninGraphState);
                    st.core_failed = true;
                    (st.lib.pw_thread_loop_signal)(st.tloop, false);
                }
            }
        }

        unsafe fn maybe_bind_client_locked(
            st: &mut FaninGraphState,
            client_id: u32,
            cb_data: *mut c_void,
        ) {
            if st.bound_objs.contains_key(&client_id)
                || st.client_app_pids.contains_key(&client_id)
                || !st.known_clients.contains(&client_id)
            {
                return;
            }
            // SAFETY: called on `tloop` callback with valid `st.registry` and `'static` `FANIN_CLIENT_EVENTS`.
            unsafe {
                let proxy = st.lib.registry_bind(
                    st.registry,
                    client_id,
                    c"PipeWire:Interface:Client".as_ptr(),
                    3,
                    0,
                );
                if !proxy.is_null() {
                    let mut hook = Box::new(SpaHook::default());
                    (st.lib.pw_proxy_add_object_listener)(
                        proxy,
                        &mut *hook,
                        (&FANIN_CLIENT_EVENTS as *const PwClientEvents).cast(),
                        cb_data,
                    );
                    st.bound_objs
                        .insert(client_id, FaninBoundObj { proxy, _hook: hook });
                }
            }
        }

        unsafe extern "C" fn on_fanin_node_info(data: *mut c_void, info: *const PwNodeInfo) {
            // SAFETY: `data` points to `FaninGraphState` and `info` is valid during callback.
            unsafe {
                if info.is_null() {
                    return;
                }
                let st = &mut *(data as *mut FaninGraphState);
                let inf = &*info;
                if !inf.props.is_null() {
                    let app_pid = SpaDict::lookup(inf.props, "application.process.id")
                        .and_then(|s| s.trim().parse::<u32>().ok());
                    let client_id = SpaDict::lookup(inf.props, "client.id")
                        .and_then(|s| s.trim().parse::<u32>().ok());
                    let entry = st.output_nodes.entry(inf.id).or_insert((None, None));
                    if client_id.is_some() {
                        entry.0 = client_id;
                    }
                    if app_pid.is_some() {
                        entry.1 = app_pid;
                    } else if let Some(cid) = entry.0 {
                        maybe_bind_client_locked(st, cid, data);
                    }
                }
                reconcile_fanin_in_place(st);
            }
        }

        unsafe extern "C" fn on_fanin_client_info(data: *mut c_void, info: *const PwClientInfo) {
            // SAFETY: `data` points to `FaninGraphState` and `info` is valid during callback.
            unsafe {
                if info.is_null() {
                    return;
                }
                let st = &mut *(data as *mut FaninGraphState);
                let inf = &*info;
                if !inf.props.is_null() {
                    if let Some(pid_txt) = SpaDict::lookup(inf.props, "application.process.id")
                        && let Ok(pid) = pid_txt.trim().parse::<u32>()
                    {
                        st.client_app_pids.insert(inf.id, pid);
                    }
                    if let Some(sec_txt) = SpaDict::lookup(inf.props, "pipewire.sec.pid")
                        && let Ok(sec_pid) = sec_txt.trim().parse::<u32>()
                    {
                        st.client_sec_pids.insert(inf.id, sec_pid);
                    }
                }
                reconcile_fanin_in_place(st);
            }
        }

        unsafe extern "C" fn on_fanin_global(
            data: *mut c_void,
            id: u32,
            _permissions: u32,
            type_ptr: *const c_char,
            _version: u32,
            props: *const SpaDict,
        ) {
            // SAFETY: `data` points to `FaninGraphState` and `type_ptr`/`props` are valid during callback.
            unsafe {
                if type_ptr.is_null() || props.is_null() {
                    return;
                }
                let st = &mut *(data as *mut FaninGraphState);
                let Ok(type_str) = CStr::from_ptr(type_ptr).to_str() else {
                    return;
                };
                match type_str {
                    "PipeWire:Interface:Client" => {
                        st.known_clients.insert(id);
                        if let Some(pid_txt) = SpaDict::lookup(props, "application.process.id")
                            && let Ok(pid) = pid_txt.trim().parse::<u32>()
                        {
                            st.client_app_pids.insert(id, pid);
                        }
                        if let Some(sec_txt) = SpaDict::lookup(props, "pipewire.sec.pid")
                            && let Ok(sec_pid) = sec_txt.trim().parse::<u32>()
                        {
                            st.client_sec_pids.insert(id, sec_pid);
                        }
                        let needed_by_output = st
                            .output_nodes
                            .values()
                            .any(|&(cid, app_pid)| cid == Some(id) && app_pid.is_none());
                        if needed_by_output && !st.client_app_pids.contains_key(&id) {
                            maybe_bind_client_locked(st, id, data);
                        }
                        reconcile_fanin_in_place(st);
                    }
                    "PipeWire:Interface:Node" => {
                        let own_nid = {
                            let n = (st.lib.pw_stream_get_node_id)(st.stream);
                            (n != PW_ID_ANY && n != 0).then_some(n)
                        };
                        let name = SpaDict::lookup(props, "node.name").unwrap_or_default();
                        if Some(id) == own_nid || name == st.stream_node_name {
                            st.stream_node_id = Some(id);
                            if let Some(&(fl, fr)) = st.input_ports_by_node.get(&id) {
                                if fl.is_some() {
                                    st.stream_in_fl = fl;
                                }
                                if fr.is_some() {
                                    st.stream_in_fr = fr;
                                }
                            }
                            reconcile_fanin_in_place(st);
                            return;
                        }
                        let media_class = SpaDict::lookup(props, "media.class").unwrap_or_default();
                        if media_class == "Stream/Output/Audio" {
                            let client_id = SpaDict::lookup(props, "client.id")
                                .and_then(|s| s.trim().parse::<u32>().ok());
                            let app_pid = SpaDict::lookup(props, "application.process.id")
                                .and_then(|s| s.trim().parse::<u32>().ok());
                            st.output_nodes.insert(id, (client_id, app_pid));
                            let client_already_has_app_pid =
                                client_id.is_some_and(|cid| st.client_app_pids.contains_key(&cid));
                            if app_pid.is_none() && !client_already_has_app_pid {
                                let proxy = st.lib.registry_bind(
                                    st.registry,
                                    id,
                                    c"PipeWire:Interface:Node".as_ptr(),
                                    3,
                                    0,
                                );
                                if !proxy.is_null() {
                                    let mut hook = Box::new(SpaHook::default());
                                    (st.lib.pw_proxy_add_object_listener)(
                                        proxy,
                                        &mut *hook,
                                        (&FANIN_NODE_EVENTS as *const PwNodeEvents).cast(),
                                        data,
                                    );
                                    st.bound_objs
                                        .insert(id, FaninBoundObj { proxy, _hook: hook });
                                }
                                if let Some(cid) = client_id {
                                    maybe_bind_client_locked(st, cid, data);
                                }
                            }
                            reconcile_fanin_in_place(st);
                        }
                    }
                    "PipeWire:Interface:Port" => {
                        let Some(node_id) = SpaDict::lookup(props, "node.id")
                            .and_then(|s| s.trim().parse::<u32>().ok())
                        else {
                            return;
                        };
                        let direction =
                            SpaDict::lookup(props, "port.direction").unwrap_or_default();
                        let channel = SpaDict::lookup(props, "audio.channel").unwrap_or_default();
                        if direction == "in" {
                            let is_fl = channel == "FL" || channel == "MONO";
                            let is_fr = channel == "FR";
                            if !is_fl && !is_fr {
                                return;
                            }
                            let entry = st
                                .input_ports_by_node
                                .entry(node_id)
                                .or_insert((None, None));
                            if is_fl {
                                entry.0 = Some(id);
                            } else {
                                entry.1 = Some(id);
                            }
                            let own_nid = st.stream_node_id.or_else(|| {
                                let n = (st.lib.pw_stream_get_node_id)(st.stream);
                                (n != PW_ID_ANY && n != 0).then_some(n)
                            });
                            if Some(node_id) == own_nid {
                                st.stream_node_id = Some(node_id);
                                if is_fl {
                                    st.stream_in_fl = Some(id);
                                } else {
                                    st.stream_in_fr = Some(id);
                                }
                                reconcile_fanin_in_place(st);
                            }
                        } else if direction == "out" {
                            let port_ch = match channel.as_str() {
                                "FL" => FaninPortCh::Fl,
                                "FR" => FaninPortCh::Fr,
                                "MONO" => FaninPortCh::Mono,
                                _ => return,
                            };
                            st.output_ports.insert(id, (node_id, port_ch));
                            reconcile_fanin_in_place(st);
                        }
                    }
                    _ => {}
                }
            }
        }

        unsafe extern "C" fn on_fanin_global_remove(data: *mut c_void, id: u32) {
            // SAFETY: `data` points to `FaninGraphState`.
            unsafe {
                let st = &mut *(data as *mut FaninGraphState);
                if st.stream_node_id == Some(id) {
                    st.stream_node_id = None;
                    st.stream_in_fl = None;
                    st.stream_in_fr = None;
                }
                if st.stream_in_fl == Some(id) {
                    st.stream_in_fl = None;
                }
                if st.stream_in_fr == Some(id) {
                    st.stream_in_fr = None;
                }
                st.known_clients.remove(&id);
                st.output_nodes.remove(&id);
                st.output_ports.remove(&id);
                st.input_ports_by_node.remove(&id);
                st.client_app_pids.remove(&id);
                st.client_sec_pids.remove(&id);
                if let Some(bound) = st.bound_objs.remove(&id)
                    && !bound.proxy.is_null()
                {
                    (st.lib.pw_proxy_destroy)(bound.proxy);
                }
                reconcile_fanin_in_place(st);
            }
        }

        unsafe fn reconcile_fanin_in_place(st: &mut FaninGraphState) {
            if !st.sync1_done {
                return;
            }
            if st.output_ports.is_empty() && st.link_proxies.is_empty() {
                if st.active_links_count.load(SeqCst) == 0 {
                    let current_targets = st
                        .shared_targets
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    check_stop_roots_exited(&current_targets, &st.exit_callback);
                }
                return;
            }
            if st.stream_node_id.is_none() {
                let n = unsafe { (st.lib.pw_stream_get_node_id)(st.stream) };
                if n != PW_ID_ANY && n != 0 {
                    st.stream_node_id = Some(n);
                }
            }
            if let Some(nid) = st.stream_node_id
                && (st.stream_in_fl.is_none() || st.stream_in_fr.is_none())
                && let Some(&(fl, fr)) = st.input_ports_by_node.get(&nid)
            {
                if fl.is_some() {
                    st.stream_in_fl = fl;
                }
                if fr.is_some() {
                    st.stream_in_fr = fr;
                }
            }
            let (Some(in_node), Some(in_fl), Some(in_fr)) =
                (st.stream_node_id, st.stream_in_fl, st.stream_in_fr)
            else {
                return;
            };
            let current_targets = st
                .shared_targets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let mut changed = false;

            {
                let mut topo = st.topology.lock().unwrap_or_else(|e| e.into_inner());
                let _ = topo.prune_missing_sources(|src_key| {
                    let Some((lhs, _rhs)) = src_key.split_once("->") else {
                        return false;
                    };
                    let Some((node_s, port_s)) = lhs.split_once(':') else {
                        return false;
                    };
                    let (Ok(node_id), Ok(port_id)) = (node_s.parse::<u32>(), port_s.parse::<u32>())
                    else {
                        return false;
                    };
                    st.output_nodes.contains_key(&node_id)
                        && st
                            .output_ports
                            .get(&port_id)
                            .is_some_and(|&(n, _)| n == node_id)
                });
                st.active_links_count
                    .store(topo.active_link_count() as u64, SeqCst);
                let active_set: BTreeSet<Arc<str>> = topo.active_sources().into_iter().collect();
                drop(topo);

                let mut to_remove = Vec::new();
                for key in st.link_proxies.keys() {
                    if !active_set.contains(key) {
                        to_remove.push(key.clone());
                    }
                }
                for key in to_remove {
                    if let Some(proxy) = st.link_proxies.remove(&key)
                        && !proxy.is_null()
                    {
                        // SAFETY: `tloop` lock is held by caller.
                        unsafe { (st.lib.pw_proxy_destroy)(proxy) };
                        changed = true;
                    }
                }
            }

            if st.cached_proc_map.is_none() {
                if changed {
                    // SAFETY: `tloop` lock is held by caller.
                    let _ = unsafe { st.lib.core_sync(st.core, 0, 3) };
                }
                return;
            }

            let any_tree = current_targets
                .iter()
                .flatten()
                .any(|t| t.scope() == ProcessScope::Tree);
            let mut candidate_pids: Vec<(u32, FaninPortCh, u32, u32)> = Vec::new();
            for (&out_port_id, &(out_node_id, port_ch)) in &st.output_ports {
                let Some(&(client_id, node_app_pid)) = st.output_nodes.get(&out_node_id) else {
                    continue;
                };
                let Some(node_pid) = crate::discovery::resolve_pipewire_node_pid(
                    node_app_pid,
                    client_id,
                    &st.client_app_pids,
                    &st.client_sec_pids,
                ) else {
                    continue;
                };
                candidate_pids.push((out_port_id, port_ch, out_node_id, node_pid));
            }

            if let Some(ref mut proc_map) = st.cached_proc_map {
                for target in current_targets.iter().flatten() {
                    if let Some(root_pid) = target.pid()
                        && !proc_map.contains_key(&root_pid)
                        && let Ok(rec) =
                            inspect_process_stat_only_in_proc_root(Path::new("/proc"), root_pid)
                    {
                        proc_map.insert(root_pid, rec);
                    }
                }
                if any_tree {
                    for &(_, _, _, node_pid) in &candidate_pids {
                        populate_ancestry_chain_in_proc_root(
                            Path::new("/proc"),
                            node_pid,
                            proc_map,
                        );
                    }
                } else {
                    for &(_, _, _, node_pid) in &candidate_pids {
                        if !proc_map.contains_key(&node_pid)
                            && let Ok(rec) =
                                inspect_process_stat_only_in_proc_root(Path::new("/proc"), node_pid)
                        {
                            proc_map.insert(node_pid, rec);
                        }
                    }
                }
            }

            let proc_map = st.cached_proc_map.as_ref().unwrap();
            for (out_port_id, port_ch, out_node_id, node_pid) in candidate_pids {
                let mut matching_targets = Vec::new();
                for (t_idx, target_opt) in current_targets.iter().enumerate() {
                    let Some(target) = target_opt else {
                        continue;
                    };
                    if let Some(root_pid) = target.pid() {
                        let root_id = ProcessIdentity {
                            pid: root_pid,
                            generation: target.process_start_time().unwrap_or(0),
                        };
                        let exact_only = target.scope() == ProcessScope::Exact;
                        if pid_belongs_to_target(proc_map, root_id, exact_only, node_pid)
                            == Ok(true)
                        {
                            matching_targets.push(t_idx);
                        }
                    }
                }
                if matching_targets.is_empty() {
                    continue;
                }

                let dest_ports: &[u32] = match port_ch {
                    FaninPortCh::Fl => &[in_fl],
                    FaninPortCh::Fr => &[in_fr],
                    FaninPortCh::Mono => &[in_fl, in_fr],
                };
                for &in_port_id in dest_ports {
                    let link_key: Arc<str> =
                        format!("{out_node_id}:{out_port_id}->{in_port_id}").into();
                    let mut created_in_topo = false;
                    {
                        let mut topo = st.topology.lock().unwrap_or_else(|e| e.into_inner());
                        for &t_idx in &matching_targets {
                            if let Ok(is_new) = topo.attach_source(t_idx, link_key.clone())
                                && is_new
                            {
                                created_in_topo = true;
                            }
                        }
                        st.active_links_count
                            .store(topo.active_link_count() as u64, SeqCst);
                    }

                    if created_in_topo && !st.link_proxies.contains_key(&link_key) {
                        let out_node_s = out_node_id.to_string();
                        let out_port_s = out_port_id.to_string();
                        let in_node_s = in_node.to_string();
                        let in_port_s = in_port_id.to_string();
                        // SAFETY: `tloop` lock is held by caller and `st.core` is valid.
                        unsafe {
                            let lprops = st.lib.new_properties(&[
                                ("object.linger", "false"),
                                ("link.output.node", out_node_s.as_str()),
                                ("link.output.port", out_port_s.as_str()),
                                ("link.input.node", in_node_s.as_str()),
                                ("link.input.port", in_port_s.as_str()),
                            ]);
                            let lproxy = st.lib.core_create_object(
                                st.core,
                                c"link-factory".as_ptr(),
                                c"PipeWire:Interface:Link".as_ptr(),
                                3,
                                &(*lprops).dict,
                                0,
                            );
                            (st.lib.pw_properties_free)(lprops);
                            if !lproxy.is_null() {
                                st.link_proxies.insert(link_key, lproxy);
                                st.created_links_count.fetch_add(1, SeqCst);
                                changed = true;
                            }
                        }
                    }
                }
            }
            if changed {
                // SAFETY: `tloop` lock is held by caller.
                let _ = unsafe { st.lib.core_sync(st.core, 0, 3) };
            }
            if st.active_links_count.load(SeqCst) == 0 {
                check_stop_roots_exited(&current_targets, &st.exit_callback);
            }
        }

        let armed = Arc::new(AtomicBool::new(overflow != Overflow::Fail));
        let stop_stream = Arc::new(AtomicBool::new(false));
        let (spawner, exit_guard) = WorkerLifecycle::prepare(stop_stream.clone());
        let ready = Arc::new(ReadySignal::default());
        let ended = Arc::new(AtomicU32::new(0));

        let exit_callback: Arc<Mutex<Option<TopologyExitCallback>>> = Arc::new(Mutex::new(None));
        let created_links_count = Arc::new(AtomicU64::new(0));
        let active_links_count = Arc::new(AtomicU64::new(0));
        let shared_targets: Arc<Mutex<Vec<Option<CaptureTarget>>>> =
            Arc::new(Mutex::new(targets.iter().cloned().map(Some).collect()));

        // SAFETY: initializes single `pw_thread_loop`, connects non-autoconnect `pw_stream`
        // (`"node.latency" = "256/48000"`) + registry, overlaps `/proc` scan on caller thread,
        // waits on `sync1`, and hands teardown ownership to `Arc<PwFaninTeardown>`.
        let teardown = unsafe {
            let tloop = (lib.pw_thread_loop_new)(c"cspa-pw-fanin".as_ptr(), std::ptr::null());
            if tloop.is_null() {
                return Err(CapabilityError::ServerUnavailable);
            }
            let loop_obj = (lib.pw_thread_loop_get_loop)(tloop);
            let context = (lib.pw_context_new)(loop_obj, std::ptr::null_mut(), 0);
            if context.is_null() || (lib.pw_thread_loop_start)(tloop) < 0 {
                if !context.is_null() {
                    (lib.pw_context_destroy)(context);
                }
                (lib.pw_thread_loop_destroy)(tloop);
                return Err(CapabilityError::ServerUnavailable);
            }

            (lib.pw_thread_loop_lock)(tloop);
            let core = (lib.pw_context_connect)(context, std::ptr::null_mut(), 0);
            if core.is_null() {
                (lib.pw_thread_loop_unlock)(tloop);
                (lib.pw_thread_loop_stop)(tloop);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(tloop);
                return Err(CapabilityError::ServerUnavailable);
            }

            let props = lib.new_properties(&[
                ("node.name", stream_node_name.as_str()),
                ("media.type", "Audio"),
                ("media.category", "Capture"),
                ("media.class", "Stream/Input/Audio"),
                ("node.autoconnect", "false"),
                ("node.want-driver", "true"),
                ("node.dont-reconnect", "true"),
                ("node.latency", "256/48000"),
                ("audio.channels", "2"),
                ("audio.position", "[ FL FR ]"),
            ]);
            let stream_name_c = std::ffi::CString::new(stream_node_name.as_str())
                .map_err(|_| CapabilityError::InvalidTarget)?;
            let stream = (lib.pw_stream_new)(core, stream_name_c.as_ptr(), props);
            if stream.is_null() {
                (lib.pw_core_disconnect)(core);
                (lib.pw_thread_loop_unlock)(tloop);
                (lib.pw_thread_loop_stop)(tloop);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(tloop);
                return Err(CapabilityError::ServerUnavailable);
            }

            let mut rt_ctx = Box::new(FaninRtContext {
                tloop,
                signal_fn: lib.pw_thread_loop_signal,
                gs_ptr: AtomicU64::new(0),
                stream,
                dequeue_fn: lib.pw_stream_dequeue_buffer,
                queue_fn: lib.pw_stream_queue_buffer,
                get_time_fn: lib.pw_stream_get_time_n,
                producer: Mutex::new(Some(producer)),
                policy: overflow,
                armed: armed.clone(),
                active_links: active_links_count.clone(),
                ready: ready.clone(),
                ended: ended.clone(),
                clock_domain: 1,
                sequence: 0,
                segment: 1,
                frame_cursor: 0,
                state: AtomicU32::new(0),
                failed: AtomicBool::new(false),
            });

            let mut hooks = Box::new((SpaHook::default(), SpaHook::default(), SpaHook::default()));
            let rt_ptr: *mut c_void = (&mut *rt_ctx as *mut FaninRtContext).cast();
            (lib.pw_stream_add_listener)(stream, &mut hooks.0, &FANIN_STREAM_EVENTS, rt_ptr);

            let mut params: [*const c_void; 1] = [pod.0.as_ptr().cast()];
            let flags = PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS;
            let conn_rc = (lib.pw_stream_connect)(
                stream,
                PW_DIRECTION_INPUT,
                PW_ID_ANY,
                flags,
                params.as_mut_ptr(),
                1,
            );
            if conn_rc < 0 {
                (lib.pw_thread_loop_unlock)(tloop);
                (lib.pw_thread_loop_stop)(tloop);
                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(tloop);
                return Err(CapabilityError::ServerUnavailable);
            }

            let registry = lib.core_get_registry(core, 3, 0);
            if registry.is_null() {
                let _ = (lib.pw_stream_disconnect)(stream);
                (lib.pw_thread_loop_unlock)(tloop);
                (lib.pw_thread_loop_stop)(tloop);
                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(tloop);
                return Err(CapabilityError::ServerUnavailable);
            }

            let graph_state = Box::new(std::cell::UnsafeCell::new(FaninGraphState {
                lib: Arc::clone(&lib),
                tloop,
                core,
                stream,
                registry,
                stream_node_name: stream_node_name.clone(),
                stream_node_id: None,
                stream_in_fl: None,
                stream_in_fr: None,
                input_ports_by_node: BTreeMap::new(),
                sync1_seq: 0,
                sync1_done: false,
                core_failed: false,
                known_clients: BTreeSet::new(),
                client_app_pids: BTreeMap::new(),
                client_sec_pids: BTreeMap::new(),
                output_nodes: BTreeMap::new(),
                output_ports: BTreeMap::new(),
                bound_objs: BTreeMap::new(),
                link_proxies: BTreeMap::new(),
                cached_proc_map: Some(target_root_stats),
                shared_targets: shared_targets.clone(),
                topology: topology.clone(),
                exit_callback: exit_callback.clone(),
                created_links_count: created_links_count.clone(),
                active_links_count: active_links_count.clone(),
            }));
            let gs_ptr: *mut c_void = graph_state.get().cast();
            rt_ctx.gs_ptr.store(gs_ptr as usize as u64, SeqCst);

            lib.core_add_listener(core, &mut hooks.1, &FANIN_CORE_EVENTS, gs_ptr);
            lib.registry_add_listener(registry, &mut hooks.2, &FANIN_REGISTRY_EVENTS, gs_ptr);
            (*graph_state.get()).sync1_seq = lib.core_sync(core, 0, 1);
            while !(*graph_state.get()).sync1_done
                && !(*graph_state.get()).core_failed
                && !rt_ctx.failed.load(SeqCst)
            {
                (lib.pw_thread_loop_wait)(tloop);
            }
            let failed = (*graph_state.get()).core_failed || rt_ctx.failed.load(SeqCst);
            if failed {
                let gs_ref = &mut *graph_state.get();
                for (_k, proxy) in std::mem::take(&mut gs_ref.link_proxies) {
                    if !proxy.is_null() {
                        (lib.pw_proxy_destroy)(proxy);
                    }
                }
                for (_id, bound) in std::mem::take(&mut gs_ref.bound_objs) {
                    if !bound.proxy.is_null() {
                        (lib.pw_proxy_destroy)(bound.proxy);
                    }
                }
                (lib.pw_proxy_destroy)(registry);
                let _ = (lib.pw_stream_disconnect)(stream);
                (lib.pw_thread_loop_unlock)(tloop);
                (lib.pw_thread_loop_stop)(tloop);
                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(tloop);
                return Err(CapabilityError::ServerUnavailable);
            }
            (lib.pw_thread_loop_unlock)(tloop);

            Arc::new(PwFaninTeardown {
                lib: Arc::clone(&lib),
                tloop,
                context,
                core,
                stream,
                rt_ctx,
                graph_state,
                _hooks: hooks,
            })
        };

        // Zero-thread synchronous disconnect hook for `PipeWireStream`:
        drop(exit_guard);
        let lifecycle = spawner.bind_completed();
        let control = reader.control_handle();
        let td_disconnect = Mutex::new(Some(Arc::clone(&teardown)));
        let ready_disc = ready.clone();
        let disconnect_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let Some(td) = td_disconnect
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            else {
                return;
            };
            // SAFETY: disconnects `pw_stream` under `pw_thread_loop_lock` so RT `on_process`
            // halts cleanly before closing `Producer`.
            unsafe {
                (td.lib.pw_thread_loop_lock)(td.tloop);
                let _ = (td.lib.pw_stream_disconnect)(td.stream);
                (td.lib.pw_thread_loop_unlock)(td.tloop);
            }
            if let Some(mut prod) = td
                .rt_ctx
                .producer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                prod.close();
            }
            ready_disc.notify();
            drop(td);
        });

        let td_reconcile = Arc::downgrade(&teardown);
        let reconcile_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(td) = td_reconcile.upgrade() {
                // SAFETY: reconciles links directly under `pw_thread_loop_lock` with zero extra threads.
                unsafe {
                    (td.lib.pw_thread_loop_lock)(td.tloop);
                    let gs_mut = &mut *td.graph_state.get();
                    if !gs_mut.registry.is_null() {
                        reconcile_fanin_in_place(gs_mut);
                    }
                    (td.lib.pw_thread_loop_unlock)(td.tloop);
                }
            }
        });

        let td_shutdown = teardown;
        let shutdown_hook: Box<dyn FnOnce() + Send> = Box::new(move || {
            // SAFETY: destroys all link proxies, bound proxies, and `registry` under `tloop` lock
            // before dropping `td_shutdown`.
            unsafe {
                (td_shutdown.lib.pw_thread_loop_lock)(td_shutdown.tloop);
                let gs_mut = &mut *td_shutdown.graph_state.get();
                for (_k, proxy) in std::mem::take(&mut gs_mut.link_proxies) {
                    if !proxy.is_null() {
                        (td_shutdown.lib.pw_proxy_destroy)(proxy);
                    }
                }
                for (_id, bound) in std::mem::take(&mut gs_mut.bound_objs) {
                    if !bound.proxy.is_null() {
                        (td_shutdown.lib.pw_proxy_destroy)(bound.proxy);
                    }
                }
                if !gs_mut.registry.is_null() {
                    (td_shutdown.lib.pw_proxy_destroy)(gs_mut.registry);
                    gs_mut.registry = std::ptr::null_mut();
                }
                (td_shutdown.lib.pw_thread_loop_unlock)(td_shutdown.tloop);
            }
            drop(td_shutdown);
        });

        let has_stop_root = targets.iter().any(|t| t.on_root_exit() == OnRootExit::Stop);
        let watch_id = if has_stop_root {
            register_root_exit_watch(RootExitWatchEntry {
                shared_targets: shared_targets.clone(),
                active_links: active_links_count.clone(),
                exit_callback: exit_callback.clone(),
            })
        } else {
            0
        };

        let stream_out = PipeWireStream {
            format,
            trace,
            reads: ReadStream::new(reader),
            control,
            default_cancel: Cancellation::default(),
            armed,
            stop: stop_stream,
            ready,
            ended,
            lifecycle,
            disconnect_hook: Some(disconnect_hook),
            _reservation: retained_reservation,
        };
        let topo_out = PlatformTopologyController {
            sink_name: stream_node_name,
            targets,
            shared_targets,
            topology,
            exit_callback,
            reconcile_hook: Some(reconcile_hook),
            shutdown_hook: Mutex::new(Some(shutdown_hook)),
            watch_id: AtomicU64::new(watch_id),
            created_links_count,
            active_links_count,
        };
        Ok((stream_out, topo_out))
    }
}

#[cfg(target_os = "linux")]
pub use imp::{
    open_pipewire_fanin_session, open_pipewire_point, open_pipewire_point_validated,
    open_pipewire_source_point,
};

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
pub fn open_pipewire_point_with_format(
    paths: &LinuxClientPaths,
    _target_object: Option<&str>,
    _capture_sink: bool,
    _format: Format,
    _clock_domain: u64,
    _overflow: Overflow,
    _timing: TimingRequirement,
    _budget: &StorageBudget,
    _observed: bool,
) -> Result<PipeWireStream, CapabilityError> {
    let _ = linux_endpoint_clock_domain("stub");
    Err(
        crate::loader::ClientLoadError::LibraryAbsent(paths.pipewire_so.clone())
            .into_capability_error(BackendId::PipeWire, paths.pipewire_min_version),
    )
}

#[cfg(not(target_os = "linux"))]
pub fn open_pipewire_source_point(
    paths: &LinuxClientPaths,
    _source_name: Option<&str>,
    _format_override: Option<Format>,
    _overflow: Overflow,
    _timing: TimingRequirement,
    _budget: &StorageBudget,
    _observed: bool,
) -> Result<PipeWireStream, CapabilityError> {
    Err(
        crate::loader::ClientLoadError::LibraryAbsent(paths.pipewire_so.clone())
            .into_capability_error(BackendId::PipeWire, paths.pipewire_min_version),
    )
}

#[cfg(not(target_os = "linux"))]
pub fn open_pipewire_point(
    paths: &LinuxClientPaths,
    _target_object: Option<&str>,
    _capture_sink: bool,
    _overflow: Overflow,
    _timing: TimingRequirement,
    _budget: &StorageBudget,
    _observed: bool,
) -> Result<PipeWireStream, CapabilityError> {
    let _ = (
        POOL_SLOTS,
        QUEUE_SLOTS,
        MAX_FRAMES_PER_SLOT,
        SESSION_METADATA_BYTES,
        &MIX_SINK_COUNTER,
        WorkerLifecycle::prepare,
        thread::yield_now,
        publish_linux_packet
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
    let _ = (
        populate_ancestry_chain_in_proc_root,
        inspect_process_stat_only_in_proc_root,
        pid_belongs_to_target,
        std::mem::size_of::<ProcStatRecord>(),
    );
    let _ = (
        std::mem::size_of::<BTreeMap<u32, u32>>(),
        Path::new(""),
        OnRootExit::Stop,
        ProcessIdentity {
            pid: 1,
            generation: 1,
        },
        ProcessScope::Tree,
        TargetKind::Process,
        Format::new(
            SampleType::F32,
            ByteOrder::Little,
            48_000,
            2,
            Layout::Unknown,
        ),
        StorageLimits::new(8, 4096, 8, 262_144),
        Pool::new_reserved,
        ordering::channel,
        ReadStream::new,
    );
    Err(
        crate::loader::ClientLoadError::LibraryAbsent(paths.pipewire_so.clone())
            .into_capability_error(BackendId::PipeWire, paths.pipewire_min_version),
    )
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
pub fn open_pipewire_point_validated(
    paths: &LinuxClientPaths,
    _target_object: Option<&str>,
    _capture_sink: bool,
    _pre_validated_sink: bool,
    _overflow: Overflow,
    _timing: TimingRequirement,
    _budget: &StorageBudget,
    _observed: bool,
) -> Result<PipeWireStream, CapabilityError> {
    Err(
        crate::loader::ClientLoadError::LibraryAbsent(paths.pipewire_so.clone())
            .into_capability_error(BackendId::PipeWire, paths.pipewire_min_version),
    )
}

#[cfg(not(target_os = "linux"))]
pub fn open_pipewire_fanin_session(
    paths: &LinuxClientPaths,
    _targets: Vec<CaptureTarget>,
    _max_links: usize,
    _overflow: Overflow,
    _timing: TimingRequirement,
    _budget: &StorageBudget,
    _observed: bool,
) -> Result<(PipeWireStream, PlatformTopologyController), CapabilityError> {
    Err(
        crate::loader::ClientLoadError::LibraryAbsent(paths.pipewire_so.clone())
            .into_capability_error(BackendId::PipeWire, paths.pipewire_min_version),
    )
}
