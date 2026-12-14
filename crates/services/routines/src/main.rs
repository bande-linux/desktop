use std::process::ExitCode;

fn main() -> ExitCode {
    bande_log::init("bande-routines");
    bande_routines::run()
}
