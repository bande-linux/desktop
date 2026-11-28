use std::path::{Path, PathBuf};

use bande_l10n::tr;
use bande_notify::Urgency;
use bande_notify::client::{self, Request};
use futures_lite::StreamExt;
use zbus::Connection;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;

use crate::service::BUS_NAME;

async fn owner_program(bus: &DBusProxy<'_>) -> zbus::Result<PathBuf> {
    let name = BusName::try_from(BUS_NAME)?;
    let pid = bus.get_connection_unix_process_id(name).await?;
    Ok(std::fs::read_link(format!("/proc/{pid}/exe"))?)
}

fn program_name(program: &Path) -> String {
    program
        .file_name()
        .unwrap_or(program.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn tell(connection: &Connection, program: &str) {
    let connection = zbus::blocking::Connection::from(connection.clone());
    let program = program.to_owned();
    let posted = std::thread::Builder::new()
        .name("bande-secrets notice".to_owned())
        .spawn(move || {
            let posted = client::notify(
                &connection,
                &Request {
                    app_name: &tr!("Keyring"),
                    replaces_id: 0,
                    app_icon: "dialog-password-symbolic",
                    summary: &tr!("Another Program Keeps Your Passwords"),
                    body: &tr!(
                        "{program} is answering apps in place of your keyring, so the passwords they save go there until it quits. Sign out and sign in again to use your keyring.",
                        program = program
                    ),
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
        Ok(program) => (program.display().to_string(), program_name(&program)),
        Err(error) => {
            tracing::warn!("cannot tell which program owns {BUS_NAME}: {error}");
            (
                owner.map_or_else(|error| error.to_string(), |owner| owner.to_string()),
                tr!("Another program"),
            )
        }
    };
    tracing::warn!(
        "{program} owns {BUS_NAME} and does not let it go, so apps keep their secrets there; the keyring waits in the bus queue until it quits"
    );
    tell(connection, &shown);
    if acquired.next().await.is_none() {
        return Err(zbus::Error::Failure(format!(
            "the bus stopped before {BUS_NAME} was free"
        )));
    }
    tracing::info!("{BUS_NAME} is the keyring's now that {program} left it");
    Ok(())
}
