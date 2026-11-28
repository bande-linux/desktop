mod broker;
mod server;
mod tools;

use std::process::ExitCode;

use bande_l10n::tr;

const USAGE: &str = "bande-mcp --agent <name> [--remote]";

fn main() -> ExitCode {
    bande_log::init("bande-mcp");
    let words: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    match broker::Broker::from_words(&words) {
        Some(broker) => server::serve(broker),
        None => {
            tracing::error!("{}", tr!("Usage: {usage}", usage = USAGE));
            ExitCode::from(2)
        }
    }
}
