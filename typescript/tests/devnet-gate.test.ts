import assert from "node:assert/strict";
import test from "node:test";
import { createServer } from "node:http";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { tmpdir } from "node:os";
import { createHash } from "node:crypto";
import { PublicKey } from "@solana/web3.js";
const execute = promisify(execFile);
const archivedRelease = "artifacts/releases/mainnet-2026-11-19";

// Synthetic devnet bank for testing the explicit exception. This is not a
// deployment capture: the active release artifacts remain pinned to mainnet.
function devnetTestContext() {
  const root = mkdtempSync(join(tmpdir(), "dusk-devnet-gate-"));
  // The structure of the last real capture, retargeted to the pinned lock:
  // the pinned candidate is not deployed, so it has no capture of its own.
  const deployment = JSON.parse(readFileSync(`${archivedRelease}/protocol/mainnet-deployment.v1.json`, "utf8"));
  const pinned = JSON.parse(readFileSync("protocol.lock.json", "utf8"));
  Object.assign(deployment, {
    protocolRevision: pinned.revision,
    sourceCommit: pinned.source.gitCommit,
    capturedAt: pinned.generatedAt,
  });
  for (const program of deployment.programs) {
    const lockProgram = pinned.programs.find((p: any) => p.name === program.name);
    Object.assign(program, {
      programId: lockProgram.programId,
      binarySha256: lockProgram.binary.sha256,
      idlSha256: lockProgram.idl.sha256,
      binaryBytes: readFileSync(lockProgram.binary.path).length,
    });
  }
  deployment.cluster = "devnet";
  deployment.genesisHash = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG";
  deployment.artifactOrigin = "synthetic-local-rpc-gate-test";
  mkdirSync(join(root, "protocol"));
  symlinkSync(resolve("artifacts"), join(root, "artifacts"), "dir");
  const lock = JSON.parse(readFileSync("protocol.lock.json", "utf8"));
  lock.status = "captured";
  writeFileSync(join(root, "protocol.lock.json"), JSON.stringify(lock));
  writeFileSync(join(root, "protocol/devnet-deployment.v1.json"), JSON.stringify(deployment));
  return { root, deployment };
}

for (const condition of ["normal live", "wrong network", "wrong deployment", "excess sends"] as const) {
  test(`native devnet gate rejects ${condition} before signing or submission`, async () => {
    const { root } = devnetTestContext();
    const requests: string[] = [];
    const server = createServer(async (req, res) => {
      const chunks: Buffer[] = [];
      for await (const chunk of req) chunks.push(chunk);
      const body = JSON.parse(Buffer.concat(chunks).toString());
      requests.push(body.method);
      res.end(JSON.stringify({ jsonrpc: "2.0", id: body.id, result: body.method === "getGenesisHash"
        ? condition === "wrong network" ? "mainnet" : "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG"
        : { context: { slot: 1 }, value: [null, null] } }));
    });
    await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
    try {
      const env: NodeJS.ProcessEnv = {
        PATH: process.env.PATH, KEEPER_MODE: "live", KEEPER_PROFILE: "lending",
        DUSK_PROTOCOL_LOCK: join(root, "protocol.lock.json"),
        KEEPER_MAX_SENDS_PER_PASS: condition === "excess sends" ? "2" : "1",
        SOLANA_RPC_HTTP_URL: `http://127.0.0.1:${(server.address() as any).port}`,
      };
      if (condition !== "normal live") env.KEEPER_ALLOW_CAPTURED_DEVNET = "1";
      const expected = { "normal live": /NotFrozen/, "wrong network": /refuses this network/, "wrong deployment": /account identity changed/, "excess sends": /MAX_SENDS_PER_PASS=1/ }[condition];
      await assert.rejects(execute("target/debug/dusk-keeper", ["--check"], { env, timeout: 20000 }), (error: any) => expected.test(error.stderr));
      assert.ok(!requests.includes("sendTransaction"));
      if (["normal live", "excess sends"].includes(condition)) assert.equal(requests.length, 0);
    } finally {
      await new Promise<void>(resolve => server.close(() => resolve()));
      rmSync(root, { recursive: true, force: true });
    }
  });
}

test("verified devnet live startup accepts all markets without a market selector", async () => {
  const { root, deployment } = devnetTestContext();
  const lock = JSON.parse(readFileSync("protocol.lock.json", "utf8"));
  const accounts = new Map<string, object>();
  const loader = "BPFLoaderUpgradeab1e11111111111111111111111";
  const account = (data: Buffer, owner: string, executable = false) => ({
    data: [data.toString("base64"), "base64"], owner, executable, lamports: 1_000_000,
  });
  for (const program of deployment.programs) {
    const executable = Buffer.alloc(36);
    executable.writeUInt32LE(2);
    new PublicKey(program.programData).toBuffer().copy(executable, 4);
    const header = Buffer.alloc(45);
    header.writeUInt32LE(3);
    header.writeBigUInt64LE(BigInt(program.lastUpgradeSlot), 4);
    const binary = readFileSync(lock.programs.find((p: any) => p.name === program.name).binary.path);
    const idl = Buffer.from(`mock deployed IDL ${program.name}`);
    program.idlAccountSha256 = createHash("sha256").update(idl).digest("hex");
    accounts.set(program.programId, account(executable, loader, true));
    accounts.set(program.programData, account(Buffer.concat([header, binary]), loader));
    accounts.set(program.idlAccount, account(idl, program.programId));
  }
  const requests: string[] = [];
  const server = createServer(async (req, res) => {
    const chunks: Buffer[] = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = JSON.parse(Buffer.concat(chunks).toString());
    requests.push(body.method);
    const context = { slot: 600_000_000 };
    const result = body.method === "getGenesisHash" ? deployment.genesisHash
      : body.method === "getMultipleAccounts" ? { context, value: body.params[0].map((address: string) => accounts.get(address) ?? null) }
      : { context, value: accounts.get(body.params[0]) ?? null };
    res.end(JSON.stringify({ jsonrpc: "2.0", id: body.id, result }));
  });
  try {
    writeFileSync(join(root, "protocol/devnet-deployment.v1.json"), JSON.stringify(deployment));
    await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
    const { stdout } = await execute("target/debug/dusk-keeper", ["--check"], {
      env: {
        PATH: process.env.PATH, KEEPER_MODE: "live", KEEPER_PROFILE: "lending",
        KEEPER_ALLOW_CAPTURED_DEVNET: "1", KEEPER_MAX_SENDS_PER_PASS: "1",
        DUSK_PROTOCOL_LOCK: join(root, "protocol.lock.json"),
        SOLANA_RPC_HTTP_URL: `http://127.0.0.1:${(server.address() as any).port}`,
      }, timeout: 20000,
    });
    assert.match(stdout, /verified explicit devnet test exception/);
    assert.match(stdout, /profile=lending mode=live/);
    assert.equal(requests.filter(method => method === "getMultipleAccounts").length, deployment.programs.length);
    assert.equal(requests.filter(method => method === "getAccountInfo").length, deployment.programs.length);
    assert.ok(!requests.includes("sendTransaction"));
  } finally {
    if (server.listening) await new Promise<void>(resolve => server.close(() => resolve()));
    rmSync(root, { recursive: true, force: true });
  }
});
