use std::process::ExitCode;

use bande_l10n::tr;

fn main() -> ExitCode {
    let words: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["inside", listen, command] => bande_agent_run::inside(listen, command),
        ["run", agent] => {
            bande_log::init("bande-agent");
            bande_agent_run::run(agent)
        }
        _ => {
            eprintln!("{}", tr!("Usage: bande-agent run <name>"));
            ExitCode::from(2)
        }
    }
}
