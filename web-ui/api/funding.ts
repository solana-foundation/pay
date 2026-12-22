// Keeps the debugger's wallets funded on a surfnet sandbox.
//
// A payment needs two things on chain: SOL for the fee payer, which co-signs
// and pays the network fee, and a USDC token account for the recipient, which
// receives the transfer. Without that token account every payment fails
// simulation (`InvalidAccountData`), so the debugger refuses all of them.
// Surfnet's cheatcodes create both; this module makes sure they exist.
//
// The public sandbox is slow (0.5 to 17 s per call has been seen) and can be
// reset while an instance is warm, so funding is checked, not assumed:
// - the two cheatcodes are independent and sent together, so a slow first one
//   never keeps the second from being sent (issue #577);
// - a success is trusted for `recheckMs`, then read again;
// - a failure is not remembered: the next payment request tries again.

/** One JSON-RPC call: the result, or a thrown error naming the method. */
export type Rpc = (method: string, params: unknown[]) => Promise<unknown>;

export interface FundingTarget {
  feePayer: string;
  recipient: string;
  usdcMint: string;
}

/** SOL the fee payer is given: 100 SOL, far more than any session's fees. */
export const FEE_PAYER_LAMPORTS = 100_000_000_000;
/** Below this the fee payer is topped up again: 1 SOL. */
export const FEE_PAYER_LAMPORTS_MIN = 1_000_000_000;
/** USDC the recipient's token account is created with: 1,000 USDC. */
export const RECIPIENT_USDC_BASE_UNITS = 1_000_000_000;
/** How long a confirmed funding is trusted before it is read again. */
export const FUNDING_RECHECK_MS = 60_000;
/** Per call: the slowest sandbox answer seen was 17 s. */
export const RPC_TIMEOUT_MS = 30_000;

/**
 * A guard to await before serving a payment. It resolves once funding is
 * confirmed or has failed (logged); it never rejects, so a sandbox outage
 * degrades to the payment failing as it would have, not to an error page.
 */
export function createFundingGuard(options: {
  rpc: Rpc;
  target: FundingTarget;
  now?: () => number;
  recheckMs?: number;
  warn?: (message: string) => void;
}): () => Promise<void> {
  const {
    rpc,
    target,
    now = Date.now,
    recheckMs = FUNDING_RECHECK_MS,
    warn = console.warn,
  } = options;
  let fundedAt: number | null = null;
  let pending: Promise<void> | null = null;

  return () => {
    if (fundedAt !== null && now() - fundedAt < recheckMs) {
      return Promise.resolve();
    }
    // Concurrent requests share one attempt.
    pending ??= fund(rpc, target, warn)
      .then((isFunded) => {
        fundedAt = isFunded ? now() : null;
      })
      .finally(() => {
        pending = null;
      });
    return pending;
  };
}

/** Reads both accounts and creates what is missing; true when both exist. */
async function fund(
  rpc: Rpc,
  target: FundingTarget,
  warn: (message: string) => void,
): Promise<boolean> {
  const [lamports, tokenAccounts] = await Promise.all([
    attempt(warn, "getBalance", () =>
      rpc("getBalance", [target.feePayer, { commitment: "confirmed" }]),
    ),
    attempt(warn, "getTokenAccountsByOwner", () =>
      rpc("getTokenAccountsByOwner", [
        target.recipient,
        { mint: target.usdcMint },
        { encoding: "base64", commitment: "confirmed" },
      ]),
    ),
  ]);
  const needsSol = !(balanceOf(lamports) >= FEE_PAYER_LAMPORTS_MIN);
  const needsTokenAccount = !(accountCount(tokenAccounts) > 0);

  const cheatcodes: Promise<unknown>[] = [];
  if (needsSol) {
    cheatcodes.push(
      attempt(warn, "surfnet_setAccount", () =>
        rpc("surfnet_setAccount", [
          target.feePayer,
          {
            lamports: FEE_PAYER_LAMPORTS,
            data: "",
            executable: false,
            owner: "11111111111111111111111111111111",
          },
        ]),
      ),
    );
  }
  if (needsTokenAccount) {
    cheatcodes.push(
      attempt(warn, "surfnet_setTokenAccount", () =>
        rpc("surfnet_setTokenAccount", [
          target.recipient,
          target.usdcMint,
          { amount: RECIPIENT_USDC_BASE_UNITS },
        ]),
      ),
    );
  }
  const results = await Promise.all(cheatcodes);
  return results.every((result) => result !== FAILED);
}

const FAILED = Symbol("failed");

async function attempt(
  warn: (message: string) => void,
  method: string,
  call: () => Promise<unknown>,
): Promise<unknown> {
  try {
    return await call();
  } catch (err: any) {
    warn(`funding: ${method} failed: ${err?.message ?? err}`);
    return FAILED;
  }
}

/** `getBalance`'s lamports, or -1 when the read failed or is malformed. */
function balanceOf(result: unknown): number {
  const value = (result as { value?: unknown } | null)?.value;
  return typeof value === "number" ? value : -1;
}

/** How many token accounts `getTokenAccountsByOwner` listed; 0 when unknown. */
function accountCount(result: unknown): number {
  const value = (result as { value?: unknown } | null)?.value;
  return Array.isArray(value) ? value.length : 0;
}

/** A JSON-RPC client over `fetch`, bounded by `RPC_TIMEOUT_MS` per call. */
export function jsonRpc(url: string): Rpc {
  return async (method, params) => {
    const response = await fetch(url, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
      signal: AbortSignal.timeout(RPC_TIMEOUT_MS),
    });
    const body = (await response.json()) as {
      result?: unknown;
      error?: { message?: string };
    };
    if (body.error) throw new Error(body.error.message ?? "RPC error");
    return body.result;
  };
}
