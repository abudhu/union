//! The ordinary host's end of the optional elevated input helper. Control
//! thread only. Every authority check stays in the host: a record comes here
//! only where the host would otherwise insert it itself. While no helper is
//! connected, control continues without elevated windows, as before.
use crate::{prompt, report::ElevatedReport};
use std::{
    fs::File,
    io::{Read, Write},
    sync::mpsc::{Receiver, TryRecvError, channel},
    time::{Duration, Instant},
};
use union_host_windows::elevated::{PIPE, Request};

const RETRY: Duration = Duration::from_secs(1);
const JOIN: Duration = Duration::from_secs(5);

enum Link {
    Idle(Option<Instant>),
    Joining(Receiver<Result<File, String>>, Instant),
    Ready(File),
}

pub(super) struct Elevated {
    link: Link,
    report: ElevatedReport,
}

impl Elevated {
    pub(super) fn new() -> Self {
        Self {
            link: Link::Idle(None),
            report: ElevatedReport::default(),
        }
    }

    pub(super) fn report(&self) -> ElevatedReport {
        self.report.clone()
    }

    pub(super) fn connected(&self) -> bool {
        matches!(self.link, Link::Ready(_))
    }

    /// Never blocks. The helper needs a moment to start, so another thread
    /// waits for it. An abandoned join drops its result, which ends the helper.
    pub(super) fn poll(&mut self) {
        let now = Instant::now();
        let failed = match &self.link {
            Link::Ready(_) => return,
            Link::Idle(Some(retry)) if now < *retry => return,
            Link::Idle(_) => {
                let (send, joined) = channel();
                std::thread::spawn(move || {
                    let _ = send.send(prompt::connect(PIPE).and_then(|mut pipe| {
                        prompt::reply(&mut pipe)?;
                        Ok(pipe)
                    }));
                });
                self.link = Link::Joining(joined, now);
                return;
            }
            Link::Joining(joined, since) => match joined.try_recv() {
                Ok(Ok(pipe)) => {
                    self.link = Link::Ready(pipe);
                    self.report.connections += 1;
                    return;
                }
                Ok(Err(error)) => error,
                Err(TryRecvError::Empty) if now.duration_since(*since) < JOIN => return,
                Err(_) => "helper did not start".into(),
            },
        };
        self.fail(failed);
    }

    fn fail(&mut self, error: String) {
        self.report.error = Some(error);
        self.link = Link::Idle(Some(Instant::now() + RETRY));
    }

    /// None when the helper is gone. The request may still have taken effect,
    /// so the caller must not repeat it.
    pub(super) fn ask(&mut self, request: Request) -> Option<bool> {
        let Link::Ready(pipe) = &mut self.link else {
            return None;
        };
        let mut answer = [0];
        match pipe
            .write_all(&request.encode())
            .and_then(|()| pipe.read_exact(&mut answer))
        {
            Ok(()) => {
                let yes = answer == [1];
                if yes && matches!(request, Request::Insert(_)) {
                    self.report.inserted += 1;
                }
                Some(yes)
            }
            Err(error) => {
                self.fail(format!("elevated input helper: {error}"));
                None
            }
        }
    }
}
