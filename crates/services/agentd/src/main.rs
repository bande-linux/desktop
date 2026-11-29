use std::process::ExitCode;

fn main() -> ExitCode {
    bande_log::init("bande-agentd");
    bande_agentd::run()
}
