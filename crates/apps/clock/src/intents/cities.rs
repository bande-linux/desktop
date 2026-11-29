use bande_clock::cities;
use bande_datetime::city_name;
use bande_intents::{
    Computed, Describe, Done, Effect, Find, Found, Intent, Job, Limits, Name, Perform, Plan, Ref,
    Refusal, Text, Thing, Wanted,
};
use bande_l10n::{text, tr};
use jiff::tz::TimeZone;
use jiff::{Span, Zoned};

use super::{Clocks, DOMAIN, formats, gone, plan};

/// A city, and the time of its zone from UTC.
#[derive(Thing)]
#[thing(id = "clock.city", title = text!("City"))]
pub struct City {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub offset: Option<Span>,
}

/// Find cities by name, country or time zone.
#[derive(Intent)]
#[intent(id = "clock.find_city", title = text!("Find Cities"), effects = [Read])]
pub struct FindCities {
    /// Words such as "Tokyo" or "Japan"; the cities in Clock when absent.
    pub text: Option<Text<256>>,
}

/// Tell what time it is, or was or will be, in a city.
#[derive(Intent)]
#[intent(id = "clock.compute_time", title = text!("Time in City"), effects = [Read])]
pub struct ComputeTime {
    pub city: Ref<City>,
    /// The time to tell there; now when absent.
    pub at: Option<Zoned>,
}

fn zone_of(city: &Ref<City>, limits: &Limits) -> Result<TimeZone, Refusal> {
    if !limits.covers(DOMAIN, city.as_str()) {
        return Err(gone());
    }
    jiff::tz::db().get(city.token()).map_err(|_| gone())
}

impl Find<Clocks> for FindCities {
    type Thing = City;

    fn find(self, clocks: &Clocks, limits: &Limits) -> Result<Found<City>, Refusal> {
        let zones = match self.text {
            Some(text) => {
                let all = cities::all();
                cities::matching(&all, &text.0)
                    .into_iter()
                    .map(|city| city.zone.clone())
                    .collect()
            }
            None => clocks.with(|state| Ok(state.clock.cities.clone()))?,
        };
        let found = zones
            .iter()
            .map(|zone| Ref::new(zone))
            .filter(|city| zone_of(city, limits).is_ok());
        Ok(Found::new(found.collect()))
    }
}

impl Describe<City> for Clocks {
    fn describe(
        &self,
        city: &Ref<City>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<City, Refusal> {
        let zone = zone_of(city, limits)?;
        let name = Name::new(&city_name(city.token()));
        let offset = Zoned::now().with_time_zone(zone).offset();
        Ok(City {
            reference: city.clone(),
            title: name.clone(),
            name: Some(name),
            offset: Some(Span::new().seconds(offset.seconds())),
        })
    }
}

impl Perform<Clocks> for ComputeTime {
    type Prepared = Zoned;
    type Output = Computed<Zoned>;

    fn prepare(self, _clocks: &Clocks, limits: &Limits) -> Result<Plan<Zoned>, Refusal> {
        let zone = zone_of(&self.city, limits)?;
        let there = self.at.unwrap_or_else(Zoned::now).with_time_zone(zone);
        let summary = tr!(
            "{time} in {city}",
            time = formats().date_time(&there, true),
            city = city_name(self.city.token())
        );
        Ok(plan(
            Effect::Read,
            summary,
            Vec::new(),
            Some(self.city.as_str()),
            there,
        ))
    }

    fn perform(
        there: Zoned,
        _clocks: &Clocks,
        _job: &Job,
    ) -> Result<Done<Computed<Zoned>>, Refusal> {
        Ok(Done::new(Computed(there)))
    }
}
