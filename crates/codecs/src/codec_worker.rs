//! A software codec on a dedicated stack. Only requests and results cross threads.

use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::{Builder, JoinHandle};

type Request<S> = Box<dyn FnOnce(&mut S) + Send>;

/// Synchronous access to codec state kept on a worker with enough stack for the codec.
pub struct CodecWorker<S> {
    queue: Option<SyncSender<Request<S>>>,
    thread: Option<JoinHandle<()>>,
}

impl<S: 'static> CodecWorker<S> {
    /// Construct the state inside its worker before returning to the caller.
    pub fn start(name: &str, init: impl FnOnce() -> Result<S, String> + Send + 'static) -> Result<Self, String> {
        let (queue, requests) = sync_channel::<Request<S>>(0);
        let (ready, started) = sync_channel(0);
        let thread = Builder::new()
            .name(name.into())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let mut state = match init() {
                    Ok(state) => state,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                if ready.send(Ok(())).is_ok() {
                    for request in requests {
                        request(&mut state);
                    }
                }
            })
            .map_err(|e| format!("could not start codec worker: {e}"))?;
        let worker = Self { queue: Some(queue), thread: Some(thread) };
        started.recv().map_err(|_| "codec worker exited during startup".to_owned())??;
        Ok(worker)
    }

    /// Run one operation against the worker's state.
    pub fn call<T: Send + 'static>(&self, work: impl FnOnce(&mut S) -> T + Send + 'static) -> Result<T, String> {
        let (reply, result) = sync_channel(1);
        let queue = self.queue.as_ref().ok_or("codec worker is closed")?;
        queue
            .send(Box::new(move |state| {
                let _ = reply.send(work(state));
            }))
            .map_err(|_| "codec worker exited before accepting the request".to_owned())?;
        result.recv().map_err(|_| "codec worker exited before returning a result".to_owned())
    }
}

impl<S> Drop for CodecWorker<S> {
    fn drop(&mut self) {
        drop(self.queue.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
