//! Token, dollar, wall-clock and tool-call budgets.
//!
//! Limits come from the `[budget]` table. The run loop copies them into its
//! [`BudgetSnapshot`] and asks [`tripped`] before every model and tool call.
//! A budget is spent when what has been used reaches the limit, so
//! `max_tool_calls = 400` allows exactly 400 calls. Tokens, dollars and wall
//! time are only known after a call returns, so the call that crosses one of
//! those limits completes and the next one is refused.

use std::fmt;

use tether_types::BudgetSnapshot;

use crate::config::BudgetConfig;

/// The limits of a run. `None` means unlimited.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Limits {
    pub max_tokens: Option<u64>,
    pub max_usd: Option<f64>,
    pub max_wall_secs: Option<u64>,
    pub max_tool_calls: Option<u64>,
}

impl From<&BudgetConfig> for Limits {
    fn from(config: &BudgetConfig) -> Self {
        Self {
            max_tokens: config.max_tokens,
            max_usd: config.max_usd,
            max_wall_secs: config.max_wall_secs,
            max_tool_calls: config.max_tool_calls,
        }
    }
}

impl Limits {
    /// A snapshot with nothing used yet and these limits.
    pub fn fresh(&self) -> BudgetSnapshot {
        BudgetSnapshot {
            tokens_limit: self.max_tokens,
            usd_limit: self.max_usd,
            wall_secs_limit: self.max_wall_secs,
            tool_calls_limit: self.max_tool_calls,
            ..BudgetSnapshot::default()
        }
    }
}

/// One of the four limits, by its `tether.toml` key. What a budget amend
/// names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    MaxTokens,
    MaxUsd,
    MaxWallSecs,
    MaxToolCalls,
}

impl Field {
    pub const ALL: [Self; 4] = [
        Self::MaxTokens,
        Self::MaxUsd,
        Self::MaxWallSecs,
        Self::MaxToolCalls,
    ];

    /// The key in `[budget]`.
    pub fn name(self) -> &'static str {
        match self {
            Self::MaxTokens => "max_tokens",
            Self::MaxUsd => "max_usd",
            Self::MaxWallSecs => "max_wall_secs",
            Self::MaxToolCalls => "max_tool_calls",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|field| field.name() == name)
    }

    /// The limit `snapshot` has for this field, as the policy file would
    /// write it: whole for a count, with its decimals for dollars. `None`
    /// when there is no limit.
    pub fn limit(self, snapshot: &BudgetSnapshot) -> Option<serde_json::Number> {
        match self {
            Self::MaxTokens => snapshot.tokens_limit.map(Into::into),
            Self::MaxUsd => snapshot.usd_limit.and_then(serde_json::Number::from_f64),
            Self::MaxWallSecs => snapshot.wall_secs_limit.map(Into::into),
            Self::MaxToolCalls => snapshot.tool_calls_limit.map(Into::into),
        }
    }

    /// `to` as a limit for this field, written as the policy file would
    /// write it, or why it cannot be one. A count is a whole number, dollars
    /// are a number that is not negative, and neither is ever "no limit".
    pub fn limit_from(self, to: f64) -> Result<serde_json::Number, String> {
        let name = self.name();
        if !to.is_finite() || to < 0.0 {
            return Err(format!(
                "{name} must be a number that is not negative, and {to} is not"
            ));
        }
        if self == Self::MaxUsd {
            return serde_json::Number::from_f64(to)
                .ok_or_else(|| format!("{name} cannot be {to}"));
        }
        // Whole, and small enough that the number given is the number meant.
        if to.fract() != 0.0 || to > 9_007_199_254_740_992.0 {
            return Err(format!("{name} is a whole number, and {to} is not"));
        }
        Ok((to as u64).into())
    }

    /// Make `to` this field's limit in `snapshot`. False, and nothing
    /// changed, when `to` is not a limit this field can have.
    pub fn set(self, snapshot: &mut BudgetSnapshot, to: &serde_json::Number) -> bool {
        match self {
            Self::MaxUsd => match to.as_f64().filter(|usd| usd.is_finite() && *usd >= 0.0) {
                Some(usd) => snapshot.usd_limit = Some(usd),
                None => return false,
            },
            count => {
                let Some(to) = to.as_u64() else {
                    return false;
                };
                match count {
                    Self::MaxTokens => snapshot.tokens_limit = Some(to),
                    Self::MaxWallSecs => snapshot.wall_secs_limit = Some(to),
                    _ => snapshot.tool_calls_limit = Some(to),
                }
            }
        }
        true
    }
}

/// A spent budget, named by its `tether.toml` key.
#[derive(Debug, Clone, PartialEq)]
pub struct Tripped {
    pub budget: &'static str,
    pub used: f64,
    pub limit: f64,
}

impl fmt::Display for Tripped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({} of {})", self.budget, self.used, self.limit)
    }
}

/// The first spent budget in `snapshot`, if any.
pub fn tripped(snapshot: &BudgetSnapshot) -> Option<Tripped> {
    let checks = [
        (
            "max_tokens",
            snapshot.tokens_used as f64,
            snapshot.tokens_limit.map(|limit| limit as f64),
        ),
        ("max_usd", snapshot.usd_used, snapshot.usd_limit),
        (
            "max_wall_secs",
            snapshot.wall_secs_used as f64,
            snapshot.wall_secs_limit.map(|limit| limit as f64),
        ),
        (
            "max_tool_calls",
            snapshot.tool_calls_used as f64,
            snapshot.tool_calls_limit.map(|limit| limit as f64),
        ),
    ];
    checks.into_iter().find_map(|(budget, used, limit)| {
        let limit = limit?;
        (used >= limit).then_some(Tripped {
            budget,
            used,
            limit,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::{tripped, Limits};

    fn limits() -> Limits {
        Limits {
            max_tokens: Some(100),
            max_usd: Some(1.5),
            max_wall_secs: Some(60),
            max_tool_calls: Some(3),
        }
    }

    #[test]
    fn nothing_trips_below_the_limits_or_without_them() {
        let mut snapshot = limits().fresh();
        snapshot.tokens_used = 99;
        snapshot.usd_used = 1.49;
        snapshot.wall_secs_used = 59;
        snapshot.tool_calls_used = 2;
        assert_eq!(tripped(&snapshot), None);

        let mut unlimited = Limits::default().fresh();
        unlimited.tokens_used = u64::MAX;
        unlimited.usd_used = 1e9;
        assert_eq!(tripped(&unlimited), None);
    }

    #[test]
    fn a_budget_is_spent_when_used_reaches_the_limit() {
        type Spend = fn(&mut tether_types::BudgetSnapshot);
        let spend: [(&str, Spend); 4] = [
            ("max_tokens (100 of 100)", |s| s.tokens_used = 100),
            ("max_usd (1.75 of 1.5)", |s| s.usd_used = 1.75),
            ("max_wall_secs (61 of 60)", |s| s.wall_secs_used = 61),
            ("max_tool_calls (3 of 3)", |s| s.tool_calls_used = 3),
        ];
        for (expected, spend) in spend {
            let mut snapshot = limits().fresh();
            spend(&mut snapshot);
            let tripped = tripped(&snapshot).map(|t| t.to_string());
            assert_eq!(tripped.as_deref(), Some(expected));
        }
    }

    #[test]
    fn a_field_takes_a_limit_written_as_the_policy_file_writes_it() {
        use super::Field;
        let mut snapshot = limits().fresh();
        assert_eq!(Field::parse("max_usd"), Some(Field::MaxUsd));
        assert_eq!(Field::parse("max_cats"), None);
        assert_eq!(
            Field::MaxUsd.limit(&snapshot).map(|n| n.to_string()),
            Some("1.5".to_owned())
        );
        assert_eq!(Field::MaxUsd.limit(&Limits::default().fresh()), None);

        // Dollars keep their decimals and counts are whole.
        let usd = Field::MaxUsd.limit_from(40.0).expect("dollars");
        assert_eq!(usd.to_string(), "40.0");
        assert!(Field::MaxUsd.set(&mut snapshot, &usd));
        assert_eq!(snapshot.usd_limit, Some(40.0));
        let calls = Field::MaxToolCalls.limit_from(400.0).expect("a count");
        assert_eq!(calls.to_string(), "400");
        assert!(Field::MaxToolCalls.set(&mut snapshot, &calls));
        assert_eq!(snapshot.tool_calls_limit, Some(400));

        // Not limits: half a call, a negative, and nothing at all.
        assert!(Field::MaxToolCalls.limit_from(2.5).is_err());
        assert!(Field::MaxTokens.limit_from(-1.0).is_err());
        assert!(Field::MaxUsd.limit_from(f64::NAN).is_err());
        assert!(!Field::MaxTokens.set(&mut snapshot, &usd));
        assert_eq!(snapshot.tokens_limit, Some(100));
    }

    #[test]
    fn the_first_spent_budget_is_the_one_named() {
        let mut snapshot = limits().fresh();
        snapshot.tool_calls_used = 3;
        snapshot.tokens_used = 500;
        assert_eq!(tripped(&snapshot).map(|t| t.budget), Some("max_tokens"));
    }
}
