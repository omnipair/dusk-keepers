//! Close-factor sizing. The program decides every fill size; the keeper never
//! searches sizes or discounts.
//!
//! A flash partial is quoted once with the operator's repayment cap (by default
//! `u64::MAX`), which the program clamps to `LIQUIDATION_CLOSE_FACTOR_BPS` of
//! the debt shares. An emergency partial sells exactly the close-factor share of
//! the collateral. When either partial is refused, the keeper quotes the full
//! close, which the program allows only when the position is insolvent or the
//! close-factor partial cannot improve health.

/// Mirrors the pinned IDL constant of the same name.
pub(super) const LIQUIDATION_CLOSE_FACTOR_BPS: u16 = 5_000;

/// Inventory payments are grossed up for transfer fees and share rounding, so a
/// proportional resize can land one share above the budget. Bound the retries.
pub(super) const INVENTORY_FIT_QUOTES: usize = 4;

/// `liquidation_close_factor_cap`: half the amount, rounded down. It is never
/// the whole amount, so a one-unit position has no partial.
pub(super) fn close_factor_cap(amount: u64) -> u64 {
    (u128::from(amount) * u128::from(LIQUIDATION_CLOSE_FACTOR_BPS) / 10_000) as u64
}

/// The next repayment to quote when a partial's gross wallet payment exceeds
/// the inventory budget: the quote's repayment scaled to the budget, and always
/// strictly smaller so every retry makes progress. `None` once nothing fits.
pub(super) fn inventory_fit(repayment: u64, gross_payment: u64, budget: u64) -> Option<u64> {
    if gross_payment <= budget {
        return Some(repayment);
    }
    let scaled = (u128::from(repayment) * u128::from(budget) / u128::from(gross_payment)) as u64;
    Some(scaled.min(repayment.checked_sub(1)?)).filter(|repay| *repay > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_factor_matches_the_pinned_idl_constant() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let idl: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("artifacts/dusk.json")).unwrap())
                .unwrap();
        let constant = idl["constants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "LIQUIDATION_CLOSE_FACTOR_BPS")
            .expect("pinned IDL exposes LIQUIDATION_CLOSE_FACTOR_BPS");
        assert_eq!(constant["type"], "u16");
        assert_eq!(
            constant["value"],
            LIQUIDATION_CLOSE_FACTOR_BPS.to_string().as_str()
        );
    }

    #[test]
    fn close_factor_cap_is_half_rounded_down_and_never_everything() {
        for (amount, cap) in [
            (0, 0),
            (1, 0),
            (2, 1),
            (3, 1),
            (1_000_001, 500_000),
            (u64::MAX, u64::MAX / 2),
        ] {
            assert_eq!(close_factor_cap(amount), cap, "amount {amount}");
            assert!(amount == 0 || close_factor_cap(amount) < amount);
        }
    }

    #[test]
    fn inventory_fit_shrinks_until_nothing_fits() {
        assert_eq!(inventory_fit(500, 515, 515), Some(500));
        assert_eq!(inventory_fit(500, 517, 515), Some(498));
        // Rounding that leaves the scaled amount unchanged still makes progress.
        assert_eq!(inventory_fit(500, 501, 500), Some(499));
        assert_eq!(inventory_fit(1, 3, 2), None);
        assert_eq!(inventory_fit(10, 1_000, 5), None);
        assert_eq!(inventory_fit(u64::MAX, u64::MAX, 0), None);
        assert_eq!(
            inventory_fit(u64::MAX / 2, u64::MAX, u64::MAX / 4),
            Some(u64::MAX / 8)
        );
    }
}
