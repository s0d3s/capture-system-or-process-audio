use cspa_facade::{
    AggregateManagerBudgets, BackendId, BoundaryKind, Cancellation, CaptureRequest, CaptureTarget,
    Channel, DitherMode, Failure, Format, Header, Layout, MixedBlockMetadata, MixerConfig,
    OnRootExit, OutputConverterConfig, Overflow, PartialReason, ParticipationState,
    ProcessIdentity, ProcessScope, Provenance, ReadError, ReadResult, SampleType, Stamp, Stop,
    StorageBudget, StorageLimits,
    core::{
        manager::{MultiInputManager, StorageReservation},
        mixer::MixerInputPacket,
        ordering,
        reads::ReadStream,
        schema::ByteOrder,
        storage::{CopyStats, Pool},
        stream_runtime::{
            CallerWait, ReadySignal, SessionNotifier, StreamReadContext, poll_read_stream,
            poll_read_stream_into,
        },
    },
};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

pub struct SyntheticSegment {
    pub session_id: u64,
    pub segment_id: u64,
    pub boundary_before: Option<BoundaryKind>,
    pub stream: ReadStream,
    pub format: Arc<Format>,
    pub _reservation: StorageReservation,
}

struct SyntheticSegmentedInner {
    segments: VecDeque<SyntheticSegment>,
    pending_boundary: Option<(u64, u64, BoundaryKind)>,
    current_session: u64,
    current_segment: u64,
    waiting_forever: bool,
    terminal_failure: Option<Failure>,
}

/// Deterministic synthetic manager for segments, retention, waiting and failures.
pub struct SyntheticSegmentedManager {
    inner: Mutex<SyntheticSegmentedInner>,
    ready: ReadySignal,
    stopped: AtomicBool,
    aborted: AtomicBool,
    pub simulate_cleanup_timeout: AtomicBool,
}

impl SyntheticSegmentedManager {
    pub fn new_segmented_demo() -> Result<Self, String> {
        let limits = StorageLimits::new(8, 256, 8, 16384).map_err(|e| format!("{e:?}"))?;
        let budget = StorageBudget::new(2, 65536).map_err(|e| format!("{e:?}"))?;
        let format = Arc::new(
            Format::new(
                SampleType::F32,
                ByteOrder::Little,
                48_000,
                2,
                Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
            )
            .map_err(|e| format!("{e:?}"))?,
        );

        let res1 = budget.reserve(limits, 4096).map_err(|e| format!("{e:?}"))?;
        let (mut prod1, read1) = ordering::channel(
            Pool::new_reserved(limits, 256, format.clone(), res1.retain())
                .map_err(|e| format!("{e:?}"))?,
            4,
        )
        .map_err(|e| format!("{e:?}"))?;
        let header = Header {
            sequence: 1,
            segment: 1,
            generation: 1,
            frames: 2,
            sample_position: Some(0),
            timestamp: None,
        };
        let mut pcm1 = Vec::with_capacity(16);
        for val in [0.25_f32, -0.25, 0.5, -0.5] {
            pcm1.extend_from_slice(&val.to_le_bytes());
        }
        prod1.offer(&pcm1, header, Overflow::Fail);
        prod1.close();
        drop(prod1);

        let res2 = budget.reserve(limits, 4096).map_err(|e| format!("{e:?}"))?;
        let (mut prod2, read2) = ordering::channel(
            Pool::new_reserved(limits, 256, format.clone(), res2.retain())
                .map_err(|e| format!("{e:?}"))?,
            4,
        )
        .map_err(|e| format!("{e:?}"))?;
        let mut pcm2 = Vec::with_capacity(16);
        for val in [0.75_f32, -0.75, 1.0, -1.0] {
            pcm2.extend_from_slice(&val.to_le_bytes());
        }
        prod2.offer(
            &pcm2,
            Header {
                sequence: 1,
                segment: 2,
                generation: 1,
                frames: 2,
                sample_position: Some(2),
                timestamp: None,
            },
            Overflow::Fail,
        );
        prod2.close();
        drop(prod2);

        let mut segments = VecDeque::with_capacity(2);
        segments.push_back(SyntheticSegment {
            session_id: 1,
            segment_id: 1,
            boundary_before: None,
            stream: ReadStream::new(read1),
            format: format.clone(),
            _reservation: res1,
        });
        segments.push_back(SyntheticSegment {
            session_id: 2,
            segment_id: 2,
            boundary_before: Some(BoundaryKind::ConfigurationChanged),
            stream: ReadStream::new(read2),
            format,
            _reservation: res2,
        });

        Ok(Self {
            inner: Mutex::new(SyntheticSegmentedInner {
                segments,
                pending_boundary: None,
                current_session: 1,
                current_segment: 1,
                waiting_forever: false,
                terminal_failure: None,
            }),
            ready: ReadySignal::new(),
            stopped: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            simulate_cleanup_timeout: AtomicBool::new(false),
        })
    }

    pub fn new_retention_demo() -> Result<Self, String> {
        let limits = StorageLimits::new(8, 256, 8, 16384).map_err(|e| format!("{e:?}"))?;
        let budget = StorageBudget::new(2, 65536).map_err(|e| format!("{e:?}"))?;
        let format = Arc::new(
            Format::new(
                SampleType::F32,
                ByteOrder::Little,
                48_000,
                2,
                Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
            )
            .map_err(|e| format!("{e:?}"))?,
        );
        let res = budget.reserve(limits, 4096).map_err(|e| format!("{e:?}"))?;
        let (mut prod, read) = ordering::channel(
            Pool::new_reserved(limits, 256, format.clone(), res.retain())
                .map_err(|e| format!("{e:?}"))?,
            8,
        )
        .map_err(|e| format!("{e:?}"))?;
        for seq in 1..=8_u64 {
            let mut pcm = Vec::with_capacity(64);
            for ch in 0..16_u32 {
                let val = (seq as f32) + (ch as f32) * 0.01;
                pcm.extend_from_slice(&val.to_le_bytes());
            }
            prod.offer(
                &pcm,
                Header {
                    sequence: seq,
                    segment: 1,
                    generation: 1,
                    frames: 8,
                    sample_position: Some((seq - 1) * 8),
                    timestamp: None,
                },
                Overflow::Fail,
            );
        }
        prod.close();
        drop(prod);

        let mut segments = VecDeque::with_capacity(1);
        segments.push_back(SyntheticSegment {
            session_id: 1,
            segment_id: 1,
            boundary_before: None,
            stream: ReadStream::new(read),
            format,
            _reservation: res,
        });

        Ok(Self {
            inner: Mutex::new(SyntheticSegmentedInner {
                segments,
                pending_boundary: None,
                current_session: 1,
                current_segment: 1,
                waiting_forever: false,
                terminal_failure: None,
            }),
            ready: ReadySignal::new(),
            stopped: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            simulate_cleanup_timeout: AtomicBool::new(false),
        })
    }

    pub fn new_waiting_demo() -> Self {
        Self {
            inner: Mutex::new(SyntheticSegmentedInner {
                segments: VecDeque::new(),
                pending_boundary: None,
                current_session: 1,
                current_segment: 1,
                waiting_forever: true,
                terminal_failure: None,
            }),
            ready: ReadySignal::new(),
            stopped: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            simulate_cleanup_timeout: AtomicBool::new(false),
        }
    }

    pub fn new_failure_demo(failure: Failure) -> Self {
        Self {
            inner: Mutex::new(SyntheticSegmentedInner {
                segments: VecDeque::new(),
                pending_boundary: None,
                current_session: 1,
                current_segment: 1,
                waiting_forever: false,
                terminal_failure: Some(failure),
            }),
            ready: ReadySignal::new(),
            stopped: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            simulate_cleanup_timeout: AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub fn from_single_stream_for_test(
        stream: ReadStream,
        format: Arc<Format>,
        reservation: StorageReservation,
    ) -> Self {
        let mut segments = VecDeque::with_capacity(1);
        segments.push_back(SyntheticSegment {
            session_id: 1,
            segment_id: 1,
            boundary_before: None,
            stream,
            format,
            _reservation: reservation,
        });
        Self {
            inner: Mutex::new(SyntheticSegmentedInner {
                segments,
                pending_boundary: None,
                current_session: 1,
                current_segment: 1,
                waiting_forever: false,
                terminal_failure: None,
            }),
            ready: ReadySignal::new(),
            stopped: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            simulate_cleanup_timeout: AtomicBool::new(false),
        }
    }

    fn empty_result(reason: PartialReason) -> ReadResult {
        ReadResult {
            frames: 0,
            chunks: Vec::new(),
            first_packet: None,
            last_packet: None,
            reason,
            control: None,
            copies: CopyStats::default(),
        }
    }

    pub fn park_wakeups(&self) -> u64 {
        self.ready.park_wakeups()
    }

    pub fn poll_read(
        &self,
        mut dst: Option<&mut [u8]>,
        frames: usize,
        timeout_ms: u64,
        cancel: Cancellation,
    ) -> Result<(u64, u64, Option<BoundaryKind>, ReadResult), String> {
        if frames == 0 {
            return Err(format!("{:?}", ReadError::InvalidRequest));
        }
        let (cur_sess, cur_seg, waiting_forever, terminal_failure) = {
            let state = self.inner.lock().map_err(|_| "synthetic lock poisoned")?;
            (
                state.current_session,
                state.current_segment,
                state.waiting_forever,
                state.terminal_failure,
            )
        };
        if cancel.is_cancelled() {
            return Ok((
                cur_sess,
                cur_seg,
                None,
                Self::empty_result(PartialReason::Cancelled),
            ));
        }
        if self.aborted.load(SeqCst) {
            return Ok((
                cur_sess,
                cur_seg,
                None,
                Self::empty_result(PartialReason::Eof),
            ));
        }
        if let Some(failure) = terminal_failure {
            return Ok((
                cur_sess,
                cur_seg,
                None,
                Self::empty_result(PartialReason::Failure(failure)),
            ));
        }
        if waiting_forever {
            if timeout_ms == 0 {
                return Ok((
                    cur_sess,
                    cur_seg,
                    None,
                    Self::empty_result(PartialReason::WouldBlock),
                ));
            }
            let started = Instant::now();
            let timeout = Duration::from_millis(timeout_ms);
            let timeout_ns = timeout.as_nanos().min(u128::from(u64::MAX)) as u64;
            let reason = self.ready.poll_until(started, timeout, &cancel, |elapsed| {
                if cancel.is_cancelled() {
                    return Some(PartialReason::Cancelled);
                }
                if self.aborted.load(SeqCst) || self.stopped.load(SeqCst) {
                    return Some(PartialReason::Eof);
                }
                if elapsed >= timeout_ns {
                    return Some(PartialReason::Timeout);
                }
                None
            });
            return Ok((cur_sess, cur_seg, None, Self::empty_result(reason)));
        }

        let mut state = self.inner.lock().map_err(|_| "synthetic lock poisoned")?;
        if let Some((sess, seg, bkind)) = state.pending_boundary.take() {
            state.current_session = sess;
            state.current_segment = seg;
            return Ok((
                sess,
                seg,
                Some(bkind),
                Self::empty_result(PartialReason::Boundary),
            ));
        }

        loop {
            let (sess, seg) = {
                let Some(front) = state.segments.front() else {
                    return Ok((
                        state.current_session,
                        state.current_segment,
                        None,
                        Self::empty_result(PartialReason::Eof),
                    ));
                };
                (front.session_id, front.segment_id)
            };
            state.current_session = sess;
            state.current_segment = seg;

            let timeout = Duration::from_millis(timeout_ms);
            let res = {
                let front = state.segments.front().expect("checked non-empty");
                let ctx = StreamReadContext {
                    reads: &front.stream,
                    ready: &self.ready,
                    trace: None,
                };
                if let Some(buf) = dst.as_deref_mut() {
                    poll_read_stream_into(
                        ctx,
                        front.format.clone(),
                        buf,
                        frames,
                        timeout,
                        cancel.clone(),
                    )
                    .map_err(|e| format!("{e:?}"))?
                } else {
                    poll_read_stream(ctx, frames, timeout, cancel.clone())
                        .map_err(|e| format!("{e:?}"))?
                }
            };

            if res.reason == PartialReason::Eof && res.frames == 0 {
                state.segments.pop_front();
                if let Some(next_seg) = state.segments.front() {
                    if let Some(bkind) = next_seg.boundary_before {
                        let next_sess = next_seg.session_id;
                        let next_seg_id = next_seg.segment_id;
                        state.current_session = next_sess;
                        state.current_segment = next_seg_id;
                        return Ok((
                            next_sess,
                            next_seg_id,
                            Some(bkind),
                            Self::empty_result(PartialReason::Boundary),
                        ));
                    }
                    continue;
                }
                return Ok((state.current_session, state.current_segment, None, res));
            }
            return Ok((state.current_session, state.current_segment, None, res));
        }
    }

    pub fn stop(&self, mode: Stop) {
        self.stopped.store(true, SeqCst);
        if mode == Stop::Abort {
            self.aborted.store(true, SeqCst);
        }
        if let Ok(mut state) = self.inner.lock() {
            if mode == Stop::Abort {
                for seg in &state.segments {
                    seg.stream.control_handle().stop(Stop::Abort);
                }
                state.segments.clear();
            } else {
                for seg in &state.segments {
                    seg.stream.control_handle().stop(Stop::Drain);
                }
            }
        }
        self.ready.notify();
    }

    pub fn wait_cleanup(&self) -> bool {
        !self.simulate_cleanup_timeout.load(SeqCst)
    }
}

pub type SyntheticMixOutcome = (
    u64,
    u64,
    Option<BoundaryKind>,
    Option<MixedBlockMetadata>,
    ReadResult,
);

pub struct SyntheticManagerHolder {
    working_format: Arc<Format>,
    output_format: Arc<Format>,
    input_handles: Vec<cspa_facade::InputStatusHandle>,
    inner: Mutex<MultiInputManager>,
}

impl SyntheticManagerHolder {
    fn new(inner: MultiInputManager) -> Self {
        let working_format = inner.working_format().clone();
        let output_format = inner.output_format().clone();
        let input_handles = inner.input_handles().to_vec();
        Self {
            working_format,
            output_format,
            input_handles,
            inner: Mutex::new(inner),
        }
    }

    pub fn working_format(&self) -> &Arc<Format> {
        &self.working_format
    }

    pub fn output_format(&self) -> &Arc<Format> {
        &self.output_format
    }

    pub fn input_handles(&self) -> &[cspa_facade::InputStatusHandle] {
        &self.input_handles
    }
}

pub struct PortableMultiState {
    pub manager: SyntheticManagerHolder,
    pub notifier: Arc<SessionNotifier>,
    pub stopped: AtomicBool,
    pub aborted: AtomicBool,
    pub queued_batches: Mutex<Vec<Vec<(usize, MixerInputPacket)>>>,
}

impl PortableMultiState {
    pub fn new_demo(
        sample: SampleType,
        clamp_f32: bool,
        silence_on_idle: bool,
        idle_grace_ns: u64,
        converter_rate_hz: Option<u32>,
        active_batches: Option<usize>,
        inject_failed_code: Option<u32>,
    ) -> Result<Arc<Self>, String> {
        let t1 = CaptureTarget::process(
            ProcessIdentity {
                pid: 501,
                generation: 5001,
            },
            ProcessScope::Tree,
            OnRootExit::Stop,
        )
        .map_err(|e| format!("{e:?}"))?;
        let t2 = CaptureTarget::application(
            ProcessIdentity {
                pid: 502,
                generation: 5002,
            },
            Some("app.two".into()),
            Some("AppTwo".into()),
            Some("C:\\Apps\\two.exe".into()),
            ProcessScope::Tree,
            OnRootExit::Stop,
        )
        .map_err(|e| format!("{e:?}"))?;

        let native_format = Arc::new(
            Format::new(
                SampleType::F32,
                ByteOrder::Little,
                48_000,
                2,
                Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
            )
            .map_err(|e| format!("{e:?}"))?,
        );
        let mixer_cfg = MixerConfig {
            clamp_f32,
            silence_on_idle,
            idle_grace_ns,
            ..MixerConfig::default()
        };
        mixer_cfg.validate().map_err(|e| format!("{e:?}"))?;

        let out_rate = converter_rate_hz.unwrap_or(48_000);
        let mut req = CaptureRequest::new(vec![t1, t2]).with_mixer_config(mixer_cfg);
        if sample != SampleType::F32 || out_rate != 48_000 {
            let conv_fmt = Format::new(
                sample,
                ByteOrder::Little,
                out_rate,
                2,
                Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
            )
            .map_err(|e| format!("{e:?}"))?;
            let dither = if sample == SampleType::F32 {
                DitherMode::None
            } else {
                DitherMode::Tpdf
            };
            req = req.with_output_converter(Some(OutputConverterConfig::new(conv_fmt, dither)));
        }
        req = req.with_budgets(AggregateManagerBudgets::default());

        let default_bk = BackendId::Wasapi;
        let per_input = vec![
            (default_bk, native_format.clone()),
            (default_bk, native_format),
        ];
        let mut multi = MultiInputManager::new_heterogeneous(req, per_input, 480, 480)
            .map_err(|e| format!("{e:?}"))?;

        if let Some(code) = inject_failed_code {
            let _ = multi.set_input_state(1, ParticipationState::Failed(code));
        }
        let notifier = multi.session_notifier().clone();

        let batch_count = active_batches.unwrap_or(usize::from(!silence_on_idle));
        let mut batches = Vec::new();
        for b_idx in 0..batch_count {
            let mut s1 = vec![0.25_f32; 960];
            s1[0] = 0.75;
            s1[1] = -0.75;
            let mut s2 = vec![0.25_f32; 960];
            s2[0] = 0.75;
            s2[1] = -0.75;
            s2[2] = f32::NAN;
            s2[3] = f32::INFINITY;
            let base_ticks = 100_000 + (b_idx as u64) * 100_000;
            let stamp1 = Some(Stamp {
                ticks: base_ticks,
                ticks_per_second: 10_000_000,
                clock_domain: 1,
                provenance: Provenance::Native,
                uncertainty_ns: Some(250_000),
            });
            let stamp2 = Some(Stamp {
                ticks: base_ticks + 20_000,
                ticks_per_second: 10_000_000,
                clock_domain: 1,
                provenance: Provenance::Native,
                uncertainty_ns: Some(250_000),
            });
            let mut batch = vec![(
                0,
                MixerInputPacket {
                    samples: s1,
                    frames: 480,
                    timestamp: stamp1,
                    arrival_ns: 0,
                },
            )];
            if inject_failed_code.is_none() {
                batch.push((
                    1,
                    MixerInputPacket {
                        samples: s2,
                        frames: 480,
                        timestamp: stamp2,
                        arrival_ns: 0,
                    },
                ));
            }
            batches.push(batch);
        }

        Ok(Arc::new(Self {
            manager: SyntheticManagerHolder::new(multi),
            notifier,
            stopped: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            queued_batches: Mutex::new(batches),
        }))
    }

    pub fn park_wakeups(&self) -> u64 {
        self.notifier.park_wakeups()
    }

    pub fn poll_read(
        &self,
        dst: Option<&mut [u8]>,
        frames: usize,
        timeout_ms: u64,
        cancel: Cancellation,
    ) -> Result<SyntheticMixOutcome, String> {
        if frames == 0 {
            return Err(format!("{:?}", ReadError::InvalidRequest));
        }
        if cancel.is_cancelled() {
            return Ok((
                1,
                1,
                None,
                None,
                ReadResult {
                    frames: 0,
                    chunks: Vec::new(),
                    first_packet: None,
                    last_packet: None,
                    reason: PartialReason::Cancelled,
                    control: None,
                    copies: CopyStats::default(),
                },
            ));
        }
        if self.aborted.load(SeqCst) {
            return Ok((
                1,
                1,
                None,
                None,
                ReadResult {
                    frames: 0,
                    chunks: Vec::new(),
                    first_packet: None,
                    last_packet: None,
                    reason: PartialReason::Eof,
                    control: None,
                    copies: CopyStats::default(),
                },
            ));
        }

        let num_inputs = self.manager.input_handles().len();
        let wait = CallerWait::from_timeout(Duration::from_millis(timeout_ms));
        let mut mgr_guard = self
            .manager
            .inner
            .lock()
            .map_err(|_| "manager lock poisoned")?;

        let mut drain_fn = |mgr: &mut MultiInputManager, now_ns: u64| {
            if let Ok(mut batches) = self.queued_batches.lock() {
                if !batches.is_empty() {
                    let batch = batches.remove(0);
                    for (idx, mut pkt) in batch {
                        pkt.arrival_ns = now_ns;
                        let _ = mgr.push_input_packet(idx, pkt);
                    }
                } else if self.stopped.load(SeqCst) {
                    for idx in 0..num_inputs {
                        let _ = mgr.set_input_state(idx, ParticipationState::Exited);
                    }
                }
            }
        };

        let (res, meta) = if let Some(buf) = dst {
            mgr_guard
                .schedule_mixed_into(buf, frames, wait, &cancel, &mut drain_fn)
                .map_err(|e| format!("{e:?}"))?
        } else {
            mgr_guard
                .schedule_mixed_owned(frames, wait, &cancel, &mut drain_fn)
                .map_err(|e| format!("{e:?}"))?
        };
        drop(mgr_guard);
        Ok((1, meta.membership_version, None, Some(meta), res))
    }

    pub fn stop(&self, mode: Stop) {
        self.stopped.store(true, SeqCst);
        if mode == Stop::Abort {
            self.aborted.store(true, SeqCst);
            if let Ok(mut b) = self.queued_batches.lock() {
                b.clear();
            }
        }
        let _ = self.notifier.notify();
    }
}
