use std::process::ExitCode;

use bande_intents::Owner;

const BUS: &str = "org.bande.Intents.System";
const PROGRAM: &str = "/usr/libexec/bande-system-intents";
const STAY_AWAKE: &str = "--stay-awake";

fn owner() -> Owner {
    Owner::new(BUS, PROGRAM)
        .with(bande_intents_devices::devices())
        .with(bande_intents_lookup::calculator())
        .with(bande_intents_lookup::dictionary())
        .with(bande_intents_backups::backups())
        .with(bande_intents_media::media())
        .with(bande_intents_network::network())
        .with(bande_intents_session::session())
}

fn main() -> ExitCode {
    bande_log::init("bande-system-intents");
    if std::env::args().skip(1).eq([STAY_AWAKE]) {
        return match bande_intents_session::stay_awake() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                tracing::error!("cannot stay awake: {error}");
                ExitCode::FAILURE
            }
        };
    }
    bande_intents::run(owner())
}
