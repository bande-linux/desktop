pub mod devices {
    use bande_intents::{Intent, Level, List, Name, Ref, Refs, Text, Thing, Words};
    use bande_l10n::text;

    /// A Bluetooth device this computer has paired with or seen nearby.
    #[derive(Thing)]
    #[thing(id = "devices.device", title = text!("Device"))]
    pub struct Device {
        pub reference: Ref<Self>,
        pub title: Name,
        #[thing(find)]
        pub name: Option<Name>,
        #[thing(find)]
        pub kind: Option<Kind>,
        #[thing(find)]
        pub connected: Option<bool>,
        /// Whether it is paired, so that it can be connected to.
        #[thing(find)]
        pub known: Option<bool>,
        #[thing(find)]
        pub battery: Option<Level>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
    pub enum Kind {
        Sound,
        Input,
        Phone,
        Other,
    }

    /// Find devices by name and kind; with `nearby`, search for a while for those nearby first.
    #[derive(Intent)]
    #[intent(id = "devices.find", title = text!("Find Devices"), effects = [Read, Disrupt])]
    pub struct Find {
        pub text: Option<Text<256>>,
        pub kind: Option<Kind>,
        pub nearby: Option<bool>,
    }

    /// Get properties of devices.
    #[derive(Intent)]
    #[intent(id = "devices.get", title = text!("Get Devices"), effects = [Read])]
    pub struct Get {
        pub devices: Refs<Device>,
        pub properties: List<Text<64>, 32>,
    }

    /// Connect a paired device.
    #[derive(Intent)]
    #[intent(
        id = "devices.connect",
        title = text!("Connect"),
        effects = [Change, Disrupt],
        undo,
        phrases = [phrase(text!("connect {device}"))]
    )]
    pub struct Connect {
        pub device: Ref<Device>,
    }

    /// Disconnect a paired device.
    #[derive(Intent)]
    #[intent(
        id = "devices.disconnect",
        title = text!("Disconnect"),
        effects = [Change, Disrupt],
        undo
    )]
    pub struct Disconnect {
        pub device: Ref<Device>,
    }
}

pub mod print {
    use bande_intents::{Between, Intent, List, Name, Ref, Referent, Refs, Text, Thing, Words};
    use bande_l10n::text;

    pub const KEYWORD_BYTES: usize = 64;
    pub const LISTED: usize = 64;
    pub const TITLE_BYTES: usize = 255;

    /// A file of the files owner.
    pub struct File;

    impl Referent for File {
        const TYPES: &'static [&'static str] = &["files.file"];
    }

    /// A printer the print service knows: one on the network, by address, or a CUPS queue.
    #[derive(Thing)]
    #[thing(id = "print.printer", title = text!("Printer"))]
    pub struct Printer {
        pub reference: Ref<Self>,
        pub title: Name,
        #[thing(find)]
        pub name: Option<Name>,
        #[thing(find)]
        pub state: Option<State>,
        /// Why it is in its state, as IPP's `printer-state-reasons` keywords.
        #[thing(find)]
        pub reasons: Option<List<Text<KEYWORD_BYTES>, LISTED>>,
        /// The paper it takes, as PWG media names.
        pub paper: Option<List<Text<KEYWORD_BYTES>, LISTED>>,
        #[thing(find)]
        pub default: Option<bool>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
    pub enum State {
        Ready,
        Printing,
        Stopped,
    }

    /// A print job of this person that has not finished.
    #[derive(Thing)]
    #[thing(id = "print.job", title = text!("Print Job"))]
    pub struct Job {
        pub reference: Ref<Self>,
        #[thing(foreign)]
        pub title: Text<TITLE_BYTES>,
        #[thing(find)]
        pub state: Option<JobState>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
    pub enum JobState {
        Waiting,
        Printing,
        Stopped,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
    pub enum Sides {
        One,
        Two,
    }

    /// Find printers by name; with `nearby`, search the network for a while first.
    #[derive(Intent)]
    #[intent(
        id = "print.find_printer",
        title = text!("Find Printers"),
        effects = [Read, Disrupt]
    )]
    pub struct FindPrinter {
        pub text: Option<Text<256>>,
        pub nearby: Option<bool>,
    }

    /// Find the print jobs that have not finished, of one printer or of all.
    #[derive(Intent)]
    #[intent(
        id = "print.find_job",
        title = text!("Find Print Jobs"),
        effects = [Read, ReadForeign]
    )]
    pub struct FindJob {
        pub printer: Option<Ref<Printer>>,
    }

    /// Get properties of printers.
    #[derive(Intent)]
    #[intent(id = "print.get_printer", title = text!("Get Printers"), effects = [Read])]
    pub struct GetPrinter {
        pub printers: Refs<Printer>,
        pub properties: List<Text<64>, 32>,
    }

    /// Print a PDF file; without a printer, on the default one.
    #[derive(Intent)]
    #[intent(id = "print.start", title = text!("Print"), effects = [Send])]
    pub struct Start {
        pub file: Ref<File>,
        pub printer: Option<Ref<Printer>>,
        pub copies: Option<Between<1, 999>>,
        /// The pages to print, as `1-3,7`; without them, all.
        pub pages: Option<Text<256>>,
        pub sides: Option<Sides>,
        /// A PWG media name the printer takes, as `iso_a4_210x297mm`.
        pub paper: Option<Text<KEYWORD_BYTES>>,
        pub colour: Option<bool>,
    }

    /// Cancel a print job.
    #[derive(Intent)]
    #[intent(id = "print.cancel_job", title = text!("Cancel Print Job"), effects = [Disrupt])]
    pub struct CancelJob {
        pub job: Ref<Job>,
    }
}
