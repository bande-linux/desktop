use std::path::{Path, PathBuf};
use std::sync::Arc;

use bande_l10n::tr;
use bande_notify::Urgency;
use bande_notify::client::{self, Request};
use futures_lite::StreamExt;
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::names::BusName;
use zbus::{Connection, Task};

use crate::lock;
use crate::service::{BUS_NAME, Daemon};

async fn owner_program(bus: &DBusProxy<'_>) -> zbus::Result<PathBuf> {
    let name = BusName::try_from(BUS_NAME)?;
    let pid = bus.get_connection_unix_process_id(name).await?;
    Ok(std::fs::read_link(format!("/proc/{pid}/exe"))?)
}

/// The program's own name, without the "(deleted)" the kernel adds to a program it replaced
/// while it runs.
fn program_name(program: &Path) -> String {
    let name = program
        .file_name()
        .unwrap_or(program.as_os_str())
        .to_string_lossy()
        .into_owned();
    match name.strip_suffix(" (deleted)") {
        Some(kept) => kept.to_owned(),
        None => name,
    }
}

fn tell(connection: &Connection, program: Option<String>) {
    let connection = zbus::blocking::Connection::from(connection.clone());
    let posted = std::thread::Builder::new()
        .name("bande-secrets notice".to_owned())
        .spawn(move || {
            let body = match &program {
                Some(program) => tr!(
                    "{program} is answering apps in place of your keyring, so the passwords they save go there. Quit {program} to use your keyring, or restart the computer if it comes back.",
                    program = program
                ),
                None => tr!(
                    "Another program is answering apps in place of your keyring, so the passwords they save go there. Restart the computer to use your keyring."
                ),
            };
            let posted = client::notify(
                &connection,
                &Request {
                    app_name: &tr!("Keyring"),
                    replaces_id: 0,
                    app_icon: "dialog-password-symbolic",
                    summary: &tr!("Another Program Keeps Your Passwords"),
                    body: &body,
                    actions: &[],
                    urgency: Urgency::Normal,
                    sound: None,
                    desktop_entry: None,
                },
            );
            if let Err(error) = posted {
                tracing::warn!("cannot say that another program keeps the passwords: {error}");
            }
        });
    if let Err(error) = posted {
        tracing::warn!("cannot say that another program keeps the passwords: {error}");
    }
}

/// Waits in the bus queue behind the program that owns `org.freedesktop.secrets`, telling the
/// person once, until the name is the keyring's.
pub async fn wait_for_name(connection: &Connection) -> zbus::Result<()> {
    let bus = DBusProxy::new(connection).await?;
    let mut acquired = bus
        .receive_name_acquired_with_args(&[(0, BUS_NAME)])
        .await?;
    let ours = connection.unique_name().map(|name| name.as_str());
    let owner = bus.get_name_owner(BusName::try_from(BUS_NAME)?).await;
    if owner
        .as_ref()
        .is_ok_and(|owner| Some(owner.as_str()) == ours)
    {
        return Ok(());
    }
    let (program, shown) = match owner_program(&bus).await {
        Ok(program) => (program.display().to_string(), Some(program_name(&program))),
        Err(error) => {
            tracing::warn!("cannot tell which program owns {BUS_NAME}: {error}");
            (
                owner.map_or_else(|error| error.to_string(), |owner| owner.to_string()),
                None,
            )
        }
    };
    tracing::warn!(
        "{program} owns {BUS_NAME} and does not let it go, so apps keep their secrets there; the keyring waits in the bus queue until it quits"
    );
    tell(connection, shown);
    if acquired.next().await.is_none() {
        return Err(zbus::Error::Failure(format!(
            "the bus stopped before {BUS_NAME} was free"
        )));
    }
    tracing::info!("{BUS_NAME} is the keyring's now that {program} left it");
    Ok(())
}

fn wait_in_queue(connection: &Connection, reply: RequestNameReply) -> Option<Task<()>> {
    if reply != RequestNameReply::InQueue {
        return None;
    }
    let waiting = connection.clone();
    Some(connection.executor().spawn(
        async move {
            if let Err(error) = wait_for_name(&waiting).await {
                tracing::warn!("stopped waiting for {BUS_NAME}: {error}");
            }
        },
        "bande-secrets queue",
    ))
}

/// Keeps `org.freedesktop.secrets` while the user has a Bande session: the name is let go, and
/// a login password kept for the keyring's first use forgotten, when the last one ends, also
/// when it ended before this started following them, and asked for again when one starts.
pub async fn follow_sessions(
    daemon: Arc<Daemon>,
    connection: Connection,
    system: Option<Connection>,
    reply: RequestNameReply,
) -> zbus::Result<()> {
    let mut waiting = wait_in_queue(&connection, reply);
    let Some(system) = system else {
        if let Some(waiting) = waiting {
            waiting.detach();
        }
        return Ok(());
    };
    let changes = lock::session_changes(&system)
        .await?
        .map(|change| match change {
            Ok(change) => change
                .header()
                .member()
                .is_some_and(|member| member == "SessionNew" || member == "SessionRemoved"),
            Err(error) => {
                tracing::debug!("cannot read a change of the logind sessions: {error}");
                false
            }
        });
    let mut checks = futures_lite::stream::once(true).chain(changes);
    let mut serving = true;
    while let Some(started_or_ended) = checks.next().await {
        if !started_or_ended {
            continue;
        }
        let bande = match lock::has_bande_session(&system).await {
            Ok(bande) => bande,
            Err(error) => {
                tracing::warn!("cannot tell whether a Bande session is open: {error}");
                continue;
            }
        };
        if bande == serving {
            continue;
        }
        serving = bande;
        if bande {
            tracing::info!("a Bande session started, so the keyring asks for {BUS_NAME} again");
            match connection
                .request_name_with_flags(BUS_NAME, RequestNameFlags::ReplaceExisting.into())
                .await
            {
                Ok(reply) => drop(std::mem::replace(
                    &mut waiting,
                    wait_in_queue(&connection, reply),
                )),
                Err(error) => {
                    tracing::warn!("cannot ask for {BUS_NAME} again: {error}");
                    serving = false;
                }
            }
        } else {
            tracing::info!("the last Bande session ended, so the keyring lets {BUS_NAME} go");
            drop(waiting.take());
            daemon.forget_login();
            if let Err(error) = connection.release_name(BUS_NAME).await {
                tracing::warn!("cannot let {BUS_NAME} go: {error}");
                serving = true;
            }
        }
    }
    Ok(())
}
