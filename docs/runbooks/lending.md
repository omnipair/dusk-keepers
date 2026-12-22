# Lending keeper

Run one service with `KEEPER_PROFILE=lending`. It discovers borrowing positions,
reads both debt sides directly from RPC, and previews current health. The removed
`lending-trigger`, `lending-bidder`, and `lending-settler` profiles fail startup;
update existing service configuration before deploying this revision.

## Modes

| `KEEPER_LENDING_MODE` | Behavior |
| --- | --- |
| `both` (default) | Try ordinary partial/full flash liquidation, then the emergency write-off of an EMA-insolvent position if no acceptable ordinary route exists. |
| `ordinary` | Only ordinary flash liquidation. |
| `emergency` | Only emergency settlement; ordinary repayment and inventory bounds are not required. |

Keep `KEEPER_MODE=shadow` with a `KEEPER_SHADOW_PUBLIC_KEY` to discover and simulate
without signing. Live mainnet startup needs the frozen lock and its
[release decision](../evidence/mainnet-20261223-release-decision.json). This
devnet artifact update does not grant live release permissions. See the
[devnet capture record](../devnet-capture.md) for the pinned deployment.

## Liquidation sizing (close factor)

The program sizes every fill; the keeper never searches fill sizes or discounts.
The rules are the "Keeper guide" in `docs/LIQUIDATION_CLOSE_FACTOR.md` of
[omnipair/dusk](https://github.com/omnipair/dusk) (PR #120).

| Path | Partial | Full close |
| --- | --- | --- |
| Flash | One quote with `max_repayment = KEEPER_FLASH_MAX_REPAY` (default `u64::MAX`) and `full = false`. The program burns at most half the debt shares (`LIQUIDATION_CLOSE_FACTOR_BPS` = 5,000) and clamps a larger request. The fill executes at the ramp discount and must improve health, else `LiquidationDoesNotImproveHealth`. | Quoted after any refused partial. Allowed only when the position is EMA-insolvent or the half partial cannot improve health, else `LiquidationRepayTooLarge`. Needs `KEEPER_FLASH_MAX_REPAY` of at least the debt. |
| Emergency write-off | None: `full = false` is rejected with `InvalidArgument`. | The only quote. Allowed only, and always, when the position is insolvent at the EMA price; a solvent position is rejected with `PositionNotLiquidatable`. |

Each pass, per position and debt side:

1. Read `preview_liquidation_health`. Stop if the position is not eligible.
2. Quote the close-factor flash partial.
3. If the program refuses it for any reason, or its execution simulation misses
   the configured bounds, re-read state and health, then quote the full close.
4. In `both` mode, if no flash route passes, re-read again. When the position
   is insolvent at the EMA price, quote the emergency write-off, which closes it
   whole.
5. Submit the selected plan once. The next pass (every `DISCOVERY_INTERVAL_MS`,
   default 5 s) re-reads health after journal reconciliation and repeats: one
   partial can leave the position liquidatable but healthier.

There is no recovery target (the former maintenance + 2 points), no discount
search and no fill-size proof. The close factor is a maximum, so an inventory
wallet that cannot fund the half partial requotes a smaller one (see below).
Internal and Jupiter settlement quote only the close-factor partial: if it misses
`KEEPER_LIQUIDATION_MIN_PROFIT`, the position is reported unfilled and no
smaller fill is tried. Lower `KEEPER_FLASH_MAX_REPAY` to cap fills on thin routes.

**Deployment dependency.** This sizing needs a close-factor program, such as
the pinned candidate (Dusk `4956e99c`). The archived `mainnet-2026-11-19`
program (Dusk `aa196e34`) predates the close factor: it rejects a partial that
overshoots its first recovery instead of clamping it, so against it the
`u64::MAX` partial is usually refused and most positions stay unfilled. Never
run this keeper against that program.

## Economic bounds

Ordinary execution requires `KEEPER_FLASH_MAX_REPAY`. Jupiter settlement
(`KEEPER_FLASH_SETTLEMENT=jupiter`, the default) routes collateral through the
Swap API V2 and settles externally in one transaction. It requires
`KEEPER_LIQUIDATION_MIN_PROFIT` in debt-token atoms, as does explicit internal
settlement (`KEEPER_FLASH_SETTLEMENT=dusk`). Jupiter is mainnet-only; set `dusk`
explicitly for devnet. See [Jupiter routing](jupiter-routing.md) for configuration,
supported instructions, verification and rollout limits. The leverage worker
uses the same ordinary routing setting.

For an inventory purchase, set `KEEPER_FLASH_SETTLEMENT=inventory`,
`KEEPER_FLASH_MAX_PAYMENT_DEBIT`, and `KEEPER_FLASH_MIN_COLLATERAL_CREDIT`.
It pays the debt token from that worker's wallet and keeps the quoted collateral,
without a swap, market-price comparison, or profit floor. It supports every
discovered supported market; the obsolete `KEEPER_FLASH_MARKET` setting is ignored.
The transfer is grossed up for effective token transfer fees. The first partial
quote requests at most the wallet balance and the debit bound. If its gross
payment still exceeds either, the keeper requotes the partial scaled to that
budget, at most four quotes per pass. A quote below the collateral minimum is not
requoted, since a smaller fill only lowers the credit. Simulated debt reduction, wallet debit/credit, session
closure, and all on-chain eligibility rules still must pass.

To buy at the program's quoted terms up to available inventory, explicitly set
`KEEPER_FLASH_MAX_REPAY=18446744073709551615`,
`KEEPER_FLASH_MAX_PAYMENT_DEBIT=18446744073709551615`, and
`KEEPER_FLASH_MIN_COLLATERAL_CREDIT=1`. These remove the operator's amount ceilings
while requiring at least one collateral atom; they do not bypass wallet balances
or protocol rules. `KEEPER_LIQUIDATION_MIN_PROFIT` does not filter ordinary
inventory purchases, but is still required for emergency evaluation in `both` mode.

With `KEEPER_LOG_POSITIONS=1`, logs show every preview's amount and full/partial
flag, exact program rejection codes, quoted repayment/fees/gross wallet payment,
available inventory, and collateral credit. Simulation amounts are labeled
`SIMULATED`; only finalized receipts report actual payments and received assets.
An inventory acquisition is reported as tokens paid and collateral received,
without claiming that the collateral is realized profit.

On markets with active hLP, liquidation settlement also supplies the hLP interest
accounting prefix, both asset mints and both reserve vaults. These are required
even for inventory purchases when repayment includes accrued interest. This
does not activate the separate hLP recovery worker or swap the seized collateral.

Emergency execution independently requires `KEEPER_LIQUIDATION_MIN_PROFIT`.
`KEEPER_EMERGENCY_SLIPPAGE_BPS` optionally tolerates movement between the preview
and execution quotes for both the reward and swap output. It defaults to `0`
(exact quotes), accepts `0..10000` basis points, and never lowers the transaction's
reward floor below `KEEPER_LIQUIDATION_MIN_PROFIT`. For example, `10` allows 0.1%.
`10000` allows 100%: the quote-derived reward and swap-output floors become zero,
while the configured minimum profit remains enforced on chain.
An inventory purchase bound does not replace the emergency reward/profit bound.
Full liquidation always requires an accepted full preview; a refused or
unprofitable partial is never permission. Both mechanisms retain their pinned protocol
eligibility and loss-allocation rules.

## Simulation fallback

A refused close-factor partial, or an expected rejection of its execution
simulation, ends the partial phase for that attempt. The keeper discards the quote,
re-reads the position, market, wallet, oracle and fee accounts, and previews
health again before trying a full ordinary liquidation. The full preview must
independently permit closing the position; a partial rejection is not permission.

If no full ordinary route passes and `KEEPER_LENDING_MODE=both`, the keeper
refreshes again and checks emergency eligibility before quoting the emergency
write-off. The pinned emergency threshold is insolvency at the EMA price (debt at
or above collateral value). The on-chain emergency preview and execution
simulation must still approve the write-off, payment and reward bounds. Logs identify each refresh
and explain when emergency is unavailable. This sequence is bounded to one
partial phase, one full phase and one emergency phase per position attempt.

Unexpected program errors, RPC failures and invariant failures abort the attempt.
Once a selected plan enters submission, no failure triggers another route;
pending signatures must be reconciled before a later attempt.

## Submission and recovery

Route selection finishes before submission. An unexpected preview, RPC, or
invariant error aborts evaluation. A selected plan is submitted once through the
PostgreSQL journal; a submission timeout or unknown signature never triggers the
other mechanism. Recovery reconciles pending signatures before new work. All
instances must share the same `DATABASE_URL` to coordinate position/debt-side
locks and pending transactions.

Configure the wallet, SOL reserve, per-pass budget and optional address lookup
table as for the prior executors. When switching from two instances to one,
remove the old deployments and preserve their journal database until pending
transactions have been reconciled. Do not discard pending records to start the
new service.
