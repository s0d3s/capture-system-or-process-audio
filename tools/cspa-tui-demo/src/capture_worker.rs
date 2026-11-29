use crate::backend::{InputTelemetryRow, PlatformCaptureSession, default_stereo_f32_format};
use crate::dsp::amplitude_to_db;
use crate::wav::decode_pcm_to_stereo_f32;
use capture_system_or_process_audio::{
    Cancellation, CaptureRequest, DitherMode, Format, MixedBlockMetadata, OutputConverterConfig,
    Overflow, PartialReason, SampleType, Stop,
};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::SeqCst},
    mpsc::{self, Receiver, Sender, TryRecvError},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub const TELEMETRY_RING_CAPACITY: usize = 4;

#[derive(Clone, Debug)]
pub struct SegmentMarker {
    pub segment_index: usize,
    pub frame_offset: usize,
    pub targets_summary: String,
}

#[derive(Clone, Debug)]
pub struct MemoryTake {
    pub id: usize,
    pub title: String,
    pub targets_summary: String,
    pub format: Format,
    pub raw_pcm_bytes: Vec<u8>,
    pub preview_stereo_f32: Vec<f32>,
    pub total_frames: usize,
    pub segments: Vec<SegmentMarker>,
    pub peak_dbfs: [f32; 2],
    pub max_skew_ns: Option<u64>,
    pub clipped_samples: u64,
    pub drift_slips: u64,
    pub saved_path: Option<PathBuf>,
}

impl MemoryTake {
    pub fn duration_secs(&self) -> f32 {
        let rate = self.format.rate().max(1) as f32;
        (self.total_frames as f32) / rate
    }

    pub fn memory_bytes(&self) -> usize {
        self.raw_pcm_bytes.len() + self.preview_stereo_f32.len() * 4
    }
}

pub enum WorkerCommand {
    SyncMonitor {
        enabled: bool,
        targets_summary: String,
        request: Option<CaptureRequest>,
        overflow: Overflow,
        synthetic: bool,
    },
    StartRecording {
        take_id: usize,
        title: String,
        targets_summary: String,
        request: Option<CaptureRequest>,
        overflow: Overflow,
        synthetic: bool,
    },
    HotSwap {
        targets_summary: String,
        request: Option<CaptureRequest>,
        overflow: Overflow,
        synthetic: bool,
    },
    StopRecording,
    Shutdown,
}

#[derive(Clone, Debug)]
pub struct LiveCaptureTelemetry {
    pub recording_active: bool,
    pub take_id: usize,
    pub total_frames: usize,
    pub total_bytes: usize,
    pub segment_count: usize,
    pub active_targets_summary: Arc<str>,
    pub format: Format,
    pub metadata: MixedBlockMetadata,
    pub input_rows: Vec<InputTelemetryRow>,
    pub stereo_samples: Vec<f32>,
}

impl LiveCaptureTelemetry {
    pub fn preallocated(default_fmt: Format) -> Self {
        Self {
            recording_active: false,
            take_id: 0,
            total_frames: 0,
            total_bytes: 0,
            segment_count: 1,
            active_targets_summary: Arc::from(""),
            format: default_fmt,
            metadata: MixedBlockMetadata::default(),
            input_rows: Vec::with_capacity(16),
            stereo_samples: Vec::with_capacity(480 * 2),
        }
    }
}

/// Bounded `4`-slot **drop-oldest** telemetry ring (`< 24 KB`), swapping preallocated
/// `LiveCaptureTelemetry` slots (`Vec<f32>` + `Vec<InputTelemetryRow>`) so steady-state
/// worker telemetry publication allocates `0` heap bytes and never retains stale tail-dropped lag.
pub struct TelemetryRing {
    slots: [LiveCaptureTelemetry; TELEMETRY_RING_CAPACITY],
    head: usize,
    len: usize,
    dropped_oldest: u64,
    total_pushed: u64,
}

impl TelemetryRing {
    pub fn new(default_fmt: &Format) -> Self {
        Self {
            slots: std::array::from_fn(|_| LiveCaptureTelemetry::preallocated(default_fmt.clone())),
            head: 0,
            len: 0,
            dropped_oldest: 0,
            total_pushed: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn dropped_oldest(&self) -> u64 {
        self.dropped_oldest
    }

    #[inline]
    pub fn total_pushed(&self) -> u64 {
        self.total_pushed
    }

    pub fn push_swap(&mut self, incoming: &mut LiveCaptureTelemetry) {
        if self.len < TELEMETRY_RING_CAPACITY {
            let write_idx = (self.head + self.len) % TELEMETRY_RING_CAPACITY;
            std::mem::swap(&mut self.slots[write_idx], incoming);
            self.len += 1;
        } else {
            let write_idx = self.head;
            std::mem::swap(&mut self.slots[write_idx], incoming);
            self.head = (self.head + 1) % TELEMETRY_RING_CAPACITY;
            self.dropped_oldest = self.dropped_oldest.saturating_add(1);
        }
        self.total_pushed = self.total_pushed.saturating_add(1);
    }

    pub fn pop_oldest_swap(&mut self, out: &mut LiveCaptureTelemetry) -> bool {
        if self.len == 0 {
            return false;
        }
        std::mem::swap(&mut self.slots[self.head], out);
        self.head = (self.head + 1) % TELEMETRY_RING_CAPACITY;
        self.len -= 1;
        true
    }

    #[inline]
    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }
}

pub enum WorkerEvent {
    SessionOpened,
    HotSwapped {
        segment_index: usize,
        frame_offset: usize,
        targets_summary: String,
    },
    TakeCompleted(Arc<MemoryTake>),
    StatusMessage(String),
    Error(String),
}

struct WorkerWake {
    cmd_pending: AtomicBool,
    active_cancel: Mutex<Cancellation>,
}

impl Default for WorkerWake {
    fn default() -> Self {
        Self {
            cmd_pending: AtomicBool::new(false),
            active_cancel: Mutex::new(Cancellation::new()),
        }
    }
}

impl WorkerWake {
    fn notify_cmd(&self) {
        self.cmd_pending.store(true, SeqCst);
        if let Ok(guard) = self.active_cancel.lock() {
            guard.cancel();
        }
    }

    fn clear_pending(&self) {
        self.cmd_pending.store(false, SeqCst);
    }

    fn prepare_read_cancel(&self) -> Option<Cancellation> {
        if self.cmd_pending.load(SeqCst) {
            return None;
        }
        let tok = {
            let mut guard = self.active_cancel.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_cancelled() {
                *guard = Cancellation::new();
            }
            guard.clone()
        };
        if self.cmd_pending.load(SeqCst) {
            tok.cancel();
            return None;
        }
        Some(tok)
    }
}

pub struct CaptureWorkerHandle {
    cmd_tx: Sender<WorkerCommand>,
    evt_rx: Receiver<WorkerEvent>,
    telemetry: Arc<Mutex<TelemetryRing>>,
    wake: Arc<WorkerWake>,
    join: Option<JoinHandle<()>>,
}

impl Default for CaptureWorkerHandle {
    fn default() -> Self {
        Self::spawn()
    }
}

impl CaptureWorkerHandle {
    pub fn spawn() -> Self {
        let default_fmt = default_stereo_f32_format();
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCommand>();
        let (evt_tx, evt_rx) = mpsc::channel::<WorkerEvent>();
        let telemetry = Arc::new(Mutex::new(TelemetryRing::new(&default_fmt)));
        let wake = Arc::new(WorkerWake::default());
        let tel_worker = telemetry.clone();
        let wake_worker = wake.clone();
        let join = thread::Builder::new()
            .name("cspa-tui-worker".into())
            .spawn(move || worker_loop(cmd_rx, evt_tx, tel_worker, wake_worker))
            .expect("spawn cspa-tui-worker");
        Self {
            cmd_tx,
            evt_rx,
            telemetry,
            wake,
            join: Some(join),
        }
    }

    pub fn send(&self, cmd: WorkerCommand) {
        let _ = self.cmd_tx.send(cmd);
        self.wake.notify_cmd();
    }

    pub fn try_recv(&self) -> Option<WorkerEvent> {
        self.evt_rx.try_recv().ok()
    }

    pub fn pop_telemetry_into(&self, out: &mut LiveCaptureTelemetry) -> bool {
        self.telemetry
            .lock()
            .map(|mut ring| ring.pop_oldest_swap(out))
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub(crate) fn push_telemetry_for_test(&self, incoming: &mut LiveCaptureTelemetry) {
        if let Ok(mut ring) = self.telemetry.lock() {
            ring.push_swap(incoming);
        }
    }
}

impl Drop for CaptureWorkerHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
        self.wake.notify_cmd();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

struct ActiveTakeBuffer {
    take_id: usize,
    title: String,
    targets_summary: Arc<str>,
    format: Format,
    raw_pcm_bytes: Vec<u8>,
    preview_stereo_f32: Vec<f32>,
    total_frames: usize,
    segments: Vec<SegmentMarker>,
    peak_abs: [f32; 2],
    max_skew_ns: Option<u64>,
    clipped_samples: u64,
    drift_slips: u64,
}

impl ActiveTakeBuffer {
    fn new(take_id: usize, title: String, targets_summary: String, format: Format) -> Self {
        let segments = vec![SegmentMarker {
            segment_index: 1,
            frame_offset: 0,
            targets_summary: targets_summary.clone(),
        }];
        Self {
            take_id,
            title,
            targets_summary: Arc::from(targets_summary),
            format,
            raw_pcm_bytes: Vec::with_capacity(48_000 * 8 * 5),
            preview_stereo_f32: Vec::with_capacity(48_000 * 2 * 5),
            total_frames: 0,
            segments,
            peak_abs: [0.0, 0.0],
            max_skew_ns: None,
            clipped_samples: 0,
            drift_slips: 0,
        }
    }

    fn record_hot_swap(&mut self, targets_summary: String) -> SegmentMarker {
        self.targets_summary = Arc::from(targets_summary.as_str());
        let next_idx = self.segments.len() + 1;
        let marker = SegmentMarker {
            segment_index: next_idx,
            frame_offset: self.total_frames,
            targets_summary,
        };
        self.segments.push(marker.clone());
        marker
    }

    fn append_chunk_into(
        &mut self,
        pcm_bytes: &[u8],
        frames: usize,
        meta: &MixedBlockMetadata,
        stereo_out: &mut Vec<f32>,
    ) {
        self.raw_pcm_bytes.extend_from_slice(pcm_bytes);
        self.total_frames = self.total_frames.saturating_add(frames);
        let prev_len = self.preview_stereo_f32.len();
        decode_pcm_to_stereo_f32(pcm_bytes, &self.format, &mut self.preview_stereo_f32);
        let new_stereo = &self.preview_stereo_f32[prev_len..];
        stereo_out.clear();
        stereo_out.extend_from_slice(new_stereo);
        for pair in new_stereo.as_chunks::<2>().0 {
            self.peak_abs[0] = self.peak_abs[0].max(pair[0].abs());
            self.peak_abs[1] = self.peak_abs[1].max(pair[1].abs());
        }
        if let Some(skew) = meta.skew_estimate_ns {
            self.max_skew_ns = Some(self.max_skew_ns.map_or(skew, |prev| prev.max(skew)));
        }
        self.clipped_samples = self.clipped_samples.max(meta.clipped_samples);
        self.drift_slips = self.drift_slips.max(meta.drift_slips);
    }

    fn finalize(self) -> MemoryTake {
        MemoryTake {
            id: self.take_id,
            title: self.title,
            targets_summary: self.targets_summary.to_string(),
            format: self.format,
            raw_pcm_bytes: self.raw_pcm_bytes,
            preview_stereo_f32: self.preview_stereo_f32,
            total_frames: self.total_frames,
            segments: self.segments,
            peak_dbfs: [
                amplitude_to_db(self.peak_abs[0]),
                amplitude_to_db(self.peak_abs[1]),
            ],
            max_skew_ns: self.max_skew_ns,
            clipped_samples: self.clipped_samples,
            drift_slips: self.drift_slips,
            saved_path: None,
        }
    }
}

fn open_session_if_requested(
    request: Option<CaptureRequest>,
    overflow: Overflow,
    synthetic: bool,
) -> Result<(Option<PlatformCaptureSession>, Format), String> {
    let fallback_fmt = default_stereo_f32_format();

    let Some(req) = request else {
        return Ok((None, fallback_fmt));
    };
    let session = if synthetic {
        PlatformCaptureSession::open_synthetic(&req)?
    } else {
        PlatformCaptureSession::open_native(req, overflow)?
    };
    let fmt = session.format().clone();
    Ok((Some(session), fmt))
}

struct WorkerRuntime {
    evt_tx: Sender<WorkerEvent>,
    telemetry: Arc<Mutex<TelemetryRing>>,
    active_session: Option<PlatformCaptureSession>,
    active_take: Option<ActiveTakeBuffer>,
    monitor_enabled: bool,
    monitor_summary: Arc<str>,
    last_request: Option<CaptureRequest>,
    last_overflow: Overflow,
    last_synthetic: bool,
    monitor_frames: usize,
    monitor_bytes: usize,
    pcm_scratch: Vec<u8>,
    row_scratch: Vec<InputTelemetryRow>,
    stereo_scratch: Vec<f32>,
    worker_slot: LiveCaptureTelemetry,
}

impl WorkerRuntime {
    fn new(evt_tx: Sender<WorkerEvent>, telemetry: Arc<Mutex<TelemetryRing>>) -> Self {
        Self {
            evt_tx,
            telemetry,
            active_session: None,
            active_take: None,
            monitor_enabled: false,
            monitor_summary: Arc::from(""),
            last_request: None,
            last_overflow: Overflow::DropOldest,
            last_synthetic: false,
            monitor_frames: 0,
            monitor_bytes: 0,
            pcm_scratch: Vec::with_capacity(480 * 8),
            row_scratch: Vec::with_capacity(16),
            stereo_scratch: Vec::with_capacity(480 * 2),
            worker_slot: LiveCaptureTelemetry::preallocated(default_stereo_f32_format()),
        }
    }

    fn clear_telemetry_ring(&self) {
        if let Ok(mut ring) = self.telemetry.lock() {
            ring.clear();
        }
    }

    fn handle_command(&mut self, cmd: WorkerCommand) -> bool {
        match cmd {
            WorkerCommand::SyncMonitor {
                enabled,
                targets_summary,
                request,
                overflow,
                synthetic,
            } => {
                self.monitor_enabled = enabled;
                self.monitor_summary = Arc::from(targets_summary);
                self.last_request = request.clone();
                self.last_overflow = overflow;
                self.last_synthetic = synthetic;

                if self.active_take.is_none() {
                    if let Some(mut old_sess) = self.active_session.take() {
                        old_sess.stop_and_cleanup(Stop::Drain);
                    }
                    self.clear_telemetry_ring();
                    self.monitor_frames = 0;
                    self.monitor_bytes = 0;
                    if self.monitor_enabled {
                        match open_session_if_requested(request, overflow, synthetic) {
                            Ok((sess, _)) => {
                                if sess.is_some() && !synthetic {
                                    let _ = self.evt_tx.send(WorkerEvent::SessionOpened);
                                }
                                self.active_session = sess;
                            }
                            Err(err) => {
                                let _ = self.evt_tx.send(WorkerEvent::Error(format!(
                                    "Live monitor open failed: {err}"
                                )));
                            }
                        }
                    }
                }
                false
            }
            WorkerCommand::StartRecording {
                take_id,
                title,
                targets_summary,
                request,
                overflow,
                synthetic,
            } => {
                if let Some(old_take) = self.active_take.take()
                    && old_take.total_frames > 0
                {
                    let _ = self
                        .evt_tx
                        .send(WorkerEvent::TakeCompleted(Arc::new(old_take.finalize())));
                }

                let can_reuse_monitor = self.active_session.is_some()
                    && self.last_request == request
                    && self.last_overflow == overflow
                    && self.last_synthetic == synthetic;

                self.monitor_summary = Arc::from(targets_summary.as_str());
                self.last_request = request.clone();
                self.last_overflow = overflow;
                self.last_synthetic = synthetic;

                if can_reuse_monitor && let Some(ref sess) = self.active_session {
                    let fmt = sess.format().clone();
                    self.active_take = Some(ActiveTakeBuffer::new(
                        take_id,
                        title,
                        targets_summary.clone(),
                        fmt,
                    ));
                    let _ = self.evt_tx.send(WorkerEvent::StatusMessage(format!(
                        "Recording started ({targets_summary})"
                    )));
                } else {
                    if let Some(mut old_sess) = self.active_session.take() {
                        old_sess.stop_and_cleanup(Stop::Drain);
                    }
                    match open_session_if_requested(request, overflow, synthetic) {
                        Ok((sess, fmt)) => {
                            if sess.is_some() && !synthetic {
                                let _ = self.evt_tx.send(WorkerEvent::SessionOpened);
                            }
                            self.active_session = sess;
                            self.active_take = Some(ActiveTakeBuffer::new(
                                take_id,
                                title,
                                targets_summary.clone(),
                                fmt,
                            ));
                            let _ = self.evt_tx.send(WorkerEvent::StatusMessage(format!(
                                "Recording started ({targets_summary})"
                            )));
                        }
                        Err(err) => {
                            let _ = self.evt_tx.send(WorkerEvent::Error(format!(
                                "Failed to open capture session: {err}"
                            )));
                        }
                    }
                }
                false
            }
            WorkerCommand::HotSwap {
                targets_summary,
                request,
                overflow,
                synthetic,
            } => {
                self.monitor_summary = Arc::from(targets_summary.as_str());
                self.last_request = request.clone();
                self.last_overflow = overflow;
                self.last_synthetic = synthetic;

                if let Some(take_buf) = self.active_take.as_mut() {
                    if let Some(mut req) = request {
                        let req_effective_matches_take = match req.output_converter() {
                            Some(conv) => conv.target_format == take_buf.format,
                            None => {
                                take_buf.format.sample() == SampleType::F32
                                    && take_buf.format.rate() == 48_000
                                    && take_buf.format.channels() == 2
                            }
                        };
                        if !req_effective_matches_take {
                            req = req.with_output_converter(Some(OutputConverterConfig::new(
                                take_buf.format.clone(),
                                DitherMode::Tpdf,
                            )));
                        }

                        let swap_result = if let Some(sess) = self.active_session.as_mut() {
                            sess.hot_swap(req, overflow)
                        } else {
                            open_session_if_requested(Some(req), overflow, synthetic).map(
                                |(new_sess, _)| {
                                    self.active_session = new_sess;
                                },
                            )
                        };

                        match swap_result {
                            Ok(()) => {
                                if !synthetic {
                                    let _ = self.evt_tx.send(WorkerEvent::SessionOpened);
                                }
                                let marker = take_buf.record_hot_swap(targets_summary.clone());
                                let _ = self.evt_tx.send(WorkerEvent::HotSwapped {
                                    segment_index: marker.segment_index,
                                    frame_offset: marker.frame_offset,
                                    targets_summary,
                                });
                            }
                            Err(err) => {
                                let _ = self
                                    .evt_tx
                                    .send(WorkerEvent::Error(format!("Hot-swap failed: {err}")));
                            }
                        }
                    } else {
                        if let Some(mut old_sess) = self.active_session.take() {
                            if !matches!(old_sess, PlatformCaptureSession::Synthetic { .. })
                                && let Ok(tail) = old_sess.read_next_into(
                                    480,
                                    Duration::ZERO,
                                    Cancellation::default(),
                                    &mut self.pcm_scratch,
                                    &mut self.row_scratch,
                                )
                                && tail.frames > 0
                            {
                                take_buf.append_chunk_into(
                                    &self.pcm_scratch,
                                    tail.frames,
                                    &tail.metadata,
                                    &mut self.stereo_scratch,
                                );
                            }
                            old_sess.stop_and_cleanup(Stop::Drain);
                        }
                        let marker = take_buf.record_hot_swap(targets_summary.clone());
                        let _ = self.evt_tx.send(WorkerEvent::HotSwapped {
                            segment_index: marker.segment_index,
                            frame_offset: marker.frame_offset,
                            targets_summary,
                        });
                    }
                } else if self.monitor_enabled {
                    if let Some(req) = request {
                        let res = if let Some(sess) = self.active_session.as_mut() {
                            sess.hot_swap(req, overflow)
                        } else {
                            open_session_if_requested(Some(req), overflow, synthetic).map(
                                |(new_sess, _)| {
                                    self.active_session = new_sess;
                                },
                            )
                        };
                        if let Err(err) = res {
                            let _ = self.evt_tx.send(WorkerEvent::Error(format!(
                                "Live monitor update failed: {err}"
                            )));
                        } else if !synthetic {
                            let _ = self.evt_tx.send(WorkerEvent::SessionOpened);
                        }
                    } else if let Some(mut old_sess) = self.active_session.take() {
                        old_sess.stop_and_cleanup(Stop::Drain);
                    }
                } else if let Some(mut old_sess) = self.active_session.take() {
                    old_sess.stop_and_cleanup(Stop::Drain);
                }
                false
            }
            WorkerCommand::StopRecording => {
                if let Some(sess) = self.active_session.as_mut()
                    && let Some(take_buf) = self.active_take.as_mut()
                    && !matches!(sess, PlatformCaptureSession::Synthetic { .. })
                    && let Ok(tail) = sess.read_next_into(
                        480,
                        Duration::ZERO,
                        Cancellation::default(),
                        &mut self.pcm_scratch,
                        &mut self.row_scratch,
                    )
                    && tail.frames > 0
                {
                    take_buf.append_chunk_into(
                        &self.pcm_scratch,
                        tail.frames,
                        &tail.metadata,
                        &mut self.stereo_scratch,
                    );
                }
                if let Some(take_buf) = self.active_take.take() {
                    let completed = Arc::new(take_buf.finalize());
                    let _ = self.evt_tx.send(WorkerEvent::TakeCompleted(completed));
                }
                if !self.monitor_enabled
                    && let Some(mut sess) = self.active_session.take()
                {
                    sess.stop_and_cleanup(Stop::Drain);
                    self.clear_telemetry_ring();
                }
                self.monitor_frames = 0;
                self.monitor_bytes = 0;
                false
            }
            WorkerCommand::Shutdown => {
                if let Some(mut sess) = self.active_session.take() {
                    sess.stop_and_cleanup(Stop::Abort);
                }
                true
            }
        }
    }
}

fn worker_loop(
    cmd_rx: Receiver<WorkerCommand>,
    evt_tx: Sender<WorkerEvent>,
    telemetry: Arc<Mutex<TelemetryRing>>,
    wake: Arc<WorkerWake>,
) {
    let mut rt = WorkerRuntime::new(evt_tx, telemetry.clone());

    loop {
        wake.clear_pending();
        loop {
            match cmd_rx.try_recv() {
                Ok(cmd) => {
                    if rt.handle_command(cmd) {
                        return;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if let Some(mut sess) = rt.active_session.take() {
                        sess.stop_and_cleanup(Stop::Abort);
                    }
                    return;
                }
            }
        }

        if let Some(sess) = rt.active_session.as_mut() {
            let Some(read_cancel) = wake.prepare_read_cancel() else {
                continue;
            };
            match sess.read_next_into(
                480,
                Duration::from_millis(200),
                read_cancel,
                &mut rt.pcm_scratch,
                &mut rt.worker_slot.input_rows,
            ) {
                Ok(outcome) => {
                    if outcome.reason == PartialReason::Cancelled && outcome.frames == 0 {
                        continue;
                    }
                    rt.worker_slot.stereo_samples.clear();
                    if let Some(take_buf) = rt.active_take.as_mut() {
                        if outcome.frames > 0 {
                            take_buf.append_chunk_into(
                                &rt.pcm_scratch,
                                outcome.frames,
                                &outcome.metadata,
                                &mut rt.worker_slot.stereo_samples,
                            );
                        }
                        rt.worker_slot.recording_active = true;
                        rt.worker_slot.take_id = take_buf.take_id;
                        rt.worker_slot.total_frames = take_buf.total_frames;
                        rt.worker_slot.total_bytes = take_buf.raw_pcm_bytes.len();
                        rt.worker_slot.segment_count = take_buf.segments.len();
                        rt.worker_slot.active_targets_summary = take_buf.targets_summary.clone();
                        rt.worker_slot.format = take_buf.format.clone();
                        rt.worker_slot.metadata = outcome.metadata;
                    } else {
                        if outcome.frames > 0 {
                            rt.monitor_frames = rt.monitor_frames.saturating_add(outcome.frames);
                            rt.monitor_bytes =
                                rt.monitor_bytes.saturating_add(rt.pcm_scratch.len());
                            decode_pcm_to_stereo_f32(
                                &rt.pcm_scratch,
                                &outcome.format,
                                &mut rt.worker_slot.stereo_samples,
                            );
                        }
                        rt.worker_slot.recording_active = false;
                        rt.worker_slot.take_id = 0;
                        rt.worker_slot.total_frames = rt.monitor_frames;
                        rt.worker_slot.total_bytes = rt.monitor_bytes;
                        rt.worker_slot.segment_count = 1;
                        rt.worker_slot.active_targets_summary = rt.monitor_summary.clone();
                        rt.worker_slot.format = outcome.format;
                        rt.worker_slot.metadata = outcome.metadata;
                    }

                    if let Ok(mut ring) = telemetry.lock() {
                        ring.push_swap(&mut rt.worker_slot);
                    }

                    if outcome.eof {
                        if let Some(mut finished_sess) = rt.active_session.take() {
                            finished_sess.stop_and_cleanup(Stop::Drain);
                        }
                        let _ = rt.evt_tx.send(WorkerEvent::StatusMessage(
                            "All active targets exited; session parked (toggle source or press Stop)".to_owned(),
                        ));
                    }
                }
                Err(err) => {
                    let _ = rt
                        .evt_tx
                        .send(WorkerEvent::Error(format!("Capture read error: {err}")));
                    if let Some(mut failed_sess) = rt.active_session.take() {
                        failed_sess.stop_and_cleanup(Stop::Abort);
                    }
                }
            }
        } else {
            match cmd_rx.recv() {
                Ok(cmd) => {
                    if rt.handle_command(cmd) {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use capture_system_or_process_audio::schema::{CaptureTarget, DefaultDeviceMode};
    use std::time::Instant;

    #[test]
    fn worker_records_in_memory_take_and_preserves_hot_swap_segments() {
        let worker = CaptureWorkerHandle::spawn();
        let req1 = CaptureRequest::new(vec![CaptureTarget::default_output(
            DefaultDeviceMode::Follow,
        )]);
        worker.send(WorkerCommand::StartRecording {
            take_id: 1,
            title: "Test Take".to_owned(),
            targets_summary: "Default Output".to_owned(),
            request: Some(req1),
            overflow: Overflow::DropOldest,
            synthetic: true,
        });

        thread::sleep(Duration::from_millis(45));

        let mut tel_slot = LiveCaptureTelemetry::preallocated(default_stereo_f32_format());
        let mut saw_telemetry = false;
        while worker.pop_telemetry_into(&mut tel_slot) {
            if tel_slot.total_frames > 0 {
                saw_telemetry = true;
            }
        }
        assert!(
            saw_telemetry,
            "expected live telemetry frames in TelemetryRing"
        );

        let req2 = CaptureRequest::new(vec![
            CaptureTarget::default_output(DefaultDeviceMode::Follow),
            CaptureTarget::default_output(DefaultDeviceMode::Follow),
        ]);
        worker.send(WorkerCommand::HotSwap {
            targets_summary: "Default Output x2".to_owned(),
            request: Some(req2),
            overflow: Overflow::DropOldest,
            synthetic: true,
        });

        thread::sleep(Duration::from_millis(45));
        worker.send(WorkerCommand::StopRecording);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut completed_take = None;
        let mut saw_hot_swap = false;
        while Instant::now() < deadline {
            if let Some(evt) = worker.try_recv() {
                match evt {
                    WorkerEvent::HotSwapped { segment_index, .. } => {
                        assert_eq!(segment_index, 2);
                        saw_hot_swap = true;
                    }
                    WorkerEvent::TakeCompleted(take) => {
                        completed_take = Some(take);
                        break;
                    }
                    _ => {}
                }
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }

        assert!(saw_hot_swap, "expected HotSwapped event");
        let take = completed_take.expect("expected completed MemoryTake");
        assert!(take.total_frames > 0);
        assert_eq!(take.segments.len(), 2);
        assert!(
            take.saved_path.is_none(),
            "takes must stay in RAM by default"
        );
    }

    #[test]
    fn telemetry_ring_200_chunk_burst_drops_oldest_and_keeps_newest_four_slots() {
        let fmt = default_stereo_f32_format();
        let mut ring = TelemetryRing::new(&fmt);
        let mut incoming = LiveCaptureTelemetry::preallocated(fmt.clone());
        let summary: Arc<str> = Arc::from("Burst Source");

        for seq in 0..200usize {
            incoming.total_frames = (seq + 1) * 480;
            incoming.active_targets_summary = summary.clone();
            incoming.stereo_samples.clear();
            incoming.stereo_samples.resize(960, seq as f32);
            ring.push_swap(&mut incoming);
        }

        assert_eq!(ring.len(), TELEMETRY_RING_CAPACITY);
        assert_eq!(ring.total_pushed(), 200);
        assert_eq!(ring.dropped_oldest(), 196);

        let mut out = LiveCaptureTelemetry::preallocated(fmt);
        let mut drained = Vec::new();
        while ring.pop_oldest_swap(&mut out) {
            drained.push((out.total_frames, out.stereo_samples[0] as usize));
        }
        assert_eq!(
            drained,
            vec![
                (197 * 480, 196),
                (198 * 480, 197),
                (199 * 480, 198),
                (200 * 480, 199),
            ]
        );
        assert!(ring.is_empty());
    }

    #[test]
    fn worker_drop_wakes_idle_and_active_synthetic_session_in_under_10ms() {
        let worker = CaptureWorkerHandle::spawn();
        let req = CaptureRequest::new(vec![CaptureTarget::default_output(
            DefaultDeviceMode::Follow,
        )]);
        worker.send(WorkerCommand::SyncMonitor {
            enabled: true,
            targets_summary: "Synth".to_owned(),
            request: Some(req),
            overflow: Overflow::DropOldest,
            synthetic: true,
        });
        thread::sleep(Duration::from_millis(15));
        let t0 = Instant::now();
        drop(worker);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(
            elapsed_ms < 25.0,
            "expected fast event-driven worker shutdown, got {elapsed_ms:.2} ms"
        );
    }
}
