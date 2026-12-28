use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use super::RfbResult;
use super::framebuffer::Framebuffer;
use super::input::UpdateSource;
use super::protocol::{FrameRequest, UpdateCommand};
use crate::frame::{Frame, ImageSize};

const SESSION_RETENTION: Duration = Duration::from_secs(60);
const PRESENTATION_TIMEOUT: Duration = Duration::from_millis(250);

pub(super) struct Expired;

#[derive(Default)]
pub(crate) struct Updates {
    pub reconnected: bool,
    pub(crate) frame: Option<Frame>,
    pub(crate) text: Option<String>,
    pub(crate) error: Option<String>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Subscription {
    #[default]
    Unconfirmed,
    Ready,
    Paused,
    Active(ImageSize),
    Draining,
}

#[derive(Default)]
struct Presentation {
    hidden_since: Option<Instant>,
    updates: Updates,
    request: Option<FrameRequest>,
    subscription: Subscription,
    queued_at: Option<Instant>,
}

impl Presentation {
    fn can_present(&self) -> bool {
        self.hidden_since.is_none() && self.subscription != Subscription::Draining
    }

    fn waiting(&self, timeout: Duration) -> bool {
        self.queued_at.is_some_and(|at| at.elapsed() >= timeout)
    }

    fn next_command(&mut self) -> Option<UpdateCommand> {
        let hidden = self.hidden_since.is_some();
        let active = matches!(self.subscription, Subscription::Active(_));
        if active && (hidden || self.waiting(PRESENTATION_TIMEOUT)) {
            self.subscription = Subscription::Draining;
            return Some(UpdateCommand::Pause);
        }
        if !self.can_present() || self.queued_at.is_some() {
            return None;
        }
        let request = self.request.take()?;
        use Subscription::{Active, Paused, Ready};
        match (self.subscription, request) {
            (Paused, _) => self.subscription = Ready,
            (Ready | Active(_), FrameRequest::Incremental(size)) => {
                self.subscription = Active(size);
                return Some(UpdateCommand::Subscribe(size));
            }
            _ => {}
        }
        Some(UpdateCommand::Request(request))
    }
}

pub(crate) struct Display {
    presentation: Mutex<Presentation>,
    ready: Notify,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

impl Display {
    pub(super) fn new(repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            presentation: Mutex::default(),
            ready: Notify::new(),
            repaint,
        }
    }

    pub(super) fn restart(&self) -> Self {
        let mut state = self.presentation.lock().unwrap();
        let mut next = Self::new(self.repaint.clone());
        let fresh = next.presentation.get_mut().unwrap();
        fresh.updates.reconnected = true;
        fresh.updates.frame = state.updates.frame.take();
        next
    }

    pub(super) fn set_visible(&self, visible: bool) -> Result<(), Expired> {
        let mut state = self.presentation.lock().unwrap();
        match (visible, state.hidden_since) {
            (true, Some(since)) => {
                if since.elapsed() >= SESSION_RETENTION {
                    return Err(Expired);
                }
                state.hidden_since = None;
            }
            (false, None) => state.hidden_since = Some(Instant::now()),
            _ => return Ok(()),
        }
        let repaint = visible && state.queued_at.is_some();
        drop(state);
        self.ready.notify_one();
        if repaint {
            (self.repaint)();
        }
        Ok(())
    }

    pub(super) fn take(&self) -> Result<Updates, Expired> {
        let mut state = self.presentation.lock().unwrap();
        let visible = state.hidden_since.is_none();
        if visible && state.waiting(SESSION_RETENTION) {
            return Err(Expired);
        }
        let ready = state.can_present() && state.queued_at.is_some();
        let wake = ready && state.request.is_some();
        if ready {
            state.queued_at = None;
        }
        let updates = Updates {
            reconnected: std::mem::take(&mut state.updates.reconnected),
            frame: state.updates.frame.as_mut().map(Frame::snapshot),
            text: state.updates.text.take(),
            error: state.updates.error.take(),
        };
        drop(state);
        if wake {
            self.ready.notify_one();
        }
        Ok(updates)
    }

    pub(super) fn commit(&self, desktop: &mut Framebuffer) -> RfbResult<()> {
        let Some(mut frame) = desktop.finish()? else {
            return Ok(());
        };
        let mut state = self.presentation.lock().unwrap();
        let previous = state.updates.frame.take();
        if let Some(last) = &previous
            && last.size == frame.size
        {
            for &rect in &last.damage.regions {
                frame.damage.add(rect);
            }
        }
        state.updates.frame = Some(frame);
        let first = state.queued_at.is_none();
        if first {
            state.queued_at = Some(Instant::now());
        }
        let repaint = first && state.can_present();
        let active = matches!(state.subscription, Subscription::Active(_));
        let pause = active && !first && state.waiting(PRESENTATION_TIMEOUT);
        drop(state);
        drop(previous);
        if pause {
            self.ready.notify_one();
        }
        if repaint {
            (self.repaint)();
        }
        Ok(())
    }

    pub(super) fn end_continuous(&self, size: ImageSize) {
        let mut state = self.presentation.lock().unwrap();
        match state.subscription {
            Subscription::Unconfirmed => state.subscription = Subscription::Ready,
            Subscription::Draining | Subscription::Active(_) => {
                let catch_up = FrameRequest::Incremental(size);
                state.request.get_or_insert(catch_up);
                state.subscription = Subscription::Paused;
            }
            _ => return,
        }
        let repaint = state.hidden_since.is_none() && state.updates.frame.is_some();
        drop(state);
        self.ready.notify_one();
        if repaint {
            (self.repaint)();
        }
    }

    pub(super) fn clipboard(&self, text: String) {
        let previous = self.presentation.lock().unwrap().updates.text.replace(text);
        if previous.is_none() {
            (self.repaint)();
        }
    }

    pub(super) fn fail(&self, error: String) {
        let mut state = self.presentation.lock().unwrap();
        state.updates.frame = None;
        state.queued_at = None;
        state.updates.error = Some(error);
        drop(state);
        (self.repaint)();
    }

    pub(super) fn schedule(&self, request: FrameRequest) {
        let mut state = self.presentation.lock().unwrap();
        let full = matches!(state.request, Some(FrameRequest::Full(_)));
        if let FrameRequest::Incremental(size) = request
            && (full || state.subscription == Subscription::Active(size))
        {
            return;
        }
        state.request = Some(request);
        if state.hidden_since.is_none() && state.queued_at.is_none() {
            self.ready.notify_one();
        }
    }
}

impl UpdateSource for Display {
    async fn next_request(&self) -> UpdateCommand {
        loop {
            self.ready.notified().await;
            let mut state = self.presentation.lock().unwrap();
            if let Some(command) = state.next_command() {
                return command;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{Pixel, Rect};

    #[test]
    fn restart_reports_the_new_connection_once_without_stale_text() {
        let display = Display::new(Arc::new(|| {}));
        display.clipboard(String::from("old"));
        let next = display.restart();
        let updates = next.take().ok().unwrap();
        assert!(updates.reconnected);
        assert!(updates.text.is_none());
        assert!(!next.take().ok().unwrap().reconnected);
    }

    #[test]
    fn coalescing_keeps_unseen_damage_and_releases_consumed_damage() {
        let size = ImageSize::new(64, 1).unwrap();
        let cell = ImageSize::new(1, 1).unwrap();
        let display = Display::new(Arc::new(|| {}));
        let mut desktop = Framebuffer::new(size);
        desktop.fill(size.into(), Pixel([0; 4])).unwrap();
        display.commit(&mut desktop).unwrap();
        let initial = display.take().ok().unwrap().frame.unwrap();
        for x in [1, 61] {
            let rect = Rect::within([x, 0], cell, size).unwrap();
            desktop.fill(rect, Pixel([255; 4])).unwrap();
            display.commit(&mut desktop).unwrap();
        }
        let visible = display.take().ok().unwrap().frame.unwrap();
        assert_eq!(visible.damage.regions.len(), 2);
        for x in [1, 61] {
            assert_eq!(initial.pixels[x], Pixel([0; 4]));
            assert_eq!(visible.pixels[x], Pixel([255; 4]));
        }
        let next = display.take().ok().unwrap().frame.unwrap();
        assert!(next.damage.regions.is_empty());
    }
}
