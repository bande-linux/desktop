use bande_intents::{Intent, List, Name, Ref, Refs, Text, Thing, Words};
use bande_l10n::text;

pub const NOTES: usize = 64 * 1024;

/// Software that can be installed: a Debian package or a Flatpak, from a source already set up.
#[derive(Thing)]
#[thing(id = "software.package", title = text!("Package"))]
pub struct Package {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(foreign)]
    pub summary: Option<Text<1024>>,
    #[thing(foreign, content)]
    pub notes: Option<Text<NOTES>>,
    /// The installed version, else the one that would be installed.
    pub version: Option<Text<255>>,
    /// Bytes: what it takes up when it is installed, else what installing it downloads.
    pub size: Option<i64>,
    #[thing(find)]
    pub installed: Option<bool>,
    /// Whether installing it needs a restart.
    pub restart: Option<bool>,
    pub source: Option<Name>,
    /// What a Flatpak may reach outside its sandbox.
    pub permissions: Option<List<Text<64>, 32>>,
}

/// A newer version of an installed package.
#[derive(Thing)]
#[thing(id = "software.update", title = text!("Update"))]
pub struct Update {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub package: Option<Ref<Package>>,
    #[thing(find)]
    pub version: Option<Text<255>>,
    /// Bytes to download.
    #[thing(find)]
    pub size: Option<i64>,
    /// Whether it is installed while the computer restarts.
    #[thing(find)]
    pub restart: Option<bool>,
}

/// Find apps in the catalogue of the sources that are set up, by words of their names, and of
/// their descriptions when those may be read.
#[derive(Intent)]
#[intent(id = "software.find", title = text!("Find Apps"), effects = [Read, ReadForeign])]
pub struct Find {
    pub text: Option<Text<256>>,
    pub installed: Option<bool>,
}

/// Find the updates already known, without asking the sources for new ones.
#[derive(Intent)]
#[intent(id = "software.find_update", title = text!("Find Updates"), effects = [Read])]
pub struct FindUpdate {}

/// Get packages: their versions, sizes, sources and permissions, and their descriptions.
#[derive(Intent)]
#[intent(id = "software.get", title = text!("Get Packages"), effects = [Read, ReadForeign])]
pub struct Get {
    pub packages: Refs<Package>,
    pub properties: List<Text<64>, 16>,
}

/// Install packages from the sources already set up, in one go; the system asks for an
/// administrator when it needs one.
#[derive(Intent)]
#[intent(id = "software.install", title = text!("Install"), effects = [Critical], undo)]
pub struct Install {
    pub packages: Refs<Package>,
}

/// Remove packages, with everything that has to go with them.
#[derive(Intent)]
#[intent(id = "software.remove", title = text!("Remove"), effects = [Critical], undo)]
pub struct Remove {
    pub packages: Refs<Package>,
    /// Keep a Flatpak's own files in the home folder.
    pub keep_data: bool,
}

/// What to do after installing the updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Then {
    Nothing,
    Restart,
    ShutDown,
}

/// Install the updates of packages, with everything that goes with them; the ones that only a
/// restart can apply are staged for it.
#[derive(Intent)]
#[intent(
    id = "software.install_update",
    title = text!("Install Updates"),
    effects = [Critical]
)]
pub struct InstallUpdate {
    /// The updates to install; all of them when left out.
    pub updates: Option<Refs<Update>>,
    pub then: Option<Then>,
}

/// Show a package's page in Software.
#[derive(Intent)]
#[intent(
    id = "software.open",
    title = text!("Show in Software"),
    effects = [Show],
    phrases = [phrase(text!("open {package}"))]
)]
pub struct Open {
    pub package: Ref<Package>,
}

/// Find packages and runtimes that nothing needs anymore.
#[derive(Intent)]
#[intent(id = "software.find_unused", title = text!("Find Unused Packages"), effects = [Read])]
pub struct FindUnused {
    pub text: Option<Text<256>>,
}

/// Remove packages that nothing needs anymore, with everything only they needed.
#[derive(Intent)]
#[intent(
    id = "software.remove_unused",
    title = text!("Remove Unused Packages"),
    effects = [Critical]
)]
pub struct RemoveUnused {
    pub packages: Refs<Package>,
}

/// Ask the sources what is new: refreshes the package lists, the catalogue and the updates.
#[derive(Intent)]
#[intent(id = "software.start_check", title = text!("Check for Updates"), effects = [Disrupt])]
pub struct StartCheck {}
