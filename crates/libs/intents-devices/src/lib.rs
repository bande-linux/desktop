mod bluetooth;
mod intents;
mod printing;

use bande_intents::{Domain, Refusal, Store, Undo};
use bande_l10n::tr;
use sha2::{Digest, Sha256};
use zbus::blocking::Connection;

use crate::intents::{devices, print};

const TOKEN_BYTES: usize = 16;

/// The things of both domains, reached through BlueZ and the print service on each call.
pub struct Devices {
    connection: Connection,
}

fn token(key: &[u8]) -> String {
    Sha256::digest(key)[..TOKEN_BYTES]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn searched_only_when_prepared() -> Refusal {
    Refusal::invalid("nearby", vec![tr!("no, or a prepared search")])
}

impl Store for Devices {
    fn look(&self, reference: &str, properties: &[String]) -> Result<String, Refusal> {
        bluetooth::look(reference, properties)
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        bluetooth::recover(undo)
    }
}

/// The domains `devices` and `print`: Bluetooth devices, and the printers and print jobs of the
/// print service.
pub fn devices() -> Domain<Devices> {
    Domain::new(|connection| {
        Ok(Devices {
            connection: connection.clone(),
        })
    })
    .find::<devices::Find>()
    .perform::<devices::Find>()
    .get::<devices::Get, devices::Device>()
    .perform::<devices::Connect>()
    .perform::<devices::Disconnect>()
    .find::<print::FindPrinter>()
    .perform::<print::FindPrinter>()
    .find::<print::FindJob>()
    .get::<print::GetPrinter, print::Printer>()
    .perform::<print::Start>()
    .perform::<print::CancelJob>()
}
