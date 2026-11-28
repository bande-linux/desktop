use std::cell::RefCell;
use std::fs;
use std::marker::PhantomData;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use accesskit::TreeUpdate;
use bande_app::View;
use bande_inbox::Inbox;
use bande_toolkit::ui::Ui;
use bande_toolkit::{Appearance, Rect, Scene, Window, WindowEvent};
use bande_watch::{Changes, FolderWatch};
use bande_xdg::Saver;

pub trait Stored: Clone + PartialEq + Default + 'static {
    const FILE: &'static str;

    fn parse(text: &str) -> Self;

    fn to_text(&self) -> String;

    fn load(folder: &Path) -> Self {
        fs::read_to_string(folder.join(Self::FILE))
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }
}

pub type Shared<S> = Rc<RefCell<S>>;

/// An app's settings file, written off the window's thread through the process's one
/// [`Saver`] of it. A save writes only the settings that changed, onto the file as it is then,
/// so changes from other windows and processes stay.
pub struct SettingsFile<S: Stored> {
    saver: Saver,
    stored: PhantomData<S>,
}

fn set_pairs(text: &str, changed: &[(String, String)], removed: &[String]) -> String {
    let mut written = Vec::new();
    let mut out = String::new();
    for line in text.lines() {
        let key = line.split_once('=').map(|(key, _)| key.trim());
        match key.and_then(|key| changed.iter().find(|(changed, _)| changed == key)) {
            Some((key, value)) => {
                out.push_str(&format!("{key} = {value}\n"));
                written.push(key.clone());
            }
            None if key.is_some_and(|key| removed.iter().any(|removed| removed == key)) => {}
            None => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    for (key, value) in changed {
        if !written.contains(key) {
            out.push_str(&format!("{key} = {value}\n"));
        }
    }
    out
}

impl<S: Stored> SettingsFile<S> {
    pub fn in_folder(folder: &Path) -> Self {
        Self {
            saver: Saver::of(&folder.join(S::FILE)),
            stored: PhantomData,
        }
    }

    /// The settings as stored, with the changes still on their way to the file.
    pub fn load(&self) -> S {
        match self.saver.read() {
            Ok(text) => S::parse(&text),
            Err(error) => {
                tracing::warn!("cannot read {}: {error}", S::FILE);
                S::default()
            }
        }
    }

    /// Writes the settings that differ between `before` and `after`.
    pub fn save(&self, before: &S, after: &S) {
        let (before, after) = (before.to_text(), after.to_text());
        let old: Vec<(&str, &str)> = pairs(&before).collect();
        let new: Vec<(&str, &str)> = pairs(&after).collect();
        let changed: Vec<(String, String)> = new
            .iter()
            .filter(|pair| !old.contains(pair))
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        let removed: Vec<String> = old
            .iter()
            .filter(|(key, _)| !new.iter().any(|(new, _)| new == key))
            .map(|(key, _)| (*key).to_owned())
            .collect();
        if changed.is_empty() && removed.is_empty() {
            return;
        }
        self.saver
            .change(move |text| set_pairs(text, &changed, &removed));
    }
}

pub fn settings_folder() -> Option<PathBuf> {
    bande_xdg::config_home().map(|config| config.join("bande"))
}

pub fn pairs(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
}

pub fn flag(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

pub struct SettingsWatch {
    _watch: FolderWatch,
    changes: Inbox<()>,
}

impl SettingsWatch {
    pub fn start(folder: &Path, file: &'static str) -> Option<Self> {
        let started = fs::create_dir_all(folder).and_then(|()| {
            let changes = Inbox::new()?;
            let changed = changes.outbox();
            let watch = FolderWatch::spawn(Changes::Saved, move |paths| {
                if paths
                    .iter()
                    .any(|path| path.file_name().is_some_and(|name| name == file))
                {
                    changed.send(());
                }
            })?;
            watch.watch(folder)?;
            Ok(Self {
                _watch: watch,
                changes,
            })
        });
        started
            .inspect_err(|error| tracing::warn!("cannot follow the settings: {error}"))
            .ok()
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.changes.fd()
    }

    pub fn drain(&mut self) -> bool {
        !self.changes.drain().is_empty()
    }
}

pub type Build<S> = fn(Appearance, &Shared<S>) -> Ui;

pub struct SettingsWindow<S: Stored> {
    ui: Ui,
    settings: Shared<S>,
    saved: S,
    file: Option<SettingsFile<S>>,
    watch: Option<SettingsWatch>,
    build: Build<S>,
}

impl<S: Stored> SettingsWindow<S> {
    pub fn new(appearance: Appearance, folder: Option<PathBuf>, build: Build<S>) -> Self {
        let file: Option<SettingsFile<S>> = folder.as_deref().map(SettingsFile::in_folder);
        let saved = file.as_ref().map(SettingsFile::load).unwrap_or_default();
        let settings = Rc::new(RefCell::new(saved.clone()));
        let watch = folder
            .as_deref()
            .and_then(|folder| SettingsWatch::start(folder, S::FILE));
        Self {
            ui: build(appearance, &settings),
            settings,
            saved,
            file,
            watch,
            build,
        }
    }

    pub fn settings(&self) -> S {
        self.settings.borrow().clone()
    }

    /// The window's controls, for presenting a sheet over them.
    pub fn ui_mut(&mut self) -> &mut Ui {
        &mut self.ui
    }

    pub fn follow(&mut self, appearance: Appearance) -> bool {
        let Some(file) = &self.file else {
            return false;
        };
        let stored = file.load();
        if stored == self.saved {
            return false;
        }
        self.saved = stored.clone();
        *self.settings.borrow_mut() = stored;
        self.ui = (self.build)(appearance, &self.settings);
        true
    }

    fn save(&mut self) {
        let settings = self.settings();
        if settings == self.saved {
            return;
        }
        if let Some(file) = &self.file {
            file.save(&self.saved, &settings);
            self.saved = settings;
        }
    }
}

impl<S: Stored> View for SettingsWindow<S> {
    fn scene(&mut self, window: &mut Window) -> Scene {
        let (width, height) = window.size();
        let mut scene = self.ui.scene(width, height);
        scene.background = window.appearance().palette().sheet;
        scene
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        let handled = View::event(&mut self.ui, window, event);
        self.save();
        handled
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        self.ui.set_appearance(appearance);
    }

    fn set_active(&mut self, active: bool) {
        self.ui.set_window_active(active);
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        self.watch.iter().map(SettingsWatch::fd).collect()
    }

    fn source_ready(&mut self, window: &mut Window, _index: usize) -> bool {
        if let Some(watch) = &mut self.watch {
            watch.drain();
        }
        self.follow(window.appearance())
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
    #![allow(clippy::expect_used)]

    use super::*;

    #[derive(Debug, Clone, Default, PartialEq)]
    struct Pair {
        first: String,
        second: String,
    }

    impl Stored for Pair {
        const FILE: &'static str = "pair.conf";

        fn parse(text: &str) -> Self {
            let mut pair = Self::default();
            for (key, value) in pairs(text) {
                match key {
                    "first" => pair.first = value.to_owned(),
                    "second" => pair.second = value.to_owned(),
                    _ => {}
                }
            }
            pair
        }

        fn to_text(&self) -> String {
            format!("first = {}\nsecond = {}\n", self.first, self.second)
        }
    }

    #[test]
    fn two_windows_and_another_process_each_keep_the_setting_they_changed() {
        let folder = tempfile::tempdir().expect("temporary folder");
        let path = folder.path().join(Pair::FILE);
        std::fs::write(&path, "first = a\nsecond = a\nthird = a\n").expect("first text");
        let (main, settings) = (
            SettingsFile::<Pair>::in_folder(folder.path()),
            SettingsFile::<Pair>::in_folder(folder.path()),
        );
        let stale = main.load();
        let window = settings.load();
        settings.save(
            &window,
            &Pair {
                second: "window".to_owned(),
                ..window.clone()
            },
        );
        assert_eq!(
            main.load().second,
            "window",
            "a reload sees a change on its way"
        );
        main.save(
            &stale,
            &Pair {
                first: "main".to_owned(),
                ..stale.clone()
            },
        );
        bande_xdg::change_file(&path, |text| Ok(text.replace("third = a", "third = other")))
            .expect("another process's change");
        drop((main, settings));
        let wanted = "first = main\nsecond = window\nthird = other\n";
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read_to_string(&path).ok().as_deref() != Some(wanted) {
            assert!(std::time::Instant::now() < until, "all three changes land");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
