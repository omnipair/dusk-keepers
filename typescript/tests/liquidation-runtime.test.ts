import assert from "node:assert/strict";
import test from "node:test";
import { createServer } from "node:http";
import { readFileSync } from "node:fs";
import { spawn } from "node:child_process";
import {
  PublicKey,
  VersionedTransaction,
} from "@solana/web3.js";
import bs58 from "bs58";
import { createHash } from "node:crypto";
import { withOracle, base as oracleFeed, provider as oracleProvider } from "./helpers/oracle-fixture.ts";
import { bank, planWithTable } from "./helpers/liquidation-bank.ts";
import { resolveLiquidationAccounts } from "../packages/dusk-adapter/src/liquidation.ts";
const layout = JSON.parse(
  readFileSync("protocol/keeper-account-layout.v1.json", "utf8"),
);
for (const { file, profile, expected, settlement, maxRepay, minProfit, name, mode = "both", rejectOrdinary = false, rejectEmergencyPartial = false, emergencySlippage = "0", driftEmergencyQuote = false, oracle = false, devnetAllMarkets = false, maxSends = "4", debtShares = null, clockMismatch = false, inventoryBalance = null, paymentCap = "18446744073709551615", requiredLog = null, fallback = null, fallbackAfter = 1, rejectFull = false, refreshedHealth = null, refreshRpcError = false, unexpectedExecution = false } of [
  ...[
    { name: "partial execution rejection refreshes before full inventory liquidation", expected: "flash_full" },
    { name: "rejected full liquidation refreshes before eligible emergency fallback", expected: "emergency", rejectFull: true },
    { name: "ordinary-only full rejection never enters emergency", expected: "unfilled", rejectFull: true, mode: "ordinary", file: "01-flash-BorrowPosition.json", profile: "lending" },
    { name: "fresh health below emergency threshold skips emergency probes", expected: "unfilled", rejectFull: true, refreshedHealth: "ordinary_only" },
    { name: "recovered position stops fallback after refresh", expected: "unfilled", refreshedHealth: "healthy" },
    { name: "failed snapshot refresh never uses the stale full quote", expected: "error", refreshRpcError: true },
    { name: "unexpected partial execution error never triggers fallback", expected: "error", unexpectedExecution: true },
  ].map(scenario => ({
    file: "05-flash-LeveragePosition.json", profile: "leverage", settlement: "inventory",
    maxRepay: "18446744073709551615", minProfit: "0", fallback: "execution",
    ...scenario,
  })),
  {
    file: "01-flash-BorrowPosition.json", profile: "lending", expected: "flash",
    settlement: "inventory", maxRepay: "18446744073709551615", minProfit: "18446744073709551615",
    mode: "ordinary", name: "inventory purchase ignores swap profitability and obsolete market selector",
    requiredLog: "no price or profit filter",
  },
  {
    file: "01-flash-BorrowPosition.json", profile: "lending", expected: "unfilled",
    settlement: "inventory", maxRepay: "18446744073709551615", minProfit: "0",
    mode: "ordinary", name: "empty inventory is explained without attempting payment", inventoryBalance: "0",
    requiredLog: "no spendable debt-token inventory",
  },
  {
    file: "01-flash-BorrowPosition.json", profile: "lending", expected: "flash",
    settlement: "inventory", maxRepay: "18446744073709551615", minProfit: "0",
    mode: "ordinary", name: "inventory purchase sizes down to cover payment and fees", inventoryBalance: "1000",
    requiredLog: "insufficient debt-token inventory",
  },
  {
    file: "01-flash-BorrowPosition.json", profile: "lending", expected: "flash",
    settlement: "inventory", maxRepay: "18446744073709551615", minProfit: "0",
    mode: "ordinary", name: "inventory purchase respects gross payment cap", paymentCap: "1000",
    requiredLog: "gross wallet payment exceeds configured maximum",
  },
  {
    file: "01-flash-BorrowPosition.json", profile: "lending", expected: "flash",
    settlement: "inventory", maxRepay: "18446744073709551615", minProfit: "0",
    name: "devnet evaluates a market outside the obsolete selector", devnetAllMarkets: true,
  },
  {
    file: "01-flash-BorrowPosition.json", profile: "lending", expected: "monitor",
    settlement: "inventory", maxRepay: "1", minProfit: "0",
    name: "exhausted transaction budget reports health without planning execution", maxSends: "0",
  },
  {
    file: "01-flash-BorrowPosition.json", profile: "lending", expected: "healthy",
    settlement: "inventory", maxRepay: "1", minProfit: "0",
    name: "healthy positions recover a transient clock mismatch without liquidation probes", debtShares: 1n, clockMismatch: true,
  },
  {
    file: "01-flash-BorrowPosition.json", profile: "lending", expected: "debt_free",
    settlement: "inventory", maxRepay: "1", minProfit: "0",
    name: "debt-free positions show collateral without inventing health ratios", debtShares: 0n,
  },
  {
    file: "01-flash-BorrowPosition.json",
    profile: "lending",
    expected: "flash",
    settlement: "inventory",
    maxRepay: "18446744073709551615",
    minProfit: "0",
    name: "inventory flash",
  },
  {
    file: "02-emergency-BorrowPosition.json",
    profile: "lending",
    expected: "emergency",
    settlement: "inventory",
    maxRepay: "18446744073709551615",
    minProfit: "0",
    name: "emergency settlement",
  },
  {
    file: "02-emergency-BorrowPosition.json",
    profile: "lending",
    mode: "emergency",
    expected: "emergency",
    settlement: "inventory",
    maxRepay: "not-required",
    minProfit: "0",
    name: "emergency-only skips ordinary evaluation",
  },
  {
    file: "02-emergency-BorrowPosition.json",
    profile: "lending",
    mode: "ordinary",
    expected: "unfilled",
    settlement: "inventory",
    maxRepay: "18446744073709551615",
    minProfit: "0",
    name: "ordinary-only never falls back",
  },
  {
    file: "02-emergency-BorrowPosition.json",
    profile: "lending",
    expected: "error",
    rejectOrdinary: true,
    settlement: "inventory",
    maxRepay: "18446744073709551615",
    minProfit: "0",
    name: "unexpected ordinary failure never falls back",
  },
  {
    file: "01-flash-BorrowPosition.json", profile: "lending", expected: "flash",
    settlement: "inventory", maxRepay: "18446744073709551615", minProfit: "0",
    name: "oracle-backed inventory flash", oracle: true,
  },
  // Final-notice eligibility is rechecked directly on every pass.
  {
    file: "05-flash-LeveragePosition.json",
    profile: "leverage",
    expected: "flash",
    settlement: "inventory",
    maxRepay: "18446744073709551615",
    minProfit: "0",
    name: "final-notice leverage",
  },
  // No registration is needed for a fresh leverage fill.
  {
    file: "07-flash-LeveragePosition.json",
    profile: "leverage",
    expected: "flash",
    settlement: "inventory",
    maxRepay: "18446744073709551615",
    minProfit: "0",
    name: "fresh leverage",
  },
  {
    file: "03-emergency-LeveragePosition.json",
    profile: "leverage",
    expected: "emergency",
    settlement: "inventory",
    maxRepay: "18446744073709551615",
    minProfit: "0",
    name: "leverage emergency",
  },
  {
    file: "03-emergency-LeveragePosition.json",
    profile: "leverage",
    expected: "emergency",
    settlement: "inventory",
    maxRepay: "18446744073709551615",
    minProfit: "0",
    rejectEmergencyPartial: true,
    name: "zero-output close-factor emergency sale still reaches a valid full emergency liquidation",
  },
  {
    file: "02-emergency-BorrowPosition.json", profile: "lending", expected: "unfilled",
    settlement: "inventory", maxRepay: "18446744073709551615", minProfit: "0",
    driftEmergencyQuote: true, name: "default zero slippage rejects a worse emergency quote",
  },
  {
    file: "02-emergency-BorrowPosition.json", profile: "lending", expected: "emergency",
    settlement: "inventory", maxRepay: "18446744073709551615", minProfit: "0",
    driftEmergencyQuote: true, emergencySlippage: "10", name: "explicit tolerance accepts small emergency quote movement",
  },
  {
    file: "02-emergency-BorrowPosition.json", profile: "lending", expected: "unfilled",
    settlement: "inventory", maxRepay: "18446744073709551615", minProfit: "96",
    driftEmergencyQuote: true, emergencySlippage: "10", name: "emergency tolerance preserves the configured profit floor",
  },
  {
    file: "02-emergency-BorrowPosition.json", profile: "lending", expected: "emergency",
    settlement: "inventory", maxRepay: "18446744073709551615", minProfit: "1",
    driftEmergencyQuote: true, emergencySlippage: "10000", name: "100 percent emergency tolerance accepts execution",
  },
  {
    file: "02-emergency-BorrowPosition.json", profile: "lending", expected: "unfilled",
    settlement: "inventory", maxRepay: "18446744073709551615", minProfit: "96",
    driftEmergencyQuote: true, emergencySlippage: "10000", name: "100 percent emergency tolerance still enforces minimum profit",
  },
  // One flash quote per pass at the maximum repayment: the program clamps
  // the partial to the close factor. No size is searched in either case.
  {
    file: "01-flash-BorrowPosition.json", profile: "lending", expected: "flash",
    settlement: "dusk", maxRepay: "18446744073709551615", minProfit: "1",
    name: "internal settlement quotes one close-factor partial at the maximum repayment",
  },
  {
    file: "01-flash-BorrowPosition.json", profile: "lending", expected: "unfilled",
    settlement: "dusk", maxRepay: "18446744073709551615", minProfit: "1000000",
    name: "a close-factor partial below the profit floor is skipped, not resized",
  },
] as const) {
  test(`native ${profile} completes ${name} via RPC`, async () => {
    const f = JSON.parse(readFileSync(`fixtures/litesvm/${file}`, "utf8"));
    const oracleState = oracle ? withOracle(f).state : null;
    const svm = bank(f);
    if (debtShares !== null) {
      const key = new PublicKey(f.position);
      const account = svm.getAccount(key)!;
      const data = Buffer.from(account.data);
      const fields = layout.accounts.find((a: any) => a.name === f.kind).fields;
      for (const path of ["fixed_base_shares", "fixed_quote_shares"]) {
        const field = fields.find((f: any) => f.path === path);
        data.fill(0, field.offset, field.offset + 16);
        if (path === (f.debtAsset === 0 ? "fixed_base_shares" : "fixed_quote_shares")) data.writeBigUInt64LE(debtShares, field.offset);
      }
      svm.setAccount(key, { ...account, data });
    }
    if (oracleState) {
      const clock = svm.getClock();
      const data = Buffer.alloc(145);
      data.set(Buffer.from("DOPRV001")); data.fill(7, 8, 40);
      data.set(oracleState.base_side.asset_mint.toBytes(), 40);
      data.set(oracleState.quote_side.asset_mint.toBytes(), 72);
      data.writeBigUInt64LE(1_000_000_000n, 104);
      data.writeBigInt64LE(clock.unixTimestamp, 120);
      data.writeBigUInt64LE(clock.slot, 128);
      data.writeBigUInt64LE(1n, 136); data[144] = 1;
      svm.setAccount(oracleFeed, {data, owner: oracleProvider, lamports: 10_000_000n, executable: false});
    }
    let oracleReads = 0;
    const { lookupTable } = planWithTable(
      { ...f, internal: settlement === "dusk" },
      svm,
    );
    const requests: string[] = [];
    let simulations = 0;
    let partialExecutions = 0;
    let fallbackInjected = false;
    let refreshReads = 0;
    let fullPreviewCalls = 0;
    let fullExecutionCalls = 0;
    let emergencyAfterRefresh = false;
    let eventTrace: string[] = [];
    let simulatedSwaps = 0;
    let clockMismatches = 0;
    const previewNames = ["preview_flash_liquidation", "preview_emergency_liquidation"];
    const previews: string[] = [];
    let rejectedEmergencyPartials = 0;
    // Partial requests as the keeper sent them, before the stand-in below.
    const partialFlashRequests: bigint[] = [];
    const partialEmergencyRequests: { requested: bigint; collateral: bigint }[] = [];
    let fullEmergencyPreviews = 0;
    const fullEmergencyBounds: { reward: bigint; output: bigint }[] = [];
    const healthPreviews: { debt: bigint; collateralValue: bigint; maintenance: number }[] = [];
    const discriminator = (name: string) => createHash("sha256").update(`global:${name}`).digest().subarray(0, 8);
    const collateralPath = f.kind === "LeveragePosition" ? "collateral_amount" : f.debtAsset === 0 ? "quote_collateral" : "base_collateral";
    const collateralField = layout.accounts.find((a: any) => a.name === f.kind).fields.find((v: any) => v.path === collateralPath);
    const positionCollateral = () => Buffer.from(svm.getAccount(new PublicKey(f.position))!.data).readBigUInt64LE(collateralField.offset);
    // The pinned program predates the close factor: it rejects a flash partial
    // that overshoots its first recovery instead of clamping it to half the
    // debt shares. Until the pins move to a close-factor program, stand in for
    // that clamp by capping partial requests at the repayment this fixture
    // captured as accepted. Remove this once the pinned program clamps.
    const closeFactorStandIn = BigInt(f.maxRepayment ?? "0");
    const setInstructionData = (tx: VersionedTransaction, index: number, data: Buffer) => {
      const message: any = tx.message;
      if (message.version === 0) message.compiledInstructions[index].data = data;
      else message.instructions[index].data = bs58.encode(data);
    };
    const recordPartialRequests = (tx: VersionedTransaction) => {
      tx.message.compiledInstructions.forEach((ix, index) => {
        const data = Buffer.from(ix.data);
        const tag = data.subarray(0, 8);
        if (tag.equals(discriminator("preview_emergency_liquidation")) && !data[17]) {
          partialEmergencyRequests.push({ requested: data.readBigUInt64LE(9), collateral: positionCollateral() });
          return;
        }
        // Preview: debt side then max_repayment at 9, full at 17. Begin: a
        // 32-byte position and debt side, then max_repayment at 41, full at 73.
        const preview = tag.equals(discriminator("preview_flash_liquidation"));
        if (!preview && !tag.equals(discriminator("begin_flash_liquidation"))) return;
        const [offset, fullAt] = preview ? [9, 17] : [41, 73];
        if (data[fullAt]) return;
        const requested = data.readBigUInt64LE(offset);
        if (preview) partialFlashRequests.push(requested);
        if (closeFactorStandIn > 0n && requested > closeFactorStandIn) {
          data.writeBigUInt64LE(closeFactorStandIn, offset);
          setInstructionData(tx, index, data);
        }
      });
    };
    const rpcAccount = (a: any) => {
      if (!a) return null;
      const field = (name: string) =>
        typeof a[name] === "function" ? a[name]() : a[name];
      return field("lamports") > 0
        ? {
            lamports: Number(field("lamports")),
            owner: new PublicKey(field("owner")).toBase58(),
            executable: field("executable"),
            data: [Buffer.from(field("data")).toString("base64"), "base64"],
          }
        : null;
    };
    const server = createServer(async (req, res) => {
      try {
        const chunks = [];
        for await (const chunk of req) chunks.push(chunk);
        const call = JSON.parse(Buffer.concat(chunks).toString());
        const p = call.params;
        requests.push(call.method);
        let answer: any;
        const context = { slot: Number(svm.getClock().slot) };
        switch (call.method) {
          case "getSlot":
            answer = context.slot;
            break;
          case "getMultipleAccounts":
            if (fallbackInjected) {
              refreshReads++;
              eventTrace.push("refresh_read");
              if (refreshRpcError) throw new Error("injected snapshot refresh failure");
            }
            if (p[0].includes(oracleFeed.toBase58())) oracleReads++;
            answer = {
              context,
              value: p[0].map((key: string) =>
                rpcAccount(svm.getAccount(new PublicKey(key))),
              ),
            };
            if (clockMismatch && clockMismatches === 0 && p[0].includes(f.position) && p[0].includes("SysvarC1ock11111111111111111111111111111111")) {
              const account = answer.value[p[0].indexOf("SysvarC1ock11111111111111111111111111111111")];
              const data = Buffer.from(account.data[0], "base64");
              data.writeBigUInt64LE(BigInt(context.slot) + 1n, 0);
              account.data[0] = data.toString("base64");
              clockMismatches++;
            }
            break;
          case "getProgramAccounts": {
            const discriminator = p[1].filters[0].memcmp.bytes;
            answer = Object.keys(f.bank)
              .map((pubkey) => ({
                pubkey,
                account: rpcAccount(svm.getAccount(new PublicKey(pubkey))),
              }))
              .filter(
                (a) =>
                  a.account?.owner === p[0] &&
                  bs58.encode(
                    Buffer.from(a.account.data[0], "base64").subarray(0, 8),
                  ) === discriminator,
              );
            // Removed devnet markets leave short position accounts behind.
            // The runtime must scope their identity before a full-layout read.
            if (
              !p[1].dataSlice &&
              answer.some((a: any) => a.pubkey === f.position)
            ) {
              const old = Buffer.alloc(f.kind === "BorrowPosition" ? 266 : 220);
              Buffer.from(bs58.decode(discriminator)).copy(old);
              new PublicKey(f.buyer).toBuffer().copy(old, 8);
              Buffer.alloc(32, 239).copy(old, 40);
              answer.push({
                pubkey: new PublicKey(Buffer.alloc(32, 238)).toBase58(),
                account: {
                  owner: p[0],
                  lamports: 1000000,
                  executable: false,
                  data: [old.toString("base64"), "base64"],
                },
              });
            }
            if (p[1].dataSlice)
              answer = answer.map((a: any) => ({
                ...a,
                account: { ...a.account, data: ["", "base64"] },
              }));
            break;
          }
          case "simulateTransaction": {
            simulations++;
            const tx = VersionedTransaction.deserialize(
              Buffer.from(p[0], "base64"),
            );
            recordPartialRequests(tx);
            const invoked = previewNames.filter((name) => tx.message.compiledInstructions.some((ix) => Buffer.from(ix.data).subarray(0, 8).equals(discriminator(name))));
            previews.push(...invoked);
            for (const ix of tx.message.compiledInstructions) {
              const data = Buffer.from(ix.data);
              if (data.subarray(0, 8).equals(discriminator("emergency_liquidation")) && data[17]) {
                fullEmergencyBounds.push({ reward: data.readBigUInt64LE(18), output: data.readBigUInt64LE(26) });
              }
            }
            const flashPreview = tx.message.compiledInstructions.find(ix => Buffer.from(ix.data).subarray(0, 8).equals(discriminator("preview_flash_liquidation")));
            const flashBegin = tx.message.compiledInstructions.find(ix => Buffer.from(ix.data).subarray(0, 8).equals(discriminator("begin_flash_liquidation")));
            const fullPreview = flashPreview && Buffer.from(flashPreview.data)[17] === 1;
            // Begin has a 32-byte position key, debt side and four u64 bounds.
            const fullExecution = flashBegin && Buffer.from(flashBegin.data)[73] === 1;
            const rejection = (name: string, code: number) => ({ context, value: {
              err: { InstructionError: [2, { Custom: code }] },
              logs: [`Program log: AnchorError occurred. Error Code: ${name}. Error Number: ${code}.`],
            } });
            if (fallback && flashBegin && !fullExecution) {
              partialExecutions++;
              if (partialExecutions === fallbackAfter) {
                fallbackInjected = true;
                eventTrace.push("partial_rejected");
                if (unexpectedExecution) {
                  answer = { context, value: { err: "injected unexpected ordinary failure", logs: [] } };
                  break;
                }
                // A new bank makes this position insolvent, permitting a full
                // close. The keeper must fetch it instead of reusing the quote.
                const positionKey = new PublicKey(f.position);
                const position = svm.getAccount(positionKey)!;
                const data = Buffer.from(position.data);
                data.writeBigUInt64LE(data.readBigUInt64LE(collateralField.offset) / 4n, collateralField.offset);
                svm.setAccount(positionKey, { ...position, data });
                const clock = svm.getClock(); clock.slot += 1n; clock.unixTimestamp += 1n; svm.setClock(clock);
                answer = rejection("LiquidationDoesNotImproveHealth", 6138);
                break;
              }
            }
            if (fallback && fullPreview) {
              fullPreviewCalls++;
              eventTrace.push("full_preview");
              assert.ok(refreshReads > 0, "full preview must follow a fresh account snapshot");
            }
            if (fallback && fullExecution) {
              fullExecutionCalls++;
              eventTrace.push("full_execution");
              if (rejectFull) { answer = rejection("LiquidationDoesNotImproveHealth", 6138); break; }
            }
            const emergency = tx.message.compiledInstructions.find(ix => Buffer.from(ix.data).subarray(0, 8).equals(discriminator("preview_emergency_liquidation")));
            if (emergency) {
              if (fallback) {
                assert.ok(fullExecutionCalls > 0, "emergency cannot precede the full attempt");
                assert.ok(eventTrace.lastIndexOf("refresh_read") > eventTrace.lastIndexOf("full_execution"), "emergency must use another fresh snapshot");
                emergencyAfterRefresh = true;
              }
              const data = Buffer.from(emergency.data);
              if (data[17]) fullEmergencyPreviews++;
              if (rejectEmergencyPartial && !data[17]) {
                rejectedEmergencyPartials++;
                answer = { context, value: {
                  err: { InstructionError: [2, { Custom: 6032 }] },
                  logs: ["Program log: AnchorError thrown in programs/dusk/src/transitions/amm/mod.rs:1806. Error Code: InsufficientOutputAmount. Error Number: 6032. Error Message: Insufficient output amount."],
                } };
                break;
              }
            }
            if (rejectOrdinary && invoked.includes("preview_flash_liquidation")) {
              answer = { context, value: { err: "injected unexpected ordinary failure", logs: [] } };
              break;
            }
            const outcome: any = svm.simulateTransaction(tx);
            const failed = typeof outcome.err === "function";
            const meta = outcome.meta();
            if (!failed) {
              const swapEvent = createHash("sha256").update("event:SwapExecuted").digest().subarray(0, 8);
              for (const group of meta.innerInstructions()) for (const inner of group) {
                const data = Buffer.from(inner.instruction().data());
                if (data.subarray(0, 8).toString("hex") === "e445a52e51cb9a1d" && data.subarray(8, 16).equals(swapEvent)) simulatedSwaps++;
              }
            }
            const returned = meta.returnData();
            if (!failed && tx.message.compiledInstructions.some(ix => Buffer.from(ix.data).subarray(0, 8).equals(discriminator("preview_liquidation_health")))) {
              const data = Buffer.from(returned.data());
              healthPreviews.push({ collateralValue: data.readBigUInt64LE(0), debt: data.readBigUInt64LE(8), maintenance: data.readUInt16LE(16) });
            }
            const posts = new Map<string, any>(
              failed
                ? []
                : outcome
                    .postAccounts()
                    .map(([k, a]: any) => [new PublicKey(k).toBase58(), a]),
            );
            answer = {
              context,
              value: {
                err: failed ? String(outcome.err()) : null,
                logs: meta.logs(),
                returnData: {
                  programId: new PublicKey(returned.programId()).toBase58(),
                  data: [
                    Buffer.from(returned.data()).toString("base64"),
                    "base64",
                  ],
                },
                accounts: (p[1].accounts?.addresses ?? []).map((key: string) =>
                  rpcAccount(
                    posts.has(key)
                      ? posts.get(key)
                      : svm.getAccount(new PublicKey(key)),
                  ),
                ),
              },
            };
            if (fallbackInjected && refreshedHealth && !failed && tx.message.compiledInstructions.some(ix => Buffer.from(ix.data).subarray(0, 8).equals(discriminator("preview_liquidation_health")))) {
              const data = Buffer.from(answer.value.returnData.data[0], "base64");
              data.writeBigUInt64LE(100_000n, 0);
              data.writeBigUInt64LE(refreshedHealth === "healthy" ? 90_000n : 94_400n, 8);
              data.writeUInt16LE(700, 16);
              answer.value.returnData.data[0] = data.toString("base64");
            }
            if (driftEmergencyQuote && !failed && emergency && Buffer.from(emergency.data)[17]) {
              // The execution bank delivers one atom less than the preview.
              const quote = Buffer.from(answer.value.returnData.data[0], "base64");
              quote.writeBigUInt64LE(quote.readBigUInt64LE(41) + 1n, 41);
              answer.value.returnData.data[0] = quote.toString("base64");
            }
            break;
          }
          default:
            throw new Error(`unexpected RPC ${call.method}`);
        }
        res.setHeader("content-type", "application/json");
        res.end(
          JSON.stringify({ jsonrpc: "2.0", id: call.id, result: answer }),
        );
      } catch (e) {
        res.end(
          JSON.stringify({
            jsonrpc: "2.0",
            id: 1,
            error: { message: String(e) },
          }),
        );
      }
    });
    await new Promise<void>((resolve) =>
      server.listen(0, "127.0.0.1", resolve),
    );
    const endpoint = `http://127.0.0.1:${(server.address() as any).port}`;
    const context = resolveLiquidationAccounts(
      layout,
      f.snapshot,
      f.position,
      f.buyer,
      f.kind,
      f.debtAsset,
    );
    if (inventoryBalance !== null) {
      const key = new PublicKey(context.named.buyer_refund_account);
      const account = svm.getAccount(key)!;
      const data = Buffer.from(account.data);
      data.writeBigUInt64LE(BigInt(inventoryBalance), 64);
      svm.setAccount(key, { ...account, data });
    }
    async function once() {
      return await new Promise<{ code: number | null; output: string }>(
        (resolve, reject) => {
          const proc = spawn("target/debug/dusk-keeper", ["--once"], {
            env: {
              ...process.env,
              KEEPER_MODE: "shadow",
              KEEPER_PROFILE: profile,
              KEEPER_LENDING_MODE: mode,
              KEEPER_SHADOW_PUBLIC_KEY: f.buyer,
              KEEPER_LOG_POSITIONS: "1",
              KEEPER_ALLOW_CAPTURED_DEVNET: devnetAllMarkets ? "1" : "0",
              KEEPER_MAX_SENDS_PER_PASS: maxSends,
              KEEPER_DEVNET_MARKET: new PublicKey(Buffer.alloc(32, 240)).toBase58(),
              PORT: "0",
              SOLANA_RPC_HTTP_URL: endpoint,
              KEEPER_LIQUIDATION_LOOKUP_TABLE: lookupTable,
              KEEPER_FLASH_SETTLEMENT: settlement,
              KEEPER_FLASH_MARKET: "obsolete-selector-is-ignored",
              KEEPER_FLASH_MAX_REPAY: maxRepay,
              KEEPER_FLASH_MAX_PAYMENT_DEBIT: paymentCap,
              KEEPER_FLASH_MIN_COLLATERAL_CREDIT:
                !fallback && ["emergency", "unfilled", "error"].includes(expected) ? "18446744073709551615" : "1",
              KEEPER_LIQUIDATION_MIN_PROFIT: minProfit,
              KEEPER_EMERGENCY_SLIPPAGE_BPS: emergencySlippage,
            },
          });
          let output = "";
          proc.stdout.on("data", (d) => (output += d));
          proc.stderr.on("data", (d) => (output += d));
          proc.on("error", reject);
          proc.on("exit", (code) => resolve({ code, output }));
        },
      );
    }
    try {
      const diagnostic = ["monitor", "healthy", "debt_free"].includes(expected);
      const expectedOutput = expected === "monitor" ? /MONITOR ONLY: transaction budget used for this pass/
        : expected === "healthy" ? /state=HEALTHY/
        : expected === "debt_free" ? /state=DEBT_FREE health_factor=n\/a/
        : expected === "unfilled" ? /eligible but unfilled/
        : expected === "error" ? (refreshRpcError ? /injected snapshot refresh failure/ : /injected unexpected ordinary failure/) : new RegExp(`shadow ${expected}`);
      // The keeper never searches sizes: an emergency partial sells exactly
      // the close-factor share of the collateral, internal settlement quotes
      // one flash partial per pass at the maximum repayment, and only an
      // over-budget inventory wallet requotes a smaller partial, a bounded
      // number of times.
      const checkCloseFactorSizing = (passes: number) => {
        for (const { requested, collateral } of partialEmergencyRequests)
          assert.equal(requested, collateral / 2n, "an emergency partial sells exactly the close-factor share");
        assert.ok(partialEmergencyRequests.length <= passes, "one emergency partial quote per pass");
        if (settlement === "inventory") {
          assert.ok(partialFlashRequests.length <= 4 * passes, `${partialFlashRequests}`);
          if (inventoryBalance === "1000" || paymentCap === "1000") {
            assert.equal(partialFlashRequests[0], 1000n, "the first quote is bounded by the wallet budget");
            assert.ok(partialFlashRequests[1] < 1000n, "an over-budget partial is requoted smaller");
          }
        } else {
          assert.deepEqual(partialFlashRequests, Array(passes).fill(BigInt(maxRepay)));
        }
      };
      const first = await once();
      assert.equal(first.code, 0, first.output);
      assert.match(first.output, expectedOutput);
      if (requiredLog) assert.ok(first.output.includes(requiredLog), first.output);
      if (expected === "flash" && settlement === "inventory") {
        assert.match(first.output, /inventory_simulation.*SIMULATED wallet_payment=/);
        assert.match(first.output, /collateral_received=/);
        assert.match(first.output, /stage=ordinary_selected/);
      }
      if (expected === "unfilled" && inventoryBalance !== "0" && !fallback) {
        assert.match(first.output, /stage=(ordinary_preview_rejected|inventory_quote_rejected)/);
      }
      if (devnetAllMarkets) {
        assert.match(first.output, /execution_scope=all_supported_markets/);
        assert.ok(!first.output.includes("outside configured execution market"));
      }
      assert.ok(first.output.includes(`position_health kind=${f.kind} position=${f.position}`), first.output);
      assert.ok(first.output.includes(`market=${context.named.market}`));
      assert.match(first.output, /debt_mint=.+ collateral_mint=.+ snapshot_slot=\d+/);
      if (expected !== "debt_free") {
        assert.ok(healthPreviews.length > 0);
        assert.ok(first.output.includes(`debt_raw=${healthPreviews[0].debt}`), "log must use indexed debt returned by the program");
        assert.match(first.output, /liquidation_ltv_pct=\d+\.\d+ maintenance_pct=\d+\.\d+/);
      }
      if (fallback) {
        assert.equal(partialExecutions, fallbackAfter, first.output);
        assert.ok(fallbackInjected);
        assert.ok(!requests.includes("sendTransaction"));
        if (unexpectedExecution) {
          assert.equal(refreshReads, 0); assert.equal(fullPreviewCalls, 0);
          assert.ok(!previews.includes("preview_emergency_liquidation"));
        } else if (refreshRpcError || refreshedHealth === "healthy") {
          assert.ok(refreshReads > 0); assert.equal(fullPreviewCalls, 0);
          assert.ok(!previews.includes("preview_emergency_liquidation"));
        } else {
          assert.equal(fullPreviewCalls, 1, first.output);
          assert.equal(fullExecutionCalls, 1, first.output);
          assert.ok(eventTrace.indexOf("refresh_read") > eventTrace.indexOf("partial_rejected"));
          assert.ok(eventTrace.indexOf("full_preview") > eventTrace.indexOf("refresh_read"));
          assert.equal(emergencyAfterRefresh, expected === "emergency", first.output);
        }
        if (refreshedHealth === "ordinary_only") assert.match(first.output, /emergency_unavailable/);
        assert.ok(!first.output.includes("selected flash route failed protected revalidation"));
        checkCloseFactorSizing(1);
        return;
      }
      const advanced = svm.getClock();
      advanced.slot += 1n;
      advanced.unixTimestamp += 1n;
      svm.setClock(advanced);
      const second = await once();
      assert.equal(second.code, 0, second.output);
      assert.match(second.output, expectedOutput);
      if (diagnostic) {
        assert.deepEqual(previews, [], "position diagnostics must not plan a liquidation");
        assert.equal(simulations, expected === "debt_free" ? 0 : 2);
      } else if (inventoryBalance === "0") {
        assert.deepEqual(previews, []);
        assert.equal(simulations, 4);
      } else assert.ok(simulations >= 4);
      if (expected === "flash" && settlement === "inventory") assert.equal(simulatedSwaps, 0, "inventory settlement must retain collateral without a swap");
      if (clockMismatch) assert.equal(clockMismatches, 1);
      if (rejectEmergencyPartial) {
        assert.equal(rejectedEmergencyPartials, 2, "each pass quotes one close-factor emergency sale");
        assert.equal(fullEmergencyPreviews, 2, "a refused partial must not abort the independent full-close preview");
        assert.match(first.output, /shadow emergency_full/);
        assert.ok(!first.output.includes("unexpected preview rejection"));
        assert.match(first.output, /emergency_preview_rejected.*InsufficientOutputAmount/);
      }
      if (driftEmergencyQuote) {
        assert.ok(fullEmergencyBounds.length >= 2);
        for (const bounds of fullEmergencyBounds) {
          assert.ok(bounds.reward >= BigInt(minProfit), "minimum profit must be enforced by the transaction");
          // Exact deployed-program fixture, including the injected one-atom
          // optimistic preview and the keeper's integer slippage bound.
          assert.equal(bounds.output, emergencySlippage === "0" ? 9514n : emergencySlippage === "10000" ? 0n : 9505n);
          if (emergencySlippage === "10000") assert.equal(bounds.reward, BigInt(minProfit));
        }
      }
      if (oracle) assert.ok(oracleReads >= 2, "each fresh evaluation must fetch the active feed into its snapshot");
      if (mode === "emergency") assert.ok(!previews.includes("preview_flash_liquidation"));
      checkCloseFactorSizing(2);
      if (expected === "flash" || mode === "ordinary" || rejectOrdinary) assert.ok(!previews.includes("preview_emergency_liquidation"));
      if (expected === "emergency") {
        assert.ok(previews.includes("preview_emergency_liquidation"));
        if (mode === "both") {
          assert.equal(previews[0], "preview_flash_liquidation");
        }
      }
      assert.ok(
        !requests.includes("sendTransaction"),
        "captured shadow must never submit",
      );
    } finally {
      await new Promise<void>((resolve, reject) =>
        server.close((e) => (e ? reject(e) : resolve())),
      );
    }
  });
}
