import { createServer } from "node:http";
import { once } from "node:events";
import type { AddressInfo } from "node:net";
import { afterEach, describe, expect, test, vi } from "vitest";
import {
  createFundingGuard,
  FEE_PAYER_LAMPORTS_MIN,
  FUNDING_RECHECK_MS,
  type FundingTarget,
  type Rpc,
} from "./funding.js";

const TARGET: FundingTarget = {
  feePayer: "FeePayer1111111111111111111111111111111111",
  recipient: "Recipient111111111111111111111111111111111",
  usdcMint: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
};

/** A sandbox whose state and answers the test controls, call by call. */
function sandbox(state: { lamports: number; tokenAccounts: number }) {
  const calls: string[] = [];
  const held = new Map<
    string,
    { release: () => void; fail: (e: Error) => void }
  >();
  const failing = new Set<string>();
  const holding = new Set<string>();
  const rpc: Rpc = async (method, params) => {
    calls.push(method);
    if (holding.has(method)) {
      await new Promise<void>((release, reject) =>
        held.set(method, { release, fail: reject }),
      );
    }
    if (failing.has(method)) throw new Error(`${method} timed out`);
    switch (method) {
      case "getBalance":
        return { value: state.lamports };
      case "getTokenAccountsByOwner":
        expect(params[0]).toBe(TARGET.recipient);
        return {
          value: Array.from({ length: state.tokenAccounts }, () => ({})),
        };
      case "surfnet_setAccount":
        expect(params[0]).toBe(TARGET.feePayer);
        state.lamports = 100 * FEE_PAYER_LAMPORTS_MIN;
        return null;
      case "surfnet_setTokenAccount":
        expect(params[0]).toBe(TARGET.recipient);
        state.tokenAccounts = 1;
        return null;
      default:
        throw new Error(`Unexpected RPC: ${method}`);
    }
  };
  return { rpc, calls, held, failing, holding, state };
}

/** Lets pending promise callbacks run. */
const settle = () => new Promise((resolve) => setImmediate(resolve));

describe("createFundingGuard", () => {
  test("creates the token account while funding SOL is still pending", async () => {
    const box = sandbox({ lamports: 0, tokenAccounts: 0 });
    box.holding.add("surfnet_setAccount");
    const guard = createFundingGuard({
      rpc: box.rpc,
      target: TARGET,
      warn: () => {},
    });

    const done = guard();
    await settle();
    // The SOL call has not answered, and the token call is already out:
    // a slow first call no longer keeps the second from being sent (#577).
    expect(box.held.has("surfnet_setAccount")).toBe(true);
    expect(box.calls).toContain("surfnet_setTokenAccount");
    expect(box.state.tokenAccounts).toBe(1);

    box.held.get("surfnet_setAccount")!.release();
    await done;
  });

  test("a failed funding is retried by the next request, not remembered", async () => {
    const box = sandbox({ lamports: 0, tokenAccounts: 0 });
    box.failing.add("surfnet_setTokenAccount");
    const warnings: string[] = [];
    const guard = createFundingGuard({
      rpc: box.rpc,
      target: TARGET,
      warn: (message) => warnings.push(message),
    });

    await guard();
    expect(box.state.tokenAccounts).toBe(0);
    expect(warnings).toEqual([
      expect.stringContaining("surfnet_setTokenAccount failed"),
    ]);

    box.failing.clear();
    await guard();
    expect(box.state.tokenAccounts).toBe(1);
  });

  test("a confirmed funding is trusted, then read again after a sandbox reset", async () => {
    let clock = 0;
    const box = sandbox({ lamports: 0, tokenAccounts: 0 });
    const guard = createFundingGuard({
      rpc: box.rpc,
      target: TARGET,
      now: () => clock,
      warn: () => {},
    });

    await guard();
    const afterFirst = box.calls.length;
    // Within the recheck window nothing is asked of the sandbox.
    clock += FUNDING_RECHECK_MS - 1;
    await guard();
    expect(box.calls.length).toBe(afterFirst);

    // The sandbox is wiped while the instance is warm.
    box.state.lamports = 0;
    box.state.tokenAccounts = 0;
    clock += 1;
    await guard();
    expect(box.state.tokenAccounts).toBe(1);
    expect(box.state.lamports).toBeGreaterThanOrEqual(FEE_PAYER_LAMPORTS_MIN);
  });

  test("a funded sandbox is only read", async () => {
    const box = sandbox({
      lamports: 5 * FEE_PAYER_LAMPORTS_MIN,
      tokenAccounts: 1,
    });
    const warn = vi.fn();
    await createFundingGuard({ rpc: box.rpc, target: TARGET, warn })();
    expect(box.calls.sort()).toEqual(["getBalance", "getTokenAccountsByOwner"]);
    expect(warn).not.toHaveBeenCalled();
  });

  test("an unreadable sandbox is funded anyway", async () => {
    const box = sandbox({ lamports: 0, tokenAccounts: 0 });
    box.failing.add("getBalance");
    box.failing.add("getTokenAccountsByOwner");
    const guard = createFundingGuard({
      rpc: box.rpc,
      target: TARGET,
      warn: () => {},
    });
    await guard();
    expect(box.calls).toEqual(
      expect.arrayContaining(["surfnet_setAccount", "surfnet_setTokenAccount"]),
    );
  });

  test("concurrent requests share one attempt", async () => {
    const box = sandbox({ lamports: 0, tokenAccounts: 0 });
    box.holding.add("getBalance");
    const guard = createFundingGuard({
      rpc: box.rpc,
      target: TARGET,
      warn: () => {},
    });
    const both = Promise.all([guard(), guard(), guard()]);
    await settle();
    box.held.get("getBalance")!.release();
    await both;
    expect(box.calls.filter((method) => method === "getBalance")).toHaveLength(
      1,
    );
  });
});

// The API itself: the recipient, not only the fee payer, gets its token
// account, and a payment route waits for it.
describe("the debugger API", () => {
  const RPC = "http://rpc.test";
  const realFetch = globalThis.fetch;
  const RECIPIENT = "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM";

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    vi.unstubAllEnvs();
    vi.resetModules();
  });

  test("funds a configured recipient before serving a payment", async () => {
    const asked: { method: string; owner: unknown }[] = [];
    let releaseSol!: () => void;
    const solHeld = new Promise<void>((resolve) => (releaseSol = resolve));
    vi.stubEnv("VERCEL", "1");
    vi.stubEnv("RPC_URL", RPC);
    vi.stubEnv("RECIPIENT", RECIPIENT);
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.stubGlobal(
      "fetch",
      async (input: Parameters<typeof fetch>[0], init?: RequestInit) => {
        if (String(input) !== RPC) return realFetch(input, init);
        const { id, method, params } = JSON.parse(String(init?.body));
        asked.push({ method, owner: params?.[0] });
        if (method === "surfnet_setAccount") await solHeld;
        const result =
          method === "getBalance" || method === "getTokenAccountsByOwner"
            ? { value: method === "getBalance" ? 0 : [] }
            : method === "getLatestBlockhash"
              ? {
                  context: { slot: 1 },
                  value: {
                    blockhash: "EkSnNWid2cvwEVnVx9aBqawnmiCNiDgp3gUdkDPTKN1N",
                    lastValidBlockHeight: 1000,
                  },
                }
              : null;
        return Response.json({ jsonrpc: "2.0", id, result });
      },
    );

    const { default: handler } = await import("./index.js");
    const server = createServer((req, res) => void handler(req, res));
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    try {
      const { port } = server.address() as AddressInfo;
      const quote = realFetch(`http://127.0.0.1:${port}/mpp/quote/AAPL`);
      // The payment route is held while SOL funding is pending...
      const early = await Promise.race([
        quote.then(() => "answered"),
        new Promise((resolve) => setTimeout(() => resolve("waiting"), 200)),
      ]);
      expect(early).toBe("waiting");
      // ...yet the recipient's token account has already been asked for.
      expect(asked).toContainEqual({
        method: "surfnet_setTokenAccount",
        owner: RECIPIENT,
      });

      releaseSol();
      const response = await quote;
      expect(response.status).toBe(402);
    } finally {
      releaseSol();
      await new Promise((resolve) => server.close(resolve));
    }
  });
});
