use std::process::ExitCode;

fn main() -> ExitCode {
    bande_log::init("bande-files-intents");
    bande_intents::run(bande_files_intents::owner())
}
