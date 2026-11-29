use bande_content_lines::{Component, Property, escape, unescape};
use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::tz::Zones;
use crate::value::{Duration, Moment};

#[derive(Debug, Clone, PartialEq)]
pub enum Trigger {
    Relative { offset: Duration, from_end: bool },
    Absolute(Timestamp),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Alarm {
    pub trigger: Trigger,
    pub action: String,
    pub description: String,
    pub component: Component,
}

impl Alarm {
    pub fn before(offset: Duration) -> Self {
        Self {
            trigger: Trigger::Relative {
                offset,
                from_end: false,
            },
            action: "DISPLAY".to_owned(),
            description: String::new(),
            component: Component::new("VALARM"),
        }
    }

    /// Whether it tells the person here, and is not a mail.
    pub fn is_shown(&self) -> bool {
        ["DISPLAY", "AUDIO"]
            .iter()
            .any(|action| self.action.eq_ignore_ascii_case(action))
    }

    pub fn parse(component: &Component) -> Option<Self> {
        let trigger = component.property("TRIGGER")?;
        let absolute = trigger
            .param("VALUE")
            .is_some_and(|kind| kind.eq_ignore_ascii_case("DATE-TIME"));
        let trigger = match absolute {
            true => Trigger::Absolute(
                Moment::parse_text(&trigger.value, None, None, &Zones::default())?
                    .timestamp(&TimeZone::UTC),
            ),
            false => Trigger::Relative {
                offset: Duration::parse(&trigger.value)?,
                from_end: trigger
                    .param("RELATED")
                    .is_some_and(|related| related.eq_ignore_ascii_case("END")),
            },
        };
        Some(Self {
            trigger,
            action: component
                .value("ACTION")
                .unwrap_or("DISPLAY")
                .trim()
                .to_owned(),
            description: component
                .value("DESCRIPTION")
                .map(unescape)
                .unwrap_or_default(),
            component: component.clone(),
        })
    }

    /// The `VALARM`, described by `summary` when it has no description of its own.
    pub fn to_component(&self, summary: &str) -> Component {
        let mut component = self.component.clone();
        component.properties.retain(|property| {
            !["TRIGGER", "ACTION", "DESCRIPTION"].contains(&property.name.as_str())
        });
        let trigger = match &self.trigger {
            Trigger::Relative { offset, from_end } => {
                let property = Property::new("TRIGGER", offset.to_text());
                match from_end {
                    true => property.with_param("RELATED", "END"),
                    false => property,
                }
            }
            Trigger::Absolute(at) => Moment::utc(*at)
                .property("TRIGGER")
                .with_param("VALUE", "DATE-TIME"),
        };
        component.push(trigger);
        component.push(Property::new("ACTION", self.action.clone()));
        let description = match self.description.is_empty() {
            true => summary,
            false => self.description.as_str(),
        };
        component.push(Property::new("DESCRIPTION", escape(description)));
        component
    }
}
