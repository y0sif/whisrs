//! Each dictation leases one focused field. Cancellation revokes the lease
//! synchronously, before another session can begin. The selected input
//! method handles focus changes and output in order. Never retry a commit
//! with uncertain delivery.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use tokio::sync::{mpsc, oneshot};
use tracing::debug;
use whisrs::config::DraftProvider;

mod fcitx5;
mod ibus;

const BUS_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub(crate) struct Engine {
    tx: mpsc::UnboundedSender<Request>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    ready: bool,
    next: u64,
    active: Option<u64>,
}

pub(crate) struct Session {
    engine: Engine,
    id: u64,
}

struct Request {
    id: u64,
    text: String,
    commit: bool,
    done: Option<oneshot::Sender<()>>,
}

impl Engine {
    fn channel() -> (Self, mpsc::UnboundedReceiver<Request>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                tx,
                state: Arc::default(),
            },
            rx,
        )
    }

    pub(crate) fn start(provider: DraftProvider) -> Self {
        let (engine, mut rx) = Self::channel();
        let shared = Arc::clone(&engine.state);
        tokio::spawn(async move {
            while !rx.is_closed() {
                let result = match provider {
                    DraftProvider::Off => return,
                    DraftProvider::Ibus => ibus::serve(&mut rx, &shared).await,
                    DraftProvider::Fcitx5 => fcitx5::serve(&mut rx, &shared).await,
                };
                if let Err(error) = result {
                    debug!(?provider, %error, "dictation drafts unavailable");
                }
                shared.lock().unwrap().invalidate(false);
                while rx.try_recv().is_ok() {}
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        engine
    }

    pub(crate) fn begin(&self) -> Option<Session> {
        let mut state = self.state.lock().unwrap();
        if self.tx.is_closed() || !state.ready || state.active.is_some() {
            return None;
        }
        state.next += 1;
        state.active = Some(state.next);
        Some(Session {
            engine: self.clone(),
            id: state.next,
        })
    }

    pub(crate) fn cancel(&self) {
        self.revoke(None);
    }

    fn revoke(&self, owner: Option<u64>) {
        let mut state = self.state.lock().unwrap();
        if let Some(id) = state
            .active
            .filter(|id| owner.is_none_or(|owner| owner == *id))
        {
            state.active = None;
            // A new session cannot enqueue a draft ahead of this clear.
            let _ = self.tx.send(Request {
                id,
                text: String::new(),
                commit: false,
                done: None,
            });
        }
    }
}

impl State {
    fn invalidate(&mut self, ready: bool) {
        self.ready = ready;
        self.active = None;
    }
}

impl Session {
    pub(crate) fn is_valid(&self) -> bool {
        !self.engine.tx.is_closed() && self.engine.state.lock().unwrap().active == Some(self.id)
    }

    pub(crate) async fn draft(&mut self, text: &str) -> Result<()> {
        self.send(text, false).await
    }

    pub(crate) async fn clear(&mut self) -> Result<()> {
        self.draft("").await
    }

    pub(crate) async fn commit(&mut self, text: &str) -> Result<()> {
        self.send(text, true).await
    }

    async fn send(&self, text: &str, commit: bool) -> Result<()> {
        let (done, receipt) = oneshot::channel();
        {
            let state = self.engine.state.lock().unwrap();
            ensure!(state.active == Some(self.id), "input context changed");
            self.engine
                .tx
                .send(Request {
                    id: self.id,
                    text: text.to_owned(),
                    commit,
                    done: Some(done),
                })
                .ok()
                .context("draft provider unavailable")?;
        }
        receipt.await.context("input context lost")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.engine.revoke(Some(self.id));
    }
}

impl Request {
    // Only a detached clear may outlive the lease. It belongs to the popup
    // the old session left on screen, never to a later session.
    fn valid(&self, state: &Mutex<State>, visible: Option<u64>) -> bool {
        match &self.done {
            Some(done) => !done.is_closed() && state.lock().unwrap().active == Some(self.id),
            None => visible == Some(self.id),
        }
    }
}

fn popup_line(draft: &str) -> String {
    const LIMIT: usize = 60;
    let mut line = draft.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > LIMIT {
        // Reserve one character for the ellipsis. Prefer whole words, but
        // keep the tail even in languages without spaces.
        let start = line.char_indices().rev().nth(LIMIT - 2).unwrap().0;
        let tail = &line[start..];
        let words = if line[..start].ends_with(' ') {
            tail
        } else {
            tail.split_once(' ').map_or(tail, |(_, rest)| rest)
        };
        line = format!("…{words}");
    }
    line
}

#[cfg(test)]
pub(crate) fn test_engine() -> (Engine, mpsc::UnboundedReceiver<(bool, String)>) {
    let (engine, mut rx) = Engine::channel();
    engine.state.lock().unwrap().ready = true;
    let (tx, events) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(req) = rx.recv().await {
            let _ = tx.send((req.commit, req.text));
            if let Some(done) = req.done {
                let _ = done.send(());
            }
        }
    });
    (engine, events)
}
