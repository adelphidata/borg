import { ClientError, Metadata, Status, type createChannel } from "nice-grpc-web";

/** `nice-grpc-web`'s transport type, which its index does not export. */
export type Transport = NonNullable<Parameters<typeof createChannel>[1]>;

/**
 * Whether the sign-in in front of the page has ended. Shared with the page,
 * which may also learn it from another tab of the same browser.
 */
export interface SignInLatch {
  ended: () => boolean;
  /** `since`: when the refused request was sent, epoch milliseconds. */
  end: (since: number) => void;
}

/**
 * The browser's gRPC-Web transport: `nice-grpc-web`'s fetch transport, except
 * that a redirect is not followed.
 *
 * A hosted Borg sits behind its organization's sign-in. When that sign-in
 * lapses, the edge answers every call with a redirect to the identity
 * provider, and starts a new login each time it does, replacing any login the
 * person is completing. So, behind a sign-in (`signIn` given), the first
 * redirect ends the sign-in, and while it is ended every call fails at once
 * as unauthenticated without reaching the network. With no sign-in in front,
 * a redirect is only a failed call.
 */
export function fetchTransport(signIn?: SignInLatch): Transport {
  return async function* ({ url, body, metadata, signal, method }) {
    if (signIn?.ended()) throw new ClientError(method.path, Status.UNAUTHENTICATED, SIGNED_OUT);

    // The web surface has no client-streaming method (see `WEB_SERVICES`), so
    // a request is one framed message.
    let payload: Uint8Array<ArrayBuffer> | undefined;
    for await (const chunk of body) {
      payload = chunk as Uint8Array<ArrayBuffer>;
      break;
    }

    const sent = Date.now();
    const response = await fetch(url, {
      method: "POST",
      body: payload,
      headers: toHeaders(metadata),
      signal,
      redirect: "manual",
    });

    if (response.type === "opaqueredirect") {
      if (!signIn) {
        throw new ClientError(method.path, Status.UNKNOWN, `${url} answered with a redirect`);
      }
      signIn.end(sent);
      throw new ClientError(method.path, Status.UNAUTHENTICATED, SIGNED_OUT);
    }

    yield { type: "header", header: toMetadata(response.headers) };

    if (!response.ok) {
      const text = await response.text();
      throw new ClientError(
        method.path,
        statusOf(response.status),
        `Received HTTP ${response.status} response: ${text.slice(0, 1000)}`,
      );
    }

    // A cancelled call ends as an abort, never as a reply that just stopped.
    signal.throwIfAborted();
    if (!response.body) return;
    const reader = response.body.getReader();
    const cancel = () => void reader.cancel().catch(() => {});
    signal.addEventListener("abort", cancel);
    try {
      for (;;) {
        const { done, value } = await reader.read();
        if (value) yield { type: "data", data: value };
        if (done) break;
      }
    } finally {
      signal.removeEventListener("abort", cancel);
      signal.throwIfAborted();
    }
  };
}

/** What a call made after the sign-in ended fails with. */
export const SIGNED_OUT = "your sign-in has ended; sign in again";

function toHeaders(metadata: Metadata): Headers {
  const headers = new Headers();
  for (const [key, values] of metadata) {
    for (const value of values) {
      headers.append(key, typeof value === "string" ? value : btoa(String.fromCharCode(...value)));
    }
  }
  return headers;
}

function toMetadata(headers: Headers): Metadata {
  const metadata = new Metadata();
  for (const [key, value] of headers) {
    if (key.endsWith("-bin")) {
      for (const item of value.split(/,\s?/)) {
        metadata.append(
          key,
          Uint8Array.from(atob(item.replace(/-/g, "+").replace(/_/g, "/")), (c) => c.charCodeAt(0)),
        );
      }
    } else {
      metadata.set(key, value);
    }
  }
  return metadata;
}

/** The status a gRPC-Web client gives an HTTP failure, as `nice-grpc-web` maps it. */
function statusOf(http: number): Status {
  switch (http) {
    case 400:
      return Status.INTERNAL;
    case 401:
      return Status.UNAUTHENTICATED;
    case 403:
      return Status.PERMISSION_DENIED;
    case 404:
      return Status.UNIMPLEMENTED;
    case 429:
    case 502:
    case 503:
    case 504:
      return Status.UNAVAILABLE;
    default:
      return Status.UNKNOWN;
  }
}
