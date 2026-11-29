use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use bande_intents::{
    Access, Client, Describe, Done, Effect, Find, Found, Job, Limits, List, Manifests, Name,
    Perform, Plan, Reason, Ref, Refusal, Row, RowKind, Text, Wanted, Words,
};
use bande_l10n::tr;
use bande_printers::{Cups, JobInfo, JobOptions, JobState as CupsState, Kind, PrintClient};
use bande_printers::{PrinterInfo, PrinterState};

use zbus::blocking::Connection;

use crate::Devices;
use crate::intents::print::{
    self, CancelJob, FindJob, FindPrinter, JobState, KEYWORD_BYTES, LISTED, Printer, Sides, Start,
    State, TITLE_BYTES,
};

const DOMAIN: &str = "print";
const CUPS_PREFIX: &str = "cups:";
const SERVICE_JOB: &str = "b";
const QUEUED_JOB: &str = "c";
const OFFLINE: &str = "offline-report";
const PDF: &str = "application/pdf";
const SEARCH: Duration = Duration::from_secs(5);

type Keywords = List<Text<KEYWORD_BYTES>, LISTED>;

fn refusal(error: zbus::Error) -> Refusal {
    match bande_bus::is_unowned(&error) {
        true => Refusal::unavailable(tr!("The print service is not installed")),
        false => error.into(),
    }
}

fn cups_refusal(error: bande_printers::Error) -> Refusal {
    match error {
        bande_printers::Error::NotAllowed => Refusal::new(Reason::AccessDenied, error.to_string()),
        other => Refusal::failed(other.to_string()),
    }
}

fn client(owner: &Devices) -> Result<PrintClient<'static>, Refusal> {
    PrintClient::new(&owner.connection).map_err(refusal)
}

fn printer_reference(id: &str) -> Ref<Printer> {
    Ref::new(&crate::token(id.as_bytes()))
}

fn no_printer() -> Refusal {
    Refusal::not_found(tr!("That printer is not there"))
}

fn no_job() -> Refusal {
    Refusal::not_found(tr!("That print job is not there"))
}

fn listed_printer(
    client: &PrintClient<'_>,
    wanted: &Ref<Printer>,
) -> Result<Option<PrinterInfo>, Refusal> {
    Ok(client
        .printers()
        .map_err(refusal)?
        .into_iter()
        .find(|printer| printer_reference(&printer.id).as_str() == wanted.as_str()))
}

fn printer(
    client: &PrintClient<'_>,
    wanted: &Ref<Printer>,
    limits: &Limits,
) -> Result<PrinterInfo, Refusal> {
    if !limits.covers(DOMAIN, wanted.as_str()) {
        return Err(no_printer());
    }
    listed_printer(client, wanted)?.ok_or_else(no_printer)
}

fn reached(
    client: &PrintClient<'_>,
    wanted: &Ref<Printer>,
    limits: &Limits,
) -> Result<(PrinterInfo, Option<Connection>), Refusal> {
    match printer(client, wanted, limits) {
        Err(refused)
            if refused.reason == Reason::NotFound && limits.covers(DOMAIN, wanted.as_str()) =>
        {
            let session = bande_bus::session()?;
            let watching = PrintClient::new(&session).map_err(refusal)?;
            watching.watch().map_err(refusal)?;
            let until = Instant::now() + SEARCH;
            while Instant::now() < until {
                if let Some(found) = listed_printer(&watching, wanted)? {
                    return Ok((found, Some(session)));
                }
                std::thread::sleep(crate::SEARCH_STEP);
            }
            Err(refused)
        }
        other => other.map(|found| (found, None)),
    }
}

fn keywords(values: &[String]) -> Keywords {
    List(
        values
            .iter()
            .take(LISTED)
            .map(|value| Text::clipped(value))
            .collect(),
    )
}

fn queue_state(name: &str) -> Result<(State, Vec<String>), Refusal> {
    let cups = Cups::new();
    let queue = match cups.installed() {
        true => cups
            .printers()
            .map_err(cups_refusal)?
            .into_iter()
            .find(|queue| queue.name == name),
        false => None,
    };
    Ok(match queue {
        Some(queue) => (
            match queue.state {
                PrinterState::Idle => State::Ready,
                PrinterState::Printing => State::Printing,
                PrinterState::Stopped => State::Stopped,
            },
            queue.reasons,
        ),
        None => (State::Stopped, vec![OFFLINE.to_owned()]),
    })
}

fn service_state(client: &PrintClient<'_>, printer: &PrinterInfo) -> Result<State, Refusal> {
    let jobs = client.jobs().map_err(refusal)?;
    let states = jobs
        .iter()
        .filter(|job| job.printer == printer.id)
        .map(service_job_state);
    let mut state = match printer.reachable {
        true => State::Ready,
        false => State::Stopped,
    };
    for job in states {
        state = match (state, job) {
            (State::Stopped, _) | (_, JobState::Stopped) => State::Stopped,
            (_, JobState::Printing) => State::Printing,
            (state, JobState::Waiting) => state,
        };
    }
    Ok(state)
}

fn service_job_state(job: &JobInfo) -> JobState {
    match job.state.as_str() {
        "sending" | "printing" => JobState::Printing,
        "stopped" => JobState::Stopped,
        _ => JobState::Waiting,
    }
}

fn described(
    client: &PrintClient<'_>,
    printer: &PrinterInfo,
    wanted: &Wanted,
) -> Result<Printer, Refusal> {
    let name = Name::new(&printer.name);
    let (state, reasons) = match (wanted.has("state") || wanted.has("reasons"), printer.kind) {
        (false, _) => (None, None),
        (true, Kind::Cups) => {
            let queue = printer.id.strip_prefix(CUPS_PREFIX).unwrap_or(&printer.id);
            let (state, reasons) = queue_state(queue)?;
            (Some(state), Some(keywords(&reasons)))
        }
        (true, Kind::Direct | Kind::Address) => {
            let reasons = match printer.reachable {
                true => Vec::new(),
                false => vec![OFFLINE.to_owned()],
            };
            (
                Some(service_state(client, printer)?),
                Some(keywords(&reasons)),
            )
        }
    };
    let paper = match wanted.has("paper") {
        true => Some(keywords(
            &client.capabilities(&printer.id).map_err(refusal)?.media,
        )),
        false => None,
    };
    Ok(Printer {
        reference: printer_reference(&printer.id),
        title: name.clone(),
        name: Some(name),
        state,
        reasons,
        paper,
        default: Some(printer.default),
    })
}

impl Describe<Printer> for Devices {
    fn describe(
        &self,
        reference: &Ref<Printer>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Printer, Refusal> {
        let client = client(self)?;
        let printer = printer(&client, reference, limits)?;
        described(&client, &printer, wanted)
    }
}

fn matching(
    client: &PrintClient<'_>,
    text: &[String],
    limits: &Limits,
) -> Result<Vec<PrinterInfo>, Refusal> {
    Ok(client
        .printers()
        .map_err(refusal)?
        .into_iter()
        .filter(|printer| {
            let name = printer.name.to_lowercase();
            text.iter().all(|word| name.contains(word.as_str()))
        })
        .filter(|printer| limits.covers(DOMAIN, printer_reference(&printer.id).as_str()))
        .collect())
}

impl Find<Devices> for FindPrinter {
    type Thing = Printer;

    fn find(self, owner: &Devices, limits: &Limits) -> Result<Found<Printer>, Refusal> {
        if self.nearby == Some(true) {
            return Err(crate::searched_only_when_prepared());
        }
        let found = matching(&client(owner)?, &crate::words(self.text), limits)?;
        Ok(Found::new(
            found
                .iter()
                .map(|printer| printer_reference(&printer.id))
                .collect(),
        ))
    }
}

pub struct Search {
    nearby: bool,
    text: Vec<String>,
    limits: Limits,
}

fn watching(job: &Job) -> Result<zbus::blocking::Connection, Refusal> {
    let session = bande_bus::session()?;
    PrintClient::new(&session)
        .and_then(|client| client.watch())
        .map_err(refusal)?;
    crate::wait(SEARCH, job);
    Ok(session)
}

fn listed(client: &PrintClient<'_>, search: &Search) -> Result<Vec<Printer>, Refusal> {
    let wanted = Wanted::of(&["name", "state", "reasons", "default"]);
    let mut printers = Vec::new();
    for printer in matching(client, &search.text, &search.limits)? {
        printers.push(described(client, &printer, &wanted)?);
    }
    Ok(printers)
}

impl Perform<Devices> for FindPrinter {
    type Prepared = Search;
    type Output = Vec<Printer>;

    fn prepare(self, _owner: &Devices, limits: &Limits) -> Result<Plan<Search>, Refusal> {
        let nearby = self.nearby == Some(true);
        let (effects, summary, rows) = match nearby {
            true => (
                vec![Effect::Read, Effect::Disrupt],
                tr!("Search for printers on the network"),
                vec![Row::new(
                    RowKind::Text,
                    tr!("Search"),
                    tr!("The print service searches the network for printers for a few seconds"),
                )],
            ),
            false => (vec![Effect::Read], tr!("Find printers"), Vec::new()),
        };
        Ok(Plan {
            effects,
            summary,
            rows,
            references: Vec::new(),
            prepared: Search {
                nearby,
                text: crate::words(self.text),
                limits: limits.clone(),
            },
        })
    }

    fn perform(search: Search, owner: &Devices, job: &Job) -> Result<Done<Vec<Printer>>, Refusal> {
        if !search.nearby {
            return Ok(Done::new(listed(&client(owner)?, &search)?));
        }
        let session = watching(job)?;
        let printers = PrintClient::new(&session)
            .map_err(refusal)
            .and_then(|client| listed(&client, &search));
        if let Err(error) = session.close() {
            tracing::debug!("cannot end the search for printers: {error}");
        }
        Ok(Done::new(printers?))
    }
}

struct Queued {
    reference: Ref<print::Job>,
    title: String,
    printer: String,
    state: JobState,
    cancel: Cancel,
}

#[derive(Clone, Copy)]
enum Cancel {
    Service(u32),
    Queue(i32),
}

fn queued(client: &PrintClient<'_>) -> Result<Vec<Queued>, Refusal> {
    let mut jobs: Vec<Queued> = client
        .jobs()
        .map_err(refusal)?
        .into_iter()
        .map(|job| Queued {
            reference: Ref::new(&format!("{SERVICE_JOB}{}", job.id)),
            state: service_job_state(&job),
            title: job.title,
            printer: job.printer,
            cancel: Cancel::Service(job.id),
        })
        .collect();
    let cups = Cups::new();
    if cups.installed() {
        let user = bande_printers::user();
        jobs.extend(
            cups.jobs()
                .map_err(cups_refusal)?
                .into_iter()
                .filter(|job| job.user == user)
                .map(|job| Queued {
                    reference: Ref::new(&format!("{QUEUED_JOB}{}", job.id)),
                    title: job.name,
                    printer: format!("{CUPS_PREFIX}{}", job.printer),
                    state: match job.state {
                        CupsState::Waiting | CupsState::Held => JobState::Waiting,
                        CupsState::Printing => JobState::Printing,
                        CupsState::Stopped => JobState::Stopped,
                    },
                    cancel: Cancel::Queue(job.id),
                }),
        );
    }
    Ok(jobs)
}

fn reachable(job: &Queued, limits: &Limits) -> bool {
    limits.covers(DOMAIN, printer_reference(&job.printer).as_str())
        || limits.covers(DOMAIN, job.reference.as_str())
}

fn job(
    client: &PrintClient<'_>,
    wanted: &Ref<print::Job>,
    limits: &Limits,
) -> Result<Queued, Refusal> {
    queued(client)?
        .into_iter()
        .find(|job| job.reference.as_str() == wanted.as_str())
        .filter(|job| reachable(job, limits))
        .ok_or_else(no_job)
}

fn job_thing(job: Queued) -> print::Job {
    print::Job {
        reference: job.reference,
        title: Text::<TITLE_BYTES>::clipped(&job.title),
        state: Some(job.state),
    }
}

impl Describe<print::Job> for Devices {
    fn describe(
        &self,
        reference: &Ref<print::Job>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<print::Job, Refusal> {
        Ok(job_thing(job(&client(self)?, reference, limits)?))
    }
}

impl Find<Devices> for FindJob {
    type Thing = print::Job;

    fn find(self, owner: &Devices, limits: &Limits) -> Result<Found<print::Job>, Refusal> {
        let client = client(owner)?;
        let of = self
            .printer
            .map(|wanted| printer(&client, &wanted, limits))
            .transpose()?;
        Ok(Found::new(
            queued(&client)?
                .into_iter()
                .filter(|job| of.as_ref().is_none_or(|printer| printer.id == job.printer))
                .filter(|job| reachable(job, limits))
                .map(|job| job.reference)
                .collect(),
        ))
    }
}

impl Perform<Devices> for CancelJob {
    type Prepared = Ref<print::Job>;
    type Output = ();

    fn prepare(self, owner: &Devices, limits: &Limits) -> Result<Plan<Ref<print::Job>>, Refusal> {
        job(&client(owner)?, &self.job, limits)?;
        Ok(Plan {
            effects: vec![Effect::Disrupt],
            summary: tr!("Cancel a print job"),
            rows: vec![Row::new(
                RowKind::Thing,
                tr!("Print Job"),
                self.job.to_string(),
            )],
            references: vec![self.job.to_string()],
            prepared: self.job,
        })
    }

    fn perform(
        reference: Ref<print::Job>,
        owner: &Devices,
        _job: &Job,
    ) -> Result<Done<()>, Refusal> {
        let client = client(owner)?;
        let found = queued(&client)?
            .into_iter()
            .find(|job| job.reference.as_str() == reference.as_str())
            .ok_or_else(no_job)?;
        match found.cancel {
            Cancel::Service(id) => client.cancel(id).map_err(refusal)?,
            Cancel::Queue(id) => Cups::new().cancel(id).map_err(cups_refusal)?,
        }
        Ok(Done::new(()))
    }
}

pub struct Printing {
    watch: Option<Connection>,
    queue: bool,
    title: String,
    printer: String,
    options: JobOptions,
    document: OwnedFd,
}

fn default_printer(client: &PrintClient<'_>, limits: &Limits) -> Result<PrinterInfo, Refusal> {
    client
        .printers()
        .map_err(refusal)?
        .into_iter()
        .find(|printer| printer.default)
        .filter(|printer| limits.covers(DOMAIN, printer_reference(&printer.id).as_str()))
        .ok_or_else(|| Refusal::invalid("printer", vec![tr!("a printer, as there is no default")]))
}

impl Perform<Devices> for Start {
    type Prepared = Printing;
    type Output = Vec<print::Job>;

    fn prepare(self, owner: &Devices, limits: &Limits) -> Result<Plan<Printing>, Refusal> {
        let client = client(owner)?;
        let (target, watch) = match &self.printer {
            Some(wanted) => reached(&client, wanted, limits)?,
            None => (default_printer(&client, limits)?, None),
        };
        let pages = match &self.pages {
            Some(pages) => bande_printers::parse_ranges(&pages.0).ok_or_else(|| {
                Refusal::invalid("pages", vec![tr!("pages and ranges, as 1-3,7")])
            })?,
            None => Vec::new(),
        };
        let capabilities = client.capabilities(&target.id).map_err(refusal)?;
        let paper = match &self.paper {
            Some(paper) if !capabilities.media.contains(&paper.0) => {
                return Err(Refusal::invalid("paper", capabilities.media));
            }
            Some(paper) => paper.0.clone(),
            None => capabilities.default_media.clone(),
        };
        if self.sides == Some(Sides::Two) && !capabilities.two_sided {
            return Err(Refusal::invalid(
                "sides",
                vec![Sides::One.word().to_owned()],
            ));
        }
        if self.colour == Some(true) && !capabilities.color {
            return Err(Refusal::invalid("colour", vec![tr!("no")]));
        }
        let most = || {
            Refusal::invalid(
                "copies",
                vec![tr!("at most {most}", most = capabilities.maximum_copies)],
            )
        };
        let copies = self
            .copies
            .map_or(Ok(1), |copies| i32::try_from(copies.0))
            .map_err(|_| most())?;
        if copies > capabilities.maximum_copies.max(1) {
            return Err(most());
        }
        let (mut opened, _) = Client::passing(&owner.connection, limits)?.open_files(
            &Manifests::installed(),
            &[self.file.as_str().to_owned()],
            Access::Read,
        )?;
        let file = opened
            .pop()
            .ok_or_else(|| Refusal::not_found(tr!("There is no such file")))?;
        if file.media_type != PDF {
            return Err(Refusal::invalid("file", vec![tr!("a PDF file")]));
        }
        let mut rows = vec![
            Row::new(RowKind::Thing, tr!("File"), self.file.to_string()),
            Row::new(RowKind::Thing, tr!("Printer"), target.name.clone()),
            Row::new(RowKind::Count, tr!("Copies"), copies.to_string()),
        ];
        if let Some(pages) = &self.pages {
            rows.push(Row::new(RowKind::Text, tr!("Pages"), pages.0.clone()));
        }
        if self.sides == Some(Sides::Two) {
            rows.push(Row::new(RowKind::Text, tr!("Sides"), tr!("Both")));
        }
        let colour = self.colour.unwrap_or(capabilities.color);
        let summary = tr!(
            "Print {file} on {printer}",
            file = file.name.clone(),
            printer = target.name.clone()
        );
        Ok(Plan {
            effects: vec![Effect::Send],
            summary,
            rows,
            references: vec![self.file.to_string()],
            prepared: Printing {
                watch,
                queue: target.kind == Kind::Cups,
                title: file.name,
                printer: target.id,
                options: JobOptions {
                    media: paper,
                    landscape: false,
                    sides: match self.sides {
                        Some(Sides::One) => "one-sided".to_owned(),
                        Some(Sides::Two) => "two-sided-long-edge".to_owned(),
                        None => String::new(),
                    },
                    color: colour,
                    copies,
                    pages,
                },
                document: file.file,
            },
        })
    }

    fn perform(
        printing: Printing,
        owner: &Devices,
        _job: &Job,
    ) -> Result<Done<Vec<print::Job>>, Refusal> {
        let submitted = client(owner)?
            .submit(
                &printing.title,
                &printing.printer,
                &printing.options,
                printing.document,
            )
            .map_err(refusal);
        if let Some(watch) = printing.watch
            && let Err(error) = watch.close()
        {
            tracing::debug!("cannot end the search for printers: {error}");
        }
        let id = submitted?;
        Ok(Done::new(match printing.queue {
            true => Vec::new(),
            false => vec![print::Job {
                reference: Ref::new(&format!("{SERVICE_JOB}{id}")),
                title: Text::clipped(&printing.title),
                state: Some(JobState::Waiting),
            }],
        }))
    }
}
