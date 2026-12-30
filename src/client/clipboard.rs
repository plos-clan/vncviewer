use std::mem;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

use crate::rfb::Input;
use crate::window::{Clipboard, Wake, WakeProxy, Window};

#[derive(Default)]
struct Transfer {
    write: Option<Arc<String>>,
    read: Option<oneshot::Sender<Option<String>>>,
}

impl Transfer {
    fn run(self, clipboard: &mut Clipboard, signal: &WakeProxy) {
        if let Some(text) = self.write {
            clipboard.write(&text);
        }
        let Some(reply) = self.read.filter(|reply| !reply.is_closed()) else {
            return;
        };
        if reply.send(clipboard.read()).is_ok() {
            let _ = signal.send_event(Wake::Input);
        }
    }
}

struct Read {
    reply: oneshot::Receiver<Option<String>>,
    deadline: Option<Instant>,
}

pub(super) struct ClipboardSync {
    pending: Arc<Mutex<Transfer>>,
    wake: mpsc::SyncSender<()>,
    local: Option<Read>,
    shared: Option<Arc<String>>,
    focused: bool,
}

impl ClipboardSync {
    pub(super) fn new(window: &Window) -> Self {
        let pending = Arc::<Mutex<Transfer>>::default();
        let jobs = Arc::downgrade(&pending);
        let (wake, requests) = mpsc::sync_channel(1);
        let signal = window.proxy.clone();
        let display = window.display.clone();
        std::thread::spawn(move || {
            let Some(mut clipboard) = Clipboard::open(display) else {
                return;
            };
            for () in requests {
                let Some(jobs) = jobs.upgrade() else { break };
                let job = mem::take(&mut *jobs.lock().unwrap());
                job.run(&mut clipboard, &signal);
            }
        });
        Self {
            pending,
            wake,
            local: None,
            shared: None,
            focused: false,
        }
    }

    pub(super) fn reconnect(&mut self) {
        self.local = None;
        self.shared = None;
        *self.pending.lock().unwrap() = Transfer::default();
        self.refresh();
    }

    pub(super) fn focus(&mut self, focused: bool, input: &mut Input) {
        self.focused = focused;
        if focused {
            self.refresh();
        } else {
            self.local = None;
            input.resume(None);
        }
    }

    pub(super) fn refresh(&mut self) {
        if !self.focused {
            return;
        }
        let deadline = self.local.take().and_then(|read| read.deadline);
        let (send, reply) = oneshot::channel();
        self.pending.lock().unwrap().read = Some(send);
        if let Err(mpsc::TrySendError::Disconnected(_)) = self.wake.try_send(()) {
            self.pending.lock().unwrap().read = None;
        }
        self.local = Some(Read { reply, deadline });
    }

    pub(super) fn paste(&mut self, input: &mut Input) {
        self.refresh();
        if let Some(read) = &mut self.local
            && read.deadline.is_none()
        {
            input.defer();
            read.deadline = Some(Instant::now() + Duration::from_millis(120));
        }
    }

    pub(super) fn receive(&mut self, text: String, input: &mut Input) {
        self.local = None;
        input.resume(None);
        let text = Arc::new(text);
        self.shared = Some(text.clone());
        *self.pending.lock().unwrap() = Transfer {
            write: Some(text),
            read: None,
        };
        let _ = self.wake.try_send(());
    }

    pub(super) fn flush(&mut self, input: &mut Input) -> Option<Instant> {
        let read = self.local.as_mut()?;
        let result = read.reply.try_recv();
        let timed_out = read.deadline.is_some_and(|t| Instant::now() >= t);
        if matches!(result, Err(TryRecvError::Empty)) && !timed_out {
            return read.deadline;
        }
        self.local = None;
        let text = result
            .ok()
            .flatten()
            .filter(|s| self.shared.as_deref() != Some(s));
        let changed = text.map(Arc::new);
        if let Some(text) = &changed {
            self.shared = Some(text.clone());
        }
        input.resume(changed);
        None
    }
}
