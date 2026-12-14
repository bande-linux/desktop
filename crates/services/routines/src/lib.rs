//! `bande-routines`: the person's fixed plans, run at their times, by their keys and from their
//! tiles.

pub mod fire;
pub mod intents;
pub mod keys;
pub mod served;
pub mod store;

use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

use zbus::blocking::Connection;

use bande_intents::{Effect, Owner};

pub const BUS: &str = "org.bande.Routines";
const PROGRAM: &str = "/usr/bin/bande-routines";

static OPENED: OnceLock<Arc<store::Kept>> = OnceLock::new();

/// The routines as the catalogue lists them.
pub fn owner() -> Owner {
    Owner::new(BUS, PROGRAM)
        .with(served::Routines::domain())
        .event("routines.changed", "routines.routine", &[Effect::Read])
}

/// The kept routines, opened once by the service; the domain reads what is kept.
pub(crate) fn opened() -> Result<Arc<store::Kept>, bande_intents::Refusal> {
    OPENED.get().cloned().ok_or_else(|| {
        bande_intents::Refusal::failed(bande_l10n::tr!("The routines are not open yet"))
    })
}

/// Keeps the person's routines, serves their intents, and stays while any is kept.
pub fn run() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if let [flag, folder] = &arguments[..]
        && flag == bande_intents::WRITE_INTENTS
    {
        return match owner().write_manifest(std::path::Path::new(folder)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                tracing::error!("cannot write the manifest: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let served = bande_bus::session().and_then(open);
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn open(connection: Connection) -> Result<(), zbus::Error> {
    let folder = bande_xdg::data_home()
        .map(|data| data.join("bande").join("routines"))
        .ok_or_else(|| zbus::Error::Failure("neither XDG_DATA_HOME nor HOME is set".into()))?;
    std::fs::create_dir_all(&folder).map_err(zbus::Error::from)?;
    let (telling, told) = std::sync::mpsc::channel();
    let fired = connection.clone();
    let kept = store::Kept::open(&folder, telling, move |kept, token, when| {
        fire::arrives(kept, &fired, token, when)
    })
    .map_err(|refusal| zbus::Error::Failure(refusal.message))?;
    keys::follow(&connection, &kept, told);
    OPENED
        .set(kept)
        .map_err(|_| zbus::Error::Failure("the routines are already kept".into()))?;
    let name = owner().bus();
    owner().serve(&connection)?;
    connection.request_name(name)?;
    bande_bus::serve_until_closed(&connection);
    Ok(())
}
