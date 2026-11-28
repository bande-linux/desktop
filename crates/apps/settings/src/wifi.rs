use bande_l10n::{text, tr};
use bande_network::{
    ConnectionChange, KnownNetwork, Network, PrivateAddress, Security, valid_hotspot_password,
};
use bande_settings_panes::{PaneId, SettingId, Value};
use bande_toolkit::ui::{
    Axis, Button, SecureField, SegmentedControl, Stack, TextField, Toggle, Widget,
};
use bande_toolkit::{Spacing, TextRole};

use crate::follow::Command;
use crate::forget::Forget;
use crate::general::info_row;
use crate::pages::{FIELD_SIZE, Widgets, boxed, muted_row, submit};
use crate::services::NetworkCommand;
use crate::state::SignIn;
use crate::view::{Anchor, Detail, Intent, SettingsView, intent};
use crate::widgets::{Caption, Card, HEADER_SYMBOL, Header, Row, Signal, Text, Tone};

pub(crate) const WIFI_FIELDS: [(SettingId, bande_l10n::Text, bande_l10n::Text); 3] = [
    (
        SettingId::WifiAddress,
        text!("IP address"),
        text!("192.168.1.20/24"),
    ),
    (SettingId::WifiRouter, text!("Router"), text!("192.168.1.1")),
    (
        SettingId::WifiDns,
        text!("DNS servers"),
        text!("192.0.2.1, 198.51.100.1"),
    ),
];

pub(crate) const WIFI_IPV6_FIELDS: [(SettingId, bande_l10n::Text, bande_l10n::Text); 2] = [
    (
        SettingId::WifiIpv6Address,
        text!("IPv6 address"),
        text!("2001:db8::20/64"),
    ),
    (
        SettingId::WifiIpv6Router,
        text!("IPv6 router"),
        text!("2001:db8::1"),
    ),
];

pub(crate) const HIDDEN_SECURITY: [Security; 5] = [
    Security::Open,
    Security::Personal { sae_only: false },
    Security::Personal { sae_only: true },
    Security::Enterprise,
    Security::Wep,
];

const PRIVATE_ADDRESS: [(PrivateAddress, bande_l10n::Text); 3] = [
    (PrivateAddress::Off, text!("Off")),
    (PrivateAddress::Fixed, text!("Fixed")),
    (PrivateAddress::Rotating, text!("Rotating")),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Other {
    pub name: String,
    pub security: Security,
    pub hidden: bool,
}

impl Default for Other {
    fn default() -> Self {
        Self {
            name: String::new(),
            security: Security::Personal { sae_only: false },
            hidden: true,
        }
    }
}

fn wep_warning() -> String {
    tr!(
        "WEP is not secure: anyone nearby can read what you send. Join only if the network can’t use WPA2 or WPA3."
    )
}

fn ssid_text(ssid: &[u8]) -> String {
    String::from_utf8_lossy(ssid).into_owned()
}

impl SettingsView {
    fn nearby(&self, ssid: &[u8]) -> Option<&Network> {
        self.wifi
            .present()?
            .networks
            .iter()
            .find(|network| network.ssid == ssid)
    }

    fn known_status(&self, known: &KnownNetwork) -> String {
        let nearby = self.nearby(&known.ssid);
        let current = nearby.is_some_and(|network| network.current);
        if current
            && self
                .wifi
                .present()
                .is_some_and(|wifi| wifi.sign_in == SignIn::Required)
        {
            tr!("Connected · sign in to use the internet")
        } else if current {
            tr!("Connected")
        } else if self.join.joining.as_ref() == Some(&known.ssid) {
            tr!("Joining…")
        } else if nearby.is_none() {
            tr!("Not in range")
        } else if !known.auto_join {
            tr!("Saved · Doesn’t connect automatically")
        } else {
            tr!("Saved")
        }
    }

    fn details_button(&self, ssid: &[u8]) -> Box<dyn Widget> {
        let mut open = intent(&self.intents, Intent::OpenNetwork);
        let ssid = ssid.to_vec();
        boxed(Button::new(&tr!("Details…"), move || open(ssid.clone())))
    }

    pub(crate) fn known_network_rows(&mut self) -> Widgets {
        let Some(wifi) = self.wifi.present().cloned() else {
            return Vec::new();
        };
        if wifi.known.is_empty() {
            return vec![muted_row(&tr!("Networks you join are remembered here"))];
        }
        let mut known = wifi.known.clone();
        known.sort_by_key(|network| {
            let nearby = self.nearby(&network.ssid);
            (
                !nearby.is_some_and(|nearby| nearby.current),
                nearby.is_none(),
                std::cmp::Reverse(nearby.map_or(0, |nearby| nearby.strength)),
            )
        });
        let mut rows = Vec::new();
        for network in known {
            let name = network.name();
            let nearby = self.nearby(&network.ssid).cloned();
            let mut controls = Vec::new();
            if wifi.sign_in != SignIn::Unneeded
                && nearby.as_ref().is_some_and(|nearby| nearby.current)
            {
                let mut sign_in =
                    intent(&self.intents, |()| Intent::Network(NetworkCommand::SignIn));
                let button = Button::new(&tr!("Sign In…"), move || sign_in(()));
                controls.push(boxed(if wifi.sign_in == SignIn::Required {
                    button.primary()
                } else {
                    button
                }));
            }
            controls.push(self.details_button(&network.ssid));
            if let Some(nearby) = &nearby {
                controls.push(boxed(Signal::new(
                    nearby.strength,
                    nearby.security.needs_password(),
                )));
            }
            let mut row = Row::new(
                Text::new(&name, Tone::Primary),
                Some(boxed(Stack::new(
                    Axis::Horizontal,
                    Spacing::S as f32,
                    0.0,
                    controls,
                ))),
            )
            .detail(Text::new(&self.known_status(&network), Tone::Muted).caption());
            if nearby.is_some_and(|nearby| !nearby.current) {
                let mut join = intent(&self.intents, Intent::Join);
                let ssid = network.ssid.clone();
                row = row.on_activate(move || join(ssid.clone()));
            }
            rows.push(self.item_row(name, row));
        }
        rows
    }

    fn password_row(&mut self, name: &str, security: Security) -> Box<dyn Widget> {
        let field = SecureField::new(
            &tr!("Password"),
            FIELD_SIZE,
            submit(&self.intents, Intent::Password),
        );
        self.anchors.push((Anchor::Password, field.id()));
        let detail = self.join.error.clone().unwrap_or_else(|| match security {
            Security::Wep => wep_warning(),
            _ => tr!("Press Return to join or Escape to cancel"),
        });
        boxed(
            Row::new(
                Text::new(
                    &tr!("Password for “{network}”", network = name.to_owned()),
                    Tone::Primary,
                ),
                Some(boxed(field)),
            )
            .detail(Text::new(&detail, Tone::Muted).caption()),
        )
    }

    pub(crate) fn network_rows(&mut self) -> Widgets {
        let Some(wifi) = self.wifi.present().cloned() else {
            return Vec::new();
        };
        let mut rows = self.handed_over_rows();
        if let Some(outside) = &wifi.outside {
            let current = wifi.networks.iter().find(|network| network.current);
            rows.extend(self.outside_rows(outside, current));
            return rows;
        }
        let scanned = !wifi.networks.is_empty();
        let others: Vec<Network> = wifi
            .networks
            .into_iter()
            .filter(|network| !network.known)
            .collect();
        if !scanned {
            rows.push(muted_row(&tr!("Looking for networks…")));
        }
        for network in others {
            let name = network.name();
            let mut row = Row::new(
                Text::new(&name, Tone::Primary),
                Some(boxed(Signal::new(
                    network.strength,
                    network.security.needs_password(),
                ))),
            );
            if self.join.joining.as_ref() == Some(&network.ssid) {
                row = row.detail(Text::new(&tr!("Joining…"), Tone::Muted).caption());
            }
            let mut join = intent(&self.intents, Intent::Join);
            let ssid = network.ssid.clone();
            row = row.on_activate(move || join(ssid.clone()));
            rows.push(self.item_row(name.clone(), row));
            if self.join.asking.as_ref() == Some(&network.ssid) {
                rows.push(self.password_row(&name, network.security));
            }
            if let Some(other) = self
                .other
                .clone()
                .filter(|other| !other.hidden && other.name == name)
            {
                rows.extend(self.join_form_rows(other));
            }
        }
        rows.extend(self.other_rows());
        rows
    }

    fn other_rows(&mut self) -> Widgets {
        if let Some(other) = self.other.clone().filter(|other| other.hidden) {
            return self.join_form_rows(other);
        }
        let mut ask = intent(&self.intents, |()| Intent::AskOther(true));
        let button = Button::new(&tr!("Other…"), move || ask(()));
        self.anchors
            .push((Anchor::Item("other-network".to_owned()), button.id()));
        vec![boxed(Row::new(
            Text::new(
                &tr!("Join a network that does not show its name"),
                Tone::Muted,
            )
            .caption(),
            Some(boxed(button)),
        ))]
    }

    fn join_form_rows(&mut self, other: Other) -> Widgets {
        let mut rows = Vec::new();
        if other.hidden {
            let mut rename = intent(&self.intents, Intent::OtherName);
            let field = TextField::new(&tr!("Network name"), &other.name, move |text| {
                rename(text.to_owned())
            })
            .without_text_checking();
            self.anchors
                .push((Anchor::Setting(SettingId::OtherNetwork, None), field.id()));
            rows.push(boxed(Row::new(
                Text::new(&tr!("Network name"), Tone::Primary),
                Some(boxed(field)),
            )));
            let labels: Vec<String> = HIDDEN_SECURITY
                .iter()
                .map(|security| security.label())
                .collect();
            let selected = HIDDEN_SECURITY
                .iter()
                .position(|security| *security == other.security);
            let choose = intent(&self.intents, Intent::OtherSecurity);
            let segmented = SegmentedControl::new(&tr!("Security"), &labels, selected, choose);
            self.anchors
                .push((Anchor::Item("other-security".to_owned()), segmented.id()));
            rows.push(boxed(Row::new(
                Text::new(&tr!("Security"), Tone::Primary),
                Some(boxed(segmented)),
            )));
        }
        let joining = self.join.joining.as_deref() == Some(other.name.trim().as_bytes());
        let detail = if joining {
            tr!("Joining…")
        } else if let Some(error) = self.join.error.clone() {
            error
        } else if other.security == Security::Wep {
            wep_warning()
        } else {
            tr!("Press Return in the password field to join, or Escape to cancel")
        };
        let mut cancel = intent(&self.intents, |()| Intent::AskOther(false));
        let mut buttons = vec![boxed(
            Button::new(&tr!("Cancel"), move || cancel(())).cancel(),
        )];
        if other.security == Security::Enterprise {
            rows.extend(self.enterprise_rows(|password| Intent::JoinOther(Some(password))));
        } else if other.security.needs_password() {
            let field = SecureField::new(
                &tr!("Password"),
                FIELD_SIZE,
                submit(&self.intents, |password| Intent::JoinOther(Some(password))),
            );
            self.anchors.push((Anchor::Password, field.id()));
            rows.push(boxed(Row::new(
                Text::new(&tr!("Password"), Tone::Primary),
                Some(boxed(field)),
            )));
        } else {
            let mut join = intent(&self.intents, |()| Intent::JoinOther(None));
            buttons.push(boxed(Button::new(&tr!("Join"), move || join(())).primary()));
        }
        rows.push(boxed(Row::new(
            Text::new(&detail, Tone::Muted).caption(),
            Some(boxed(Stack::new(
                Axis::Horizontal,
                Spacing::S as f32,
                0.0,
                buttons,
            ))),
        )));
        rows
    }

    pub(crate) fn change_network(&mut self, command: NetworkCommand) {
        if let NetworkCommand::ChangeConnection(_, path, change) = &command
            && let Some(known) = self
                .wifi
                .present_mut()
                .and_then(|wifi| wifi.known.iter_mut().find(|known| known.path == *path))
        {
            match change {
                ConnectionChange::AutoJoin(on) => known.auto_join = *on,
                ConnectionChange::LowData(on) => known.low_data = *on,
                ConnectionChange::PrivateAddress(choice) => known.private_address = *choice,
                _ => {}
            }
        }
        self.commands.push(Command::Network(command));
    }

    fn wifi_switch(
        &mut self,
        anchor: &str,
        (label, detail): (String, String),
        on: bool,
        path: &str,
        change: fn(bool) -> ConnectionChange,
    ) -> Box<dyn Widget> {
        let path = path.to_owned();
        let set = intent(&self.intents, move |on: bool| {
            Intent::Network(NetworkCommand::ChangeConnection(
                PaneId::Wifi,
                path.clone(),
                change(on),
            ))
        });
        let toggle = Toggle::new(&label, on, set);
        self.anchors
            .push((Anchor::Item(anchor.to_owned()), toggle.id()));
        boxed(
            Row::new(Text::new(&label, Tone::Primary), Some(boxed(toggle)))
                .detail(Text::new(&detail, Tone::Muted).caption()),
        )
    }

    pub(crate) fn network_page(&mut self) -> Option<Widgets> {
        let Some(Detail::Network(ssid)) = self.detail.clone() else {
            return None;
        };
        let wifi = self.wifi.present().cloned()?;
        let known = wifi.known.iter().find(|known| known.ssid == ssid)?.clone();
        let current = self.nearby(&ssid).is_some_and(|network| network.current);
        let name = known.name();
        let mut page: Widgets = self.back_button(PaneId::Wifi).into_iter().collect();
        let ink = self.palette().ink;
        let symbol = self.symbol(PaneId::Wifi.symbol(), HEADER_SYMBOL, ink);
        let status = self.known_status(&known);
        page.push(boxed(Header::new(
            symbol,
            Text::new(&name, Tone::Primary).role(TextRole::Title),
            &status,
            None,
        )));
        let mut choices = vec![
            self.wifi_switch(
                "auto-join",
                (
                    tr!("Connect Automatically"),
                    tr!("Connect to this network whenever it is in range"),
                ),
                known.auto_join,
                &known.path,
                ConnectionChange::AutoJoin,
            ),
            self.wifi_switch(
                "low-data-mode",
                (
                    tr!("Metered Connection"),
                    tr!("Apps hold back large downloads on this network"),
                ),
                known.low_data,
                &known.path,
                ConnectionChange::LowData,
            ),
        ];
        let labels: Vec<String> = PRIVATE_ADDRESS
            .iter()
            .map(|(_, label)| label.tr())
            .collect();
        let selected = PRIVATE_ADDRESS
            .iter()
            .position(|(choice, _)| *choice == known.private_address);
        let path = known.path.clone();
        let choose = intent(&self.intents, move |index: usize| {
            let choice = PRIVATE_ADDRESS
                .get(index)
                .map_or(PrivateAddress::Off, |(choice, _)| *choice);
            Intent::Network(NetworkCommand::ChangeConnection(
                PaneId::Wifi,
                path.clone(),
                ConnectionChange::PrivateAddress(choice),
            ))
        });
        let segmented =
            SegmentedControl::new(&tr!("Random Hardware Address"), &labels, selected, choose);
        self.anchors
            .push((Anchor::Item("private-address".to_owned()), segmented.id()));
        choices.push(boxed(
            Row::new(
                Text::new(&tr!("Random Hardware Address"), Tone::Primary),
                Some(boxed(segmented)),
            )
            .detail(
                Text::new(
                    &tr!("A random hardware address makes this computer harder to track across networks"),
                    Tone::Muted,
                )
                .caption(),
            ),
        ));
        page.push(boxed(Card::new(choices)));
        if current {
            let link = &wifi.link;
            let mut rows = Vec::new();
            if let Some(address) = &link.addressing.address {
                rows.push(info_row(&tr!("IP address"), address));
            }
            if let Some(router) = &link.addressing.router {
                rows.push(info_row(&tr!("Router"), router));
            }
            if !link.addressing.dns.is_empty() {
                rows.push(info_row(
                    &tr!("DNS servers"),
                    &link.addressing.dns.join(", "),
                ));
            }
            if !link.hardware.is_empty() {
                rows.push(info_row(&tr!("Wi-Fi address"), &link.hardware));
            }
            if !rows.is_empty() {
                page.push(boxed(Caption::new(Text::label(&tr!("Connection")))));
                page.push(boxed(Card::new(rows)));
            }
        }
        let labels = [tr!("Automatically"), tr!("Manually")];
        let mut choose = intent(&self.intents, Intent::WifiManual);
        let segmented = SegmentedControl::new(
            &tr!("Configure IPv4"),
            &labels,
            Some(usize::from(self.wifi_manual)),
            move |index| choose(index == 1),
        );
        self.anchors
            .push((Anchor::Item("wifi-ipv4".to_owned()), segmented.id()));
        let mut addressing = vec![boxed(Row::new(
            Text::new(&tr!("Configure IPv4"), Tone::Primary),
            Some(boxed(segmented)),
        ))];
        if self.wifi_manual {
            for (id, label, placeholder) in WIFI_FIELDS {
                addressing.push(self.manual_field(id, label, placeholder));
            }
        } else {
            addressing.push(self.manual_field(
                SettingId::WifiDns,
                text!("DNS servers"),
                text!("Automatic"),
            ));
        }
        addressing.extend(self.ipv6_rows(PaneId::Wifi, self.wifi_ipv6, &WIFI_IPV6_FIELDS));
        page.push(boxed(Caption::new(Text::label(&tr!("TCP/IP")))));
        page.push(boxed(Card::new(addressing)));
        let forget = if self.forgetting.as_ref() == Some(&Forget::Network(ssid.clone())) {
            self.forget_row(
                &name,
                &tr!("Its password is removed and Bande no longer joins it on its own."),
            )
        } else {
            let button = self.forget_button(Forget::Network(ssid.clone()));
            self.anchors
                .push((Anchor::Item(ssid_text(&ssid)), button.id()));
            boxed(Row::new(
                Text::new(&tr!("Forget This Network"), Tone::Primary),
                Some(button),
            ))
        };
        page.push(boxed(Card::new(vec![forget])));
        Some(page)
    }

    pub(crate) fn open_network(&mut self, ssid: Vec<u8>) {
        let known = self
            .wifi
            .present()
            .and_then(|wifi| wifi.known.iter().find(|known| known.ssid == ssid))
            .cloned();
        let Some(known) = known else {
            return;
        };
        let link = self
            .wifi
            .present()
            .filter(|_| self.nearby(&ssid).is_some_and(|network| network.current))
            .map(|wifi| wifi.link.addressing.clone())
            .unwrap_or_default();
        let values = match &known.manual {
            Some(manual) => [
                format!("{}/{}", manual.address, manual.prefix),
                manual
                    .router
                    .map(|router| router.to_string())
                    .unwrap_or_default(),
                manual
                    .dns
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            ],
            None => [
                link.address.unwrap_or_default(),
                link.router.unwrap_or_default(),
                known
                    .dns
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            ],
        };
        for ((id, _, _), value) in WIFI_FIELDS.iter().zip(values) {
            self.values.insert(*id, Value::Text(value));
        }
        self.wifi_ipv6 = self.load_ipv6(known.ipv6, &WIFI_IPV6_FIELDS);
        self.wifi_manual = known.manual.is_some();
        self.detail = Some(Detail::Network(ssid));
        self.forgetting = None;
        self.clear_failure();
        self.focus_next = Some(Anchor::Back);
    }

    pub(crate) fn change_wifi_addressing(&mut self, id: SettingId) {
        let Some(Detail::Network(ssid)) = &self.detail else {
            return;
        };
        let Some(path) = self.wifi.present().and_then(|wifi| {
            wifi.known
                .iter()
                .find(|known| known.ssid == *ssid)
                .map(|known| known.path.clone())
        }) else {
            return;
        };
        let text = |id| match self.values.get(&id) {
            Some(Value::Text(text)) => text.clone(),
            _ => String::new(),
        };
        if matches!(id, SettingId::WifiIpv6Address | SettingId::WifiIpv6Router) {
            self.change_ipv6(PaneId::Wifi, path, &WIFI_IPV6_FIELDS);
            return;
        }
        let change = if self.wifi_manual {
            bande_network::parse_manual(
                &text(SettingId::WifiAddress),
                &text(SettingId::WifiRouter),
                &text(SettingId::WifiDns),
            )
            .map(|manual| ConnectionChange::Ipv4(Some(manual)))
        } else if id == SettingId::WifiDns {
            bande_network::parse_dns(&text(SettingId::WifiDns)).map(ConnectionChange::Dns)
        } else {
            return;
        };
        match change {
            Some(change) => {
                self.clear_failure();
                self.commands.push(crate::follow::Command::Network(
                    NetworkCommand::ChangeConnection(PaneId::Wifi, path, change),
                ));
            }
            None => self.fail_here(if self.wifi_manual {
                tr!("Type an address such as 192.168.1.20/24, and the router and DNS servers as addresses such as 192.168.1.1.")
            } else {
                tr!("Enter DNS servers as IPv4 addresses, such as 1.1.1.1, 9.9.9.9.")
            }),
        }
    }

    pub(crate) fn set_wifi_manual(&mut self, manual: bool) {
        self.wifi_manual = manual;
        let dns = match self.wifi.present() {
            Some(wifi) if manual => wifi.link.addressing.dns.join(", "),
            _ => String::new(),
        };
        if !manual || self.values.get(&SettingId::WifiDns) == Some(&Value::Text(String::new())) {
            self.values.insert(SettingId::WifiDns, Value::Text(dns));
        }
        if manual {
            return;
        }
        let Some(Detail::Network(ssid)) = &self.detail else {
            return;
        };
        if let Some(known) = self
            .wifi
            .present()
            .and_then(|wifi| wifi.known.iter().find(|known| known.ssid == *ssid))
            .filter(|known| known.manual.is_some())
        {
            self.commands.push(crate::follow::Command::Network(
                NetworkCommand::ChangeConnection(
                    PaneId::Wifi,
                    known.path.clone(),
                    ConnectionChange::Ipv4(None),
                ),
            ));
        }
    }

    pub(crate) fn join_other(&mut self, password: Option<String>) {
        let Some(other) = self.other.clone() else {
            return;
        };
        let name = other.name.trim().to_owned();
        if name.is_empty() {
            self.join.error = Some(tr!("Type the name of the network to join."));
            self.focus_next = Some(Anchor::Setting(SettingId::OtherNetwork, None));
            return;
        }
        let ssid = name.into_bytes();
        let command = if other.security == Security::Enterprise {
            let Some(login) = self.enterprise_login(password.unwrap_or_default()) else {
                return;
            };
            NetworkCommand::JoinEnterprise(ssid.clone(), other.hidden, Box::new(login))
        } else {
            NetworkCommand::JoinHidden(ssid.clone(), other.security, password)
        };
        self.join = crate::view::Join {
            joining: Some(ssid),
            ..crate::view::Join::default()
        };
        self.commands.push(crate::follow::Command::Network(command));
    }

    pub(crate) fn hotspot_rows(&mut self) -> Widgets {
        let Some(wifi) = self.wifi.present().cloned() else {
            return Vec::new();
        };
        if let Some(hotspot) = wifi.hotspot.as_ref().filter(|hotspot| hotspot.active) {
            let mut stop = intent(&self.intents, |()| {
                Intent::Network(NetworkCommand::StopHotspot)
            });
            let button = Button::new(&tr!("Turn Off"), move || stop(()));
            self.anchors
                .push((Anchor::Setting(SettingId::Hotspot, None), button.id()));
            return vec![boxed(
                Row::new(
                    Text::new(
                        &tr!("Sharing as “{name}”", name = hotspot.name.clone()),
                        Tone::Primary,
                    ),
                    Some(boxed(button)),
                )
                .detail(
                    Text::new(
                        &tr!("Devices nearby can join with the hotspot’s password"),
                        Tone::Muted,
                    )
                    .caption(),
                ),
            )];
        }
        self.values
            .entry(SettingId::HotspotName)
            .or_insert_with(|| {
                Value::Text(
                    wifi.hotspot
                        .as_ref()
                        .map(|hotspot| hotspot.name.clone())
                        .unwrap_or_default(),
                )
            });
        let mut rows = vec![self.manual_field(
            SettingId::HotspotName,
            text!("Hotspot name"),
            text!("Name other devices see"),
        )];
        let field = SecureField::new(
            &tr!("Hotspot password"),
            FIELD_SIZE,
            submit(&self.intents, |password| {
                Intent::StartHotspot(Some(password))
            }),
        );
        self.anchors
            .push((Anchor::Setting(SettingId::Hotspot, None), field.id()));
        rows.push(boxed(
            Row::new(
                Text::new(&tr!("Hotspot password"), Tone::Primary),
                Some(boxed(field)),
            )
            .detail(
                Text::new(
                    &tr!("Type 8 to 63 characters and press Return to share this computer’s wired connection"),
                    Tone::Muted,
                )
                .caption(),
            ),
        ));
        if wifi.hotspot.is_some() {
            let mut start = intent(&self.intents, |()| Intent::StartHotspot(None));
            let button = Button::new(&tr!("Turn On"), move || start(()));
            rows.push(boxed(Row::new(
                Text::new(&tr!("Use the saved password"), Tone::Muted).caption(),
                Some(boxed(button)),
            )));
        }
        rows
    }

    pub(crate) fn start_hotspot(&mut self, password: Option<String>) {
        self.commit_drafts();
        let name = match self.values.get(&SettingId::HotspotName) {
            Some(Value::Text(name)) => name.trim().to_owned(),
            _ => String::new(),
        };
        if name.is_empty() || name.len() > 32 {
            self.fail_here(tr!("Type a hotspot name of up to 32 characters."));
            return;
        }
        if password
            .as_deref()
            .is_some_and(|password| !valid_hotspot_password(password))
        {
            self.fail_here(tr!(
                "Use a password of 8 to 63 letters, digits and symbols."
            ));
            return;
        }
        self.clear_failure();
        self.commands.push(crate::follow::Command::Network(
            NetworkCommand::StartHotspot(name, password),
        ));
    }
}
