use crate::{
    ordering::{ControlHandle, Failure, Item, Reader, Stop},
    stream_runtime::CallerWait,
};
use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{
            AtomicBool, AtomicU32,
            Ordering::{Acquire, SeqCst},
        },
    },
    thread::{self, JoinHandle, ThreadId},
    time::{Duration, Instant},
};

#[derive(Debug)]
pub enum Delivery {
    Item(Item),
    End,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallbackError {
    Failed,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompletionResult {
    Complete,
    Pending,
    Timeout,
    SameWorker,
}

struct Worker {
    identity: OnceLock<ThreadId>,
    exited: AtomicBool,
    handle: Mutex<Option<JoinHandle<()>>>,
    joined: AtomicBool,
    failure: AtomicU32,
}

#[derive(Clone)]
pub struct Completion {
    control: ControlHandle,
    worker: Option<Arc<Worker>>,
}
impl Completion {
    pub fn pull(control: ControlHandle) -> Self {
        Self {
            control,
            worker: None,
        }
    }
    pub fn callback_failure(&self) -> Option<Failure> {
        self.worker
            .as_ref()
            .and_then(|worker| crate::ordering::failure_from_code(worker.failure.load(SeqCst)))
    }
    fn on_worker(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| worker.identity.get() == Some(&thread::current().id()))
    }
    pub fn poll(&self, now_ns: u64, deadline_ns: u64) -> CompletionResult {
        if self.on_worker() {
            return CompletionResult::SameWorker;
        }
        let worker_done = self.worker.as_ref().is_none_or(|worker| {
            if worker.joined.load(SeqCst) {
                return true;
            }
            let mut handle = worker
                .handle
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if handle.as_ref().is_some_and(JoinHandle::is_finished) {
                if handle.take().expect("finished worker").join().is_err() {
                    worker.failure.store(
                        crate::ordering::failure_code(Failure::CallbackPanic),
                        SeqCst,
                    );
                    self.control.fail(Failure::CallbackPanic);
                }
                worker.joined.store(true, SeqCst);
                true
            } else {
                worker.joined.load(SeqCst)
            }
        });
        if self.control.resources_done() && self.control.delivery_done() && worker_done {
            CompletionResult::Complete
        } else if now_ns >= deadline_ns {
            CompletionResult::Timeout
        } else {
            CompletionResult::Pending
        }
    }
    pub fn wait(&self, timeout: Duration) -> CompletionResult {
        if self.on_worker() {
            return CompletionResult::SameWorker;
        }
        if timeout.is_zero() {
            return self.poll(0, 0);
        }
        let started = Instant::now();
        let deadline_ns = timeout.as_nanos().min(u64::MAX as u128) as u64;
        self.control.completion_signal().poll_without_cancel(
            || started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            |elapsed_ns| {
                CallerWait::Bounded(Duration::from_nanos(deadline_ns.saturating_sub(elapsed_ns)))
            },
            |elapsed_ns| {
                if let Some(worker) = &self.worker
                    && worker.exited.load(Acquire)
                    && !worker.joined.load(Acquire)
                {
                    let join_handle_opt = worker
                        .handle
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .take();
                    if let Some(join_handle) = join_handle_opt {
                        if join_handle.join().is_err() {
                            worker.failure.store(
                                crate::ordering::failure_code(Failure::CallbackPanic),
                                SeqCst,
                            );
                            self.control.fail(Failure::CallbackPanic);
                        }
                        worker.joined.store(true, SeqCst);
                    }
                }
                let result = self.poll(elapsed_ns, deadline_ns);
                (result != CompletionResult::Pending).then_some(result)
            },
        )
    }
}

#[derive(Clone)]
pub struct CallbackContext {
    pub control: ControlHandle,
    pub completion: Completion,
}
pub struct CallbackStream {
    control: ControlHandle,
    completion: Completion,
}
impl CallbackStream {
    pub fn spawn(
        mut reader: Reader,
        mut callback: impl FnMut(Delivery, &CallbackContext) -> Result<(), CallbackError>
        + Send
        + 'static,
    ) -> std::io::Result<Self> {
        struct WorkerExitNotify {
            worker: Arc<Worker>,
            control: ControlHandle,
        }
        impl Drop for WorkerExitNotify {
            fn drop(&mut self) {
                self.worker.exited.store(true, SeqCst);
                let _ = self.control.completion_signal().notify();
            }
        }

        let control = reader.control_handle();
        let worker = Arc::new(Worker {
            identity: OnceLock::new(),
            exited: AtomicBool::new(false),
            handle: Mutex::new(None),
            joined: AtomicBool::new(false),
            failure: AtomicU32::new(0),
        });
        let completion = Completion {
            control: control.clone(),
            worker: Some(worker.clone()),
        };
        let context = CallbackContext {
            control: control.clone(),
            completion: completion.clone(),
        };
        let worker_state = worker.clone();
        let mut handle_guard = worker
            .handle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let handle = thread::Builder::new()
            .name("capture-delivery".into())
            .spawn(move || {
                let _exit_notify = WorkerExitNotify {
                    worker: worker_state.clone(),
                    control: context.control.clone(),
                };
                let _ = worker_state.identity.set(thread::current().id());
                loop {
                    let (delivery, terminal) =
                        context.control.delivery_signal().poll_without_cancel(
                            || 0,
                            |_| CallerWait::Unbounded,
                            |_| match reader.next_item() {
                                Some(item) => {
                                    let terminal = matches!(item, Item::Failed(_));
                                    Some((Delivery::Item(item), terminal))
                                }
                                None if reader.ended() => Some((Delivery::End, true)),
                                None => None,
                            },
                        );
                    let frames = match &delivery {
                        Delivery::Item(Item::Audio(block)) => block.header().frames,
                        _ => 0,
                    };
                    if frames != 0 {
                        reader.defer_delivery(frames);
                    }
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        callback(delivery, &context)
                    }));
                    if frames != 0 {
                        reader.finish_delivery(frames, false);
                    }
                    let failure = match result {
                        Ok(Ok(())) => None,
                        Ok(Err(_)) => Some(Failure::Callback),
                        Err(_) => Some(Failure::CallbackPanic),
                    };
                    if let Some(failure) = failure {
                        worker_state
                            .failure
                            .store(crate::ordering::failure_code(failure), SeqCst);
                        context.control.fail(failure);
                        context.control.stop(Stop::Abort);
                        break;
                    }
                    if terminal {
                        break;
                    }
                }
                drop(callback);
                drop(reader);
            })?;
        *handle_guard = Some(handle);
        drop(handle_guard);
        Ok(Self {
            control,
            completion,
        })
    }
    pub fn stop(&self, mode: Stop) {
        self.control.stop(mode);
    }
    pub fn completion(&self) -> Completion {
        self.completion.clone()
    }
    pub fn control_handle(&self) -> ControlHandle {
        self.control.clone()
    }
}
impl Drop for CallbackStream {
    fn drop(&mut self) {
        self.control.stop(Stop::Abort);
    }
}
