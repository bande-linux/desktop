mod intents;
mod owner;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

use bande_intents::{Owner, WRITE_INTENTS};
use bande_notify::{BANDE_BUS_NAME, Notices, NotificationServer, do_not_disturb_path};
use zbus::blocking::Connection;

const PROGRAM: &str = "/usr/bin/bande-notify";

fn intents(notices: Arc<OnceLock<Notices>>) -> Owner {
    Owner::new(BANDE_BUS_NAME, PROGRAM).with(owner::notifications(notices))
}

fn main() -> ExitCode {
    bande_log::init("bande-notify");
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if let [flag, folder] = &arguments[..]
        && flag == WRITE_INTENTS
    {
        return match intents(Arc::default()).write_manifest(Path::new(folder)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                tracing::error!("cannot write the manifest: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let state_home = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let remembered = do_not_disturb_path(state_home.as_deref(), home.as_deref());
    let notices = Arc::new(OnceLock::new());
    let server = Connection::session().and_then(|connection| {
        let center = Connection::session()?;
        let serving = intents(Arc::clone(&notices))
            .serve(&center)
            .inspect_err(|error| tracing::warn!("cannot serve the notifications intents: {error}"))
            .ok();
        let server = match remembered {
            Some(file) => NotificationServer::start_remembering(&connection, &center, file),
            None => NotificationServer::start(&connection, &center),
        }?;
        notices.get_or_init(|| server.notices());
        Ok((connection, center, server, serving))
    });
    match server {
        Ok((connection, center, server, _serving)) => {
            if let Err(error) = server.follow_focus_schedule(&center) {
                tracing::warn!("cannot follow the Do Not Disturb schedule: {error}");
            }
            if let Err(error) = server.follow_previews() {
                tracing::warn!("cannot follow whether notifications show previews: {error}");
            }
            bande_bus::serve_until_closed(&connection);
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}
