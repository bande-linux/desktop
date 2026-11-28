use std::cell::RefCell;
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use bande_l10n::{Text, text, tr, trn};

use crate::crypto::{GnuPg, OwnCertificate, OwnKey};
use crate::discover::Settings as Servers;
use crate::net::{Network, Security, Server};
use crate::settings::{Change, Density, MailSettings, MarkRead, announce};
use crate::setup::{Outcome, Problem, check};
use crate::store::{Account, AccountId, Identity, Rule, RuleAction, RuleField, Store};
use crate::ui::view::TOOLBAR_HEIGHT;
use crate::worker::{Event as MailEvent, Mailroom};
use accesskit::TreeUpdate;
use bande_app::View;
use bande_app_settings::{SettingsFile, settings_folder};
use bande_keyring::Keyring;
use bande_toolkit::ui::{
    Alert, Axis, BUTTON_HEIGHT, Button, Cell, Column, Context, Form, FormLine, FreeLayout,
    Heading as TableHeading, Label, PopUpButton, Row as TableRow, ScrollView, Stack, Table,
    TextField, TextView, Toggle, Ui, Widget, WidgetId,
};
use bande_toolkit::{
    Appearance, FrameRegions, Rect, SHEET_INSET, Scene, TextSystem, Window, WindowEvent,
};

pub const SETTINGS_SIZE: (u32, u32) = (780, 640);
const SIDEBAR_WIDTH: f32 = 180.0;
const ADD_ACCOUNT_FOOT: f32 = 48.0;
const ADD_ACCOUNT_INSET: f32 = 12.0;
const SIGNATURE_LINES: u16 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    General,
    Reading,
    Composing,
    Privacy,
    Rules,
    Account(AccountId),
}

const PAGES: [Page; 5] = [
    Page::General,
    Page::Reading,
    Page::Composing,
    Page::Privacy,
    Page::Rules,
];

impl Page {
    fn title(self) -> String {
        match self {
            Self::General => tr!("General"),
            Self::Reading => tr!("Reading"),
            Self::Composing => tr!("Composing"),
            Self::Privacy => tr!("Privacy"),
            Self::Rules => tr!("Rules"),
            Self::Account(_) => tr!("Account"),
        }
    }

    fn key(self) -> String {
        match self {
            Self::General => "general".to_owned(),
            Self::Reading => "reading".to_owned(),
            Self::Composing => "composing".to_owned(),
            Self::Privacy => "privacy".to_owned(),
            Self::Rules => "rules".to_owned(),
            Self::Account(id) => format!("account:{id}"),
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        match key.strip_prefix("account:") {
            Some(id) => id.parse().ok().map(Self::Account),
            None => PAGES.into_iter().find(|page| page.key() == key),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Signal {
    Page(String),
    AddAccount,
    Settings,
    Identity,
    Enabled(bool),
    Notes(bool),
    SaveServers,
    RemoveAccount,
    Remove(AccountId),
    AddRule,
    RemoveRule(i64),
    EditRule(i64),
    CancelRule,
    AddCondition,
    RemoveCondition,
    Matching(bool),
    ForgetSenders,
    ForgetIssuers,
    OpenPgpKey(usize),
    SmimeCertificate(usize),
    SignByDefault(bool),
    GenerateKey,
    Generate,
    ImportKeys,
    ExportKey,
}

#[derive(Debug, Clone, Default)]
struct Editing {
    description: String,
    name: String,
    signature: String,
    user: String,
    incoming: (String, String, usize),
    outgoing: (String, String, usize),
}

impl Editing {
    fn of(account: &Account) -> Self {
        let server = |server: &Server| {
            (
                server.host.clone(),
                server.port.to_string(),
                Security::ALL
                    .iter()
                    .position(|security| *security == server.security)
                    .unwrap_or_default(),
            )
        };
        Self {
            description: account.description.clone(),
            name: account.name.clone(),
            signature: account.signature.clone(),
            user: account.user.clone(),
            incoming: server(&account.imap),
            outgoing: server(&account.smtp),
        }
    }

    fn servers(&self) -> Option<Servers> {
        let server = |(host, port, security): &(String, String, usize)| {
            let host = host.trim();
            Some(Server {
                host: (!host.is_empty()).then(|| host.to_owned())?,
                port: port.trim().parse().ok().filter(|port| *port > 0)?,
                security: Security::ALL.get(*security).copied()?,
            })
        };
        let user = self.user.trim();
        Some(Servers {
            user: (!user.is_empty()).then(|| user.to_owned())?,
            imap: server(&self.incoming)?,
            smtp: server(&self.outgoing)?,
        })
    }
}

#[derive(Debug, Clone)]
struct NewRule {
    editing: Option<i64>,
    every: bool,
    conditions: Vec<(usize, String)>,
    action: usize,
}

impl Default for NewRule {
    fn default() -> Self {
        Self {
            editing: None,
            every: false,
            conditions: vec![(0, String::new())],
            action: 0,
        }
    }
}

#[derive(Default)]
struct State {
    settings: MailSettings,
    editing: Editing,
    signals: Vec<Signal>,
    rule: NewRule,
}

type Shared = Rc<RefCell<State>>;

fn sender(state: &Shared, signal: Signal) -> impl Fn() + 'static {
    let state = Rc::clone(state);
    move || state.borrow_mut().signals.push(signal.clone())
}

fn toggle(state: &Shared, label: &str, on: bool, set: fn(&mut MailSettings, bool)) -> Toggle {
    let state = Rc::clone(state);
    Toggle::new(label, on, move |on| {
        let mut state = state.borrow_mut();
        set(&mut state.settings, on);
        state.signals.push(Signal::Settings);
    })
}

fn edited(
    state: &Shared,
    signal: Option<Signal>,
    set: fn(&mut Editing, &str),
) -> impl FnMut(&str) + 'static {
    let state = Rc::clone(state);
    move |text| {
        let mut state = state.borrow_mut();
        set(&mut state.editing, text);
        if let Some(signal) = &signal
            && !state.signals.contains(signal)
        {
            state.signals.push(signal.clone());
        }
    }
}

fn field_row(
    state: &Shared,
    label: Text,
    text: &str,
    placeholder: Text,
    set: fn(&mut Editing, &str),
) -> FormLine {
    let field = TextField::new(&placeholder.tr(), text, edited(state, None, set))
        .without_text_checking()
        .named(&label.tr(), None);
    row(label, field)
}

fn security(state: &Shared, chosen: usize, set: fn(&mut Editing, usize)) -> PopUpButton {
    let names = Security::ALL.map(Security::title);
    let state = Rc::clone(state);
    PopUpButton::new(&tr!("Security"), &names, chosen, move |index| {
        set(&mut state.borrow_mut().editing, index);
    })
}

fn rule_field(field: RuleField) -> Text {
    match field {
        RuleField::From => text!("From"),
        RuleField::To => text!("To or Cc"),
        RuleField::Subject => text!("Subject"),
    }
}

fn heading(message: Text) -> FormLine {
    FormLine::Heading(message.tr())
}

fn row(message: Text, control: impl Widget + 'static) -> FormLine {
    FormLine::Row(message.tr(), Box::new(control))
}

fn note(message: Text) -> FormLine {
    FormLine::Wide(Box::new(Label::new(&message.tr()).secondary()))
}

fn buttons(buttons: Vec<Button>) -> FormLine {
    FormLine::Wide(Box::new(
        Stack::new(
            Axis::Horizontal,
            8.0,
            0.0,
            buttons
                .into_iter()
                .map(|button| Box::new(button) as Box<dyn Widget>)
                .collect(),
        )
        .trailing(),
    ))
}

pub struct SettingsView {
    ui: Ui,
    host: WidgetId,
    sidebar: WidgetId,
    add_account: WidgetId,
    notes: Option<Vec<AccountId>>,
    content: WidgetId,
    page: Page,
    titled: Option<String>,
    state: Shared,
    settings_file: Option<SettingsFile<MailSettings>>,
    saved: MailSettings,
    store: Option<Store>,
    accounts: Vec<Account>,
    status: Option<(String, bool)>,
    checking: Option<AccountId>,
    store_path: Option<PathBuf>,
    mailroom: Option<Mailroom>,
    network: Network,
    gnupg: GnuPg,
    own_keys: Vec<OwnKey>,
    own_certificates: Vec<OwnCertificate>,
    identity: Identity,
}

fn expiry(seconds: Option<i64>) -> String {
    let Some(date) = seconds
        .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
        .map(|time| time.to_zoned(jiff::tz::TimeZone::system()).date())
    else {
        return tr!("does not expire");
    };
    let date = bande_datetime::DateFormats::from_env().numeric_date(date);
    tr!("expires {date}", date = date)
}

impl SettingsView {
    pub fn new(
        store_path: bande_mail_core::error::Result<PathBuf>,
        appearance: Appearance,
        text: TextSystem,
    ) -> Self {
        let settings_file = settings_folder()
            .as_deref()
            .map(SettingsFile::<MailSettings>::in_folder);
        let settings = settings_file
            .as_ref()
            .map(SettingsFile::load)
            .unwrap_or_default();
        let saved = settings.clone();
        let state: Shared = Rc::new(RefCell::new(State {
            settings,
            ..State::default()
        }));
        let choose = Rc::clone(&state);
        let sidebar = Table::new(vec![Column::new("", SIDEBAR_WIDTH).flexible()])
            .without_header()
            .sidebar()
            .label(&tr!("Settings"))
            .on_selection(move |keys| {
                if let Some(key) = keys.first() {
                    choose.borrow_mut().signals.push(Signal::Page(key.clone()));
                }
            });
        let mut host = FreeLayout::new();
        let host_id = Widget::id(&host);
        let sidebar = host.insert(sidebar, Rect::default());
        let add = Rc::clone(&state);
        let add_account = host.insert(
            Button::new(&tr!("Add Account…"), move || {
                add.borrow_mut().signals.push(Signal::AddAccount);
            }),
            Rect::default(),
        );
        let content = host.insert(Label::new(""), Rect::default());
        let mut ui = Ui::new(Box::new(host), Context::new(text, appearance.palette()));
        ui.set_appearance(appearance);
        ui.set_sheet_top(TOOLBAR_HEIGHT);
        let store_path = store_path
            .inspect_err(|error| tracing::warn!("cannot read the accounts: {error}"))
            .ok();
        let store = store_path.as_deref().and_then(|path| {
            Store::open(path)
                .inspect_err(|error| tracing::warn!("cannot read the accounts: {error}"))
                .ok()
        });
        let mut view = Self {
            ui,
            host: host_id,
            sidebar,
            add_account,
            notes: None,
            content,
            page: Page::General,
            titled: None,
            state,
            settings_file,
            saved,
            accounts: Vec::new(),
            store,
            status: None,
            checking: None,
            store_path,
            mailroom: Mailroom::new()
                .inspect_err(|error| tracing::warn!("cannot check servers: {error}"))
                .ok(),
            network: Network::default(),
            gnupg: GnuPg::default(),
            own_keys: Vec::new(),
            own_certificates: Vec::new(),
            identity: Identity::default(),
        };
        view.refresh_keys();
        view.load_notes();
        view.load_accounts();
        view.refresh_sidebar();
        view.rebuild();
        view
    }

    fn read<T>(
        &self,
        what: &str,
        read: impl FnOnce(&Store) -> crate::error::Result<T>,
    ) -> Option<T> {
        let store = self.store.as_ref()?;
        read(store)
            .inspect_err(|error| tracing::warn!("cannot read {what}: {error}"))
            .ok()
    }

    fn load_notes(&mut self) {
        self.notes = bande_xdg::is_installed("org.bande.Notes").then(|| {
            self.read("the Notes accounts", Store::notes)
                .unwrap_or_default()
        });
    }

    fn load_accounts(&mut self) -> bool {
        let accounts = self
            .read("the accounts", Store::accounts)
            .unwrap_or_default();
        if accounts == self.accounts {
            return false;
        }
        self.accounts = accounts;
        self.choose_account();
        true
    }

    fn refresh_keys(&mut self) {
        self.own_keys = self
            .gnupg
            .own_keys()
            .inspect_err(|error| tracing::info!("cannot list OpenPGP keys: {error}"))
            .unwrap_or_default();
        self.own_certificates = self
            .gnupg
            .own_certificates()
            .inspect_err(|error| tracing::info!("cannot list S/MIME certificates: {error}"))
            .unwrap_or_default();
    }

    fn save_keys(&mut self) {
        let Some(account) = self.current() else {
            return;
        };
        let saved = self
            .store
            .as_ref()
            .map(|store| store.set_identity(account.id, &self.identity));
        if let Some(Err(error)) = saved {
            self.status = Some((error.to_string(), true));
        }
    }

    fn keys_lines(&self, account: &Account) -> Vec<FormLine> {
        let email = account.email.to_lowercase();
        let mut keys = vec![tr!("None")];
        keys.extend(self.own_keys.iter().map(|key| {
            let user = key
                .user_ids
                .first()
                .cloned()
                .unwrap_or_else(|| key.fingerprint.clone());
            format!("{user} ({})", expiry(key.expires))
        }));
        let chosen_key = self
            .own_keys
            .iter()
            .position(|key| key.fingerprint == self.identity.openpgp)
            .map_or(0, |index| index + 1);
        let mut certificates = vec![tr!("None")];
        certificates.extend(self.own_certificates.iter().map(|certificate| {
            let name = match certificate.emails.first() {
                Some(email) => format!("{} <{email}>", certificate.subject),
                None => certificate.subject.clone(),
            };
            format!("{name} ({})", expiry(certificate.expires))
        }));
        let chosen_certificate = self
            .own_certificates
            .iter()
            .position(|certificate| certificate.fingerprint == self.identity.smime)
            .map_or(0, |index| index + 1);
        let pick = |signal: fn(usize) -> Signal| {
            let state = Rc::clone(&self.state);
            move |index| state.borrow_mut().signals.push(signal(index))
        };
        let mut export = Button::new(
            &tr!("Export Public Key…"),
            sender(&self.state, Signal::ExportKey),
        );
        export.set_enabled(!self.identity.openpgp.is_empty());
        let mismatched = self
            .own_keys
            .iter()
            .find(|key| key.fingerprint == self.identity.openpgp)
            .is_some_and(|key| {
                !key.user_ids
                    .iter()
                    .any(|user| crate::crypto::email_of(user).as_deref() == Some(email.as_str()))
            });
        let mut lines = vec![
            heading(text!("Signing and Encryption")),
            row(
                text!("OpenPGP key"),
                PopUpButton::new(
                    &tr!("OpenPGP key"),
                    &keys,
                    chosen_key,
                    pick(Signal::OpenPgpKey),
                ),
            ),
            row(
                text!("S/MIME certificate"),
                PopUpButton::new(
                    &tr!("S/MIME certificate"),
                    &certificates,
                    chosen_certificate,
                    pick(Signal::SmimeCertificate),
                ),
            ),
            row(text!("Sign new messages"), {
                let state = Rc::clone(&self.state);
                Toggle::new(&tr!("Sign new messages"), self.identity.sign, move |on| {
                    state.borrow_mut().signals.push(Signal::SignByDefault(on));
                })
            }),
            buttons(vec![
                Button::new(
                    &tr!("Generate OpenPGP Key…"),
                    sender(&self.state, Signal::GenerateKey),
                ),
                Button::new(&tr!("Import…"), sender(&self.state, Signal::ImportKeys)),
                export,
            ]),
            note(text!(
                "Your keys and certificates stay in GnuPG, with your other GnuPG keys and smartcards; GnuPG asks for their passphrase. Import takes OpenPGP keys and S/MIME certificates with their key (PKCS #12, .p12 or .pfx)."
            )),
        ];
        if mismatched {
            lines.insert(2, note(text!("This key has no user ID with the account’s address, so recipients may not trust it for this address.")));
        }
        lines
    }

    fn generate_key(&mut self) {
        let Some(account) = self.current() else {
            return;
        };
        let user_id = crate::message::Address::from(account).full();
        let state = Rc::clone(&self.state);
        let alert = Alert::new(
            &tr!("Generate an OpenPGP key for {user}?", user = user_id),
            &tr!("GnuPG makes the key and asks for a passphrase to protect it. The key expires in three years; you can extend it with GnuPG."),
            move |choice| {
                if choice == "generate" {
                    state.borrow_mut().signals.push(Signal::Generate);
                }
            },
        )
        .primary(&tr!("Generate"), "generate")
        .cancel(&tr!("Cancel"), "cancel");
        self.ui.present_sheet(alert);
    }

    fn in_background(
        &mut self,
        task: impl FnOnce(&GnuPg) -> crate::error::Result<String> + Send + 'static,
    ) {
        let (Some(account), Some(mailroom)) =
            (self.current().map(|account| account.id), &self.mailroom)
        else {
            return;
        };
        let (gnupg, notifier) = (self.gnupg.clone(), mailroom.notifier());
        self.status = Some((tr!("Waiting for GnuPG…"), false));
        let spawned = std::thread::Builder::new()
            .name("keys".to_owned())
            .spawn(move || {
                let outcome = task(&gnupg).map_err(|error| error.to_string());
                notifier.send(MailEvent::KeysChanged(account, outcome));
            });
        if let Err(error) = spawned {
            self.status = Some((error.to_string(), true));
        }
    }

    fn keys_changed(&mut self, account: AccountId, outcome: Result<String, String>) {
        let before = self
            .own_keys
            .iter()
            .map(|key| key.fingerprint.clone())
            .collect::<Vec<_>>();
        self.refresh_keys();
        if self.page != Page::Account(account) {
            return;
        }
        if self.identity.openpgp.is_empty()
            && let Some(new) = self
                .own_keys
                .iter()
                .find(|key| !before.contains(&key.fingerprint))
        {
            self.identity.openpgp = new.fingerprint.clone();
            self.save_keys();
        }
        self.status = Some(match outcome {
            Ok(message) => (message, false),
            Err(error) => (error, true),
        });
    }

    fn account_index(&self) -> Option<usize> {
        match self.page {
            Page::Account(id) => self.accounts.iter().position(|account| account.id == id),
            _ => None,
        }
    }

    fn current(&self) -> Option<&Account> {
        self.accounts.get(self.account_index()?)
    }

    fn choose_account(&mut self) {
        let index = self.account_index().unwrap_or(usize::MAX);
        self.status = None;
        self.identity = self
            .accounts
            .get(index)
            .and_then(|account| {
                self.read("the account’s keys", |store| store.identity(account.id))
            })
            .unwrap_or_default();
        self.state.borrow_mut().editing = self
            .accounts
            .get(index)
            .map(Editing::of)
            .unwrap_or_default();
    }

    fn page_title(&self) -> String {
        match self.page {
            Page::Account(id) => self
                .accounts
                .iter()
                .find(|account| account.id == id)
                .map_or_else(|| self.page.title(), |account| account.label().to_owned()),
            page => page.title(),
        }
    }

    fn refresh_sidebar(&mut self) {
        let mut rows = PAGES
            .iter()
            .map(|page| TableRow::new(page.key(), vec![Cell::new(page.title())]))
            .collect::<Vec<_>>();
        rows.extend(self.accounts.iter().map(|account| {
            TableRow::new(
                Page::Account(account.id).key(),
                vec![Cell::new(account.label())],
            )
        }));
        if let Page::Account(id) = self.page
            && !self.accounts.iter().any(|account| account.id == id)
        {
            self.page = Page::General;
        }
        let selected = self.page.key();
        if let Some(sidebar) = self.ui.widget_as::<Table>(self.sidebar) {
            sidebar.set_rows(rows);
            sidebar.set_headings(vec![TableHeading::new(PAGES.len(), tr!("Accounts"))]);
            sidebar.select(&[selected]);
        }
    }

    fn show_page(&mut self, key: &str) {
        let Some(page) = Page::from_key(key).filter(|page| *page != self.page) else {
            return;
        };
        self.page = page;
        if let Page::Account(_) = page {
            self.choose_account();
        }
        self.rebuild();
    }

    fn rebuild(&mut self) {
        let form = match self.page {
            Page::General => self.general(),
            Page::Reading => self.reading(),
            Page::Composing => self.composing(),
            Page::Privacy => self.privacy(),
            Page::Rules => self.rules(),
            Page::Account(_) => self.account_page(),
        };
        let content = self.content;
        let replaced = self
            .ui
            .widget_as::<FreeLayout>(self.host)
            .and_then(|host| host.replace(content, ScrollView::new(form)));
        if let Some(content) = replaced {
            self.content = content;
        }
    }

    fn general(&self) -> Form {
        let settings = self.state.borrow().settings.clone();
        Form::new(
            &Page::General.title(),
            vec![
                heading(text!("Addressing")),
                row(text!("Send new messages from"), self.send_from(&settings)),
                heading(text!("New Messages")),
                row(
                    text!("Show notifications"),
                    toggle(
                        &self.state,
                        &tr!("Show notifications"),
                        settings.notify,
                        |settings, on| settings.notify = on,
                    ),
                ),
                row(
                    text!("Play a sound"),
                    toggle(
                        &self.state,
                        &tr!("Play a sound"),
                        settings.sound,
                        |settings, on| settings.sound = on,
                    ),
                ),
                row(
                    text!("Show the unread count in the Taskbar"),
                    toggle(
                        &self.state,
                        &tr!("Show the unread count in the Taskbar"),
                        settings.badge,
                        |settings, on| settings.badge = on,
                    ),
                ),
                heading(text!("Keyboard")),
                row(
                    text!("Single-key shortcuts"),
                    toggle(
                        &self.state,
                        &tr!("Single-key shortcuts"),
                        settings.single_keys,
                        |settings, on| settings.single_keys = on,
                    ),
                ),
                note(text!(
                    "In the message list and the reader, J and K choose the next and previous message, E archives, # deletes, R, A and F reply, reply to all and forward, S flags, U marks as unread, V moves, C starts a new message, / searches and ? lists every shortcut."
                )),
                heading(text!("Default Email Reader")),
                note(text!(
                    "To open email links in Mail, choose it in Settings ▸ Apps."
                )),
            ],
        )
    }

    fn reading(&self) -> Form {
        let settings = self.state.borrow().settings.clone();
        let densities = [tr!("Comfortable"), tr!("Compact")];
        let state = Rc::clone(&self.state);
        let chosen = Density::ALL
            .iter()
            .position(|density| *density == settings.density)
            .unwrap_or_default();
        let density = PopUpButton::new(&tr!("Density"), &densities, chosen, move |index| {
            let mut state = state.borrow_mut();
            state.settings.density = Density::ALL.get(index).copied().unwrap_or_default();
            state.signals.push(Signal::Settings);
        });
        let marks = [
            tr!("When the message opens"),
            tr!("After two seconds"),
            tr!("Only when you mark it"),
        ];
        let state = Rc::clone(&self.state);
        let chosen = MarkRead::ALL
            .iter()
            .position(|mark| *mark == settings.mark_read)
            .unwrap_or_default();
        let mark_read = PopUpButton::new(&tr!("Mark as read"), &marks, chosen, move |index| {
            let mut state = state.borrow_mut();
            state.settings.mark_read = MarkRead::ALL.get(index).copied().unwrap_or_default();
            state.signals.push(Signal::Settings);
        });
        Form::new(
            &Page::Reading.title(),
            vec![
                heading(text!("Message List")),
                row(text!("Density"), density),
                row(
                    text!("Organize by conversation"),
                    toggle(
                        &self.state,
                        &tr!("Organize by conversation"),
                        settings.conversations,
                        |settings, on| settings.conversations = on,
                    ),
                ),
                heading(text!("Messages")),
                row(text!("Mark as read"), mark_read),
                row(
                    text!("Show plain text when a message has it"),
                    toggle(
                        &self.state,
                        &tr!("Show plain text when a message has it"),
                        settings.plain_text,
                        |settings, on| settings.plain_text = on,
                    ),
                ),
                row(
                    text!("Use a fixed-width font for plain text"),
                    toggle(
                        &self.state,
                        &tr!("Use a fixed-width font for plain text"),
                        settings.fixed_width,
                        |settings, on| settings.fixed_width = on,
                    ),
                ),
            ],
        )
    }

    fn privacy(&self) -> Form {
        let settings = self.state.borrow().settings.clone();
        Form::new(
            &Page::Privacy.title(),
            vec![
                heading(text!("Remote Content")),
                row(
                    text!("Load remote content in messages"),
                    toggle(
                        &self.state,
                        &tr!("Load remote content in messages"),
                        settings.load_remote,
                        |settings, on| settings.load_remote = on,
                    ),
                ),
                note(text!("Remote pictures can tell the sender when and where you read a message. When this is off, a message shows Load Remote Content instead, and Mail remembers the senders you load it for.")),
            ]
            .into_iter()
            .chain(self.remote_senders())
            .chain([
                heading(text!("Links")),
                note(text!("When a link shows one address and leads to another, Mail asks before opening it.")),
                note(text!("Mail connects only to your mail servers, and fetches pictures and keys only when you ask for them or allow them above.")),
                heading(text!("Security")),
                row(
                    text!("Find decrypted messages in search"),
                    toggle(
                        &self.state,
                        &tr!("Find decrypted messages in search"),
                        settings.index_decrypted,
                        |settings, on| settings.index_decrypted = on,
                    ),
                ),
                note(text!("When this is on, the text of an encrypted message you open is kept unencrypted in Mail’s search index on this computer, and offered to desktop search.")),
            ])
            .chain(self.trusted_issuers())
            .collect(),
        )
    }

    fn remote_senders(&self) -> Option<FormLine> {
        let count = self
            .read("the remote content senders", Store::remote_senders)
            .filter(|count| *count > 0)?;
        Some(FormLine::Row(
            trn!(
                "Remote content loads for one sender",
                "Remote content loads for {count} senders",
                count = count
            ),
            Box::new(Button::new(
                &tr!("Forget"),
                sender(&self.state, Signal::ForgetSenders),
            )),
        ))
    }

    fn trusted_issuers(&self) -> Option<FormLine> {
        let count = self
            .read("the trusted issuers", Store::trusted_certificates)
            .map(|trusted| trusted.len())
            .filter(|count| *count > 0)?;
        Some(FormLine::Row(
            trn!(
                "You trust one S/MIME issuer",
                "You trust {count} S/MIME issuers",
                count = count
            ),
            Box::new(Button::new(
                &tr!("Forget"),
                sender(&self.state, Signal::ForgetIssuers),
            )),
        ))
    }

    fn rule_actions(&self) -> Vec<(String, RuleAction)> {
        let mut actions = vec![
            (tr!("Flag the message"), RuleAction::Flag),
            (tr!("Mark as read"), RuleAction::Read),
        ];
        let Some(store) = &self.store else {
            return actions;
        };
        for account in &self.accounts {
            for mailbox in store.mailboxes(account.id).unwrap_or_default() {
                if mailbox.selectable {
                    actions.push((
                        tr!(
                            "Move to {mailbox} ({account})",
                            mailbox = mailbox.path.clone(),
                            account = account.email.clone()
                        ),
                        RuleAction::Move(mailbox.id),
                    ));
                }
            }
        }
        actions
    }

    fn rules(&self) -> Form {
        let fields = RuleField::ALL
            .iter()
            .map(|field| (rule_field(*field)).tr())
            .collect::<Vec<_>>();
        let actions = self.rule_actions();
        let mut lines = vec![heading(text!("Rules"))];
        let rules = self.read("the rules", Store::rules);
        match &rules {
            None => lines.push(note(text!("Mail cannot read its rules."))),
            Some(rules) if rules.is_empty() => lines.push(note(text!("No rules yet."))),
            Some(_) => {}
        }
        let rules = rules.unwrap_or_default();
        for rule in rules {
            let action = actions
                .iter()
                .find(|(_, action)| *action == rule.action)
                .map(|(title, _)| title.clone())
                .unwrap_or_default();
            let joiner = format!(
                " {} ",
                match rule.every {
                    true => tr!("and"),
                    false => tr!("or"),
                }
            );
            let conditions = rule
                .conditions
                .iter()
                .map(|(field, pattern)| {
                    tr!(
                        "{field} contains “{pattern}”",
                        field = (rule_field(*field)).tr(),
                        pattern = pattern.clone()
                    )
                })
                .collect::<Vec<_>>()
                .join(&joiner);
            let description = tr!(
                "{conditions}: {action}",
                conditions = conditions,
                action = action
            );
            lines.push(FormLine::Row(
                description,
                Box::new(Stack::new(
                    Axis::Horizontal,
                    8.0,
                    0.0,
                    vec![
                        Box::new(Button::new(
                            &tr!("Edit"),
                            sender(&self.state, Signal::EditRule(rule.id)),
                        )),
                        Box::new(Button::new(
                            &tr!("Remove"),
                            sender(&self.state, Signal::RemoveRule(rule.id)),
                        )),
                    ],
                )),
            ));
        }
        let rule = self.state.borrow().rule.clone();
        lines.push(heading(match rule.editing {
            Some(_) => text!("Edit Rule"),
            None => text!("New Rule"),
        }));
        if rule.conditions.len() > 1 {
            let state = Rc::clone(&self.state);
            let every = PopUpButton::new(
                &tr!("Match"),
                &[tr!("Any condition"), tr!("All conditions")],
                usize::from(rule.every),
                move |index| {
                    state
                        .borrow_mut()
                        .signals
                        .push(Signal::Matching(index == 1))
                },
            );
            lines.push(row(text!("Match"), every));
        }
        for (index, (field, pattern)) in rule.conditions.iter().enumerate() {
            let state = Rc::clone(&self.state);
            let field = PopUpButton::new(&tr!("If"), &fields, *field, move |chosen| {
                if let Some(condition) = state.borrow_mut().rule.conditions.get_mut(index) {
                    condition.0 = chosen;
                }
            });
            let state = Rc::clone(&self.state);
            let pattern = TextField::new("", pattern, move |text| {
                if let Some(condition) = state.borrow_mut().rule.conditions.get_mut(index) {
                    condition.1 = text.to_owned();
                }
            })
            .named(&tr!("contains"), None);
            let label = match (index, rule.every) {
                (0, _) => text!("If"),
                (_, true) => text!("And if"),
                (_, false) => text!("Or if"),
            };
            lines.push(row(label, field));
            lines.push(row(text!("contains"), pattern));
        }
        let mut condition_buttons = vec![Button::new(
            &tr!("Add Condition"),
            sender(&self.state, Signal::AddCondition),
        )];
        if rule.conditions.len() > 1 {
            condition_buttons.push(Button::new(
                &tr!("Remove Condition"),
                sender(&self.state, Signal::RemoveCondition),
            ));
        }
        lines.push(buttons(condition_buttons));
        let titles = actions
            .iter()
            .map(|(title, _)| title.clone())
            .collect::<Vec<_>>();
        let state = Rc::clone(&self.state);
        let action = PopUpButton::new(&tr!("Then"), &titles, rule.action, move |index| {
            state.borrow_mut().rule.action = index;
        });
        let finish = match rule.editing {
            Some(_) => vec![
                Button::new(&tr!("Cancel"), sender(&self.state, Signal::CancelRule)),
                Button::new(&tr!("Save Rule"), sender(&self.state, Signal::AddRule)),
            ],
            None => vec![Button::new(
                &tr!("Add Rule"),
                sender(&self.state, Signal::AddRule),
            )],
        };
        lines.extend([
            row(text!("Then"), action),
            buttons(finish),
            note(text!("Rules act on new unread mail in the Inbox while Mail is open, in this order. Message ▸ Apply Rules runs them on the messages you choose.")),
        ]);
        Form::new(&Page::Rules.title(), lines)
    }

    fn edit_rule(&mut self, id: i64) {
        let actions = self.rule_actions();
        let Some(rule) = self
            .read("the rules", Store::rules)
            .and_then(|rules| rules.into_iter().find(|rule| rule.id == id))
        else {
            return;
        };
        let Some(action) = actions
            .iter()
            .position(|(_, action)| *action == rule.action)
        else {
            return;
        };
        self.state.borrow_mut().rule = NewRule {
            editing: Some(id),
            every: rule.every,
            conditions: rule
                .conditions
                .into_iter()
                .map(|(field, pattern)| {
                    let index = RuleField::ALL
                        .iter()
                        .position(|known| *known == field)
                        .unwrap_or_default();
                    (index, pattern)
                })
                .collect(),
            action,
        };
    }

    fn add_rule(&mut self) {
        let rule = self.state.borrow().rule.clone();
        let actions = self.rule_actions();
        let (Some(store), Some((_, action))) = (&mut self.store, actions.get(rule.action)) else {
            return;
        };
        let conditions = rule
            .conditions
            .iter()
            .filter(|(_, pattern)| !pattern.trim().is_empty())
            .filter_map(|(field, pattern)| {
                Some((*RuleField::ALL.get(*field)?, pattern.trim().to_owned()))
            })
            .collect::<Vec<_>>();
        if conditions.is_empty() {
            return;
        }
        let editing = rule.editing;
        let rule = Rule {
            id: editing.unwrap_or_default(),
            every: rule.every,
            conditions,
            action: *action,
        };
        let saved = match editing {
            Some(_) => store.replace_rule(&rule),
            None => store.add_rule(&rule),
        };
        match saved {
            Ok(()) => self.state.borrow_mut().rule = NewRule::default(),
            Err(error) => tracing::warn!("cannot add the rule: {error}"),
        }
    }

    fn send_from(&self, settings: &MailSettings) -> PopUpButton {
        let mut choices = vec![tr!("Account of the selected mailbox")];
        choices.extend(self.accounts.iter().map(|account| account.email.clone()));
        let chosen = self
            .accounts
            .iter()
            .position(|account| account.email.eq_ignore_ascii_case(&settings.send_from))
            .map_or(0, |index| index + 1);
        let state = Rc::clone(&self.state);
        let emails = self
            .accounts
            .iter()
            .map(|account| account.email.clone())
            .collect::<Vec<_>>();
        PopUpButton::new(
            &tr!("Send new messages from"),
            &choices,
            chosen,
            move |index| {
                let mut state = state.borrow_mut();
                state.settings.send_from = index
                    .checked_sub(1)
                    .and_then(|index| emails.get(index).cloned())
                    .unwrap_or_default();
                state.signals.push(Signal::Settings);
            },
        )
    }

    fn composing(&self) -> Form {
        let settings = self.state.borrow().settings.clone();
        Form::new(
            &Page::Composing.title(),
            vec![
                heading(text!("Responding")),
                row(
                    text!("Quote the original message"),
                    toggle(
                        &self.state,
                        &tr!("Quote the original message"),
                        settings.quote,
                        |settings, on| settings.quote = on,
                    ),
                ),
                heading(text!("Addressing")),
                row(
                    text!("Show the Bcc field"),
                    toggle(
                        &self.state,
                        &tr!("Show the Bcc field"),
                        settings.bcc_field,
                        |settings, on| settings.bcc_field = on,
                    ),
                ),
                note(text!("Each account’s signature is set on its page.")),
            ],
        )
    }

    fn account_page(&self) -> Form {
        let Some(account) = self.current() else {
            return Form::new(&self.page_title(), Vec::new());
        };
        let editing = self.state.borrow().editing.clone();
        let remove = Button::new(
            &tr!("Remove Account…"),
            sender(&self.state, Signal::RemoveAccount),
        );
        let description = TextField::new(
            &account.email,
            &editing.description,
            edited(&self.state, Some(Signal::Identity), |editing, text| {
                editing.description = text.to_owned();
            }),
        )
        .named(&tr!("Description"), None);
        let name = TextField::new(
            &tr!("Ann Lee"),
            &editing.name,
            edited(&self.state, Some(Signal::Identity), |editing, text| {
                editing.name = text.to_owned();
            }),
        )
        .named(&tr!("Full name"), None);
        let signature = TextView::new(
            &tr!("No signature"),
            &editing.signature,
            edited(&self.state, Some(Signal::Identity), |editing, text| {
                editing.signature = text.to_owned();
            }),
        )
        .visible_lines(SIGNATURE_LINES)
        .named(&tr!("Signature"));
        let mut save = Button::new(&tr!("Save"), sender(&self.state, Signal::SaveServers));
        save.set_enabled(self.checking.is_none());
        let mut lines = vec![
            row(text!("Use this account"), {
                let state = Rc::clone(&self.state);
                Toggle::new(&tr!("Use this account"), account.enabled, move |on| {
                    state.borrow_mut().signals.push(Signal::Enabled(on));
                })
            }),
            heading(text!("Account Information")),
            row(text!("Description"), description),
            row(text!("Full name"), name),
            row(text!("Email address"), Label::new(&account.email)),
        ];
        if let Some(notes) = &self.notes {
            let used = notes.contains(&account.id);
            let state = Rc::clone(&self.state);
            lines.push(row(
                text!("Also use this account for Notes"),
                Toggle::new(&tr!("Also use this account for Notes"), used, move |on| {
                    state.borrow_mut().signals.push(Signal::Notes(on));
                }),
            ));
        }
        lines.extend([
            heading(text!("Signature")),
            FormLine::Wide(Box::new(signature)),
        ]);
        lines.extend([
            heading(text!("Server Settings")),
            field_row(
                &self.state,
                text!("User name"),
                &editing.user,
                text!("Same as the email address"),
                |editing, text| {
                    editing.user = text.to_owned();
                },
            ),
            field_row(
                &self.state,
                text!("Incoming server (IMAP)"),
                &editing.incoming.0,
                text!("imap.example.com"),
                |editing, text| editing.incoming.0 = text.to_owned(),
            ),
            field_row(
                &self.state,
                text!("Port"),
                &editing.incoming.1,
                text!("Port"),
                |editing, text| editing.incoming.1 = text.to_owned(),
            ),
            row(
                text!("Security"),
                security(&self.state, editing.incoming.2, |editing, index| {
                    editing.incoming.2 = index;
                }),
            ),
            field_row(
                &self.state,
                text!("Outgoing server (SMTP)"),
                &editing.outgoing.0,
                text!("smtp.example.com"),
                |editing, text| editing.outgoing.0 = text.to_owned(),
            ),
            field_row(
                &self.state,
                text!("Port"),
                &editing.outgoing.1,
                text!("Port"),
                |editing, text| editing.outgoing.1 = text.to_owned(),
            ),
            row(
                text!("Security"),
                security(&self.state, editing.outgoing.2, |editing, index| {
                    editing.outgoing.2 = index;
                }),
            ),
        ]);
        if let Some((status, _)) = &self.status {
            lines.push(FormLine::Wide(Box::new(Label::new(status).secondary())));
        }
        lines.push(buttons(vec![save]));
        lines.extend(self.keys_lines(account));
        lines.push(buttons(vec![remove]));
        Form::new(&self.page_title(), lines)
    }

    fn save_settings(&mut self) {
        let settings = self.state.borrow().settings.clone();
        let Some(file) = &self.settings_file else {
            return;
        };
        file.save(&self.saved, &settings);
        self.saved = settings;
        announce(Change::Settings);
    }

    fn save_identity(&mut self) {
        let editing = self.state.borrow().editing.clone();
        let (Some(store), Some(account)) = (
            &self.store,
            self.account_index()
                .and_then(|index| self.accounts.get_mut(index)),
        ) else {
            return;
        };
        account.name = editing.name.trim().to_owned();
        account.signature = editing.signature;
        account.description = editing.description.trim().to_owned();
        match store.update_account(account) {
            Ok(()) => announce(Change::Accounts),
            Err(error) => tracing::warn!("cannot save {}: {error}", account.email),
        }
    }

    fn save_servers(&mut self) {
        let (Some(account), Some(mailroom), Some(store_path)) = (
            self.current().cloned(),
            &self.mailroom,
            self.store_path.clone(),
        ) else {
            return;
        };
        let Some(servers) = self.state.borrow().editing.servers() else {
            self.status = Some((tr!("Enter both server names."), true));
            return;
        };
        if (&servers.user, &servers.imap, &servers.smtp)
            == (&account.user, &account.imap, &account.smtp)
        {
            return;
        }
        self.status = Some((tr!("Checking the account…"), false));
        self.checking = Some(account.id);
        let (id, email, old_host) = (account.id, account.email.clone(), account.imap.host.clone());
        let network = self.network.clone();
        let notifier = mailroom.notifier();
        let spawned = std::thread::Builder::new()
            .name("check-servers".to_owned())
            .spawn(move || {
                let outcome = match Keyring::open(crate::KEYRING)
                    .and_then(|keyring| {
                        Ok((
                            keyring.password(&crate::keyring_key(&email, &old_host))?,
                            keyring,
                        ))
                    })
                    .map_err(crate::error::Error::from)
                {
                    Ok((Some(password), keyring)) => {
                        match check(
                            &servers,
                            &password,
                            &network,
                            &AtomicBool::new(false),
                            |_| {},
                        ) {
                            Outcome::Ready(checked) => {
                                let kept = Store::open(&store_path)
                                    .and_then(|store| store.update_servers(id, &servers))
                                    .and_then(|()| match servers.imap.host == old_host {
                                        true => Ok(()),
                                        false => keyring
                                            .save(
                                                &crate::keyring_key(&email, &servers.imap.host),
                                                &crate::keyring_label(&email),
                                                &password,
                                            )
                                            .and_then(|()| {
                                                keyring
                                                    .forget(&crate::keyring_key(&email, &old_host))
                                            })
                                            .map_err(Into::into),
                                    });
                                match kept {
                                    Ok(()) => {
                                        announce(Change::Accounts);
                                        Outcome::Ready(checked)
                                    }
                                    Err(error) => {
                                        Outcome::Failed(servers, Problem::Saving(error.to_string()))
                                    }
                                }
                            }
                            outcome => outcome,
                        }
                    }
                    Ok((None, _)) => Outcome::Failed(servers, Problem::NoPassword),
                    Err(error) => Outcome::Failed(servers, Problem::Saving(error.to_string())),
                };
                notifier.send(MailEvent::Setup(Box::new(outcome)));
            });
        if let Err(error) = spawned {
            self.checking = None;
            self.status = Some((error.to_string(), true));
        }
    }

    fn checked(&mut self, outcome: Outcome) {
        let Some(id) = self.checking.take() else {
            return;
        };
        let status = match outcome {
            Outcome::Ready(servers) => {
                if let Some(account) = self.accounts.iter_mut().find(|account| account.id == id) {
                    account.user = servers.user;
                    account.imap = servers.imap;
                    account.smtp = servers.smtp;
                }
                (tr!("The server settings were saved."), false)
            }
            Outcome::Failed(_, problem) => (problem.message(), true),
            Outcome::Stopped => return,
        };
        if self.page == Page::Account(id) {
            self.status = Some(status);
        }
    }

    fn confirm_removal(&mut self) {
        let Some(account) = self.current() else {
            return;
        };
        let (state, id) = (Rc::clone(&self.state), account.id);
        let alert = Alert::new(
            &tr!("Remove {email}?", email = account.email.clone()),
            &tr!("Mail forgets this account, its saved password and the copy of its mail on this computer. The mail on the server stays."),
            move |choice| {
                if choice == "remove" {
                    state.borrow_mut().signals.push(Signal::Remove(id));
                }
            },
        )
        .destructive(&tr!("Remove"), "remove")
        .cancel(&tr!("Cancel"), "cancel");
        self.ui.present_sheet(alert);
    }

    fn settle(&mut self) -> bool {
        let signals = std::mem::take(&mut self.state.borrow_mut().signals);
        let mut rebuild = false;
        for signal in signals {
            match signal {
                Signal::Page(key) => self.show_page(&key),
                Signal::AddAccount => announce(Change::AddAccount),
                Signal::Settings => {
                    self.save_settings();
                    if !self.state.borrow().settings.index_decrypted
                        && let Some(store) = &self.store
                        && let Err(error) = store.forget_decrypted()
                    {
                        tracing::warn!("cannot remove decrypted text from search: {error}");
                    }
                }
                Signal::Identity => {
                    self.save_identity();
                    self.refresh_sidebar();
                }
                Signal::Enabled(on) => {
                    if let Some(account) = self
                        .account_index()
                        .and_then(|index| self.accounts.get_mut(index))
                    {
                        account.enabled = on;
                    }
                    self.save_identity();
                }
                Signal::Notes(on) => {
                    if let Some((store, account)) = self.store.as_ref().zip(self.current()) {
                        let id = account.id;
                        match store.set_notes(id, on) {
                            Ok(()) => {
                                if let Some(notes) = &mut self.notes {
                                    notes.retain(|known| *known != id);
                                    notes.extend(on.then_some(id));
                                }
                                announce(Change::Accounts);
                            }
                            Err(error) => {
                                tracing::warn!("cannot change Notes for {}: {error}", account.email)
                            }
                        }
                    }
                }
                Signal::SaveServers => {
                    self.save_servers();
                    rebuild = true;
                }
                Signal::AddRule => {
                    self.add_rule();
                    rebuild = true;
                }
                Signal::AddCondition => {
                    self.state
                        .borrow_mut()
                        .rule
                        .conditions
                        .push((0, String::new()));
                    rebuild = true;
                }
                Signal::Matching(every) => {
                    self.state.borrow_mut().rule.every = every;
                    rebuild = true;
                }
                Signal::RemoveCondition => {
                    let mut state = self.state.borrow_mut();
                    if state.rule.conditions.len() > 1 {
                        state.rule.conditions.pop();
                    }
                    rebuild = true;
                }
                Signal::RemoveRule(id) => {
                    if let Some(store) = &self.store
                        && let Err(error) = store.remove_rule(id)
                    {
                        tracing::warn!("cannot remove the rule: {error}");
                    }
                    let mut state = self.state.borrow_mut();
                    if state.rule.editing == Some(id) {
                        state.rule = NewRule::default();
                    }
                    rebuild = true;
                }
                Signal::EditRule(id) => {
                    self.edit_rule(id);
                    rebuild = true;
                }
                Signal::CancelRule => {
                    self.state.borrow_mut().rule = NewRule::default();
                    rebuild = true;
                }
                Signal::ForgetSenders => {
                    if let Some(store) = &self.store
                        && let Err(error) = store.forget_remote_senders()
                    {
                        tracing::warn!("cannot forget the senders: {error}");
                    }
                    rebuild = true;
                }
                Signal::ForgetIssuers => {
                    if let Some(store) = &self.store
                        && let Err(error) = store.forget_trusted_certificates()
                    {
                        tracing::warn!("cannot forget the issuers: {error}");
                    }
                    rebuild = true;
                }
                Signal::OpenPgpKey(index) => {
                    self.identity.openpgp = index
                        .checked_sub(1)
                        .and_then(|index| self.own_keys.get(index))
                        .map(|key| key.fingerprint.clone())
                        .unwrap_or_default();
                    self.save_keys();
                    rebuild = true;
                }
                Signal::SmimeCertificate(index) => {
                    self.identity.smime = index
                        .checked_sub(1)
                        .and_then(|index| self.own_certificates.get(index))
                        .map(|certificate| certificate.fingerprint.clone())
                        .unwrap_or_default();
                    self.save_keys();
                }
                Signal::SignByDefault(on) => {
                    self.identity.sign = on;
                    self.save_keys();
                }
                Signal::GenerateKey => self.generate_key(),
                Signal::Generate => {
                    if let Some(account) = self.current() {
                        let user_id = crate::message::Address::from(account).full();
                        self.in_background(move |gnupg| {
                            gnupg.generate(&user_id)?;
                            Ok(tr!("The key was generated."))
                        });
                        rebuild = true;
                    }
                }
                Signal::ImportKeys => {
                    self.in_background(|gnupg| {
                        let files = crate::portal::choose_files(&tr!("Import Keys"))
                            .map_err(|error| crate::error::Error::Crypto(error.to_string()))?;
                        for file in &files {
                            let pkcs12 = file.extension().is_some_and(|extension| {
                                extension.eq_ignore_ascii_case("p12")
                                    || extension.eq_ignore_ascii_case("pfx")
                            });
                            match pkcs12 {
                                true => gnupg.import_pkcs12(file)?,
                                false => gnupg.import(&std::fs::read(file)?)?,
                            }
                        }
                        Ok(trn!(
                            "One file was imported.",
                            "{count} files were imported.",
                            count = files.len()
                        ))
                    });
                    rebuild = true;
                }
                Signal::ExportKey => {
                    let fingerprint = self.identity.openpgp.clone();
                    let email = self
                        .current()
                        .map(|account| account.email.clone())
                        .unwrap_or_default();
                    self.in_background(move |gnupg| {
                        let key = gnupg.export(&fingerprint)?;
                        let Some(path) = crate::portal::choose_save_path(
                            &tr!("Export Public Key"),
                            &format!("{email}.asc"),
                        )
                        .map_err(|error| crate::error::Error::Crypto(error.to_string()))?
                        else {
                            return Ok(String::new());
                        };
                        std::fs::write(&path, key)?;
                        Ok(tr!("The public key was exported."))
                    });
                    rebuild = true;
                }
                Signal::RemoveAccount => self.confirm_removal(),
                Signal::Remove(id) => {
                    announce(Change::Remove(id));
                    self.accounts.retain(|account| account.id != id);
                    self.refresh_sidebar();
                    self.choose_account();
                    rebuild = true;
                }
            }
        }
        if rebuild {
            self.rebuild();
        }
        rebuild
    }

    fn layout(&mut self, width: f32, height: f32) {
        let inset = SHEET_INSET as f32;
        let foot = (height - ADD_ACCOUNT_FOOT).max(TOOLBAR_HEIGHT);
        let sidebar = Rect::new(
            0.0,
            TOOLBAR_HEIGHT,
            SIDEBAR_WIDTH,
            (foot - TOOLBAR_HEIGHT).max(0.0),
        );
        let add_account = Rect::new(
            ADD_ACCOUNT_INSET,
            foot + ((ADD_ACCOUNT_FOOT - BUTTON_HEIGHT) / 2.0).round(),
            SIDEBAR_WIDTH - 2.0 * ADD_ACCOUNT_INSET,
            BUTTON_HEIGHT,
        );
        let content = Rect::new(
            SIDEBAR_WIDTH,
            TOOLBAR_HEIGHT,
            (width - SIDEBAR_WIDTH - inset).max(0.0),
            (height - TOOLBAR_HEIGHT - inset).max(0.0),
        );
        let (sidebar_id, content_id, add_id) = (self.sidebar, self.content, self.add_account);
        if let Some(host) = self.ui.widget_as::<FreeLayout>(self.host) {
            host.set_frame(sidebar_id, sidebar);
            host.set_frame(add_id, add_account);
            host.set_frame(content_id, content);
        }
    }
}

impl SettingsView {
    fn render(&mut self, width: u32, height: u32) -> Scene {
        self.layout(width as f32, height as f32);
        let mut scene = self.ui.scene(width, height);
        scene.background = self.ui.context().palette.sheet;
        scene
    }
}

impl View for SettingsView {
    fn scene(&mut self, window: &mut Window) -> Scene {
        window.set_frame_regions(FrameRegions {
            sidebar: SIDEBAR_WIDTH,
            toolbar: TOOLBAR_HEIGHT,
        });
        let title = self.page_title();
        if self.titled.as_ref() != Some(&title) {
            window.set_title(&title);
            self.titled = Some(title);
        }
        let (width, height) = window.size();
        window.set_move_areas(vec![Rect::new(0.0, 0.0, width as f32, TOOLBAR_HEIGHT)]);
        self.render(width, height)
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        let handled = View::event(&mut self.ui, window, event);
        self.settle() || handled
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        self.ui.set_appearance(appearance);
    }

    fn set_active(&mut self, active: bool) {
        self.ui.set_window_active(active);
        if !active {
            return;
        }
        self.load_notes();
        let stored = self
            .settings_file
            .as_ref()
            .map(SettingsFile::load)
            .unwrap_or_default();
        let changed = stored != self.state.borrow().settings;
        if changed {
            self.saved = stored.clone();
            self.state.borrow_mut().settings = stored;
        }
        if self.load_accounts() {
            self.refresh_sidebar();
            self.rebuild();
        } else if changed {
            self.rebuild();
        }
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        self.mailroom.iter().map(Mailroom::fd).collect()
    }

    fn source_ready(&mut self, _window: &mut Window, _index: usize) -> bool {
        let events = self
            .mailroom
            .as_mut()
            .map(Mailroom::take)
            .unwrap_or_default();
        for event in events {
            match event {
                MailEvent::Setup(outcome) => self.checked(*outcome),
                MailEvent::KeysChanged(account, outcome) => self.keys_changed(account, outcome),
                _ => {}
            }
        }
        self.rebuild();
        true
    }

    fn deadline(&self) -> Option<Instant> {
        self.ui.deadline()
    }

    fn animating(&self) -> bool {
        self.ui.is_animating()
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        Some(self.ui.accessibility())
    }

    fn text_input_area(&self) -> Option<Rect> {
        self.ui.text_input_area()
    }
}

#[cfg(test)]
mod tests {
    use super::SettingsView;
    use crate::net::{Security, Server};
    use crate::store::{Account, Store};
    use accesskit::{Action, ActionRequest, Node, Role, TreeId};
    use bande_app::View;
    use bande_toolkit::ui::Event;
    use bande_toolkit::{Appearance, TextSystem};

    fn act(view: &mut SettingsView, action: Action, find: impl Fn(&Node) -> bool) {
        view.render(780, 640);
        let tree = view.accessibility().unwrap();
        let (target, _) = tree.nodes.into_iter().find(|(_, node)| find(node)).unwrap();
        view.ui.perform(&ActionRequest {
            action,
            target_tree: TreeId::ROOT,
            target_node: target,
            data: None,
        });
        view.settle();
    }

    fn labels(view: &mut SettingsView) -> Vec<String> {
        view.render(780, 640);
        let tree = view.accessibility().unwrap();
        tree.nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect()
    }

    #[test]
    fn each_account_has_a_settings_page_whose_description_names_it_in_the_sidebar() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("mail.sqlite3");
        let store = Store::open(&path).unwrap();
        let server = Server {
            host: "127.0.0.1".to_owned(),
            port: 1,
            security: Security::Plain,
        };
        let email = "ann@bande.test".to_owned();
        let id = store
            .add_account(&Account {
                id: 0,
                name: "Ann".to_owned(),
                email: email.clone(),
                user: email.clone(),
                imap: server.clone(),
                smtp: server,
                signature: String::new(),
                enabled: true,
                description: String::new(),
            })
            .unwrap();
        let mut view = SettingsView::new(Ok(path), Appearance::default(), TextSystem::new());
        let shown = labels(&mut view);
        for page in [
            "General",
            "Reading",
            "Composing",
            "Privacy",
            "Rules",
            &email,
            "Add Account…",
        ] {
            assert!(
                shown.iter().any(|label| label == page),
                "no {page} in {shown:?}"
            );
        }

        act(&mut view, Action::Click, |node| {
            node.label() == Some(&email) && node.role() != Role::Label
        });
        assert!(
            labels(&mut view)
                .iter()
                .any(|label| label == "Remove Account…")
        );
        act(&mut view, Action::Focus, |node| {
            node.role() == Role::TextInput && node.placeholder() == Some(&email)
        });
        view.ui.handle(&Event::Commit("Work".to_owned()));
        view.settle();
        assert_eq!(store.account(id).unwrap().unwrap().description, "Work");
        assert!(labels(&mut view).iter().any(|label| label == "Work"));
    }
}
