mod calculator;
mod dictionary;

use bande_intents::{Domain, Refusal, Store};
use bande_l10n::tr;

use crate::dictionary::Dictionary;

/// The calculator.
pub struct Calculator;

impl Store for Calculator {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        Err(Refusal::not_found(reference.to_owned()))
    }
}

/// The domain `calculator`.
pub fn calculator() -> Domain<Calculator> {
    Domain::new(|_| Ok(Calculator)).perform::<calculator::Compute>()
}

/// The domain `dictionary`.
pub fn dictionary() -> Domain<Dictionary> {
    Domain::new(|connection| Ok(Dictionary::new(connection.clone())))
        .find::<dictionary::Find>()
        .perform::<dictionary::Open>()
}

fn not_a_word() -> Refusal {
    Refusal::invalid("word", vec![tr!("a word")])
}
