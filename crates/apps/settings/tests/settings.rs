#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use bande_config::SoftwareUpdates;
use bande_config::{Config, ConfigService, ConfigStore};
use bande_intents::Receipt;
use bande_settings::{
    ActivityCommand, Agent, AgentPermission, AgentsCommand, AgentsState, Command, Display,
    LocaleState, Logged, Mode, PaneId, Problem, ScreenSharing, SettingId, SettingsClient,
    SettingsView, SharingCommand, SharingState, SpellingCommand, SpellingState, Update, Value,
};
use bande_test_bus::SessionBus;
use bande_toolkit::ui::{Event, Key, Modifiers};
use bande_toolkit::{Palette, Scheme, TextSystem};

const SIZE: (u32, u32) = (900, 720);

fn press(view: &mut SettingsView, key: Key) {
    view.handle(&Event::Key {
        key,
        modifiers: Modifiers::default(),
    });
    view.scene(SIZE.0, SIZE.1);
}

fn search(query: &str) -> SettingsView {
    let mut view = SettingsView::new(Palette::for_scheme(Scheme::Light), TextSystem::new());
    view.set_displays(vec![Display::default()]);
    view.set_value(SettingId::BarFloating, Value::Flag(false));
    view.set_value(SettingId::NightLight, Value::Flag(false));
    view.scene(SIZE.0, SIZE.1);
    for character in query.chars() {
        press(&mut view, Key::Character(character));
    }
    view
}

#[test]
fn moved_settings_are_found_in_their_pane() {
    for (query, pane) in [
        ("sleep after", PaneId::Power),
        ("lock screen", PaneId::PrivacySecurity),
        ("recent files", PaneId::PrivacySecurity),
        ("send report", PaneId::Diagnostics),
        ("saved passwords", PaneId::Passwords),
        ("automatic updates", PaneId::SoftwareUpdate),
        ("primary button", PaneId::Mouse),
        ("tap to click", PaneId::Trackpad),
        ("show desktop", PaneId::Trackpad),
        ("spacing", PaneId::Bar),
        ("variable refresh", PaneId::Displays),
        ("warmth", PaneId::Displays),
    ] {
        assert_eq!(
            search(query).visible_panes().first(),
            Some(&pane),
            "{query}"
        );
    }
    let mut warmth = search("warmth");
    press(&mut warmth, Key::Enter);
    assert_eq!(warmth.focused_setting(), Some(SettingId::NightLight));
    let mut spacing = search("spacing");
    press(&mut spacing, Key::Enter);
    assert_eq!(spacing.focused_setting(), Some(SettingId::BarFloating));
    let panes = search("").visible_panes();
    for (first, next) in [
        (PaneId::Users, PaneId::Passwords),
        (PaneId::Keyboard, PaneId::Mouse),
        (PaneId::Mouse, PaneId::Trackpad),
    ] {
        assert!(
            panes
                .windows(2)
                .any(|pair| pair == [first, next].as_slice()),
            "{first:?} comes right before {next:?}"
        );
    }
    let mut desktop = bande_settings_panes::panes();
    bande_settings_panes::without_battery(&mut desktop);
    for (query, setting) in [
        ("sleep on battery", SettingId::BatterySleepAfter),
        ("lid is closed", SettingId::LidOnPower),
        ("battery level", SettingId::BatteryLevel),
    ] {
        assert!(
            bande_settings_panes::search(&desktop, query)
                .iter()
                .all(|hit| hit.setting(setting).is_none()),
            "{query}"
        );
    }
    assert_eq!(
        PaneId::from_keyword("software-update"),
        Some(PaneId::SoftwareUpdate)
    );
    assert_eq!(PaneId::from_keyword("passwords"), Some(PaneId::Passwords));
}

#[test]
fn a_report_is_described_while_the_pane_updates_and_sent_from_the_keyboard() {
    let mut view = SettingsView::new(Palette::for_scheme(Scheme::Light), TextSystem::new());
    view.scene(SIZE.0, SIZE.1);
    view.select_pane(PaneId::Diagnostics);
    view.scene(SIZE.0, SIZE.1);
    let (field, _) = node_labelled(&view, "What happened? (optional)").expect("a description");
    view.perform(&accesskit::ActionRequest {
        action: accesskit::Action::Focus,
        target_tree: accesskit::TreeId::ROOT,
        target_node: field,
        data: None,
    });
    for character in "It".chars() {
        press(&mut view, Key::Character(character));
    }
    view.apply(vec![Update::ReportFailed]);
    for character in " hung".chars() {
        press(&mut view, Key::Character(character));
    }
    assert!(shows(&view, "Couldn’t prepare the report. Try again."));
    view.take_commands();
    press(&mut view, Key::Tab);
    press(&mut view, Key::Enter);
    let commands = format!("{:?}", view.take_commands());
    assert!(!commands.contains("Create"), "{commands}");
    press(&mut view, Key::Tab);
    press(&mut view, Key::Space);
    let commands = format!("{:?}", view.take_commands());
    assert!(commands.contains("Create(\"It hung\", Send)"), "{commands}");
    assert!(shows(&view, "Preparing the report…"));
}

#[test]
fn a_setting_found_by_search_and_changed_from_the_keyboard_is_written_to_the_config_file() {
    let bus = SessionBus::start().expect("dbus-daemon");
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("bande").join("config.kdl");
    let _service = ConfigService::start(
        &bus.connect().expect("service connection"),
        &path,
        Arc::new(ConfigStore::default()),
        |_| {},
    )
    .expect("config service");
    let client = SettingsClient::connect(&bus.connect().expect("client connection"))
        .expect("settings client");
    let mut view = SettingsView::new(Palette::for_scheme(Scheme::Light), TextSystem::new());
    view.scene(SIZE.0, SIZE.1);
    view.set_value(
        SettingId::KeyRepeatRate,
        client.get(SettingId::KeyRepeatRate).expect("repeat rate"),
    );

    for character in "repeat rate".chars() {
        press(&mut view, Key::Character(character));
    }
    assert_eq!(view.visible_panes(), [PaneId::Keyboard]);
    press(&mut view, Key::Enter);
    assert_eq!(view.focused_setting(), Some(SettingId::KeyRepeatRate));
    press(&mut view, Key::Right);
    for command in view.take_commands() {
        if let Command::Set(id, value) = command {
            client.set(id, &value).expect("set");
        }
    }

    let written =
        Config::parse(&std::fs::read_to_string(&path).expect("config.kdl")).expect("valid config");
    assert_eq!(written.keyboard.repeat_rate, 30);
    assert_eq!(
        client.get(SettingId::KeyRepeatRate).expect("repeat rate"),
        Value::Number(30)
    );

    client
        .set(
            SettingId::AutomaticUpdates,
            &Value::Keyword("install".to_owned()),
        )
        .expect("set automatic updates");
    let written =
        Config::parse(&std::fs::read_to_string(&path).expect("config.kdl")).expect("valid config");
    assert_eq!(written.software_updates, SoftwareUpdates::Install);
}

fn node_labelled(view: &SettingsView, label: &str) -> Option<(accesskit::NodeId, accesskit::Role)> {
    view.accessibility()
        .nodes
        .into_iter()
        .find(|(_, node)| node.label() == Some(label))
        .map(|(id, node)| (id, node.role()))
}

fn shows(view: &SettingsView, text: &str) -> bool {
    view.accessibility().nodes.iter().any(|(_, node)| {
        [node.label(), node.value(), node.description()]
            .into_iter()
            .flatten()
            .any(|shown| shown.contains(text))
    })
}

#[test]
fn screen_sharing_without_a_password_asks_for_one_and_a_failure_stays_next_to_the_switch() {
    let mut view = SettingsView::new(Palette::for_scheme(Scheme::Light), TextSystem::new());
    view.select_pane(PaneId::Sharing);
    view.take_commands();
    view.apply(vec![Update::Sharing(SharingState {
        screen: Some(ScreenSharing::default()),
        ..SharingState::default()
    })]);
    view.scene(SIZE.0, SIZE.1);

    let (switch, role) = node_labelled(&view, "Screen Sharing").expect("the switch");
    assert_eq!(role, accesskit::Role::Switch);
    view.perform(&accesskit::ActionRequest {
        action: accesskit::Action::Click,
        target_tree: accesskit::TreeId::ROOT,
        target_node: switch,
        data: None,
    });
    view.scene(SIZE.0, SIZE.1);
    assert!(
        shows(&view, "Choose a password for Screen Sharing"),
        "switching on without a password asks for one"
    );
    assert!(view.take_commands().is_empty(), "nothing is turned on yet");

    view.handle(&Event::Commit("short".to_owned()));
    press(&mut view, Key::Enter);
    assert!(shows(&view, "Use at least 8 characters."));
    assert!(view.take_commands().is_empty());

    view.handle(&Event::Commit("long enough".to_owned()));
    press(&mut view, Key::Enter);
    assert_eq!(
        view.take_commands(),
        [Command::Sharing(SharingCommand::TurnOnWithPassword(
            "long enough".to_owned()
        ))]
    );
    assert!(shows(&view, "Turning on…"));

    view.apply(vec![Update::Sharing(SharingState {
        screen: Some(ScreenSharing {
            password_set: true,
            ..ScreenSharing::default()
        }),
        screen_problem: Some(Problem::NotStarted),
        ..SharingState::default()
    })]);
    view.scene(SIZE.0, SIZE.1);
    assert!(
        shows(&view, "Screen Sharing didn’t start."),
        "the reason stays next to the switch"
    );
    let switch = view
        .accessibility()
        .nodes
        .into_iter()
        .find(|(_, node)| {
            node.label() == Some("Screen Sharing") && node.role() == accesskit::Role::Switch
        })
        .map(|(_, node)| node.toggled());
    assert_eq!(
        switch,
        Some(Some(accesskit::Toggled::False)),
        "the switch is off again"
    );
}

fn switch_state(view: &SettingsView, label: &str) -> Option<accesskit::Toggled> {
    view.accessibility()
        .nodes
        .into_iter()
        .find(|(_, node)| node.label() == Some(label) && node.role() == accesskit::Role::Switch)
        .and_then(|(_, node)| node.toggled())
}

#[test]
fn a_spelling_switch_turns_before_the_service_answers_and_back_with_the_reason_when_it_fails() {
    let label = "Correct spelling automatically";
    let mut view = SettingsView::new(Palette::for_scheme(Scheme::Light), TextSystem::new());
    view.apply(vec![Update::Locale(Some(LocaleState::default()))]);
    view.select_pane(PaneId::LanguageTime);
    view.take_commands();
    view.scene(SIZE.0, SIZE.1);
    let (switch, _) = view
        .accessibility()
        .nodes
        .into_iter()
        .find(|(_, node)| node.label() == Some(label) && node.role() == accesskit::Role::Switch)
        .expect("the switch");

    view.perform(&accesskit::ActionRequest {
        action: accesskit::Action::Click,
        target_tree: accesskit::TreeId::ROOT,
        target_node: switch,
        data: None,
    });
    view.scene(SIZE.0, SIZE.1);
    assert_eq!(
        switch_state(&view, label),
        Some(accesskit::Toggled::False),
        "the next frame shows the switch off"
    );
    assert_eq!(
        view.take_commands(),
        [Command::Spelling(SpellingCommand::Switch(
            "autocorrect".to_owned(),
            false
        ))]
    );

    view.apply(vec![
        Update::PaneFailed(
            PaneId::LanguageTime,
            "Couldn’t make this change.".to_owned(),
        ),
        Update::Spelling(SpellingState::default()),
    ]);
    view.scene(SIZE.0, SIZE.1);
    assert_eq!(switch_state(&view, label), Some(accesskit::Toggled::True));
    assert!(shows(&view, "Couldn’t make this change."));
}

#[test]
fn a_sharing_switch_turns_before_the_helper_answers_and_back_with_the_reason_when_it_fails() {
    let label = "Remote Login";
    let mut view = SettingsView::new(Palette::for_scheme(Scheme::Light), TextSystem::new());
    view.select_pane(PaneId::Sharing);
    let off = SharingState {
        ssh_installed: true,
        ..SharingState::default()
    };
    view.apply(vec![Update::Sharing(off.clone())]);
    view.take_commands();
    view.scene(SIZE.0, SIZE.1);
    let (switch, _) = view
        .accessibility()
        .nodes
        .into_iter()
        .find(|(_, node)| node.label() == Some(label) && node.role() == accesskit::Role::Switch)
        .expect("the switch");

    view.perform(&accesskit::ActionRequest {
        action: accesskit::Action::Click,
        target_tree: accesskit::TreeId::ROOT,
        target_node: switch,
        data: None,
    });
    view.scene(SIZE.0, SIZE.1);
    assert_eq!(
        switch_state(&view, label),
        Some(accesskit::Toggled::True),
        "the next frame shows the switch on"
    );
    assert_eq!(
        view.take_commands(),
        [Command::Sharing(SharingCommand::RemoteLogin(true))]
    );

    view.apply(vec![Update::Sharing(SharingState {
        problem: Some(Problem::Failed),
        ..off
    })]);
    view.scene(SIZE.0, SIZE.1);
    assert_eq!(switch_state(&view, label), Some(accesskit::Toggled::False));
    assert!(shows(&view, "That change didn’t go through."));
}

fn bus_clients(bus: &zbus::blocking::Connection) -> usize {
    let names: Vec<String> = bus
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )
        .and_then(|reply| reply.body().deserialize())
        .expect("the bus's names");
    names.iter().filter(|name| name.starts_with(':')).count()
}

fn wait_for_clients(bus: &zbus::blocking::Connection, count: usize) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < until {
        if bus_clients(bus) == count {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

#[test]
fn the_spelling_threads_end_and_leave_the_bus_when_the_view_goes_away() {
    let bus = zbus::blocking::Connection::session().expect("the test bus");
    let alone = bus_clients(&bus);
    let (_feed, updates) = bande_settings::feed().expect("an update feed");
    let spelling = bande_settings::follow_spelling(updates);
    assert!(
        wait_for_clients(&bus, alone + 1),
        "Spelling connects to the bus"
    );
    drop(spelling);
    assert!(
        wait_for_clients(&bus, alone),
        "Spelling's connection closes once its view has gone"
    );
}

#[test]
fn two_displays_of_one_model_are_told_apart_and_arranged_from_the_keyboard() {
    let mode = Mode {
        width: 1920,
        height: 1080,
        millihertz: 60_000,
    };
    let display = |connector: &str, x| Display {
        connector: connector.to_owned(),
        identity: format!("Example 24 {connector}"),
        make: "Example".to_owned(),
        model: "24".to_owned(),
        modes: vec![mode],
        current: Some(mode),
        position: (x, 0),
        scale: 1.0,
        rotation: 0,
        hdr: false,
    };
    let mut view = SettingsView::new(Palette::for_scheme(Scheme::Light), TextSystem::new());
    view.set_displays(vec![display("DP-1", 0), display("DP-2", 1920)]);
    view.select_pane(PaneId::Displays);
    view.take_commands();
    view.scene(SIZE.0, SIZE.1);
    assert!(shows(&view, "Example 24 (DP-1)") && shows(&view, "Example 24 (DP-2)"));
    let uses = view
        .accessibility()
        .nodes
        .iter()
        .filter(|(_, node)| node.label() == Some("Use as"))
        .count();
    assert!(uses >= 2, "each display has its own choice of use");

    let (arrangement, _) = node_labelled(&view, "Arrangement").expect("the arrangement");
    view.perform(&accesskit::ActionRequest {
        action: accesskit::Action::Focus,
        target_tree: accesskit::TreeId::ROOT,
        target_node: arrangement,
        data: None,
    });
    press(&mut view, Key::Down);
    let moved = view
        .take_commands()
        .into_iter()
        .find_map(|command| match command {
            Command::Arrangement(placements) => Some(placements),
            _ => None,
        });
    let places: Vec<(i32, i32, bool)> = moved
        .expect("the second display moves")
        .iter()
        .map(|placement| (placement.x, placement.y, placement.main))
        .collect();
    assert_eq!(places, [(0, 0, true), (0, 1080, false)]);
}

#[test]
fn what_was_changed_is_listed_in_activity_and_undone_from_the_keyboard() {
    let mut view = SettingsView::new(Palette::for_scheme(Scheme::Light), TextSystem::new());
    view.scene(SIZE.0, SIZE.1);
    view.select_pane(PaneId::Activity);
    assert!(
        view.take_commands()
            .contains(&Command::Activity(ActivityCommand::Refresh))
    );
    view.apply(vec![Update::Activity(vec![Receipt {
        receipt: "settings:1".to_owned(),
        intent: "settings.set".to_owned(),
        summary: "Appearance: Dark to Light".to_owned(),
        references: Vec::new(),
        made: 1_800_000_000,
        agent: String::new(),
    }])]);
    view.scene(SIZE.0, SIZE.1);
    assert!(shows(&view, "Appearance: Dark to Light"));
    let (undo, _) = node_labelled(&view, "Undo").expect("Undo");
    view.perform(&accesskit::ActionRequest {
        action: accesskit::Action::Focus,
        target_tree: accesskit::TreeId::ROOT,
        target_node: undo,
        data: None,
    });
    press(&mut view, Key::Space);
    assert_eq!(
        view.take_commands(),
        [Command::Activity(ActivityCommand::Undo(
            "settings:1".to_owned()
        ))]
    );
}

fn focus(view: &mut SettingsView, label: &str) {
    let (node, _) = node_labelled(view, label).unwrap_or_else(|| panic!("{label}"));
    view.perform(&accesskit::ActionRequest {
        action: accesskit::Action::Focus,
        target_tree: accesskit::TreeId::ROOT,
        target_node: node,
        data: None,
    });
}

fn typed(view: &mut SettingsView, text: &str) {
    for character in text.chars() {
        press(view, Key::Character(character));
    }
}

fn permission(set: &str, title: &str, level: &str, folders: bool) -> AgentPermission {
    AgentPermission {
        set: set.to_owned(),
        title: title.to_owned(),
        reads: format!("May read your {title}."),
        changes: Some(format!("May also change {title}.")),
        folders,
        level: level.to_owned(),
        ask: false,
        foreign: false,
        given: Vec::new(),
    }
}

const NOT_SHOWN: [&str; 11] = [
    "intent", "receipt", "plan", "broker", "grant", "mandate", "effect", "domain", "token",
    "owner", "foreign",
];

#[test]
fn an_agent_is_added_given_notes_and_a_folder_and_undone_from_the_keyboard_in_its_own_words() {
    let mut view = SettingsView::new(Palette::for_scheme(Scheme::Light), TextSystem::new());
    view.scene(SIZE.0, SIZE.1);
    view.apply(vec![Update::Agents(AgentsState {
        installed: true,
        sandbox: true,
        ..AgentsState::default()
    })]);
    view.select_pane(PaneId::Agents);
    assert!(
        view.take_commands()
            .contains(&Command::Agents(AgentsCommand::Refresh))
    );
    view.scene(SIZE.0, SIZE.1);
    focus(&mut view, "Add Agent…");
    press(&mut view, Key::Space);
    typed(&mut view, "Organiser");
    press(&mut view, Key::Tab);
    typed(&mut view, "organiser --tools bande");
    press(&mut view, Key::Tab);
    press(&mut view, Key::Space);
    press(&mut view, Key::Tab);
    press(&mut view, Key::Tab);
    press(&mut view, Key::Space);
    assert_eq!(
        view.take_commands(),
        [Command::Agents(AgentsCommand::Add {
            name: "Organiser".to_owned(),
            command: "organiser --tools bande".to_owned(),
            sandboxed: false,
            host: String::new(),
        })]
    );

    let mut agent = Agent {
        name: "Organiser".to_owned(),
        command: "organiser --tools bande".to_owned(),
        sandboxed: false,
        host: String::new(),
        connected: true,
        stopped: false,
        permissions: vec![
            permission("files", "Files", "off", true),
            permission("notes", "Notes", "off", false),
        ],
    };
    view.apply(vec![Update::Agents(AgentsState {
        installed: true,
        agents: vec![agent.clone()],
        ..AgentsState::default()
    })]);
    view.scene(SIZE.0, SIZE.1);
    focus(&mut view, "Notes");
    press(&mut view, Key::Space);
    assert!(view.ui().take_menu_request().is_some());
    view.ui().menu_action("2");
    view.settle();
    assert_eq!(
        view.take_commands(),
        [Command::Agents(AgentsCommand::Permit {
            agent: "Organiser".to_owned(),
            set: "notes".to_owned(),
            level: "change".to_owned(),
            ask: false,
            foreign: false,
        })]
    );
    agent.permissions[0].level = "read".to_owned();
    agent.permissions[1].level = "change".to_owned();
    view.apply(vec![
        Update::Agents(AgentsState {
            installed: true,
            agents: vec![agent.clone()],
            log: vec![Logged {
                id: "1".to_owned(),
                agent: "Organiser".to_owned(),
                made: 1_800_000_000,
                summary: "New note: Milk".to_owned(),
                asked: false,
                outcome: "done".to_owned(),
                receipt: "notes:1".to_owned(),
            }],
            said: None,
            sandbox: true,
        }),
        Update::Activity(vec![Receipt {
            receipt: "notes:1".to_owned(),
            intent: "notes.create".to_owned(),
            summary: "New note: Milk".to_owned(),
            references: Vec::new(),
            made: 1_800_000_000,
            agent: "Organiser".to_owned(),
        }]),
    ]);
    view.scene(SIZE.0, SIZE.1);
    focus(&mut view, "Add Folder…");
    press(&mut view, Key::Space);
    assert_eq!(
        view.take_commands(),
        [Command::Agents(AgentsCommand::AddFolder(
            "Organiser".to_owned()
        ))]
    );
    assert!(shows(&view, "New note: Milk"));
    assert!(shows(&view, "Files, not text from strangers"));
    for (_, node) in view.accessibility().nodes {
        for shown in [node.label(), node.value(), node.description()]
            .into_iter()
            .flatten()
        {
            let shown = shown.to_lowercase();
            for word in NOT_SHOWN {
                assert!(!shown.contains(word), "“{shown}” says {word}");
            }
        }
    }
    let setup = r#"{
  "mcpServers": {
    "bande": {
      "args": [
        "--agent",
        "Organiser"
      ],
      "command": "/usr/bin/bande-mcp"
    }
  }
}"#;
    assert!(shows(&view, "\"mcpServers\""));
    focus(&mut view, "Copy");
    press(&mut view, Key::Space);
    assert_eq!(view.take_commands(), [Command::CopyText(setup.to_owned())]);
    focus(&mut view, "Undo");
    press(&mut view, Key::Space);
    assert_eq!(
        view.take_commands(),
        [Command::Activity(ActivityCommand::Undo(
            "notes:1".to_owned()
        ))]
    );
}
