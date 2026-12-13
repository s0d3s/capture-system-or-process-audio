use super::*;
use crate::{
    measurements::Trace,
    ordering::{self, ControlHandle, Stop},
    reads::ReadStream,
    stream_runtime::{EndReason, StreamReadContext, poll_read_stream, poll_read_stream_into},
};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

pub(super) struct MockClock(pub(super) Arc<AtomicU64>);
impl ReadClock for MockClock {
    fn now_ns(&mut self) -> u64 {
        self.0.load(Relaxed)
    }
}

pub(super) struct PooledTestStream {
    format: Arc<Format>,
    reads: ReadStream,
    ready: Arc<ReadySignal>,
    cancel: Cancellation,
}

impl AudioStreamBackend for PooledTestStream {
    fn format(&self) -> &Arc<Format> {
        &self.format
    }
    fn trace(&self) -> Option<&Arc<Trace>> {
        None
    }
    fn control_handle(&self) -> ControlHandle {
        self.reads.control_handle()
    }
    fn default_cancel(&self) -> Cancellation {
        self.cancel.clone()
    }
    fn end_reason(&self) -> Option<EndReason> {
        None
    }
    fn read_with_cancel(
        &mut self,
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        poll_read_stream(
            StreamReadContext {
                reads: &self.reads,
                ready: &self.ready,
                trace: None,
            },
            frames,
            timeout,
            cancel,
        )
    }
    fn read_into_with_cancel(
        &mut self,
        destination: &mut [u8],
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        poll_read_stream_into(
            StreamReadContext {
                reads: &self.reads,
                ready: &self.ready,
                trace: None,
            },
            self.format.clone(),
            destination,
            frames,
            timeout,
            cancel,
        )
    }
    fn stop(&self, mode: Stop) {
        self.reads.control_handle().stop(mode);
    }
    fn resources_done(&self) -> bool {
        true
    }
    fn wait_cleanup(&self, _timeout: Duration) -> bool {
        true
    }
}

pub(super) fn pooled_stream(
    budget: &StorageBudget,
    format: &Arc<Format>,
    slots: usize,
    frames: usize,
) -> (ordering::Producer, Arc<ReadySignal>, PooledTestStream) {
    let stride = format.bytes_per_frame();
    let limits = StorageLimits::new(slots, frames, stride, slots * frames * stride).unwrap();
    let res = budget.reserve(limits, 0).unwrap();
    let (prod, reader) = ordering::channel(
        Pool::new_reserved(limits, frames, format.clone(), res).unwrap(),
        slots,
    )
    .unwrap();
    let ready = Arc::new(ReadySignal::new());
    let stream = PooledTestStream {
        format: format.clone(),
        reads: ReadStream::new(reader),
        ready: ready.clone(),
        cancel: Cancellation::default(),
    };
    (prod, ready, stream)
}
