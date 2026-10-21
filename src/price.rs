//! Turning token counts into cost.
//!
//! No dollar price is compiled in. The default mode weights each token class
//! relative to the base input price; `--prices` supplies a per-model table.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::Error;
use crate::transcript::Tokens;

/// Cost per token class: one weight or price for each field of [`Tokens`].
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rates {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
}

impl Rates {
    /// Weights relative to the base input price.
    pub const RELATIVE: Rates = Rates {
        input: 1.0,
        output: 5.0,
        cache_read: 0.1,
        cache_write_5m: 1.25,
        cache_write_1h: 2.0,
    };

    /// Cost of each token class, in the units of these rates per token.
    pub fn apply(&self, t: &Tokens) -> ClassCost {
        ClassCost {
            input: t.input as f64 * self.input,
            output: t.output as f64 * self.output,
            cache_read: t.cache_read as f64 * self.cache_read,
            cache_write_5m: t.cache_write_5m as f64 * self.cache_write_5m,
            cache_write_1h: t.cache_write_1h as f64 * self.cache_write_1h,
        }
    }
}

/// Cost broken down by token class.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize)]
pub struct ClassCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
}

impl ClassCost {
    pub fn total(&self) -> f64 {
        self.input + self.output + self.cache_read + self.cache_write_5m + self.cache_write_1h
    }

    pub fn add(&mut self, o: &ClassCost) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write_5m += o.cache_write_5m;
        self.cache_write_1h += o.cache_write_1h;
    }
}

/// A `--prices` file: `[models.<name>]` tables of $/MTok.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceFile {
    pub models: BTreeMap<String, Rates>,
}

#[derive(Debug, Clone)]
pub enum Pricing {
    /// Input-token-equivalents.
    Relative,
    /// Dollars from a per-model $/MTok table.
    Dollars(PriceFile),
}

impl Pricing {
    pub fn load(path: &Path) -> Result<Self, Error> {
        let text = std::fs::read_to_string(path).map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&text).map_err(|e| match e {
            Error::Toml { source, .. } => Error::Toml {
                path: path.to_path_buf(),
                source,
            },
            e => e,
        })
    }

    pub fn parse(text: &str) -> Result<Self, Error> {
        let file: PriceFile = toml::from_str(text).map_err(|source| Error::Toml {
            path: Default::default(),
            source,
        })?;
        Ok(Pricing::Dollars(file))
    }

    /// Cost of `tokens` for `model`, or `None` if the model has no price.
    /// Relative mode prices every model the same.
    pub fn cost(&self, model: &str, tokens: &Tokens) -> Option<ClassCost> {
        match self {
            Pricing::Relative => Some(Rates::RELATIVE.apply(tokens)),
            Pricing::Dollars(f) => f.models.get(model).map(|r| {
                let mut c = r.apply(tokens);
                for v in [
                    &mut c.input,
                    &mut c.output,
                    &mut c.cache_read,
                    &mut c.cache_write_5m,
                    &mut c.cache_write_1h,
                ] {
                    *v /= 1e6;
                }
                c
            }),
        }
    }

    pub fn unit(&self) -> &'static str {
        match self {
            Pricing::Relative => "input-equivalents",
            Pricing::Dollars(_) => "usd",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = r#"
        [models.claude-opus-5-5]
        input = 5.0
        output = 25.0
        cache_read = 0.5
        cache_write_5m = 6.25
        cache_write_1h = 10.0
    "#;

    fn tokens() -> Tokens {
        Tokens {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
        }
    }

    #[test]
    fn relative_mode_applies_class_weights() {
        let c = Pricing::Relative.cost("anything", &tokens()).unwrap();
        assert_eq!(c.total(), 1e6 * (1.0 + 5.0 + 0.1 + 1.25 + 2.0));
        assert_eq!(c.cache_write_5m, 1.25e6);
        assert_eq!(c.cache_write_1h, 2.0e6);
    }

    #[test]
    fn dollar_mode_divides_rates_by_a_million() {
        let p = Pricing::parse(TABLE).unwrap();
        let c = p.cost("claude-opus-5-5", &tokens()).unwrap();
        assert_eq!(c.total(), 5.0 + 25.0 + 0.5 + 6.25 + 10.0);
    }

    #[test]
    fn unknown_model_is_unpriced() {
        let p = Pricing::parse(TABLE).unwrap();
        assert!(p.cost("claude-opus-5-5-20261001", &tokens()).is_none());
        assert!(p.cost("unknown", &tokens()).is_none());
    }

    #[test]
    fn missing_rate_is_an_error() {
        assert!(Pricing::parse("[models.m]\ninput = 1.0\n").is_err());
    }
}
