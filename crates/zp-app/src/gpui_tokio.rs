//! Minimal bridge between GPUI and a multi-threaded Tokio runtime.

use std::future::Future;

use gpui::{App, Global, Task};
use tokio::runtime::{Builder, Runtime};
use tokio::task::{AbortHandle, JoinError};

struct GlobalTokio {
    runtime: Option<Runtime>,
}

impl Global for GlobalTokio {}

impl Drop for GlobalTokio {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Aborts the Tokio task if the wrapping GPUI task is dropped before completion.
struct AbortOnDrop(Option<AbortHandle>);

impl AbortOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Initializes the shared Tokio runtime as a GPUI global.
pub fn init(cx: &mut App) {
    let runtime = Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to initialize Tokio runtime");
    cx.set_global(GlobalTokio {
        runtime: Some(runtime),
    });
}

pub struct Tokio;

impl Tokio {
    /// Spawns `f` on the Tokio runtime and awaits its result from GPUI's background executor.
    ///
    /// Dropping the returned [`Task`] aborts the Tokio task; detaching it lets it run to
    /// completion.
    pub fn spawn<Fut, R>(cx: &App, f: Fut) -> Task<Result<R, JoinError>>
    where
        Fut: Future<Output = R> + Send + 'static,
        R: Send + 'static,
    {
        let runtime = cx
            .global::<GlobalTokio>()
            .runtime
            .as_ref()
            .expect("Tokio runtime already shut down");
        let join_handle = runtime.spawn(f);
        let mut abort_guard = AbortOnDrop(Some(join_handle.abort_handle()));
        cx.background_executor().spawn(async move {
            let result = join_handle.await;
            abort_guard.disarm();
            result
        })
    }
}
