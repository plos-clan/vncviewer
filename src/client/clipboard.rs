use std::mem;
use std::sync::{Arc, Mutex, mpsc};

use arboard::Clipboard;
use egui::Context;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

#[derive(Default)]
struct Transfer {
    write: Option<Arc<String>>,
    read: Option<oneshot::Sender<String>>,
}

pub(super) struct ClipboardSync {
    pending: Arc<Mutex<Transfer>>,
    wake: mpsc::SyncSender<()>,
    local: Option<oneshot::Receiver<String>>,
    shared: Option<Arc<String>>,
}

impl ClipboardSync {
    pub fn new(ctx: Context) -> Self {
        let pending = Arc::<Mutex<Transfer>>::default();
        let jobs = Arc::downgrade(&pending);
        let (wake, requests) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let Ok(mut clipboard) = Clipboard::new().inspect_err(|error| {
                tracing::warn!(%error, "Clipboard unavailable");
            }) else {
                return;
            };
            for () in requests {
                let Some(jobs) = jobs.upgrade() else { break };
                let job = mem::take(&mut *jobs.lock().unwrap());
                job.run(&mut clipboard, &ctx);
            }
        });
        Self {
            pending,
            wake,
            local: None,
            shared: None,
        }
    }

    pub fn focus(&mut self, focused: bool) {
        self.local = focused.then(|| {
            let (send, receive) = oneshot::channel();
            self.pending.lock().unwrap().read = Some(send);
            let _ = self.wake.try_send(());
            receive
        });
    }

    pub fn receive(&mut self, text: String) {
        self.local = None;
        let text = Arc::new(text);
        self.pending.lock().unwrap().write = Some(text.clone());
        self.shared = Some(text);
        let _ = self.wake.try_send(());
    }

    pub fn local_change(&mut self) -> Option<Arc<String>> {
        let result = self.local.as_mut()?.try_recv();
        if matches!(result, Err(TryRecvError::Empty)) {
            return None;
        }
        self.local = None;
        let text = result.ok()?;
        if self.shared.as_deref() == Some(&text) {
            return None;
        }
        let text = Arc::new(text);
        self.shared = Some(text.clone());
        Some(text)
    }
}

impl Transfer {
    fn run(self, clipboard: &mut Clipboard, ctx: &Context) {
        if let Some(text) = self.write
            && let Err(error) = clipboard.set_text(text.as_str())
        {
            tracing::error!("Clipboard write failed: {error}");
        }
        let Some(reply) = self.read.filter(|reply| !reply.is_closed()) else {
            return;
        };
        let text = match clipboard.get_text() {
            Ok(text) => text,
            Err(arboard::Error::ContentNotAvailable) => return,
            Err(error) => {
                tracing::error!("Clipboard read failed: {error}");
                return;
            }
        };
        if reply.send(text).is_ok() {
            ctx.request_repaint();
        }
    }
}
