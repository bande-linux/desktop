use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = bande_content::serve_worker(&arguments) {
        return code;
    }
    bande_log::init("bande-files-intents");
    bande_intents::run(bande_files_intents::owner())
}
