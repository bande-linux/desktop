use bande_l10n::tr;

use crate::agents::AgentsCommand;
use crate::diagnostics::DiagnosticsCommand;
use crate::follow::Command;
use crate::pages::boxed;
use crate::passwords::PasswordCommand;
use crate::permissions::PermissionCommand;
use crate::printers::PrinterCommand;
use crate::routines::RoutinesCommand;
use crate::services::{BluetoothCommand, NetworkCommand};
use crate::view::{Anchor, Detail, Intent, SettingsView, intent};
use crate::widgets::{Row, Text, Tone};
use bande_settings_panes::{Permission, SettingId};
use bande_toolkit::Spacing;
use bande_toolkit::ui::{Axis, Button, Stack, Widget};

const CONFIRM: &str = "forget-confirm";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Forget {
    Network(Vec<u8>),
    Device(String),
    Share(String),
    Printer(String),
    Vpn(String),
    Password(String),
    SentReports,
    Agent(String),
    Routine(String),
    Strangers(String, String),
}

impl SettingsView {
    pub(crate) fn forget_button(&self, target: Forget) -> Box<dyn Widget> {
        let mut ask = intent(&self.intents, move |()| {
            Intent::AskForget(Some(target.clone()))
        });
        boxed(Button::new(&tr!("Forget…"), move || ask(())))
    }

    pub(crate) fn forget_row(&mut self, name: &str, warning: &str) -> Box<dyn Widget> {
        self.confirm_row(
            &tr!("Forget “{name}”?", name = name.to_owned()),
            warning,
            &tr!("Forget"),
        )
    }

    pub(crate) fn confirm_row(
        &mut self,
        question: &str,
        warning: &str,
        action: &str,
    ) -> Box<dyn Widget> {
        let mut cancel = intent(&self.intents, |()| Intent::AskForget(None));
        let mut forget = intent(&self.intents, |()| Intent::Forget);
        let keep = Button::new(&tr!("Cancel"), move || cancel(())).cancel();
        self.anchors
            .push((Anchor::Item(CONFIRM.to_owned()), keep.id()));
        let buttons = Stack::new(
            Axis::Horizontal,
            Spacing::S as f32,
            0.0,
            vec![
                boxed(keep),
                boxed(Button::new(action, move || forget(())).destructive()),
            ],
        );
        boxed(
            Row::new(Text::new(question, Tone::Primary), Some(boxed(buttons)))
                .detail(Text::new(warning, Tone::Muted).caption())
                .highlighted(true),
        )
    }

    pub(crate) fn ask_forget(&mut self, target: Option<Forget>) {
        let back = match target.as_ref().or(self.forgetting.as_ref()) {
            Some(Forget::Network(ssid)) => String::from_utf8_lossy(ssid).into_owned(),
            Some(Forget::Device(address)) => address.clone(),
            Some(Forget::Share(app)) => format!("grant:{app}"),
            Some(Forget::Printer(name)) => format!("printer:{name}"),
            Some(Forget::Vpn(path)) => format!("vpn:{path}"),
            Some(Forget::Password(path)) => format!("password:{path}"),
            Some(Forget::SentReports) => crate::diagnostics::SENT_REPORTS.to_owned(),
            Some(Forget::Agent(_)) => "agent-connect".to_owned(),
            Some(Forget::Strangers(_, set)) => format!("permission:{set}"),
            Some(Forget::Routine(token)) => format!("routine:{token}"),
            None => return,
        };
        self.focus_next = Some(Anchor::Item(if target.is_some() {
            CONFIRM.to_owned()
        } else {
            back
        }));
        self.forgetting = target;
    }

    pub(crate) fn forget(&mut self) {
        let command = match self.forgetting.take() {
            Some(Forget::Network(ssid)) => {
                if self.detail == Some(Detail::Network(ssid.clone())) {
                    self.detail = None;
                    self.focus_next = Some(Anchor::Setting(SettingId::KnownNetworks, None));
                }
                Some(Command::Network(NetworkCommand::Forget(ssid)))
            }
            Some(Forget::Device(address)) => self
                .bluetooth
                .present()
                .and_then(|bluetooth| {
                    bluetooth
                        .paired
                        .iter()
                        .find(|device| device.address == address)
                })
                .cloned()
                .map(|device| Command::Bluetooth(BluetoothCommand::Forget(device))),
            Some(Forget::Vpn(path)) => {
                self.focus_next = Some(Anchor::Setting(SettingId::Vpns, None));
                Some(Command::Network(NetworkCommand::RemoveVpn(path)))
            }
            Some(Forget::Password(path)) => {
                self.focus_next = Some(Anchor::Setting(SettingId::SavedPasswords, None));
                Some(Command::Passwords(PasswordCommand::Delete(path)))
            }
            Some(Forget::SentReports) => {
                self.focus_next = Some(Anchor::Setting(SettingId::ReportSending, None));
                Some(Command::Diagnostics(DiagnosticsCommand::ForgetSent))
            }
            Some(Forget::Printer(name)) => {
                self.detail = None;
                self.focus_next = Some(Anchor::Setting(SettingId::Printers, None));
                Some(Command::Printers(PrinterCommand::Remove(name)))
            }
            Some(Forget::Share(app)) => {
                if let Some((_, grants)) = self
                    .permissions
                    .iter_mut()
                    .find(|(permission, _)| *permission == Permission::ScreenSharing)
                {
                    grants.retain(|grant| grant.app != app);
                }
                Some(Command::Permission(PermissionCommand::Forget(
                    Permission::ScreenSharing,
                    app,
                )))
            }
            Some(Forget::Agent(name)) => {
                self.detail = None;
                self.focus_next = Some(Anchor::Setting(SettingId::Agents, None));
                Some(Command::Agents(AgentsCommand::Remove(name)))
            }
            Some(Forget::Routine(token)) => {
                self.detail = None;
                self.focus_next = Some(Anchor::Setting(SettingId::Routines, None));
                Some(Command::Routines(RoutinesCommand::Trash(token)))
            }
            Some(Forget::Strangers(agent, set)) => self
                .agents
                .agents
                .iter()
                .find(|shown| shown.name == agent)
                .and_then(|shown| {
                    shown
                        .permissions
                        .iter()
                        .find(|permission| permission.set == set)
                })
                .map(|permission| {
                    Command::Agents(AgentsCommand::Permit {
                        agent: agent.clone(),
                        set: set.clone(),
                        level: permission.level.clone(),
                        ask: permission.ask,
                        foreign: true,
                    })
                }),
            None => None,
        };
        self.commands.extend(command);
    }
}
