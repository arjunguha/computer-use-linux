//! Physical control belongs to the outer window. Only the Xwayland root
//! image crosses the bridge. The button never exists on the X server.
mod bridge;
mod overlay;
mod tray;
mod window;

use super::{CallToolResult, ContentBlock, X11Display};
use anyhow::{Context, Result};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tokio::process::Command;

#[derive(Clone, Default)]
pub(super) struct Control(Arc<AtomicBool>);
impl Control {
    pub fn human(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    // Only the host window writes this, under the same lock as MCP input.
    fn set(&self, human: bool) {
        self.0.store(human, Ordering::Release);
    }
}
pub(super) fn paused() -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(
        "Human control is active. Wait for the user to click Return Control before acting again.",
    )])
}

type Display = Arc<tokio::sync::Mutex<X11Display>>;
type Frame = Arc<Mutex<bridge::Frame>>;
pub(super) struct Handoff {
    frame: Frame,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl Handoff {
    pub fn attach(host: &mut Command) -> Result<Self> {
        let frame = Arc::default();
        let task = bridge::connect(host, Arc::clone(&frame))?;
        Ok(Self { frame, task })
    }

    pub fn open(
        mut self,
        display: Display,
        control: Control,
        name: &str,
    ) -> Result<impl std::future::Future<Output = Result<()>> + use<>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let frame = self.frame.clone();
        let title = format!("Agent-sh Computer Use ({name})");
        let runtime = tokio::runtime::Handle::current();
        std::thread::Builder::new()
            .name("private-window".into())
            .spawn(move || {
                let _ = tx.send(window::run(frame, display, control, title, runtime));
            })?;
        Ok(async move {
            tokio::select! {
                result = &mut self.task => result.context("private display bridge stopped")?,
                result = rx => result.context("private window stopped")?,
            }
        })
    }
}
impl Drop for Handoff {
    fn drop(&mut self) {
        self.task.abort();
    }
}
