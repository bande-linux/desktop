#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use bande_printers::{Capabilities, JobInfo, Kind, PrinterInfo};
use bande_test_intents::Owned;

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-system-intents");
const PRINTER: &str = "ipp://office.local:631/ipp/print";

#[derive(Clone, Default)]
struct Spool(Arc<Mutex<Vec<JobInfo>>>);

#[zbus::interface(name = "org.bande.Print")]
impl Spool {
    fn printers(&self) -> Vec<PrinterInfo> {
        vec![PrinterInfo {
            id: PRINTER.to_owned(),
            name: "Office Laser".to_owned(),
            model: String::new(),
            location: String::new(),
            kind: Kind::Direct,
            default: true,
            reachable: true,
        }]
    }

    fn capabilities(&self, _printer: String) -> Capabilities {
        Capabilities::default()
    }

    fn jobs(&self) -> Vec<JobInfo> {
        self.0.lock().unwrap().clone()
    }

    fn cancel(&self, job: u32) {
        self.0.lock().unwrap().retain(|kept| kept.id != job);
    }
}

#[test]
fn a_print_job_is_found_by_its_printer_and_cancelled() {
    // SAFETY: this binary's only test sets this before it starts a thread or a program that reads
    // the environment.
    unsafe { std::env::set_var("CUPS_SERVER", "/nonexistent/cups.sock") };
    let owned = Owned::start(PROGRAM);
    let spool = Spool::default();
    spool.0.lock().unwrap().push(JobInfo {
        id: 7,
        title: "Report.pdf".to_owned(),
        printer: PRINTER.to_owned(),
        state: "printing".to_owned(),
        message: String::new(),
    });
    let service = owned.connect();
    service
        .object_server()
        .at("/org/bande/Print", spool.clone())
        .unwrap();
    service.request_name("org.bande.Print").unwrap();
    let run = |words: &[&str]| {
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words).unwrap()
    };
    let printers = run(&["print", "find-printer", "--text", "office"]);
    assert!(
        printers.contains("Office Laser") && printers.contains("printing"),
        "{printers}"
    );
    let client = owned.client();
    let find = |name: &str, intent: &str, words: &[&str]| {
        let arguments = owned.arguments(intent, words);
        client
            .find(owned.name(), intent, &arguments, "", 1)
            .unwrap()
            .things
            .iter()
            .map(|thing| String::try_from(thing[name].clone()).unwrap())
            .collect::<Vec<_>>()
    };
    let printer = find("reference", "print.find_printer", &["office"]).remove(0);
    let jobs = find("reference", "print.find_job", &[&printer]);
    assert_eq!(jobs.len(), 1);
    run(&["print", "cancel-job", &jobs[0]]);
    assert!(spool.0.lock().unwrap().is_empty(), "the job is cancelled");
}
