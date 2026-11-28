//! The account sheet of the apps that speak CalDAV or CardDAV: the address and password, the
//! server found from the address's own domain (RFC 6764) to confirm or change, or the server
//! entered by hand; and, when the server refuses a saved password, the password again.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use bande_dav::{Credentials, Error, Service};
use bande_discovery::domain_of;
use bande_l10n::tr;
use bande_toolkit::ui::{
    Alert, CheckState, Checkbox, Closable, Form, FormLine, SecureField, Spinner, TextField, Ui,
    Widget, WidgetId,
};
use zeroize::Zeroizing;

const FIELD_FONT: f32 = 13.0;

static NEXT_SETUP: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Address,
    Server,
    Password,
}

/// What the sheet asks the network, for the app to answer with [`Setup::found`] and
/// [`Setup::signed`].
#[derive(Debug)]
pub enum Lookup {
    /// The server that the domain of `address` points to.
    Find { setup: u64, address: String },
    /// A sign-in at `server`, and what is there.
    SignIn {
        setup: u64,
        server: String,
        credentials: Credentials,
    },
}

/// The app that asks, and the protocol it speaks.
#[derive(Debug, Clone, Copy)]
pub struct Asker {
    /// The app's translated name.
    pub app: fn() -> String,
    pub service: Service,
}

impl Asker {
    fn protocol(self) -> &'static str {
        match self.service {
            Service::CalDav => "CalDAV",
            Service::CardDav => "CardDAV",
        }
    }
}

/// What the account sheet ends with, for the app to keep; `found` is what the sign-in found.
#[derive(Debug)]
pub enum Done<T> {
    Added {
        address: String,
        server: String,
        credentials: Credentials,
        found: T,
        /// Whether each of the other uses offered was chosen.
        also: Vec<bool>,
    },
    Updated {
        account: String,
        server: String,
        credentials: Credentials,
        found: T,
    },
    Password {
        account: String,
        credentials: Credentials,
    },
}

#[derive(Default)]
struct Fields {
    address: Option<WidgetId>,
    server: Option<WidgetId>,
    user: Option<WidgetId>,
    password: Option<WidgetId>,
    also: Vec<WidgetId>,
}

/// The account sheet.
pub struct Setup {
    asker: Asker,
    id: u64,
    step: Step,
    account: Option<String>,
    name: String,
    address: String,
    server: String,
    user: String,
    password: Zeroizing<String>,
    also: Vec<(String, bool)>,
    fields: Fields,
    busy: Option<Rc<Cell<bool>>>,
    choices: Rc<RefCell<Vec<String>>>,
}

/// What went wrong, in a sentence that says what to do.
pub fn problem(asker: Asker, error: &Error) -> String {
    let app = (asker.app)();
    match error {
        Error::Network(_) => tr!(
            "{app} could not reach the server. Check the address, and that this computer is online.",
            app = app
        ),
        Error::Certificate(server) => tr!(
            "The certificate of {server} could not be verified. Check that the address is exactly the one your provider gives.",
            server = server.clone()
        ),
        Error::Unauthorized => tr!(
            "The server did not accept the user name or password. Check both; some providers need a separate app password."
        ),
        Error::Unsupported(schemes) => tr!(
            "The server asks for a sign-in method {app} does not support ({schemes}). Ask your provider for sign-in with a password.",
            app = app,
            schemes = schemes.clone()
        ),
        Error::Insecure(server) => tr!(
            "{server} offers no encrypted connection, so {app} does not send the password. Use an https:// address.",
            server = server.clone(),
            app = app
        ),
        Error::Status { status, .. } if *status >= 500 => tr!(
            "The server answered with an error ({status}). Try again later.",
            status = *status
        ),
        _ => tr!(
            "There is no {protocol} server at this address. Check the server address and path your provider gives.",
            protocol = asker.protocol()
        ),
    }
}

fn boxed(widget: impl Widget + 'static) -> Box<dyn Widget> {
    Box::new(widget)
}

impl Setup {
    fn with(asker: Asker, step: Step, also: Vec<String>) -> Self {
        Self {
            asker,
            id: NEXT_SETUP.fetch_add(1, Ordering::Relaxed),
            step,
            account: None,
            name: String::new(),
            address: String::new(),
            server: String::new(),
            user: String::new(),
            password: Zeroizing::default(),
            also: also.into_iter().map(|label| (label, true)).collect(),
            fields: Fields::default(),
            busy: None,
            choices: Rc::default(),
        }
    }

    /// A sheet that adds an account, offering to use it for each of `also` (such as "Also use
    /// this account for Calendar") too.
    pub fn add(asker: Asker, also: Vec<String>) -> Self {
        Self::with(asker, Step::Address, also)
    }

    /// A sheet for an account whose server refused the saved password.
    pub fn password(asker: Asker, account: &str, name: &str, user: &str, server: &str) -> Self {
        Self {
            account: Some(account.to_owned()),
            name: name.to_owned(),
            user: user.to_owned(),
            server: server.to_owned(),
            ..Self::with(asker, Step::Password, Vec::new())
        }
    }

    /// A sheet that checks and changes an account's server settings.
    pub fn edit(asker: Asker, account: &str, name: &str, user: &str, server: &str) -> Self {
        Self {
            step: Step::Server,
            ..Self::password(asker, account, name, user, server)
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    fn text_field(label: &str, placeholder: &str, value: &str) -> (TextField, WidgetId) {
        let field = TextField::new(placeholder, value, |_| {})
            .without_text_checking()
            .named(label, None);
        let id = field.id();
        (field, id)
    }

    fn password_line(&mut self, lines: &mut Vec<FormLine>) {
        let field =
            SecureField::new(&tr!("Required"), FIELD_FONT, |_| {}).named(&tr!("Password"), None);
        self.fields.password = Some(field.id());
        lines.push(FormLine::Row(tr!("Password"), boxed(field)));
    }

    fn also_lines(&mut self, lines: &mut Vec<FormLine>) {
        if self.account.is_some() {
            return;
        }
        for (label, chosen) in &self.also {
            let state = match chosen {
                true => CheckState::On,
                false => CheckState::Off,
            };
            let also = Checkbox::new(label, state, |_| {});
            self.fields.also.push(also.id());
            lines.push(FormLine::Wide(boxed(also)));
        }
    }

    /// Shows the sheet's current step, with `note` (what was found, or what went wrong).
    pub fn present(&mut self, ui: &mut Ui, note: Option<&str>) {
        self.fields = Fields::default();
        let mut lines = Vec::new();
        let (title, message) = match self.step {
            Step::Address => {
                let (field, id) =
                    Self::text_field(&tr!("Address"), &tr!("jane@example.org"), &self.address);
                self.fields.address = Some(id);
                lines.push(FormLine::Row(tr!("Address"), boxed(field)));
                self.password_line(&mut lines);
                self.also_lines(&mut lines);
                (
                    tr!(
                        "Add a {protocol} Account",
                        protocol = self.asker.protocol()
                    ),
                    tr!(
                        "{app} looks up the {protocol} server of your address’s domain and shows it to you before it signs in.",
                        app = (self.asker.app)(),
                        protocol = self.asker.protocol()
                    ),
                )
            }
            Step::Server => {
                let (server, id) = Self::text_field(
                    &tr!("Server"),
                    &tr!("https://dav.example.org/"),
                    &self.server,
                );
                self.fields.server = Some(id);
                lines.push(FormLine::Row(tr!("Server"), boxed(server)));
                let (user, id) =
                    Self::text_field(&tr!("User name"), &tr!("jane@example.org"), &self.user);
                self.fields.user = Some(id);
                lines.push(FormLine::Row(tr!("User name"), boxed(user)));
                self.password_line(&mut lines);
                self.also_lines(&mut lines);
                let title = match &self.account {
                    Some(_) => tr!("Sign in to “{name}”", name = self.name.clone()),
                    None => tr!(
                        "{protocol} Server Settings",
                        protocol = self.asker.protocol()
                    ),
                };
                (
                    title,
                    tr!(
                        "Enter the server address your provider gives, with its port and path if it has them. {app} sends the password only when the server asks for it.",
                        app = (self.asker.app)()
                    ),
                )
            }
            Step::Password => {
                self.password_line(&mut lines);
                (
                    tr!("Sign in to “{name}”", name = self.name.clone()),
                    tr!(
                        "The server did not accept the password for {user}. Enter it again, or check the server settings.",
                        user = self.user.clone()
                    ),
                )
            }
        };
        let message = note.map_or(message, str::to_owned);
        let choices = Rc::clone(&self.choices);
        let mut alert = Alert::new(&title, &message, move |action| {
            choices.borrow_mut().push(action.to_owned());
        })
        .accessory(Form::new(&title, lines));
        alert = match (self.step, &self.account) {
            (Step::Address, _) => alert.other(&tr!("Enter Server Settings Manually"), "manual"),
            (Step::Server, None) => alert.other(&tr!("Back"), "back"),
            (Step::Password, _) => alert.other(&tr!("Server Settings…"), "settings"),
            (Step::Server, Some(_)) => alert,
        };
        let primary = match self.step {
            Step::Address => tr!("Continue"),
            Step::Server | Step::Password => tr!("Sign In"),
        };
        ui.present_sheet(
            alert
                .cancel(&tr!("Cancel"), "cancel")
                .primary(&primary, "primary"),
        );
        let first = match self.step {
            Step::Address => self.fields.address,
            Step::Server => self.fields.server,
            Step::Password => self.fields.password,
        };
        if let Some(first) = first {
            ui.set_focus(first);
        }
    }

    fn read(&mut self, ui: &Ui) {
        let text = |id: Option<WidgetId>| {
            id.and_then(|id| ui.widget_ref::<TextField>(id))
                .map(|field| field.text().trim().to_owned())
        };
        if let Some(address) = text(self.fields.address) {
            self.address = address;
        }
        if let Some(server) = text(self.fields.server) {
            self.server = server;
        }
        if let Some(user) = text(self.fields.user) {
            self.user = user;
        }
        if let Some(secret) = self
            .fields
            .password
            .and_then(|id| ui.widget_ref::<SecureField>(id))
        {
            self.password = Zeroizing::new(secret.secret().to_owned());
        }
        for (id, (_, chosen)) in self.fields.also.iter().zip(&mut self.also) {
            if let Some(also) = ui.widget_ref::<Checkbox>(*id) {
                *chosen = also.state() == CheckState::On;
            }
        }
    }

    fn working(&mut self, ui: &mut Ui, status: &str) {
        self.id = NEXT_SETUP.fetch_add(1, Ordering::Relaxed);
        let closed = Rc::new(Cell::new(false));
        let choices = Rc::clone(&self.choices);
        let alert = Alert::new(status, "", move |action| {
            choices.borrow_mut().push(action.to_owned());
        })
        .accessory(Spinner::new(status))
        .cancel(&tr!("Cancel"), "stop");
        ui.present_sheet(Closable::new(alert, Rc::clone(&closed)));
        self.busy = Some(closed);
    }

    fn credentials(&self) -> Credentials {
        Credentials {
            user: self.user.clone(),
            password: self.password.to_string(),
        }
    }

    /// Handles the buttons pressed in the sheet: what to look up on the network, if anything,
    /// and whether the sheet is finished.
    pub fn update<T>(&mut self, ui: &mut Ui) -> (Option<Lookup>, Option<Done<T>>, bool) {
        let choices: Vec<String> = self.choices.borrow_mut().drain(..).collect();
        let mut job = None;
        for choice in choices {
            if choice != "stop" {
                self.read(ui);
            }
            match (choice.as_str(), self.step) {
                ("cancel", _) => return (None, None, true),
                ("stop", _) => {
                    self.busy = None;
                    self.present(ui, None);
                }
                ("manual", _) => {
                    if self.user.is_empty() {
                        self.user = self.address.clone();
                    }
                    self.step = Step::Server;
                    self.present(ui, None);
                }
                ("back", _) => {
                    self.step = Step::Address;
                    self.present(ui, None);
                }
                ("settings", _) => {
                    self.step = Step::Server;
                    self.present(ui, None);
                }
                ("primary", Step::Address) => {
                    if domain_of(&self.address).is_none() {
                        self.present(
                            ui,
                            Some(&tr!("Enter your address, such as jane@example.org.")),
                        );
                    } else {
                        self.working(ui, &tr!("Looking up the server…"));
                        job = Some(Lookup::Find {
                            setup: self.id,
                            address: self.address.clone(),
                        });
                    }
                }
                ("primary", Step::Password) if self.password.is_empty() => {
                    self.present(ui, Some(&tr!("Enter your password.")));
                }
                ("primary", Step::Password) => {
                    let Some(account) = self.account.clone() else {
                        return (None, None, true);
                    };
                    return (
                        None,
                        Some(Done::Password {
                            account,
                            credentials: self.credentials(),
                        }),
                        true,
                    );
                }
                ("primary", Step::Server) => {
                    let missing = match () {
                        _ if self.server.is_empty() => {
                            Some(tr!("Enter the address of the server."))
                        }
                        _ if self.user.is_empty() => Some(tr!("Enter your user name.")),
                        _ if self.password.is_empty() => Some(tr!("Enter your password.")),
                        _ => None,
                    };
                    match missing {
                        Some(missing) => self.present(ui, Some(&missing)),
                        None => {
                            self.working(ui, &tr!("Signing in…"));
                            job = Some(Lookup::SignIn {
                                setup: self.id,
                                server: self.server.clone(),
                                credentials: self.credentials(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        (job, None, false)
    }

    fn settle(&mut self) -> bool {
        match self.busy.take() {
            Some(closed) => {
                closed.set(true);
                true
            }
            None => false,
        }
    }

    /// Takes the server the address's domain points to.
    pub fn found(&mut self, ui: &mut Ui, server: Option<String>) {
        if !self.settle() {
            return;
        }
        let domain = domain_of(&self.address).unwrap_or_default();
        let (app, protocol) = ((self.asker.app)(), self.asker.protocol());
        let note = match &server {
            Some(_) => tr!(
                "{app} found a {protocol} server for {domain}. Check that it belongs to your provider, then sign in.",
                app = app,
                protocol = protocol,
                domain = domain
            ),
            None => tr!(
                "{app} found no {protocol} server for {domain}. Enter the server address your provider gives.",
                app = app,
                protocol = protocol,
                domain = domain
            ),
        };
        self.server = server.unwrap_or_default();
        if self.user.is_empty() {
            self.user = self.address.clone();
        }
        self.step = Step::Server;
        self.present(ui, Some(&note));
    }

    /// Takes the answer of a sign-in: the account to keep, or the sheet again with what went
    /// wrong and every field as it was.
    pub fn signed<T>(&mut self, ui: &mut Ui, result: Result<T, Error>) -> Option<Done<T>> {
        if !self.settle() {
            return None;
        }
        match (result, self.account.clone()) {
            (Err(error), _) => {
                self.present(ui, Some(&problem(self.asker, &error)));
                None
            }
            (Ok(found), Some(account)) => Some(Done::Updated {
                account,
                server: self.server.clone(),
                credentials: self.credentials(),
                found,
            }),
            (Ok(found), None) => Some(Done::Added {
                address: match self.address.is_empty() {
                    true => self.user.clone(),
                    false => self.address.clone(),
                },
                server: self.server.clone(),
                credentials: self.credentials(),
                found,
                also: self.also.iter().map(|(_, chosen)| *chosen).collect(),
            }),
        }
    }
}
