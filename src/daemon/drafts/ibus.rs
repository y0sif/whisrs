//! IBus input source for dictation. Ordinary keys pass through.
//! Drafts stay in the IBus panel. Starting a preedit can delete a selection
//! in GTK before the user has a chance to cancel.
//! CommitText is a signal without a receipt.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{ensure, Context, Result};
use futures_util::TryStreamExt;
use tokio::sync::mpsc;
use tokio::time::timeout;
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::zvariant::{ObjectPath, Value};
use zbus::{Connection, Message, MessageStream};

use super::{popup_line, Request, State, BUS_TIMEOUT};

const NAME: &str = "org.freedesktop.IBus.Whisrs";
const ENGINE: &str = "org.freedesktop.IBus.Engine";
const FACTORY: &str = "/org/freedesktop/IBus/Factory";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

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

pub(super) async fn serve(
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
        if !req.valid(self.state, self.visible) {
            return Ok(());
        }
        if req.commit || req.text.is_empty() {
            self.clear().await?;
            if !req.valid(self.state, self.visible) {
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
        if let Some(done) = req.done {
            let _ = done.send(());
        }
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
    let line = popup_line(draft);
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
        let (engine, mut events) = super::test_engine();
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
