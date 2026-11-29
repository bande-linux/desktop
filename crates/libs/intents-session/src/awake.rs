use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use bande_bus::systemd::{self, ServiceManagerProxyBlocking};
use bande_intents::Refusal;
use bande_l10n::tr;
use zbus::blocking::Connection;
use zbus::blocking::fdo::DBusProxy;

const UNIT: &str = "bande-stay-awake.service";
const NO_SUCH_UNIT: &str = "org.freedesktop.systemd1.NoSuchUnit";
const REPLACE: &str = "replace";
const SETTLES: Duration = Duration::from_secs(2);
const LOOKS_EVERY: Duration = Duration::from_millis(10);
const LONGEST: Duration = Duration::from_secs(4 * 60 * 60);
const POWER: &str = "org.freedesktop.ScreenSaver";
const POWER_PATH: &str = "/org/bande/Power";
const KEEP_AWAKE: &str = "org.bande.Power.KeepAwake";

fn main_process(connection: &Connection) -> zbus::Result<Option<u32>> {
    match systemd::main_pid(connection, UNIT) {
        Err(zbus::Error::MethodError(name, ..)) if name.as_str() == NO_SUCH_UNIT => Ok(None),
        answer => answer,
    }
}

pub fn is_awake(connection: &Connection) -> zbus::Result<bool> {
    Ok(main_process(connection)?.is_some())
}

pub fn start(connection: &Connection) -> Result<(), Refusal> {
    held_meanwhile(connection, || turn(connection, true))
}

pub fn renew(connection: &Connection) -> Result<(), Refusal> {
    held_meanwhile(connection, || {
        let before = main_process(connection)?;
        ServiceManagerProxyBlocking::new(connection)?.restart_unit(UNIT, REPLACE)?;
        settle(connection, |process| process.is_some() && process != before)
    })
}

fn held_meanwhile(
    connection: &Connection,
    work: impl FnOnce() -> zbus::Result<()>,
) -> Result<(), Refusal> {
    let cookie = hold(connection).map_err(|error| match bande_bus::is_unowned(&error) {
        true => Refusal::unavailable(tr!("Bande's power service is not installed")),
        false => error.into(),
    })?;
    let done = work();
    let released = connection.call_method(
        Some(POWER),
        POWER_PATH,
        Some(KEEP_AWAKE),
        "Release",
        &(cookie,),
    );
    if let Err(error) = released {
        tracing::warn!("cannot end the hold kept while the service started: {error}");
    }
    Ok(done?)
}

pub fn stop(connection: &Connection) -> Result<(), Refusal> {
    Ok(turn(connection, false)?)
}

fn turn(connection: &Connection, on: bool) -> zbus::Result<()> {
    let manager = ServiceManagerProxyBlocking::new(connection)?;
    match on {
        true => manager.start_unit(UNIT, REPLACE)?,
        false => manager.stop_unit(UNIT, REPLACE)?,
    };
    settle(connection, |process| process.is_some() == on)
}

fn settle(connection: &Connection, done: impl Fn(Option<u32>) -> bool) -> zbus::Result<()> {
    let until = Instant::now() + SETTLES;
    while !done(main_process(connection)?) {
        if Instant::now() > until {
            return Err(zbus::Error::Failure(tr!("The service did not answer")));
        }
        std::thread::sleep(LOOKS_EVERY);
    }
    Ok(())
}

fn hold(connection: &Connection) -> zbus::Result<u32> {
    connection
        .call_method(
            Some(POWER),
            POWER_PATH,
            Some(KEEP_AWAKE),
            "Hold",
            &("Bande", tr!("The computer was asked to stay awake")),
        )?
        .body()
        .deserialize()
}

fn keep_holding(connection: &Connection) -> zbus::Result<()> {
    let owners = DBusProxy::new(connection)?.receive_name_owner_changed_with_args(&[(0, POWER)])?;
    hold(connection)?;
    for owner in owners {
        if owner.args()?.new_owner().is_some() {
            hold(connection)?;
        }
    }
    Ok(())
}

/// Keeps the computer from sleeping by itself, for at most four hours; the screen still locks.
pub fn stay_awake() -> zbus::Result<()> {
    let connection = bande_bus::session()?;
    let (ended, end) = mpsc::channel();
    std::thread::Builder::new()
        .name("awake".to_owned())
        .spawn(move || {
            let _ = ended.send(keep_holding(&connection));
        })?;
    match end.recv_timeout(LONGEST) {
        Ok(held) => held,
        Err(RecvTimeoutError::Timeout) => Ok(()),
        Err(RecvTimeoutError::Disconnected) => {
            Err(zbus::Error::Failure("the hold ended".to_owned()))
        }
    }
}
