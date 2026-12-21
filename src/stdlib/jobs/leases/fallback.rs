//! A shared worker may borrow one renewal socket while a producer holds the
//! original or a command-limited queue replaces it. The keeper keeps probing
//! the shared path without blocking on the helper.
use super::*;
use std::sync::{mpsc, Weak};

// Bound optional helpers even across worker churn and stalled system DNS.
static HELPERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);

#[derive(Default)]
pub(super) struct Fallback {
    attempted: bool,
    helper: Option<std::thread::JoinHandle<()>>,
    lane: Option<Lane>,
}

struct Lane {
    window: Weak<Window>,
    // Only the keeper owns this reference. On shared recovery, invalidate
    // work already in setup or prefetch as well as disconnecting the channel.
    _live: Arc<()>,
    request: mpsc::Sender<()>,
    reply: mpsc::Receiver<bool>,
    sent: Option<Instant>,
}

impl Drop for Fallback {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Fallback {
    pub(super) fn pending(&self) -> bool {
        self.lane.as_ref().is_some_and(|lane| lane.sent.is_some())
    }

    pub(super) fn expired(&self) -> bool {
        self.lane
            .as_ref()
            .is_some_and(|lane| lane.window.strong_count() == 0)
    }

    pub(super) fn clear(&mut self) {
        if let Some(window) = self.lane.take().and_then(|lane| lane.window.upgrade()) {
            window.send_replace(());
        }
    }

    pub(super) fn next_assignment(&mut self) {
        self.attempted = false;
    }

    fn start(&mut self, url: &str, a: &Assignment) {
        if self.attempted || self.helper.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        self.attempted = true;
        let Ok(permit) = HELPERS.try_acquire() else {
            return;
        };
        let Some(stop) = a.window.upgrade().map(|window| window.subscribe()) else {
            return;
        };
        let (request, work) = mpsc::channel();
        let (done, reply) = mpsc::channel();
        let active = Arc::new(());
        let owner = Arc::downgrade(&active);
        let assignment = a.clone();
        let url = url.to_owned();
        let setup = WORKER_PRIVATE_STARTUP_TIMEOUT;
        #[cfg(test)]
        let setup = kv::conditional::timing::external_limit(setup);
        let wait = kv::conditional::job_socket_wait();
        let Ok(helper) = std::thread::Builder::new()
            .name("ntnt-lease-private".into())
            .spawn(move || {
                let _permit = permit;
                let live = || {
                    owner.strong_count() != 0
                        && assignment.window.strong_count() != 0
                        && !assignment.cancel.is_cancelled()
                };
                if !live() {
                    return;
                }
                let Some(mut socket) = kv::RedisKV::renewal_socket(&url, setup, wait, stop) else {
                    return;
                };
                while let Ok(()) = work.recv() {
                    let Some(owned) = kv::job_leases::renew_once(
                        &mut socket,
                        &assignment.id,
                        &assignment.token,
                        assignment.policy.duration_ms,
                        live,
                    ) else {
                        break;
                    };
                    if done.send(owned).is_err() || !owned {
                        break;
                    }
                }
            })
        else {
            return;
        };
        self.helper = Some(helper);
        self.lane = Some(Lane {
            window: a.window.clone(),
            _live: active,
            request,
            reply,
            sent: None,
        });
    }

    pub(super) fn renew(
        &mut self,
        shared: &Value,
        url: &str,
        a: &Assignment,
        sent: &mut Instant,
    ) -> Result<bool> {
        let mut missed = false;
        let result =
            kv::job_leases::renew_or_busy(shared, &a.id, &a.token, a.policy.duration_ms, |busy| {
                missed = true;
                if a.window.strong_count() == 0 || a.cancel.is_cancelled() {
                    return Err(busy);
                }
                if self.lane.is_none() {
                    self.start(url, a);
                }
                let Some(lane) = self
                    .lane
                    .as_mut()
                    .filter(|lane| lane.window.ptr_eq(&a.window))
                else {
                    return Err(busy);
                };
                // Exactly one outstanding request. Preserve the original
                // failure and poll promptly only while a reply can still arrive.
                if lane.sent.is_none() {
                    if lane.request.send(()).is_ok() {
                        lane.sent = Some(*sent);
                    }
                    return Err(busy);
                }
                match lane.reply.try_recv() {
                    Ok(owned) => {
                        *sent = lane.sent.take().expect("renewal reply without a request");
                        Ok(owned)
                    }
                    Err(mpsc::TryRecvError::Empty) => Err(busy),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        lane.sent = None;
                        Err(busy)
                    }
                }
            });
        if !missed || matches!(result, Ok(false)) {
            self.clear();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stdlib::redis_test_server::{self as server, Event, Plan};

    #[test]
    fn late_fallback_setup_cannot_follow_an_assignment() {
        let server = server::start(vec![Plan::StallSetup, Plan::StallSetup], None);
        let url = format!("valkey://127.0.0.1:{}/7", server.port);
        let mut backup = Fallback::default();
        let active = Arc::new(Window::new(()));
        let mut assignment = Assignment {
            id: "old".into(),
            token: "old".into(),
            cancel: Arc::new(CancelToken::new()),
            policy: Policy::default(),
            window: Arc::downgrade(&active),
        };
        kv::conditional::timing::gated_io(|| backup.start(&url, &assignment));
        backup.lane.as_ref().unwrap().request.send(()).unwrap();
        let Event::Stalled {
            connection: 0,
            release: _first,
            ..
        } = server.next()
        else {
            panic!()
        };
        drop(active);
        assert!(backup.expired());
        backup.clear();
        // Neither peer will ever send a reply. The old helper must give up
        // its socket and permit without help from either the peer or a timer.
        assert!(matches!(
            server.next(),
            Event::ClosedByClient { connection: 0 }
        ));
        backup.helper.take().unwrap().join().unwrap();
        backup.next_assignment();
        let replacement = Arc::new(Window::new(()));
        assignment.window = Arc::downgrade(&replacement);
        kv::conditional::timing::gated_io(|| backup.start(&url, &assignment));
        let Event::Stalled {
            connection: 1,
            release: _second,
            ..
        } = server.next()
        else {
            panic!()
        };
        // Shared recovery can also retire setup before the invocation ends.
        backup.clear();
        assert!(matches!(
            server.next(),
            Event::ClosedByClient { connection: 1 }
        ));
        backup.helper.take().unwrap().join().unwrap();
    }
}
