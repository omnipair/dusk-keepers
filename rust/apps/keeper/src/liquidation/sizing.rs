//! Close-factor sizing. The program decides every fill size; the keeper never
//! searches sizes or discounts.
//!
//! A flash partial is quoted once with the operator's repayment cap (by default
//! `u64::MAX`), which the program clamps to `LIQUIDATION_CLOSE_FACTOR_BPS` of
//! the debt shares. When it is refused, the keeper quotes the full close, which
//! the program allows only when the position is insolvent or the close-factor
//! partial cannot improve health. The emergency write-off has no partials: it
//! closes an EMA-insolvent position whole.

/// Inventory payments are grossed up for transfer fees and share rounding, so a
/// proportional resize can land one share above the budget. Bound the retries.
pub(super) const INVENTORY_FIT_QUOTES: usize = 4;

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
