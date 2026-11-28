use bande_intents::{
    Computed, Done, Effect, Intent, Job, Limits, Perform, Plan, Refusal, Row, RowKind, Text,
};
use bande_l10n::{text, tr};

use crate::Calculator;

/// Compute an expression, with units; a result such as "6.213711922 mi".
#[derive(Intent)]
#[intent(id = "calculator.compute", title = text!("Calculate"), effects = [Read])]
pub struct Compute {
    /// Such as "3 * (4 + 5)" or "10 km in mi".
    pub expression: Text<1024>,
}

impl Perform<Calculator> for Compute {
    type Prepared = String;
    type Output = Computed<Text<1024>>;

    fn prepare(self, _owner: &Calculator, _limits: &Limits) -> Result<Plan<String>, Refusal> {
        let expression = self.expression.0;
        let value = bande_search::calculate(expression.trim())
            .ok_or_else(|| {
                Refusal::invalid(
                    "expression",
                    vec!["3 * (4 + 5)".to_owned(), "10 km in mi".to_owned()],
                )
            })?
            .value;
        Ok(Plan {
            effects: vec![Effect::Read],
            summary: tr!("Calculate"),
            rows: vec![Row::new(RowKind::Text, tr!("Expression"), expression)],
            references: Vec::new(),
            prepared: value,
        })
    }

    fn perform(
        value: String,
        _owner: &Calculator,
        _job: &Job,
    ) -> Result<Done<Computed<Text<1024>>>, Refusal> {
        Ok(Done::new(Computed(value.into())))
    }
}
