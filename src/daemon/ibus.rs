//! IBus input source for dictation. Ordinary keys pass through.
//! Drafts stay in the IBus panel. Starting a preedit can delete a selection
//! in GTK before the user has a chance to cancel.
//! One task handles focus changes and output in order. Each session leases
//! one focused field. Revocation is synchronous, including on cancellation.
//! CommitText is a signal without a receipt. Never replay it on failure.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use futures_util::TryStreamExt;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tracing::debug;
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::zvariant::{ObjectPath, Value};
use zbus::{Connection, Message, MessageStream};

const NAME: &str = "org.freedesktop.IBus.Whisrs";
const ENGINE: &str = "org.freedesktop.IBus.Engine";
const FACTORY: &str = "/org/freedesktop/IBus/Factory";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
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

    pub(crate) fn start() -> Self {
        let (engine, mut rx) = Self::channel();
        let shared = Arc::clone(&engine.state);
        tokio::spawn(async move {
            while !rx.is_closed() {
                if let Err(error) = serve(&mut rx, &shared).await {
                    debug!(%error, "IBus drafts unavailable");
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
            ensure!(state.active == Some(self.id), "IBus input context changed");
            self.engine
                .tx
                .send(Request {
                    id: self.id,
                    text: text.to_owned(),
                    commit,
                    done: Some(done),
                })
                .ok()
                .context("IBus unavailable")?;
        }
        receipt.await.context("IBus input context lost")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.engine.revoke(Some(self.id));
    }
}

#[derive(Default)]
struct Focus {
    enabled: bool,
    focused: bool,
    caps: u32,
    sensitive: bool,
}

impl Focus {
    fn usable(&self) -> bool {
        const PREEDIT_AND_FOCUS: u32 = 1 | 8;
        self.enabled
            && self.focused
            && !self.sensitive
            && self.caps & PREEDIT_AND_FOCUS == PREEDIT_AND_FOCUS
    }

    fn update(
        &mut self,
        interface: &str,
        member: &str,
        body: &zbus::message::Body,
        state: &Mutex<State>,
    ) -> Result<bool> {
        let before = self.usable();
        let mut reset = false;
        match (interface, member) {
            (PROPERTIES, "Set") => {
                let (_, name, value): (&str, &str, Value<'_>) = body.deserialize()?;
                if name == "ContentType" {
                    let (purpose, hints): (u32, u32) = value.try_into()?;
                    self.content_type(purpose, hints);
                }
            }
            (ENGINE, "FocusInId") => {
                let (_, client): (&str, &str) = body.deserialize()?;
                // IBus' fake desktop client reports both required capabilities.
                self.focused = !client.is_empty() && client != "fake";
                reset = true;
            }
            (ENGINE, "FocusIn" | "FocusOut" | "FocusOutId") => self.focused = false,
            (ENGINE, "Enable") => self.enabled = true,
            (ENGINE, "Disable") | ("org.freedesktop.IBus.Service", "Destroy") => {
                self.enabled = false
            }
            (ENGINE, "Reset") => reset = true,
            (ENGINE, "SetCapabilities") => self.caps = body.deserialize()?,
            _ => {}
        }
        if reset || self.usable() != before {
            state.lock().unwrap().invalidate(self.usable());
            return Ok(true);
        }
        Ok(false)
    }

    fn content_type(&mut self, purpose: u32, hints: u32) {
        const PASSWORD: u32 = 8;
        const PIN: u32 = 9;
        const PRIVATE: u32 = 1 << 11;
        const HIDDEN_TEXT: u32 = 1 << 12;
        self.sensitive = matches!(purpose, PASSWORD | PIN) || hints & (PRIVATE | HIDDEN_TEXT) != 0;
    }
}

struct Source<'a> {
    bus: Connection,
    state: &'a Mutex<State>,
    path: String,
    serial: u64,
    focus: Focus,
    visible: Option<u64>,
}

async fn serve(
    requests: &mut mpsc::UnboundedReceiver<Request>,
    state: &Mutex<State>,
) -> Result<()> {
    let bus = zbus::connection::Builder::ibus()?.build().await?;
    let mut messages = MessageStream::from(&bus);
    let name = DBusProxy::new(&bus)
        .await?
        .request_name(NAME.try_into()?, RequestNameFlags::DoNotQueue.into())
        .await?;
    ensure!(
        name == RequestNameReply::PrimaryOwner,
        "IBus engine already running"
    );
    let mut source = Source {
        bus,
        state,
        path: String::new(),
        serial: 0,
        focus: Focus::default(),
        visible: None,
    };
    loop {
        tokio::select! {
            biased;
            msg = messages.try_next() => {
                let msg = msg?.context("IBus disconnected")?;
                if msg.message_type() == zbus::message::Type::MethodCall {
                    timeout(BUS_TIMEOUT, source.handle(msg)).await??;
                }
            }
            req = requests.recv() => {
                let Some(req) = req else { return Ok(()) };
                timeout(BUS_TIMEOUT, source.deliver(req)).await??;
            }
        }
    }
}

impl Source<'_> {
    async fn deliver(&mut self, req: Request) -> Result<()> {
        let Some(done) = req.done else {
            if self.visible == Some(req.id) {
                self.clear().await?;
            }
            return Ok(());
        };
        let state = self.state;
        let valid = || !done.is_closed() && state.lock().unwrap().active == Some(req.id);
        if !valid() {
            return Ok(());
        }
        if req.commit || req.text.is_empty() {
            self.clear().await?;
            if !valid() {
                return Ok(());
            }
            if !req.text.is_empty() {
                self.bus
                    .emit_signal(
                        None::<&str>,
                        self.path.as_str(),
                        ENGINE,
                        "CommitText",
                        &text(req.text),
                    )
                    .await?;
            }
        } else {
            self.popup(&req.text).await?;
            self.visible = Some(req.id);
        }
        let _ = done.send(());
        Ok(())
    }

    async fn clear(&mut self) -> Result<()> {
        if self.visible.take().is_some() {
            self.popup("").await?;
        }
        Ok(())
    }

    async fn popup(&self, draft: &str) -> Result<()> {
        let (signal, body) = popup_signal(draft);
        self.bus
            .emit_signal(None::<&str>, self.path.as_str(), ENGINE, signal, &body)
            .await?;
        Ok(())
    }

    async fn handle(&mut self, msg: Message) -> Result<()> {
        let header = msg.header();
        // Engine calls come from ibus-daemon on its private bus.
        if header.sender().map(|s| s.as_str()) != Some("org.freedesktop.DBus") {
            return Ok(());
        }
        let target = header.path().map(|p| p.as_str()).unwrap_or("");
        let member = header.member().map(|m| m.as_str()).unwrap_or("");
        let interface = header.interface().map(|i| i.as_str()).unwrap_or("");
        if target == FACTORY
            && interface == "org.freedesktop.IBus.Factory"
            && member == "CreateEngine"
        {
            ensure!(
                msg.body().deserialize::<&str>()? == "whisrs",
                "unknown IBus engine"
            );
            self.state.lock().unwrap().invalidate(false);
            self.clear().await?;
            self.serial += 1;
            self.path = format!("/org/freedesktop/IBus/Engine/Whisrs{}", self.serial);
            self.focus = Focus::default();
            self.bus
                .reply(&header, &ObjectPath::try_from(self.path.as_str())?)
                .await?;
            return Ok(());
        }
        if target != self.path || self.path.is_empty() {
            self.bus
                .reply_error(
                    &header,
                    "org.freedesktop.DBus.Error.UnknownObject",
                    &"Unknown engine",
                )
                .await?;
            return Ok(());
        }
        let body = msg.body();
        match (interface, member) {
            (ENGINE, "ProcessKeyEvent") => {
                self.bus.reply(&header, &false).await?;
                return Ok(());
            }
            (PROPERTIES, "GetAll") => {
                let props = HashMap::from([
                    ("FocusId", Value::from(true)),
                    ("ActiveSurroundingText", Value::from(false)),
                ]);
                self.bus.reply(&header, &props).await?;
                return Ok(());
            }
            (PROPERTIES, "Get") => {
                let (_, name): (&str, &str) = body.deserialize()?;
                self.bus
                    .reply(&header, &Value::from(name == "FocusId"))
                    .await?;
                return Ok(());
            }
            _ => {
                if self.focus.update(interface, member, &body, self.state)? {
                    self.clear().await?;
                }
            }
        }
        self.bus.reply(&header, &()).await?;
        Ok(())
    }
}

fn popup_signal(draft: &str) -> (&'static str, (Value<'static>, bool)) {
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
    let visible = !line.is_empty();
    ("UpdateAuxiliaryText", (text(line), visible))
}

// IBusSerializable prefixes every object with its class and attachments.
fn text(s: String) -> Value<'static> {
    let empty = HashMap::<&str, Value<'_>>::new();
    let attrs = Value::from(("IBusAttrList", empty.clone(), Vec::<Value<'_>>::new()));
    Value::from(("IBusText", empty, s, attrs))
}

#[test]
fn drafts_use_a_single_line_panel_without_starting_preedit() {
    let limit = "語".repeat(60);
    let long = format!("新{limit}");
    for (name, draft, expected, visible) in [
        ("clear", "", String::new(), false),
        ("revision", " one\r\n two ", "one two".into(), true),
        ("fits", &limit, limit.clone(), true),
        ("no spaces", &long, format!("…{}", "語".repeat(59)), true),
        (
            "whole words",
            &format!("{long} last words"),
            "…last words".into(),
            true,
        ),
    ] {
        let (signal, (payload, show)) = popup_signal(draft);
        assert_eq!(signal, "UpdateAuxiliaryText", "{name}");
        assert_eq!(show, visible, "{name}");
        let Value::Structure(message) = payload else {
            panic!("{name}: expected IBusText")
        };
        assert_eq!(message.fields()[0], Value::from("IBusText"), "{name}");
        assert_eq!(message.fields()[2], Value::from(expected), "{name}");
    }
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

#[tokio::test]
async fn revoked_session_cannot_write_or_clear_its_successor() -> Result<()> {
    let call = |member| Message::method_call("/engine", member).unwrap();
    let content = |purpose: u32, hints: u32| {
        call("Set")
            .build(&(ENGINE, "ContentType", Value::from((purpose, hints))))
            .unwrap()
    };
    for (name, msg, ready) in [
        ("cancel", None, true),
        ("reset", Some(call("Reset").build(&())?), true),
        ("blur", Some(call("FocusOutId").build(&"/field")?), false),
        (
            "new field",
            Some(call("FocusInId").build(&("/other", "gtk"))?),
            true,
        ),
        (
            "desktop",
            Some(call("FocusInId").build(&("/dummy", "fake"))?),
            false,
        ),
        ("disable", Some(call("Disable").build(&())?), false),
        (
            "no preedit",
            Some(call("SetCapabilities").build(&8u32)?),
            false,
        ),
        ("password", Some(content(8, 0)), false),
        ("PIN", Some(content(9, 0)), false),
        ("private", Some(content(0, 1 << 11)), false),
    ] {
        let (engine, mut events) = test_engine();
        let mut old = engine.begin().expect(name);
        if let Some(msg) = msg {
            let mut focus = Focus {
                enabled: true,
                focused: true,
                caps: 41,
                sensitive: false,
            };
            let member = msg.header().member().unwrap().to_string();
            let iface = if member == "Set" { PROPERTIES } else { ENGINE };
            assert!(
                focus.update(iface, &member, &msg.body(), &engine.state)?,
                "{name}"
            );
        } else {
            engine.cancel();
            assert_eq!(events.recv().await, Some((false, String::new())), "{name}");
        }
        assert!(old.commit("late").await.is_err(), "{name}");
        assert!(old.draft("late").await.is_err(), "{name}");
        let next = engine.begin();
        assert_eq!(next.is_some(), ready, "{name}");
        drop(old);
        if let Some(mut next) = next {
            next.draft("new").await.expect(name);
            assert_eq!(events.recv().await, Some((false, "new".into())), "{name}");
        }
    }
    Ok(())
}
