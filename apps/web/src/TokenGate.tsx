import { useState, useSyncExternalStore, type ReactNode } from "react";
import { Pill, STORAGE_KEYS, TEXT_FIELD, isSubmitEnter } from "@borg/ui";

/**
 * Sign-in for the browser surface.
 *
 * The desktop app needs no equivalent: it reaches borgd over the unix socket,
 * which the filesystem already guards. A browser has no such proof, so it
 * presents a client token that the gateway checks on every gRPC-Web call.
 *
 * `borg web` issues a token and opens `/ui/#/?token=…`; the fragment never
 * reaches the gateway, so the token is not in any access log. It is taken
 * from the address bar exactly once, stored, and stripped. Pasting a token
 * from `borg client-token issue <label>` remains the fallback.
 */

/** The token carried in the hash by `borg web`, if any; strips it once read. */
export function takeTokenFromHash(location: Location, history: History): string | null {
  const query = location.hash.split("?")[1];
  if (!query) return null;
  const params = new URLSearchParams(query);
  const token = params.get("token")?.trim();
  if (!token) return null;
  params.delete("token");
  const rest = params.toString();
  const path = location.hash.split("?")[0] || "#/";
  history.replaceState(
    history.state,
    "",
    `${location.pathname}${location.search}${path}${rest ? `?${rest}` : ""}`,
  );
  return token;
}

/**
 * True when whatever serves this page signed the person in already: a Borg an
 * organization runs for someone, behind its own sign-in. The gateway marks
 * `index.html` with `<meta name="borg-auth" content="proxy">` and checks the
 * signed-in identity on every call itself, so there is no token to ask for.
 */
export function signedInByProxy(doc: Document = document): boolean {
  return doc.querySelector('meta[name="borg-auth"]')?.getAttribute("content") === "proxy";
}

function initialToken(): string | null {
  const fromHash = takeTokenFromHash(window.location, window.history);
  if (fromHash) {
    localStorage.setItem(STORAGE_KEYS.token, fromHash);
    return fromHash;
  }
  return localStorage.getItem(STORAGE_KEYS.token);
}

/**
 * Whether the sign-in in front of this page has ended. The transport ends it
 * on the first redirect to the identity provider; the gate reads it.
 *
 * Every tab of the browser learns it at once (over `channel`). The edge starts
 * a new login for any call it refuses, and that replaces the login the person
 * is completing. A tab that has not called since the sign-in ended (Chrome
 * slows a background tab's timers to one a minute) would otherwise make that
 * call in the middle of their sign-in, and it would fail.
 */
export interface SignIn {
  /** `since`: when the refused request was sent, epoch milliseconds. */
  end: (since?: number) => void;
  ended: () => boolean;
  subscribe: (listener: () => void) => () => void;
}

/** The name every tab's sign-in listens on. */
export const SIGN_IN_CHANNEL = "borg-sign-in";

export function createSignIn(
  channel: BroadcastChannel | null = typeof BroadcastChannel === "undefined"
    ? null
    : new BroadcastChannel(SIGN_IN_CHANNEL),
): SignIn {
  let ended = false;
  // A page loaded after a refused request was sent was signed in afresh: news
  // of that refusal (from a tab Chrome froze and only now woke) is not about it.
  const loaded = Date.now();
  const listeners = new Set<() => void>();
  const settle = () => {
    if (ended) return false;
    ended = true;
    for (const listener of listeners) listener();
    return true;
  };
  channel?.addEventListener("message", (event: MessageEvent) => {
    const since = (event.data as { ended?: unknown } | null)?.ended;
    if (typeof since === "number" && since >= loaded) settle();
  });
  return {
    end(since = Date.now()) {
      if (settle()) channel?.postMessage({ ended: since });
    },
    ended: () => ended,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
}

export function TokenGate({ children, signIn }: { children: ReactNode; signIn: SignIn }) {
  const [byProxy] = useState(() => signedInByProxy());
  const [token, setToken] = useState(() => (byProxy ? null : initialToken()));
  const [draft, setDraft] = useState("");
  const ended = useSyncExternalStore(signIn.subscribe, signIn.ended);

  // The app is taken down rather than left polling: nothing it asks for can
  // succeed until the page is loaded again, through the sign-in.
  if (ended) {
    return (
      <main className="flex h-full flex-col items-center justify-center gap-6 bg-surface px-6">
        <div className="flex w-full max-w-[420px] flex-col gap-5">
          <h1 className="text-[26px] leading-tight font-semibold tracking-[-0.02em] text-ink">
            You've been signed out.
          </h1>
          <Pill variant="primary" className="self-start" onClick={() => location.reload()}>
            Sign in again
          </Pill>
        </div>
      </main>
    );
  }

  if (byProxy || token) return <>{children}</>;

  const save = () => {
    const value = draft.trim();
    if (!value) return;
    localStorage.setItem(STORAGE_KEYS.token, value);
    setToken(value);
  };

  return (
    <main className="flex h-full flex-col items-center justify-center gap-6 bg-surface px-6">
      <div className="flex w-full max-w-[420px] flex-col gap-5">
        <div>
          <h1 className="text-[26px] leading-tight font-semibold tracking-[-0.02em] text-ink">
            Sign in to Borg.
          </h1>
          <p className="mt-2 text-[13.5px] leading-[1.5] text-ink2">
            Run <code className="text-ink">borg web</code> to open this page signed in, or paste a
            token from <code className="text-ink">borg client-token issue web</code>.
          </p>
        </div>

        <input
          type="password"
          value={draft}
          autoFocus
          placeholder="Client token"
          aria-label="Client token"
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => isSubmitEnter(e) && save()}
          className={`w-full ${TEXT_FIELD}`}
        />

        <Pill variant="primary" className="self-start" onClick={save}>
          Continue
        </Pill>
      </div>
    </main>
  );
}
