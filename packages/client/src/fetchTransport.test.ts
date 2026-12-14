import { afterEach, describe, expect, it, vi } from "vitest";
import { ClientError, Metadata, Status } from "nice-grpc-web";
import { fetchTransport, SIGNED_OUT, type SignInLatch, type Transport } from "./fetchTransport.js";

/**
 * The transport is driven the way `nice-grpc-web` drives it: one call with a
 * framed request body, frames read back. Only `fetch` is a stand-in, so what
 * is checked is what reaches the network and what the client is handed.
 */

const METHOD = {
  path: "/borg.admin.v1.Admin/GetDaemonStatus",
} as Parameters<Transport>[0]["method"];

async function* oneMessage() {
  yield new Uint8Array([0, 0, 0, 0, 1, 7]);
}

function call(transport: Transport, signal = new AbortController().signal) {
  const metadata = new Metadata();
  metadata.set("authorization", "Bearer tok");
  return transport({
    url: "https://agent.example/grpc/x",
    body: oneMessage(),
    metadata,
    signal,
    method: METHOD,
  });
}

async function drain(frames: AsyncIterable<unknown>) {
  const out: unknown[] = [];
  for await (const frame of frames) out.push(frame);
  return out;
}

async function failure(frames: AsyncIterable<unknown>): Promise<ClientError> {
  try {
    await drain(frames);
  } catch (error) {
    return error as ClientError;
  }
  throw new Error("the call succeeded");
}

/** What `fetch` gives back for a redirect it was told not to follow. */
const signInRedirect = () => ({ type: "opaqueredirect", status: 0, ok: false }) as Response;

afterEach(() => vi.unstubAllGlobals());

/** A sign-in that ends when told to, as the page's is. */
function latch(): SignInLatch & { end: ReturnType<typeof vi.fn> } {
  let ended = false;
  return {
    ended: () => ended,
    end: vi.fn(() => {
      ended = true;
    }),
  };
}

describe("fetchTransport", () => {
  it("sends the framed request with its metadata and reads the reply back as frames", async () => {
    const fetch = vi.fn(
      async () =>
        new Response(new Uint8Array([0, 0, 0, 0, 1, 9]), {
          headers: { "content-type": "application/grpc-web+proto" },
        }),
    );
    vi.stubGlobal("fetch", fetch);

    const frames = (await drain(call(fetchTransport(latch())))) as Array<{
      type: string;
      header?: Metadata;
      data?: Uint8Array;
    }>;

    const [, init] = fetch.mock.calls[0] as unknown as [string, RequestInit];
    expect(init.method).toBe("POST");
    expect(init.body).toEqual(new Uint8Array([0, 0, 0, 0, 1, 7]));
    expect((init.headers as Headers).get("authorization")).toBe("Bearer tok");
    // A redirect is never followed to the identity provider.
    expect(init.redirect).toBe("manual");
    expect(frames[0]?.header?.get("content-type")).toBe("application/grpc-web+proto");
    expect(frames.slice(1).map((f) => [...(f.data ?? [])])).toEqual([[0, 0, 0, 0, 1, 9]]);
  });

  it("ends the sign-in on the first redirect and stops reaching the network", async () => {
    // The edge's sign-in lapsed: every call is redirected to the identity
    // provider, and each redirect would start another login.
    const fetch = vi.fn(async () => signInRedirect());
    vi.stubGlobal("fetch", fetch);
    const signIn = latch();
    const transport = fetchTransport(signIn);

    const first = await failure(call(transport));
    const later = await failure(call(transport));

    expect([first.code, later.code]).toEqual([Status.UNAUTHENTICATED, Status.UNAUTHENTICATED]);
    expect(later.details).toBe(SIGNED_OUT);
    expect(signIn.end).toHaveBeenCalledTimes(1);
    // When the refused request was sent, so another tab can tell whether
    // the refusal is older than its own sign-in.
    expect(signIn.end.mock.calls[0]![0]).toBeLessThanOrEqual(Date.now());
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it("makes no call once the sign-in has ended elsewhere", async () => {
    // Another tab saw the redirect first; this one must not start a login.
    const fetch = vi.fn();
    vi.stubGlobal("fetch", fetch);
    const signIn = latch();
    signIn.end(Date.now());

    const error = await failure(call(fetchTransport(signIn)));

    expect(error.code).toBe(Status.UNAUTHENTICATED);
    expect(fetch).not.toHaveBeenCalled();
  });

  it("with no sign-in in front, a redirect fails the call and nothing more", async () => {
    // A token-mode Borg behind some proxy that redirects: ending a sign-in
    // that does not exist would strand the page.
    const fetch = vi.fn(async () => signInRedirect());
    vi.stubGlobal("fetch", fetch);
    const transport = fetchTransport();

    const first = await failure(call(transport));
    await failure(call(transport));

    expect(first.code).toBe(Status.UNKNOWN);
    expect(first.details).toContain("redirect");
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it.each([
    [401, Status.UNAUTHENTICATED],
    [403, Status.PERMISSION_DENIED],
    [404, Status.UNIMPLEMENTED],
    [400, Status.INTERNAL],
    [503, Status.UNAVAILABLE],
    [500, Status.UNKNOWN],
  ])("maps HTTP %i to its gRPC status and leaves the sign-in alone", async (http, status) => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response("no", { status: http })),
    );
    const signIn = latch();

    const error = await failure(call(fetchTransport(signIn)));

    expect(error.code).toBe(status);
    expect(error.details).toBe(`Received HTTP ${http} response: no`);
    expect(signIn.end).not.toHaveBeenCalled();
  });

  it("decodes binary headers, URL-safe base64 included", async () => {
    // 0xfb 0xff is "+/8=" in standard base64 and "-_8=" in URL-safe.
    vi.stubGlobal(
      "fetch",
      vi.fn(
        async () => new Response(null, { headers: { "x-std-bin": "+/8=", "x-url-bin": "-_8" } }),
      ),
    );

    const [header] = (await drain(call(fetchTransport(latch())))) as Array<{ header: Metadata }>;

    expect([...(header!.header.get("x-std-bin") as Uint8Array)]).toEqual([0xfb, 0xff]);
    expect([...(header!.header.get("x-url-bin") as Uint8Array)]).toEqual([0xfb, 0xff]);
  });

  it("stops reading a reply when the call is cancelled", async () => {
    const controller = new AbortController();
    let cancelled = false;
    const body = new ReadableStream<Uint8Array>({
      start(c) {
        c.enqueue(new Uint8Array([1]));
      },
      cancel() {
        cancelled = true;
      },
    });
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(body)),
    );

    const frames = call(fetchTransport(latch()), controller.signal)[Symbol.asyncIterator]();
    await frames.next(); // header
    await frames.next(); // the first data frame
    const pending = frames.next();
    controller.abort();

    // The call ends as an abort, not as a reply that stopped short.
    await expect(pending).rejects.toMatchObject({ name: "AbortError" });
    expect(cancelled).toBe(true);
  });
});
