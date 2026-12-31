use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

use super::datagram::Position;

pub(super) enum Route {
    Ordered(Duration),
    Replay(Duration),
    Media { receive: Duration, queue: Duration },
}

#[derive(Clone)]
pub(super) struct Stages {
    path: &'static str,
    position: Position,
    receive: Duration,
    queue: Duration,
    decode: Duration,
    finish: Duration,
    display: Presentation,
}

impl Route {
    pub(super) fn complete(self, pos: Position, start: Instant, end: Instant) -> Stages {
        let work = end - start;
        let tcp = |name, wait| (name, wait, Duration::ZERO, work.saturating_sub(wait));
        let (path, receive, queue, decode) = match self {
            Self::Ordered(wait) => tcp("Ordered", wait),
            Self::Replay(wait) => tcp("Replay", wait),
            Self::Media { receive, queue } => ("Media", receive, queue, work),
        };
        Stages {
            path,
            position: pos,
            receive,
            queue,
            decode,
            finish: end.elapsed(),
            display: Presentation::Buffered,
        }
    }
}

#[derive(Clone)]
enum Presentation {
    Buffered,
    Queued(Instant),
    Coalesced,
    Taken(Duration),
}

impl fmt::Debug for Stages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Position { epoch, decoded } = self.position;
        write!(f, "{} epoch={epoch} seq={decoded}", self.path)?;
        write!(f, " receive={:?} queue={:?}", self.receive, self.queue)?;
        write!(f, " decode={:?} finish={:?}", self.decode, self.finish)?;
        match self.display {
            Presentation::Buffered => f.write_str(" buffered"),
            Presentation::Queued(at) => write!(f, " waiting={:?}", at.elapsed()),
            Presentation::Coalesced => f.write_str(" coalesced"),
            Presentation::Taken(delay) => write!(f, " display={delay:?}"),
        }
    }
}

#[derive(Default)]
pub(super) struct Timeline {
    recent: VecDeque<Stages>,
    last_report: Option<Instant>,
}

impl Timeline {
    pub(super) fn record(&mut self, mut frame: Stages, at: Option<Instant>) -> Duration {
        let elapsed = frame.receive + frame.queue + frame.decode + frame.finish;
        if let Some(at) = at {
            if let Some((previous, _)) = self.pending() {
                *previous = Presentation::Coalesced;
            }
            frame.display = Presentation::Queued(at);
        }
        if self.recent.len() == 8 {
            self.recent.pop_front();
        }
        self.recent.push_back(frame);
        elapsed
    }

    fn pending(&mut self) -> Option<(&mut Presentation, Instant)> {
        let mut recent = self.recent.iter_mut().rev();
        let visible = recent.find(|s| !matches!(s.display, Presentation::Buffered))?;
        let Presentation::Queued(at) = visible.display else {
            return None;
        };
        Some((&mut visible.display, at))
    }

    pub(super) fn present(&mut self) {
        if let Some((display, at)) = self.pending() {
            *display = Presentation::Taken(at.elapsed());
        }
    }

    pub(super) fn snapshot(&mut self) -> Option<impl fmt::Debug + use<>> {
        let recent = self
            .last_report
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
        if recent || self.recent.is_empty() {
            return None;
        }
        self.last_report = Some(Instant::now());
        Some(self.recent.clone())
    }
}
