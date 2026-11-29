use std::time::{Duration, Instant};

use bande_bluetooth::{Bluetooth, Kind as BluezKind, Radio};
use bande_intents::{
    Between, Describe, Done, Effect, Find, Found, Job, Limits, Name, Perform, Plan, Ref, Refusal,
    Row, RowKind, Undo, Wanted,
};
use bande_l10n::tr;

use crate::Devices;
use crate::intents::devices::{self, Connect, Device, Disconnect, Kind};

const DOMAIN: &str = "devices";
const CONNECTED: &str = "connected";
const SEARCH: Duration = Duration::from_secs(10);
const SEARCH_STEP: Duration = Duration::from_millis(250);

pub struct Order {
    device: Ref<Device>,
    found: bande_bluetooth::Device,
}

pub struct Search {
    nearby: bool,
    text: Vec<String>,
    kind: Option<Kind>,
    limits: Limits,
}

fn refusal(error: zbus::Error) -> Refusal {
    match bande_bus::is_unowned(&error) {
        true => Refusal::unavailable(tr!("Bluetooth is not running")),
        false => error.into(),
    }
}

fn bluetooth() -> Result<Bluetooth, Refusal> {
    Ok(Bluetooth::new(&bande_bus::system()?))
}

fn radio(bluetooth: &Bluetooth) -> Result<Radio, Refusal> {
    bluetooth
        .radio()
        .map_err(refusal)?
        .ok_or_else(|| Refusal::unavailable(tr!("This computer has no Bluetooth")))
}

fn gone() -> Refusal {
    Refusal::not_found(tr!("That device is not there"))
}

fn reference(device: &bande_bluetooth::Device) -> Ref<Device> {
    Ref::new(&crate::token(device.address.as_bytes()))
}

fn every(radio: Radio) -> impl Iterator<Item = bande_bluetooth::Device> {
    radio.paired.into_iter().chain(radio.nearby)
}

fn seen(radio: Radio, wanted: &Ref<Device>) -> Result<bande_bluetooth::Device, Refusal> {
    every(radio)
        .find(|device| reference(device).as_str() == wanted.as_str())
        .ok_or_else(gone)
}

fn reach(reference: &Ref<Device>, limits: &Limits) -> Result<(), Refusal> {
    match limits.covers(DOMAIN, reference.as_str()) {
        true => Ok(()),
        false => Err(gone()),
    }
}

fn kind(kind: BluezKind) -> Kind {
    match kind {
        BluezKind::Headphones | BluezKind::Headset | BluezKind::Speaker => Kind::Sound,
        BluezKind::Mouse | BluezKind::Keyboard | BluezKind::Tablet | BluezKind::GameController => {
            Kind::Input
        }
        BluezKind::Phone => Kind::Phone,
        BluezKind::Computer
        | BluezKind::Camera
        | BluezKind::Printer
        | BluezKind::Display
        | BluezKind::Other => Kind::Other,
    }
}

fn thing(device: &bande_bluetooth::Device) -> Device {
    let name = Name::new(&device.name);
    Device {
        reference: reference(device),
        title: name.clone(),
        name: Some(name),
        kind: Some(kind(device.kind)),
        connected: Some(device.connected),
        known: Some(device.paired),
        battery: device.battery.map(|level| Between(i64::from(level))),
    }
}

fn words(text: Option<bande_intents::Text<256>>) -> Vec<String> {
    text.map(|text| text.0.split_whitespace().map(str::to_lowercase).collect())
        .unwrap_or_default()
}

fn matching(
    radio: Radio,
    text: &[String],
    wanted: Option<Kind>,
    limits: &Limits,
) -> Vec<bande_bluetooth::Device> {
    every(radio)
        .filter(|device| wanted.is_none_or(|wanted| kind(device.kind) == wanted))
        .filter(|device| {
            let name = device.name.to_lowercase();
            text.iter().all(|word| name.contains(word.as_str()))
        })
        .filter(|device| limits.covers(DOMAIN, reference(device).as_str()))
        .collect()
}

pub fn look(reference: &str, properties: &[String]) -> Result<String, Refusal> {
    let reference = Ref::<Device>::parse(reference).ok_or_else(gone)?;
    let device = seen(radio(&bluetooth()?)?, &reference)?;
    let looks: Vec<&str> = properties
        .iter()
        .map(|property| match (property.as_str(), device.connected) {
            (CONNECTED, true) => "yes",
            (CONNECTED, false) => "no",
            _ => "",
        })
        .collect();
    Ok(looks.join("\n"))
}

pub fn recover(undo: Undo) -> Result<Option<Undo>, Refusal> {
    let (reference, connected) = match (undo.arguments::<Disconnect>(), undo.arguments::<Connect>())
    {
        (Some(disconnect), _) => (disconnect.device, true),
        (_, Some(connect)) => (connect.device, false),
        _ => return Ok(Some(undo)),
    };
    let device = seen(radio(&bluetooth()?)?, &reference)?;
    Ok((device.connected == connected).then_some(undo))
}

impl Describe<Device> for Devices {
    fn describe(
        &self,
        reference: &Ref<Device>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Device, Refusal> {
        reach(reference, limits)?;
        Ok(thing(&seen(radio(&bluetooth()?)?, reference)?))
    }
}

impl Find<Devices> for devices::Find {
    type Thing = Device;

    fn find(self, _owner: &Devices, limits: &Limits) -> Result<Found<Device>, Refusal> {
        if self.nearby == Some(true) {
            return Err(crate::searched_only_when_prepared());
        }
        let radio = radio(&bluetooth()?)?;
        Ok(Found::new(
            matching(radio, &words(self.text), self.kind, limits)
                .iter()
                .map(reference)
                .collect(),
        ))
    }
}

fn look_nearby(bluetooth: &Bluetooth, job: &Job) -> Result<Radio, Refusal> {
    if !radio(bluetooth)?.powered {
        return Err(Refusal::unavailable(tr!("Bluetooth is off")));
    }
    bluetooth.set_searching(true).map_err(refusal)?;
    let until = Instant::now() + SEARCH;
    while Instant::now() < until && !job.cancelled() {
        std::thread::sleep(SEARCH_STEP);
    }
    let seen = radio(bluetooth);
    bluetooth.set_searching(false).map_err(refusal)?;
    seen
}

impl Perform<Devices> for devices::Find {
    type Prepared = Search;
    type Output = Vec<Device>;

    fn prepare(self, _owner: &Devices, limits: &Limits) -> Result<Plan<Search>, Refusal> {
        let nearby = self.nearby == Some(true);
        let (effects, summary, rows) = match nearby {
            true => (
                vec![Effect::Read, Effect::Disrupt],
                tr!("Search for Bluetooth devices nearby"),
                vec![Row::new(
                    RowKind::Text,
                    tr!("Search"),
                    tr!("Bluetooth searches for devices nearby for a few seconds"),
                )],
            ),
            false => (vec![Effect::Read], tr!("Find devices"), Vec::new()),
        };
        Ok(Plan {
            effects,
            summary,
            rows,
            references: Vec::new(),
            prepared: Search {
                nearby,
                text: words(self.text),
                kind: self.kind,
                limits: limits.clone(),
            },
        })
    }

    fn perform(search: Search, _owner: &Devices, job: &Job) -> Result<Done<Vec<Device>>, Refusal> {
        let bluetooth = bluetooth()?;
        let radio = match search.nearby {
            true => look_nearby(&bluetooth, job)?,
            false => radio(&bluetooth)?,
        };
        Ok(Done::new(
            matching(radio, &search.text, search.kind, &search.limits)
                .iter()
                .map(thing)
                .collect(),
        ))
    }
}

fn order(device: Ref<Device>, limits: &Limits) -> Result<Order, Refusal> {
    reach(&device, limits)?;
    let found = seen(radio(&bluetooth()?)?, &device)?;
    if !found.paired {
        return Err(Refusal::invalid("device", vec![tr!("a paired device")]));
    }
    Ok(Order { device, found })
}

fn plan(summary: String, order: Order, mut rows: Vec<Row>) -> Plan<Order> {
    rows.insert(
        0,
        Row::new(RowKind::Thing, tr!("Device"), order.found.name.clone()),
    );
    Plan {
        effects: vec![match kind(order.found.kind) {
            Kind::Sound => Effect::Change,
            Kind::Input | Kind::Phone | Kind::Other => Effect::Disrupt,
        }],
        summary,
        rows,
        references: vec![order.device.to_string()],
        prepared: order,
    }
}

fn unchanged(bluetooth: &Bluetooth, order: &Order) -> Result<(), Refusal> {
    match seen(radio(bluetooth)?, &order.device)?.connected == order.found.connected {
        true => Ok(()),
        false => Err(Refusal::conflict(tr!("This was changed by something else"))),
    }
}

fn changed(
    order: Order,
    job: &Job,
    undo: Undo,
    change: impl FnOnce(&Bluetooth, &bande_bluetooth::Device) -> zbus::Result<()>,
) -> Result<Done<()>, Refusal> {
    let bluetooth = bluetooth()?;
    unchanged(&bluetooth, &order)?;
    let undo = undo.touching(&order.device, &[CONNECTED]);
    job.keep(undo.clone())?;
    if let Err(error) = change(&bluetooth, &order.found) {
        job.not_done()?;
        return Err(refusal(error));
    }
    Ok(Done::undone_by((), undo))
}

impl Perform<Devices> for Connect {
    type Prepared = Order;
    type Output = ();

    fn prepare(self, _owner: &Devices, limits: &Limits) -> Result<Plan<Order>, Refusal> {
        let order = order(self.device, limits)?;
        let summary = tr!("Connect {device}", device = order.found.name.clone());
        Ok(plan(summary, order, Vec::new()))
    }

    fn perform(order: Order, _owner: &Devices, job: &Job) -> Result<Done<()>, Refusal> {
        if order.found.connected {
            return Ok(Done::new(()));
        }
        let undo = Undo::by(Disconnect {
            device: order.device.clone(),
        })?;
        changed(order, job, undo, Bluetooth::connect)
    }
}

impl Perform<Devices> for Disconnect {
    type Prepared = Order;
    type Output = ();

    fn prepare(self, _owner: &Devices, limits: &Limits) -> Result<Plan<Order>, Refusal> {
        let order = order(self.device, limits)?;
        let mut rows = Vec::new();
        if kind(order.found.kind) == Kind::Input {
            rows.push(Row::new(
                RowKind::Loss,
                tr!("Input"),
                tr!("Typing or pointing with it stops until it is connected again"),
            ));
        }
        let summary = tr!("Disconnect {device}", device = order.found.name.clone());
        Ok(plan(summary, order, rows))
    }

    fn perform(order: Order, _owner: &Devices, job: &Job) -> Result<Done<()>, Refusal> {
        if !order.found.connected {
            return Ok(Done::new(()));
        }
        let undo = Undo::by(Connect {
            device: order.device.clone(),
        })?;
        changed(order, job, undo, Bluetooth::disconnect)
    }
}
