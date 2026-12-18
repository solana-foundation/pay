import { createServer } from "node:http";
import { once } from "node:events";
import type { AddressInfo } from "node:net";
import { afterEach, expect, test, vi } from "vitest";

const RPC = "http://rpc.test";
const realFetch = globalThis.fetch;

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.unstubAllEnvs();
  vi.resetModules();
});

/** Cold-starts the API against an RPC that fails `failing`; returns what it asked for. */
async function coldStart(failing: Record<string, () => Response>) {
  const asked: string[] = [];
  vi.stubEnv("VERCEL", "1");
  vi.stubEnv("RPC_URL", RPC);
  vi.stubGlobal(
    "fetch",
    async (input: Parameters<typeof fetch>[0], init?: RequestInit) => {
      if (String(input) !== RPC) return realFetch(input, init);
      const { id, method } = JSON.parse(String(init?.body));
      asked.push(method);
      return (
        failing[method]?.() ?? Response.json({ jsonrpc: "2.0", id, result: null })
      );
    },
  );
  const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
  const { default: handler } = await import("./index.js");
  const server = createServer((req, res) => void handler(req, res));
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  try {
    const { port } = server.address() as AddressInfo;
    const response = await realFetch(
      `http://127.0.0.1:${port}/__402/pdb/api/config`,
    );
    expect(response.status).toBe(200);
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
  return { asked, warnings: warn.mock.calls.map((args) => args.join(" ")) };
}

test("the recipient's token account is created even when funding SOL times out", async () => {
  const { asked, warnings } = await coldStart({
    surfnet_setAccount: () => {
      throw new DOMException("timed out", "TimeoutError");
    },
  });
  expect(asked).toContain("surfnet_setTokenAccount");
  expect(warnings).toEqual([expect.stringContaining("surfnet_setAccount")]);
});

test("an RPC error while funding is reported", async () => {
  const { warnings } = await coldStart({
    surfnet_setTokenAccount: () =>
      Response.json({ jsonrpc: "2.0", id: 1, error: { message: "no such mint" } }),
  });
  expect(warnings).toEqual([expect.stringContaining("no such mint")]);
});

test("a funded cold start warns of nothing", async () => {
  const { asked, warnings } = await coldStart({});
  expect(asked).toEqual(
    expect.arrayContaining(["surfnet_setAccount", "surfnet_setTokenAccount"]),
  );
  expect(warnings).toEqual([]);
});
