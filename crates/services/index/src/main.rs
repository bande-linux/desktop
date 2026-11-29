use std::process::ExitCode;

use bande_content::Importer;

const IMPORT_FLAG: &str = "--import";

fn main() -> ExitCode {
    let words: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = bande_content::serve_worker(&words) {
        return code;
    }
    let mut arguments = words.into_iter();
    if arguments.next().as_deref() == Some(IMPORT_FLAG) {
        return match arguments.next().as_deref().and_then(Importer::from_keyword) {
            Some(importer) => bande_indexer::import_stdin(importer),
            None => ExitCode::FAILURE,
        };
    }
    bande_log::init("bande-indexer");
    match bande_indexer::serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}
