//! Payment amounts as an approval shows them and a spending policy bounds
//! them. Both read the same integer, so the text a user approves can never
//! state a different amount from the one a policy counts.

use std::fmt;

use crate::auth::USD_MINOR_UNITS_PER_DOLLAR;

/// What a payment approval is asked to authorize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaymentAmount {
    /// A USD stablecoin amount: shown exactly and bounded by USD policies.
    Usd(UsdAmount),
    /// Any other asset, already rendered in its own unit (`1.5 SOL`). It has
    /// no USD value, so a USD spending policy refuses it as unpriced.
    Unpriced(String),
}

impl PaymentAmount {
    /// The USD amount a policy bounds, when the asset has one.
    pub fn usd(&self) -> Option<UsdAmount> {
        match self {
            Self::Usd(amount) => Some(*amount),
            Self::Unpriced(_) => None,
        }
    }
}

impl fmt::Display for PaymentAmount {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usd(amount) => amount.fmt(formatter),
            Self::Unpriced(text) => formatter.write_str(text),
        }
    }
}

/// A USD stablecoin amount held exactly, in the coin's base units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsdAmount {
    base_units: u64,
    decimals: u8,
}

impl UsdAmount {
    /// `u64::MAX` has 20 digits, so 19 decimals already put every amount
    /// below one dollar; more would only add leading zeros.
    pub const DECIMALS_MAX: u8 = 19;

    /// Digits of [`USD_MINOR_UNITS_PER_DOLLAR`] after the decimal point.
    const MINOR_UNIT_DECIMALS: u8 = 4;

    /// `None` when `decimals` exceeds [`Self::DECIMALS_MAX`].
    pub fn new(base_units: u64, decimals: u8) -> Option<Self> {
        (decimals <= Self::DECIMALS_MAX).then_some(Self {
            base_units,
            decimals,
        })
    }

    /// An amount already counted in USD ten-thousandths.
    pub const fn from_minor_units(minor_units: u64) -> Self {
        Self {
            base_units: minor_units,
            decimals: Self::MINOR_UNIT_DECIMALS,
        }
    }

    /// The amount in USD ten-thousandths, rounded up so a policy never counts
    /// less than leaves the account. An amount past `u64::MAX` ten-thousandths
    /// counts as `u64::MAX`, which every cap refuses.
    pub fn minor_units(self) -> u64 {
        let base_units = u128::from(self.base_units);
        let minor_units = if self.decimals >= Self::MINOR_UNIT_DECIMALS {
            base_units.div_ceil(10u128.pow(u32::from(self.decimals - Self::MINOR_UNIT_DECIMALS)))
        } else {
            base_units * 10u128.pow(u32::from(Self::MINOR_UNIT_DECIMALS - self.decimals))
        };
        u64::try_from(minor_units).unwrap_or(u64::MAX)
    }
}

impl fmt::Display for UsdAmount {
    /// Every base unit, with at least cents: `$0`, `$0.10`, `$0.001234`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        const CENT_DECIMALS: usize = 2;
        if self.base_units == 0 {
            return formatter.write_str("$0");
        }
        let decimals = usize::from(self.decimals);
        let digits = format!("{:0>width$}", self.base_units, width = decimals + 1);
        let (whole, fraction) = digits.split_at(digits.len() - decimals);
        let fraction = fraction.trim_end_matches('0');
        write!(
            formatter,
            "${whole}.{fraction:0<width$}",
            width = CENT_DECIMALS
        )
    }
}

const _: () =
    assert!(USD_MINOR_UNITS_PER_DOLLAR == 10u64.pow(UsdAmount::MINOR_UNIT_DECIMALS as u32));

#[cfg(test)]
mod tests {
    use super::*;

    fn usd(base_units: u64, decimals: u8) -> UsdAmount {
        UsdAmount::new(base_units, decimals).unwrap()
    }

    #[test]
    fn shows_every_base_unit_with_at_least_cents() {
        for (base_units, decimals, expected) in [
            (0, 6, "$0"),
            (1, 6, "$0.000001"),
            (50, 6, "$0.00005"),
            (1_234, 6, "$0.001234"),
            (10_000, 6, "$0.01"),
            (100_000, 6, "$0.10"),
            (1_000_000, 6, "$1.00"),
            (1_001_500, 6, "$1.0015"),
            (1_500_000, 6, "$1.50"),
            (u64::MAX, 6, "$18446744073709.551615"),
            (5, 0, "$5.00"),
            (5, 1, "$0.50"),
            (1, 19, "$0.0000000000000000001"),
            (u64::MAX, 19, "$1.8446744073709551615"),
        ] {
            assert_eq!(usd(base_units, decimals).to_string(), expected);
        }
    }

    #[test]
    fn counts_minor_units_rounded_up_never_down() {
        for (base_units, decimals, expected) in [
            (0, 6, 0),
            (1, 6, 1),
            (100, 6, 1),
            (101, 6, 2),
            (1_234, 6, 13),
            (1_000_000, 6, 10_000),
            (7, 4, 7),
            (5, 0, 50_000),
            (1, 19, 1),
            (u64::MAX, 19, 18_447),
            (u64::MAX, 6, u64::MAX / 100 + 1),
        ] {
            assert_eq!(usd(base_units, decimals).minor_units(), expected);
        }
    }

    #[test]
    fn saturates_instead_of_overflowing() {
        assert_eq!(usd(u64::MAX, 0).minor_units(), u64::MAX);
        assert_eq!(usd(u64::MAX / 1_000 + 1, 1).minor_units(), u64::MAX);
    }

    #[test]
    fn refuses_more_decimals_than_any_amount_needs() {
        assert!(UsdAmount::new(1, UsdAmount::DECIMALS_MAX).is_some());
        assert!(UsdAmount::new(1, UsdAmount::DECIMALS_MAX + 1).is_none());
    }

    #[test]
    fn minor_units_round_trip() {
        let amount = UsdAmount::from_minor_units(12_345);
        assert_eq!(amount.minor_units(), 12_345);
        assert_eq!(amount.to_string(), "$1.2345");
    }

    #[test]
    fn only_usd_amounts_carry_a_usd_value() {
        let usd_amount = usd(1_000_000, 6);
        assert_eq!(PaymentAmount::Usd(usd_amount).usd(), Some(usd_amount));
        let sol = PaymentAmount::Unpriced("1.5 SOL".to_string());
        assert_eq!(sol.usd(), None);
        assert_eq!(sol.to_string(), "1.5 SOL");
    }
}
