//! Keep the authorization deadline independent of window IPC, slow worker
//! pipes and file transfers. Only this thread owns the helper's lifetime pipe.
use super::{InputShare, SUPPORTED};
use anyhow::{Context, Result};
use serde_json::Value;
use std::{
    path::Path,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const CHECK: Duration = Duration::from_millis(250);
const STOPPED: &str = "键鼠共享服务已退出，请重启 LANHub";

enum Request {
    Start(String, bool, Sender<Result<()>>),
    Stop(Sender<Result<()>>),
    Snapshot(Sender<Value>),
}

#[derive(Default)]
pub(crate) struct InputMonitor {
    worker: Option<(Sender<Request>, JoinHandle<()>)>,
}

impl InputMonitor {
    pub fn restore(&mut self, root: &Path) {
        if SUPPORTED {
            let mut input = InputShare::default();
            input.restore(root);
            self.watch(root, input);
        }
    }

    pub(super) fn watch(&mut self, root: &Path, mut input: InputShare) {
        let root = root.to_owned();
        let (tx, rx) = mpsc::channel();
        let task = thread::spawn(move || {
            run(&root, &mut input, rx);
            input.shutdown(&root);
        });
        self.worker = Some((tx, task));
    }

    // The bridge has one caller; responses never wait on a UI socket.
    fn request<T>(&self, make: impl FnOnce(Sender<T>) -> Request) -> Result<T> {
        let (tx, rx) = mpsc::channel();
        let (worker, _) = self.worker.as_ref().context(STOPPED)?;
        worker.send(make(tx)).ok().context(STOPPED)?;
        rx.recv().context(STOPPED)
    }

    pub fn start(&self, _root: &Path, id: &str, retry: bool) -> Result<()> {
        self.request(|tx| Request::Start(id.to_owned(), retry, tx))?
    }

    pub fn disable(&self, root: &Path) -> Result<()> {
        self.request(Request::Stop)
            .unwrap_or_else(|_| InputShare::default().disable(root))
    }

    pub fn snapshot(&self, root: &Path, standalone: bool) -> Value {
        if !SUPPORTED || standalone {
            return InputShare::default().snapshot(root, true);
        }
        self.request(Request::Snapshot).unwrap_or_else(|_| {
            let mut offline = InputShare::default().snapshot(root, true);
            offline["state"] = "error".into();
            offline["message"] = STOPPED.into();
            offline
        })
    }

    pub fn shutdown(&mut self) {
        if let Some((tx, task)) = self.worker.take() {
            drop(tx);
            let _ = task.join();
        }
    }

    #[cfg(test)]
    pub fn enabled(&self) -> bool {
        self.request(Request::Snapshot)
            .is_ok_and(|s| s["enabled"] == true)
    }
}

impl Drop for InputMonitor {
    fn drop(&mut self) {
        self.shutdown()
    }
}

fn run(root: &Path, input: &mut InputShare, rx: Receiver<Request>) {
    let mut next = Instant::now() + CHECK;
    loop {
        let request = if input.enabled() {
            let now = Instant::now();
            if now >= next {
                input.poll(root);
                next = now + CHECK;
            }
            // Even on a very slow volume, service pending stop/shutdown before
            // the next overdue check. No round of UI traffic resets the timer.
            match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(request) => request,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else if let Ok(request) = rx.recv() {
            request
        } else {
            return;
        };
        match request {
            Request::Start(id, retry, tx) => {
                let _ = tx.send(input.start(root, &id, retry));
            }
            Request::Stop(tx) => {
                let _ = tx.send(input.disable(root));
            }
            Request::Snapshot(tx) => {
                let _ = tx.send(input.snapshot(root, false));
            }
        }
    }
}
