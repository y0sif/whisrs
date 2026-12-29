//! The Fcitx5 addon owns the popup and checks the focus generation on
//! every update. A zero generation means there is no safe destination.
//! Losing the service invalidates every lease, even if its replacement
//! happens to issue the same generation.

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio::time::timeout;
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::{Connection, Message, Proxy};

use super::{popup_line, Request, State, BUS_TIMEOUT};

const CLIENT: &str = "org.whisrs.Drafts";
const SERVICE: &str = "org.fcitx.Fcitx5";
const PATH: &str = "/whisrs";
const INTERFACE: &str = "org.fcitx.Fcitx.Whisrs1";

pub(super) async fn serve(
    requests: &mut mpsc::UnboundedReceiver<Request>,
    state: &Mutex<State>,
) -> Result<()> {
    let bus = timeout(BUS_TIMEOUT, Connection::session()).await??;
    run(&bus, requests, state).await
}

async fn run(
    bus: &Connection,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    state: &Mutex<State>,
) -> Result<()> {
    let (addon, mut owners, mut changes) = timeout(BUS_TIMEOUT, async {
        let dbus = DBusProxy::new(bus).await?;
        // Subscribe before resolving the owner. Calling only its unique
        // name avoids activating Fcitx5 and pins the signal sender too.
        let owners = dbus
            .receive_name_owner_changed_with_args(&[(0, SERVICE)])
            .await?;
        let owner = dbus.get_name_owner(SERVICE.try_into()?).await?;
        let name = dbus
            .request_name(CLIENT.try_into()?, RequestNameFlags::DoNotQueue.into())
            .await?;
        ensure!(
            name == RequestNameReply::PrimaryOwner,
            "drafts already running"
        );
        let addon = Proxy::new(bus, owner, PATH, INTERFACE).await?;
        let changes = addon.receive_signal("FocusChanged").await?;
        Ok::<_, anyhow::Error>((addon, owners, changes))
    })
    .await??;
    let mut snapshot = timeout(BUS_TIMEOUT, watch(&addon)).await??;
    let mut generation: u64 = reply(&addon, &snapshot)?.deserialize()?;
    let mut visible = None;
    state.lock().unwrap().invalidate(generation != 0);
    loop {
        tokio::select! {
            biased;
            _ = owners.next() => bail!("Fcitx5 owner changed"),
            msg = changes.next() => {
                let msg = msg.context("Fcitx5 disconnected")?;
                // A change queued before Watch replied is already accounted for.
                if msg.recv_position() > snapshot.recv_position() {
                    generation = msg.body().deserialize()?;
                    visible = None;
                    state.lock().unwrap().invalidate(generation != 0);
                }
            }
            req = requests.recv() => {
                let Some(req) = req else { return Ok(()) };
                if generation == 0 || !req.valid(state, visible) {
                    continue;
                }
                let text = if req.commit { req.text } else { popup_line(&req.text) };
                visible = (!req.commit && !text.is_empty()).then_some(req.id);
                let body = (generation, text, req.commit);
                let response = timeout(BUS_TIMEOUT, addon.call_method("Update", &body)).await??;
                if !reply(&addon, &response)?.deserialize::<bool>()? {
                    // The addon observed a focus change first. Fail this
                    // request and refresh the field without replaying text.
                    state.lock().unwrap().invalidate(false);
                    drop(req.done);
                    snapshot = timeout(BUS_TIMEOUT, watch(&addon)).await??;
                    generation = reply(&addon, &snapshot)?.deserialize()?;
                    visible = None;
                    state.lock().unwrap().invalidate(generation != 0);
                } else if let Some(done) = req.done {
                    let _ = done.send(());
                }
            }
        }
    }
}

// The addon's owner watcher may still be processing our name
// acquisition. Retry the read on this connection, never an update.
async fn watch(addon: &Proxy<'_>) -> zbus::Result<Message> {
    match addon.call_method("Watch", &()).await {
        Err(zbus::Error::MethodError(name, ..))
            if name.as_str() == "org.freedesktop.DBus.Error.AccessDenied" =>
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
            addon.call_method("Watch", &()).await
        }
        result => result,
    }
}

fn reply(addon: &Proxy<'_>, message: &Message) -> Result<zbus::message::Body> {
    ensure!(
        message.header().sender().map(|name| name.as_str()) == Some(addon.destination().as_str()),
        "unexpected Fcitx5 reply sender"
    );
    Ok(message.body())
}

#[tokio::test]
async fn updates_belong_to_the_watched_field_and_session() -> Result<()> {
    use std::process::Stdio;

    use tokio::io::{AsyncBufReadExt, BufReader};
    use zbus::connection::Builder;

    struct Addon(mpsc::UnboundedSender<(u64, String, bool)>);

    #[zbus::interface(name = "org.fcitx.Fcitx.Whisrs1")]
    impl Addon {
        fn watch(&self) -> u64 {
            42
        }

        fn update(&self, generation: u64, text: String, commit: bool) -> bool {
            self.0.send((generation, text, commit)).unwrap();
            generation == 42
        }
    }

    // Never take a name on the desktop session bus.
    let mut daemon = match tokio::process::Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    let mut address = String::new();
    BufReader::new(daemon.stdout.take().unwrap())
        .read_line(&mut address)
        .await?;
    let (tx, mut updates) = mpsc::unbounded_channel();
    let addon = Builder::address(address.trim())?
        .name("org.fcitx.Fcitx5")?
        .serve_at("/whisrs", Addon(tx))?
        .build()
        .await?;
    let client = Builder::address(address.trim())?.build().await?;
    let (engine, mut requests) = super::Engine::channel();
    let exercise = async {
        let begin = || async {
            loop {
                if let Some(session) = engine.begin() {
                    return session;
                }
                tokio::task::yield_now().await;
            }
        };
        let mut first = begin().await;
        let owner = DBusProxy::new(&addon)
            .await?
            .get_name_owner("org.whisrs.Drafts".try_into()?)
            .await?;
        assert_eq!(&*owner, client.unique_name().unwrap());
        first.draft("new\nwords").await?;
        engine.cancel();
        let mut second = begin().await;
        second.draft("next").await?;
        drop(first);
        second.commit("final\nwords").await?;
        addon
            .emit_signal(
                Some(owner.as_str()),
                "/whisrs",
                "org.fcitx.Fcitx.Whisrs1",
                "FocusChanged",
                &43u64,
            )
            .await?;
        while second.is_valid() {
            tokio::task::yield_now().await;
        }
        assert!(second.commit("late").await.is_err());
        let mut stale = begin().await;
        assert!(stale.commit("rejected").await.is_err());
        assert!(!stale.is_valid());
        begin().await.commit("fresh").await?;
        for (id, text, commit) in [
            (42, "new words", false),
            (42, "", false),
            (42, "next", false),
            (42, "final\nwords", true),
            (43, "rejected", true),
            (42, "fresh", true),
        ] {
            assert_eq!(updates.try_recv()?, (id, text.to_owned(), commit), "{text}");
        }
        addon.release_name("org.fcitx.Fcitx5").await?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, observed) = timeout(Duration::from_secs(5), async {
        tokio::join!(run(&client, &mut requests, &engine.state), exercise)
    })
    .await?;
    observed?;
    assert!(result.is_err(), "must disconnect on owner loss");
    Ok(())
}
