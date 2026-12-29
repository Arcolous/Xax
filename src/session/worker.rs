// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! One outstanding administrative request. No backlog, no waits on the
//! input path, and no outstanding work after the radio is released.
use std::{
    io,
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
    thread,
};

pub(super) struct Worker<T, R, P> {
    requests: Option<SyncSender<T>>,
    results: Receiver<R>,
    thread: Option<thread::JoinHandle<()>>,
    // Metadata stays on the owning thread, including cancellation state.
    pub(super) pending: Option<P>,
}

impl<T: Send + 'static, R: Send + 'static, P> Worker<T, R, P> {
    pub fn start(name: &str, mut run: impl FnMut(T) -> R + Send + 'static) -> io::Result<Self> {
        let (tx, requests) = mpsc::sync_channel(1);
        let (results, rx) = mpsc::sync_channel(1);
        let thread = thread::Builder::new().name(name.into()).spawn(move || {
            while let Ok(request) = requests.recv() {
                if results.send(run(request)).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self {
            requests: Some(tx),
            results: rx,
            thread: Some(thread),
            pending: None,
        })
    }

    pub fn submit(&mut self, request: T, pending: P) -> io::Result<()> {
        if self.pending.is_some() {
            return Ok(());
        }
        self.requests
            .as_ref()
            .unwrap()
            .try_send(request)
            .map_err(|_| io::Error::other("session worker unavailable"))?;
        self.pending = Some(pending);
        Ok(())
    }

    pub fn result(&mut self, wait: bool) -> io::Result<Option<(P, R)>> {
        if self.pending.is_none() {
            return Ok(None);
        }
        let response = if wait {
            self.results.recv().map_err(|_| TryRecvError::Disconnected)
        } else {
            self.results.try_recv()
        };
        match response {
            Ok(r) => Ok(self.pending.take().map(|p| (p, r))),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(io::Error::other("session worker stopped")),
        }
    }
}

impl<T, R, P> Drop for Worker<T, R, P> {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}
