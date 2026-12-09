//! Shared position-liquidation engine used by lending and leverage workers.
mod jupiter;
use super::{
    policy::{LiquidationMode, select_liquidation},
    position_log, simulation,
    sizing::{self, INVENTORY_FIT_QUOTES},
    validation::*,
};
use crate::runtime::flash_journal::recover_pending;
use crate::{
    liquidation::plan::{Context, Snapshot, address, key},
    runtime::execution::{AttemptReport, ExecutionError},
    runtime::flash_journal::Journal,
    runtime::rpc::{RpcClient, account_discriminator},
    runtime::signer::TransactionSigner,
    runtime::transaction::{Instruction, serialize_transaction},
};
use borsh::BorshDeserialize;
use dusk_adapter::{
    AccountLayoutManifest, InstructionContract,
    liquidation::{EmergencyLiquidationQuote, FlashLiquidationQuote, LiquidationHealth},
    transfer_fees::CLOCK,
};
use keeper_core::{OutcomeStatus, ReasonCode};
use sha2::Digest;
use std::collections::BTreeSet;
type Result<T> = std::result::Result<T, String>;
#[derive(Clone, Copy)]
pub enum PositionKind {
    Borrowing,
    Leverage,
}

pub struct LiquidationJob<'a> {
    pub client: &'a RpcClient,
    pub layout: &'a AccountLayoutManifest,
    pub contract: &'a InstructionContract,
    pub signer: &'a dyn TransactionSigner,
    pub dry_run: bool,
    pub kind: PositionKind,
    pub liquidation_mode: LiquidationMode,
    pub max_sends: usize,
    pub priority_markets: &'a BTreeSet<[u8; 32]>,
}
type PreparedPlan = (Context, Snapshot, LiquidationPlan);

struct LiquidationPlan {
    action: &'static str,
    instructions: Vec<Instruction>,
    minimum_profit: u64,
    route_state: Option<jupiter::RouteState>,
}

/// How an inventory-funded flash quote compares with the wallet and the
/// operator's payment and collateral bounds.
enum InventoryBounds {
    Fits,
    /// The gross wallet payment exceeds the balance or the payment cap.
    OverBudget {
        gross: u64,
    },
    BelowMinimumCollateral,
}

impl LiquidationJob<'_> {
    pub fn run_pass(&self) -> std::result::Result<Vec<AttemptReport>, ExecutionError> {
        let mut reports =
            recover_pending(self.client, &self.contract.protocol_revision, self.dry_run)?;
        let pending = if self.dry_run {
            BTreeSet::new()
        } else {
            Journal::connect(&std::env::var("DATABASE_URL").map_err(|_| {
                ExecutionError::Assembly("DATABASE_URL is required before signing".into())
            })?)
            .and_then(|mut j| j.pending_sides(&self.contract.protocol_revision))
            .map_err(ExecutionError::Assembly)?
        };
        let kind = match self.kind {
            PositionKind::Borrowing => "BorrowPosition",
            PositionKind::Leverage => "LeveragePosition",
        };
        let program = &self.layout.program_id;
        let reader = self
            .layout
            .reader(kind)
            .map_err(|e| ExecutionError::Assembly(e.to_string()))?;
        let active_markets: BTreeSet<_> = self
            .client
            .market_accounts(self.layout)?
            .into_iter()
            .filter_map(|(address, data)| {
                crate::runtime::accounts::MarketAccounts::decode(self.layout, address, &data)
                    .map(|_| address)
            })
            .collect();
        let mut positions = self
            .client
            .program_accounts(program, account_discriminator(kind))?;
        positions.sort_by_key(|(_, data)| {
            !reader
                .pubkey("market", data)
                .ok()
                .is_some_and(|k| self.priority_markets.contains(&k))
        });
        let mut attempted = 0;
        let mut jupiter_budget = if self.liquidation_mode != LiquidationMode::Emergency
            && settlement().map_err(ExecutionError::Assembly)? == Settlement::Jupiter
        {
            crate::routing::jupiter::Config::pass_budget().map_err(ExecutionError::Assembly)?
        } else {
            0
        };
        if position_log::enabled() {
            println!(
                "position_scan kind={kind} discovered={} execution_scope=all_supported_markets",
                positions.len()
            );
        }
        for (position, data) in positions {
            // Identity is a fixed owner/market prefix shared by wallet account
            // types. Full-layout readers intentionally reject retired shapes,
            // so scope discovery before invoking those readers.
            let market: [u8; 32] = data
                .get(40..72)
                .and_then(|v| v.try_into().ok())
                .ok_or_else(|| {
                    ExecutionError::Assembly("position identity prefix is truncated".into())
                })?;
            let owner = data.get(8..40).and_then(|v| v.try_into().ok());
            if !active_markets.contains(&market) {
                position_log::unavailable(
                    position,
                    market,
                    owner,
                    kind,
                    "market is missing or unsupported; no health evaluation or execution",
                );
                continue;
            }
            let sides = if kind == "LeveragePosition" {
                vec![
                    reader
                        .u8("debt_asset", &data)
                        .map_err(|e| ExecutionError::Assembly(e.to_string()))?,
                ]
            } else {
                vec![0, 1]
            };
            for side in sides {
                if pending.contains(&(position, side)) {
                    position_log::decision(
                        position,
                        side,
                        "pending signature: awaiting reconciliation; no new route requested",
                        None,
                    );
                    continue;
                }
                let limit_reached = send_limit_reached(attempted, self.max_sends);
                if limit_reached {
                    if !position_log::enabled() {
                        return Ok(reports);
                    }
                    let reason = "MONITOR ONLY: transaction budget used for this pass";
                    // Diagnostics only simulate health. No route selection,
                    // signing or journal submission occurs after the pass limit.
                    if let Err(error) = self.inspect_health(position, kind, side, Some(reason)) {
                        position_log::unavailable(
                            position,
                            market,
                            owner,
                            kind,
                            &format!("{reason}; {error}"),
                        );
                    }
                    continue;
                }
                match self.attempt(position, kind, side, &mut jupiter_budget) {
                    Ok(Some((signature, detail))) => {
                        position_log::decision(position, side, &detail, signature.as_deref());
                        if counts_toward_send_limit(&detail) {
                            attempted += 1;
                        }
                        reports.push(AttemptReport {
                            position: address(position),
                            debt_mint: String::new(),
                            status: if signature.is_some() {
                                OutcomeStatus::Executed
                            } else {
                                OutcomeStatus::Skipped
                            },
                            reason: if signature.is_some() {
                                ReasonCode::Confirmed
                            } else if !self.dry_run && counts_toward_send_limit(&detail) {
                                ReasonCode::StateChanged
                            } else {
                                ReasonCode::BoundsNotMet
                            },
                            race: None,
                            signature,
                            detail: Some(detail),
                        });
                    }
                    Ok(None) => {}
                    Err(e) => {
                        position_log::decision(position, side, &e, None);
                        attempted += 1;
                        reports.push(AttemptReport {
                            position: address(position),
                            debt_mint: String::new(),
                            status: OutcomeStatus::RetryableFailure,
                            reason: ReasonCode::SimulationRejected,
                            race: None,
                            signature: None,
                            detail: Some(e),
                        });
                    }
                }
            }
        }
        Ok(reports)
    }
    fn fresh(&self, position: [u8; 32], kind: &str, side: u8) -> Result<(Context, Snapshot)> {
        self.fresh_with_extra(position, kind, side, &[])
    }
    fn fresh_with_extra(
        &self,
        position: [u8; 32],
        kind: &str,
        side: u8,
        extra: &[[u8; 32]],
    ) -> Result<(Context, Snapshot)> {
        let r = self.layout.reader(kind).map_err(|e| e.to_string())?;
        let first = Snapshot::fetch(self.client, &[position], 0).map_err(|e| e.to_string())?;
        let market = r
            .pubkey(
                "market",
                first.owned(position, key(&self.layout.program_id)?)?,
            )
            .map_err(|e| e.to_string())?;
        let second = Snapshot::fetch(self.client, &[position, market], first.slot)
            .map_err(|e| e.to_string())?;
        let m = crate::runtime::accounts::MarketAccounts::decode(
            self.layout,
            market,
            second.owned(market, key(&self.layout.program_id)?)?,
        )
        .ok_or("invalid market")?;
        let keys = [position, market, m.base_mint, m.quote_mint, key(CLOCK)?];
        let third = Snapshot::fetch(self.client, &keys, second.slot).map_err(|e| e.to_string())?;
        let c = Context::resolve(
            self.layout,
            &third,
            position,
            self.signer.public_key(),
            kind,
            side,
        )?;
        let mut all = keys.to_vec();
        all.extend(c.named.values());
        all.extend(c.market.hlp_remaining_accounts().iter().map(|a| a.pubkey));
        all.extend(
            c.market
                .oracle_remaining_accounts()
                .iter()
                .map(|a| a.pubkey),
        );
        all.sort();
        all.dedup();
        // Executable/static keys are not needed in the semantic state snapshot.
        all.retain(|k| *k != c.program && *k != c.named["event_authority"]);
        if let Ok(table) = std::env::var("KEEPER_LIQUIDATION_LOOKUP_TABLE") {
            all.push(key(&table)?);
            all.sort();
            all.dedup();
        }
        all.extend_from_slice(extra);
        all.sort();
        all.dedup();
        let snapshot = Snapshot::fetch(self.client, &all, third.slot).map_err(|e| e.to_string())?;
        let c = Context::resolve(
            self.layout,
            &snapshot,
            position,
            self.signer.public_key(),
            kind,
            side,
        )?;
        for feed in c.market.oracle_remaining_accounts() {
            snapshot.account(feed.pubkey)?;
        }
        Ok((c, snapshot))
    }
    fn message(
        &self,
        c: &Context,
        s: &Snapshot,
        ixs: &[Instruction],
        hash: [u8; 32],
    ) -> Result<Vec<u8>> {
        simulation::compile_message_for(c.buyer, s, ixs, hash)
    }
    fn simulate(
        &self,
        c: &Context,
        snapshot: &Snapshot,
        ixs: &[Instruction],
        post: &[[u8; 32]],
    ) -> Result<serde_json::Value> {
        simulation::simulate_for(self.client, c.buyer, snapshot, ixs, post)
    }
    fn preview<T: BorshDeserialize>(
        &self,
        c: &Context,
        s: &Snapshot,
        ix: Instruction,
    ) -> Result<Option<T>> {
        let ordinary = ix.data.get(..8)
            == Some(sha2::Sha256::digest(b"global:preview_flash_liquidation")[..8].as_ref());
        let stage = if ordinary {
            "ordinary_preview"
        } else {
            "emergency_preview"
        };
        let amount = ix
            .data
            .get(9..17)
            .and_then(|v| v.try_into().ok())
            .map(u64::from_le_bytes);
        let probe = format!(
            "{}={} raw={} full={}",
            if ordinary { "repay" } else { "collateral" },
            amount.map_or_else(
                || "unknown".into(),
                |n| position_log::amount(
                    s,
                    c.named[if ordinary {
                        "debt_mint"
                    } else {
                        "collateral_mint"
                    }],
                    n
                )
            ),
            amount.map_or_else(|| "unknown".into(), |n| n.to_string()),
            ix.data.get(17) == Some(&1)
        );
        position_log::detail(c.position, stage, &probe);
        let mut instructions = crate::liquidation::plan::resources()?;
        instructions.push(ix);
        let value = self.simulate(c, s, &instructions, &[])?;
        if !value["value"]["err"].is_null() {
            position_log::detail(
                c.position,
                &format!("{stage}_rejected"),
                &format!("{probe}; {}", rejection_detail(&value)),
            );
            if compute_limit_rejection(&value) {
                eprintln!(
                    "keeper liquidation preview exceeded transaction compute limit; treating it as refused"
                );
                return Ok(None);
            }
            return if expected_bound_rejection(&value) || zero_share_probe(&value) {
                Ok(None)
            } else {
                Err(format!("unexpected preview rejection: {}", value["value"]))
            };
        }
        crate::liquidation::plan::decode_return(&value["value"]["returnData"], c.program).map(Some)
    }
    fn inspect_health(
        &self,
        position: [u8; 32],
        kind: &str,
        side: u8,
        monitor_reason: Option<&str>,
    ) -> Result<(Context, Snapshot, Option<LiquidationHealth>)> {
        let (c, s) = self.fresh(position, kind, side)?;
        if c.shares == 0 {
            position_log::health(&c, &s, None, None, monitor_reason);
            return Ok((c, s, None));
        }
        let mut preview = crate::liquidation::plan::resources()?;
        preview.push(c.health_preview(self.contract)?);
        let result = self.simulate(&c, &s, &preview, &[])?;
        if !result["value"]["err"].is_null() {
            return Err(format!(
                "health preview rejected: {}",
                result["value"]["err"]
            ));
        }
        let health: LiquidationHealth =
            crate::liquidation::plan::decode_return(&result["value"]["returnData"], c.program)?;
        position_log::health(
            &c,
            &s,
            Some(&health),
            result["context"]["slot"].as_u64(),
            monitor_reason,
        );
        Ok((c, s, Some(health)))
    }
    fn attempt(
        &self,
        position: [u8; 32],
        kind: &str,
        side: u8,
        jupiter_budget: &mut usize,
    ) -> Result<Option<(Option<String>, String)>> {
        let (c, s, health) = self.inspect_health(position, kind, side, None)?;
        let Some(health) = health else {
            return Ok(None);
        };
        if !health.eligible() {
            return Ok(None);
        }
        let setup = c.setup(&s)?;
        if !setup.is_empty() {
            return self
                .submit(&c, &s, "prepare_accounts", setup, 0, None)
                .map(Some);
        }
        let plan = select_liquidation(
            self.liquidation_mode,
            || self.ordinary_with_refresh(c, s, health, jupiter_budget),
            || self.emergency_with_refresh(position, kind, side),
        )?;
        if let Some((c, s, plan)) = plan {
            // Once a plan enters submission, every outcome returns to the journal.
            // Submission errors and unknown signatures never select another route.
            return self
                .submit(
                    &c,
                    plan.route_state.as_ref().map_or(&s, |r| &r.snapshot),
                    plan.action,
                    plan.instructions,
                    plan.minimum_profit,
                    plan.route_state.as_ref(),
                )
                .map(Some);
        }
        Ok(Some((None, "eligible but unfilled: neither the close-factor partial nor a permitted full close met the configured payment/profit bounds".into())))
    }

    fn ordinary_with_refresh(
        &self,
        c: Context,
        s: Snapshot,
        health: LiquidationHealth,
        jupiter_budget: &mut usize,
    ) -> Result<Option<PreparedPlan>> {
        let mut jupiter_builds = if settlement()? == Settlement::Jupiter {
            crate::routing::jupiter::Config::from_env()?.attempts
        } else {
            0
        };
        if let Some(plan) =
            self.ordinary_plan(&c, &s, &health, jupiter_budget, &mut jupiter_builds, false)?
        {
            return Ok(Some((c, s, plan)));
        }
        // The program allows a full close only when the close-factor partial
        // cannot improve health (or the position is insolvent). Quote it for any
        // refused partial; the program, not this keeper, decides.
        position_log::decision(
            c.position,
            c.debt_asset,
            "ordinary_fallback: close-factor partial unavailable; refreshing state and health before the full-close quote",
            None,
        );
        let (c, s, health) = self.inspect_health(c.position, &c.kind, c.debt_asset, None)?;
        let Some(health) = health.filter(|health| health.eligible()) else {
            return Ok(None);
        };
        if !c.setup(&s)?.is_empty() {
            return Err(
                "wallet accounts changed during full-liquidation refresh; retry next pass".into(),
            );
        }
        let plan =
            self.ordinary_plan(&c, &s, &health, jupiter_budget, &mut jupiter_builds, true)?;
        Ok(plan.map(|plan| (c, s, plan)))
    }

    fn emergency_with_refresh(
        &self,
        position: [u8; 32],
        kind: &str,
        side: u8,
    ) -> Result<Option<PreparedPlan>> {
        position_log::decision(
            position,
            side,
            "emergency_eligibility: refreshing state and health before emergency liquidation",
            None,
        );
        let (c, s, health) = self.inspect_health(position, kind, side, None)?;
        if !health.is_some_and(|health| health.emergency_allowed()) {
            position_log::decision(
                position,
                side,
                "emergency_unavailable: refreshed health is outside emergency eligibility",
                None,
            );
            return Ok(None);
        }
        if !c.setup(&s)?.is_empty() {
            return Err("wallet accounts changed during emergency refresh; retry next pass".into());
        }
        // Eligibility is only a prefilter. The on-chain preview must separately
        // approve the size, health improvement and any full-close permission.
        let plan = self.emergency_plan(&c, &s)?;
        Ok(plan.map(|plan| (c, s, plan)))
    }

    /// One flash quote per phase. The partial phase quotes the close-factor
    /// partial: `max_repayment` is the operator cap (by default `u64::MAX`), and
    /// the program clamps it to half the debt shares at the ramp discount. The
    /// full phase, which the caller runs on refreshed state after any refused
    /// partial, quotes the full close; the program allows it only when the
    /// position is insolvent or that partial cannot improve health. The keeper
    /// never searches fill sizes or discounts.
    fn ordinary_plan(
        &self,
        c: &Context,
        s: &Snapshot,
        health: &LiquidationHealth,
        jupiter_budget: &mut usize,
        jupiter_builds: &mut usize,
        full_only: bool,
    ) -> Result<Option<LiquidationPlan>> {
        position_log::progress(
            c.position,
            if full_only {
                "quoting the full flash liquidation"
            } else {
                "quoting the close-factor flash partial"
            },
        );
        if settlement()? == Settlement::Jupiter {
            return self.jupiter_plan(c, s, health, jupiter_budget, jupiter_builds, full_only);
        }
        let inventory = self.inventory_mode()?;
        let minimum_profit = if inventory {
            0
        } else {
            required_u64("KEEPER_LIQUIDATION_MIN_PROFIT")?
        };
        let cap = required_u64("KEEPER_FLASH_MAX_REPAY")?;
        if cap == 0 {
            return Err("KEEPER_FLASH_MAX_REPAY must be positive".into());
        }
        let budget = if inventory {
            let available = crate::liquidation::plan::token_amount(
                &s.account(c.named["buyer_refund_account"])?.data,
            )
            .ok_or("inventory debt token balance unavailable")?;
            let payment_cap = required_u64("KEEPER_FLASH_MAX_PAYMENT_DEBIT")?;
            let minimum_collateral = required_u64("KEEPER_FLASH_MIN_COLLATERAL_CREDIT")?;
            position_log::detail(
                c.position,
                "ordinary_inventory",
                &format!(
                    "wallet={} debt_mint={} collateral_mint={} balance={} balance_raw={available} max_repay_raw={cap} max_payment_raw={payment_cap} min_collateral_raw={minimum_collateral} | pay debt tokens; retain collateral; no swap; no price or profit filter",
                    address(c.buyer),
                    address(c.named["debt_mint"]),
                    address(c.named["collateral_mint"]),
                    position_log::amount(s, c.named["debt_mint"], available),
                ),
            );
            if available == 0 || payment_cap == 0 {
                position_log::detail(
                    c.position,
                    "ordinary_unavailable",
                    "no spendable debt-token inventory or payment budget",
                );
                return Ok(None);
            }
            Some(available.min(payment_cap))
        } else {
            None
        };
        if full_only {
            return self.full_flash_plan(c, s, health, cap, minimum_profit);
        }
        // The wallet payment always covers at least the repayment, so the
        // inventory budget bounds the requested repayment from the start.
        let mut repay = budget.map_or(cap, |budget| cap.min(budget));
        let mut quote = None;
        for _ in 0..INVENTORY_FIT_QUOTES {
            let Some(q) = self.preview::<FlashLiquidationQuote>(
                c,
                s,
                c.preview_flash(self.contract, repay, false)?,
            )?
            else {
                break;
            };
            let Some(budget) = budget else {
                quote = Some(q);
                break;
            };
            match self.inventory_bounds(c, s, &q)? {
                InventoryBounds::Fits => {
                    quote = Some(q);
                    break;
                }
                // A smaller partial only lowers the collateral credit.
                InventoryBounds::BelowMinimumCollateral => break,
                // A smaller partial is still a valid partial: the close factor
                // is a maximum. Scale this one to the inventory budget.
                InventoryBounds::OverBudget { gross } => {
                    let Some(next) = sizing::inventory_fit(q.repayment, gross, budget) else {
                        break;
                    };
                    position_log::detail(
                        c.position,
                        "inventory_resize",
                        &format!(
                            "requote below the close factor to fit inventory: repay_raw={} gross_payment_raw={gross} budget_raw={budget} next_max_repay_raw={next}",
                            q.repayment
                        ),
                    );
                    repay = next;
                }
            }
        }
        let Some(q) = quote else {
            position_log::detail(
                c.position,
                "ordinary_partial_unavailable",
                "close-factor partial refused or outside the configured bounds",
            );
            return Ok(None);
        };
        let instructions = self.flash_instructions(c, s, &q, repay, minimum_profit)?;
        if !self.profitable(c, s, &instructions, minimum_profit, false)? {
            position_log::decision(
                c.position,
                c.debt_asset,
                "partial_simulation_rejected: discarding the close-factor quote before the full-close refresh",
                None,
            );
            return Ok(None);
        }
        position_log::detail(
            c.position,
            "ordinary_selected",
            if inventory {
                "inventory close-factor partial; payment and collateral verified by simulation"
            } else {
                "swap settlement close-factor partial; profit verified by simulation"
            },
        );
        Ok(Some(LiquidationPlan {
            action: "flash",
            instructions,
            minimum_profit,
            route_state: None,
        }))
    }

    fn full_flash_plan(
        &self,
        c: &Context,
        s: &Snapshot,
        health: &LiquidationHealth,
        cap: u64,
        minimum_profit: u64,
    ) -> Result<Option<LiquidationPlan>> {
        let inventory = self.inventory_mode()?;
        if cap < health.debt {
            position_log::detail(
                c.position,
                "ordinary_full_unavailable",
                &format!(
                    "repayment cap {cap} raw is below debt {} raw; full preview not attempted",
                    health.debt
                ),
            );
        } else if let Some(q) =
            self.preview::<FlashLiquidationQuote>(c, s, c.preview_flash(self.contract, cap, true)?)?
            && (!inventory || matches!(self.inventory_bounds(c, s, &q)?, InventoryBounds::Fits))
        {
            let instructions = self.flash_instructions(c, s, &q, cap, minimum_profit)?;
            if self.profitable(c, s, &instructions, minimum_profit, q.full)? {
                position_log::detail(
                    c.position,
                    "ordinary_selected",
                    if inventory {
                        "inventory full; payment and collateral verified by simulation"
                    } else {
                        "swap settlement full; profit verified by simulation"
                    },
                );
                return Ok(Some(LiquidationPlan {
                    action: "flash_full",
                    instructions,
                    minimum_profit,
                    route_state: None,
                }));
            }
        }
        position_log::detail(
            c.position,
            "ordinary_unavailable",
            "neither the close-factor partial nor a full close passed the logged quote, funding and simulation checks",
        );
        Ok(None)
    }

    /// The emergency partial sells exactly the close-factor share of the
    /// collateral; the program rejects a larger sale. Only a refused partial
    /// leads to the full-sale quote, which the program allows only when the
    /// position is insolvent or that half sale cannot improve health.
    fn emergency_plan(&self, c: &Context, s: &Snapshot) -> Result<Option<LiquidationPlan>> {
        position_log::progress(c.position, "quoting the close-factor emergency sale");
        let minimum_profit = required_u64("KEEPER_LIQUIDATION_MIN_PROFIT")?;
        let slippage_bps = std::env::var("KEEPER_EMERGENCY_SLIPPAGE_BPS")
            .unwrap_or_else(|_| "0".into())
            .parse::<u16>()
            .map_err(|_| "invalid KEEPER_EMERGENCY_SLIPPAGE_BPS")?;
        // Validate even when no quote is available. The default retains the
        // exact quoted limits; an operator must opt in to quote movement.
        emergency_slippage_floor(0, slippage_bps)?;
        let partial_debit = sizing::close_factor_cap(c.collateral);
        if partial_debit > 0
            && let Some(quote) = self.preview::<EmergencyLiquidationQuote>(
                c,
                s,
                c.preview_emergency(self.contract, partial_debit, false)?,
            )?
        {
            // The configured profit floor is in the transaction itself.
            let instructions =
                self.emergency_instructions(c, &quote, slippage_bps, minimum_profit)?;
            if self.profitable(c, s, &instructions, minimum_profit, false)? {
                return Ok(Some(LiquidationPlan {
                    action: "emergency",
                    instructions,
                    minimum_profit,
                    route_state: None,
                }));
            }
            // An accepted partial means the program refuses the full sale.
            position_log::detail(
                c.position,
                "emergency_unavailable",
                "close-factor sale missed the configured reward/profit bounds; a full sale is not allowed while it improves health",
            );
            return Ok(None);
        }
        // An unprofitable partial never authorizes a full close. The program
        // must independently accept the full emergency preview.
        if let Some(q) = self.preview::<EmergencyLiquidationQuote>(
            c,
            s,
            c.preview_emergency(self.contract, c.collateral, true)?,
        )? {
            let instructions = self.emergency_instructions(c, &q, slippage_bps, minimum_profit)?;
            if self.profitable(c, s, &instructions, minimum_profit, true)? {
                return Ok(Some(LiquidationPlan {
                    action: "emergency_full",
                    instructions,
                    minimum_profit,
                    route_state: None,
                }));
            }
        }
        Ok(None)
    }

    fn emergency_instructions(
        &self,
        c: &Context,
        q: &EmergencyLiquidationQuote,
        slippage_bps: u16,
        minimum_profit: u64,
    ) -> Result<Vec<Instruction>> {
        let mut instructions = crate::liquidation::plan::resources()?;
        instructions.push(c.emergency_with_bounds(
            self.contract,
            q,
            emergency_slippage_floor(q.reward_credit, slippage_bps)?.max(minimum_profit),
            emergency_slippage_floor(q.swap_output, slippage_bps)?,
        )?);
        Ok(instructions)
    }
    fn inventory_mode(&self) -> Result<bool> {
        Ok(settlement()? == Settlement::Inventory)
    }

    /// Checks an inventory quote against the wallet balance and operator bounds.
    fn inventory_bounds(
        &self,
        c: &Context,
        s: &Snapshot,
        q: &FlashLiquidationQuote,
    ) -> Result<InventoryBounds> {
        let (_, gross) = crate::liquidation::plan::inventory_payment(c, s, q.payment)?;
        let available = crate::liquidation::plan::token_amount(
            &s.account(c.named["buyer_refund_account"])?.data,
        )
        .ok_or("inventory debt token balance unavailable")?;
        let cap = required_u64("KEEPER_FLASH_MAX_PAYMENT_DEBIT")?;
        let min_collateral = required_u64("KEEPER_FLASH_MIN_COLLATERAL_CREDIT")?;
        position_log::inventory_quote(c, s, q, gross, available);
        let (reason, bounds) = if gross > available {
            (
                Some("insufficient debt-token inventory"),
                InventoryBounds::OverBudget { gross },
            )
        } else if gross > cap {
            (
                Some("gross wallet payment exceeds configured maximum"),
                InventoryBounds::OverBudget { gross },
            )
        } else if q.collateral_credit < min_collateral {
            (
                Some("net collateral below configured minimum"),
                InventoryBounds::BelowMinimumCollateral,
            )
        } else {
            (None, InventoryBounds::Fits)
        };
        if let Some(reason) = reason {
            position_log::detail(
                c.position,
                "inventory_quote_rejected",
                &format!(
                    "{reason}; required_payment_raw={gross} available_raw={available} payment_cap_raw={cap} collateral_raw={} min_collateral_raw={min_collateral}",
                    q.collateral_credit
                ),
            );
        }
        Ok(bounds)
    }

    fn flash_instructions(
        &self,
        c: &Context,
        s: &Snapshot,
        q: &FlashLiquidationQuote,
        repayment: u64,
        min_profit: u64,
    ) -> Result<Vec<Instruction>> {
        let inventory = self.inventory_mode()?;
        let route = if inventory {
            vec![crate::liquidation::plan::inventory_payment(c, s, q.payment)?.0]
        } else {
            vec![]
        };
        c.flash(
            self.contract,
            q,
            crate::liquidation::plan::FlashPlanOptions {
                max_repayment: repayment,
                prefix: crate::liquidation::plan::resources()?,
                route,
                internal: !inventory,
                min_buyer_credit: if inventory { 0 } else { min_profit },
            },
        )
    }

    fn profitable(
        &self,
        c: &Context,
        s: &Snapshot,
        ixs: &[Instruction],
        minimum: u64,
        full: bool,
    ) -> Result<bool> {
        let profit = self.liquidation_profit(c, s, ixs, full)?;
        if let Some(profit) = profit
            && profit < minimum
        {
            position_log::detail(
                c.position,
                "simulation_rejected",
                &format!("debt-token gain {profit} raw below minimum {minimum} raw"),
            );
        }
        Ok(profit.is_some_and(|profit| profit >= minimum))
    }
    fn liquidation_profit(
        &self,
        c: &Context,
        s: &Snapshot,
        ixs: &[Instruction],
        full: bool,
    ) -> Result<Option<u64>> {
        let jupiter = ixs
            .iter()
            .any(|i| address(i.program_id) == crate::routing::jupiter::PROGRAM);
        let mut post = vec![
            c.position,
            c.named["buyer_refund_account"],
            c.named["buyer_collateral_account"],
            c.named["session"],
            c.named["repayment_vault"],
        ];
        if jupiter {
            post.push(c.buyer);
        }
        let value = self.simulate(c, s, ixs, &post)?;
        if !value["value"]["err"].is_null() {
            position_log::detail(
                c.position,
                "execution_simulation_rejected",
                &rejection_detail(&value),
            );
            if compute_limit_rejection(&value) {
                eprintln!(
                    "keeper liquidation execution exceeded transaction compute limit; treating it as refused"
                );
                return Ok(None);
            }
            return if expected_bound_rejection(&value)
                || (jupiter && jupiter::slippage_rejection(&value, ixs))
            {
                Ok(None)
            } else {
                Err(format!(
                    "unexpected execution rejection: {}",
                    value["value"]
                ))
            };
        }
        if jupiter {
            let before = s
                .account(c.buyer)?
                .lamports
                .ok_or("missing payer SOL balance")?;
            let after = value["value"]["accounts"][5]["lamports"]
                .as_u64()
                .ok_or("missing payer SOL post-state")?;
            if before.saturating_sub(after)
                > crate::routing::jupiter::Config::from_env()?.max_sol_debit
            {
                return Err("Jupiter transaction exceeds the separate SOL spending budget".into());
            }
        }
        if post_bytes(&value, 3)?.is_some() {
            return Err("flash session did not close".into());
        }
        let payment_before = s
            .accounts
            .get(&address(post[4]))
            .and_then(Option::as_ref)
            .and_then(|a| crate::liquidation::plan::token_amount(&a.data))
            .unwrap_or(0);
        let payment_after = post_bytes(&value, 4)?
            .as_deref()
            .and_then(crate::liquidation::plan::token_amount)
            .unwrap_or(0);
        if payment_after != payment_before {
            return Err("isolated payment vault did not return to its prior balance".into());
        }
        let debt_before = crate::liquidation::plan::token_amount(&s.account(post[1])?.data)
            .ok_or("debt token balance")?;
        let debt_after = crate::liquidation::plan::token_amount(
            &post_bytes(&value, 1)?.ok_or("missing debt token post-state")?,
        )
        .ok_or("debt token post balance")?;
        let collateral_before = crate::liquidation::plan::token_amount(&s.account(post[2])?.data)
            .ok_or("collateral balance")?;
        let collateral_after = crate::liquidation::plan::token_amount(
            &post_bytes(&value, 2)?.ok_or("missing collateral post-state")?,
        )
        .ok_or("collateral post balance")?;
        let is_flash = ixs.iter().any(|i| {
            i.data.get(..8)
                == Some(sha2::Sha256::digest(b"global:begin_flash_liquidation")[..8].as_ref())
        });
        let inventory = is_flash && self.inventory_mode()?;
        if inventory {
            let cap = required_u64("KEEPER_FLASH_MAX_PAYMENT_DEBIT")?;
            let min_credit = required_u64("KEEPER_FLASH_MIN_COLLATERAL_CREDIT")?;
            position_log::detail(
                c.position,
                "inventory_simulation",
                &format!(
                    "SIMULATED wallet_payment={} collateral_received={} debt_balance={} -> {} collateral_balance={} -> {} debt_mint={} collateral_mint={}",
                    position_log::amount(
                        s,
                        c.named["debt_mint"],
                        debt_before.saturating_sub(debt_after)
                    ),
                    position_log::amount(
                        s,
                        c.named["collateral_mint"],
                        collateral_after.saturating_sub(collateral_before)
                    ),
                    position_log::amount(s, c.named["debt_mint"], debt_before),
                    position_log::amount(s, c.named["debt_mint"], debt_after),
                    position_log::amount(s, c.named["collateral_mint"], collateral_before),
                    position_log::amount(s, c.named["collateral_mint"], collateral_after),
                    address(c.named["debt_mint"]),
                    address(c.named["collateral_mint"]),
                ),
            );
            if debt_before.saturating_sub(debt_after) > cap
                || collateral_after
                    .checked_sub(collateral_before)
                    .is_none_or(|v| v < min_credit)
            {
                position_log::detail(
                    c.position,
                    "inventory_simulation_rejected",
                    "wallet debit or net collateral credit violates configured bounds",
                );
                return Ok(None);
            }
        }
        let profit = if inventory {
            0
        } else {
            let Some(profit) = debt_after.checked_sub(debt_before) else {
                position_log::detail(
                    c.position,
                    "simulation_rejected",
                    "swap settlement would spend existing debt-token inventory",
                );
                return Ok(None);
            };
            if collateral_after < collateral_before {
                position_log::detail(
                    c.position,
                    "simulation_rejected",
                    "swap settlement would spend existing collateral inventory",
                );
                return Ok(None);
            }
            profit
        };
        let Some(position_after) = post_bytes(&value, 0)? else {
            if !full {
                position_log::detail(
                    c.position,
                    "simulation_rejected",
                    "partial plan unexpectedly closed the position",
                );
            }
            return Ok(full.then_some(profit));
        };
        let r = self.layout.reader(&c.kind).map_err(|e| e.to_string())?;
        let field = if c.kind == "LeveragePosition" {
            "debt_shares"
        } else if c.debt_asset == 0 {
            "fixed_base_shares"
        } else {
            "fixed_quote_shares"
        };
        let remaining = u128::from_le_bytes(
            r.bytes(field, &position_after)
                .map_err(|e| e.to_string())?
                .try_into()
                .map_err(|_| "shares post length")?,
        );
        let reduced = remaining < c.shares && (!full || remaining == 0);
        position_log::detail(
            c.position,
            if reduced {
                "simulation_accepted"
            } else {
                "simulation_rejected"
            },
            &format!(
                "full={full} debt_shares={} -> {remaining} debt_token_profit_raw={} inventory_purchase={inventory}",
                c.shares,
                if inventory {
                    "n/a".into()
                } else {
                    profit.to_string()
                }
            ),
        );
        Ok(reduced.then_some(profit))
    }
    fn submit(
        &self,
        c: &Context,
        s: &Snapshot,
        action: &str,
        ixs: Vec<Instruction>,
        minimum: u64,
        route_state: Option<&jupiter::RouteState>,
    ) -> Result<(Option<String>, String)> {
        let liquidation = action != "prepare_accounts";
        jupiter::check_deadline(route_state)?;
        if self.dry_run {
            if !liquidation && !self.simulate(c, s, &ixs, &[])?["value"]["err"].is_null() {
                return Err("shadow account-preparation simulation rejected".into());
            }
            return Ok((
                None,
                format!("shadow {action}: simulated; no signature produced"),
            ));
        }
        // Re-read all safety-critical state, including both schedules and Clock.
        let extra = if route_state.is_some() {
            s.accounts
                .keys()
                .map(|k| key(k))
                .collect::<Result<Vec<_>>>()?
        } else {
            vec![]
        };
        let (fresh, now) = self.fresh_with_extra(c.position, &c.kind, c.debt_asset, &extra)?;
        if state_hash(s, c.epoch)? != state_hash(&now, fresh.epoch)? {
            return Err("state or fee epoch changed; requote".into());
        }
        position_log::detail(
            c.position,
            "pre_submit_revalidation",
            &format!("action={action}; freshly read accounts match; checking execution again"),
        );
        if liquidation && !self.profitable(&fresh, &now, &ixs, minimum, action.ends_with("full"))? {
            return Err("execution no longer meets bounds".into());
        }
        if !liquidation && !self.simulate(&fresh, &now, &ixs, &[])?["value"]["err"].is_null() {
            return Err("pre-submit simulation rejected".into());
        }
        let block: serde_json::Value = self
            .client
            .call(
                "getLatestBlockhash",
                serde_json::json!([{"commitment":"confirmed","minContextSlot":now.slot}]),
            )
            .map_err(|e| e.to_string())?;
        let hash = block["value"]["blockhash"]
            .as_str()
            .ok_or("blockhash missing")?;
        let height = block["value"]["lastValidBlockHeight"]
            .as_u64()
            .ok_or("block height missing")?;
        let message = self.message(c, &now, &ixs, key(hash)?)?;
        if serialize_transaction(&[[0; 64]], &message).len() > 1232 {
            return Err("transaction exceeds packet limit".into());
        }
        let mut journal = Journal::connect(
            &std::env::var("DATABASE_URL")
                .map_err(|_| "DATABASE_URL is required before signing")?,
        )?;
        journal.set_token_debits(if self.inventory_mode()? && action.starts_with("flash") {
            crate::runtime::risk::inventory_debits(&ixs, fresh.buyer)?
        } else {
            vec![]
        });
        jupiter::check_deadline(route_state)?;
        let signature = journal.submit_before(
            self.client,
            self.signer,
            &self.contract.protocol_revision,
            &address(c.position),
            c.debt_asset,
            &address(c.market.address),
            action,
            now.slot,
            &state_hash(&now, fresh.epoch)?,
            &message,
            hash,
            height,
            route_state.map(|state| state.expires_at),
        )?;
        Ok((
            signature,
            format!("{action}: journaled; pending signatures are reconciled before replacement"),
        ))
    }
}

fn send_limit_reached(attempted: usize, maximum: usize) -> bool {
    attempted >= maximum
}

fn counts_toward_send_limit(detail: &str) -> bool {
    !detail.starts_with("eligible but unfilled:")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unfilled_positions_do_not_consume_transaction_send_budget() {
        assert!(send_limit_reached(4, 4));
        assert!(counts_toward_send_limit(
            "shadow flash: simulated; no signature produced"
        ));
        assert!(!counts_toward_send_limit("eligible but unfilled: no route"));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Settlement {
    Jupiter,
    Dusk,
    Inventory,
}
fn settlement() -> Result<Settlement> {
    match std::env::var("KEEPER_FLASH_SETTLEMENT")
        .unwrap_or_else(|_| "jupiter".into())
        .as_str()
    {
        "jupiter" => Ok(Settlement::Jupiter),
        "dusk" => Ok(Settlement::Dusk),
        "inventory" => Ok(Settlement::Inventory),
        _ => Err("KEEPER_FLASH_SETTLEMENT must be jupiter, dusk or inventory".into()),
    }
}
