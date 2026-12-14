import { beforeEach, describe, expect, it } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { STORAGE_KEYS } from "@borg/ui";
import { act } from "react";
import { TokenGate, createSignIn, type SignIn } from "./TokenGate";

const app = () => <div>the app</div>;

const renderGate = (signIn: SignIn = createSignIn(null)) =>
  render(<TokenGate signIn={signIn}>{app()}</TokenGate>);
const box = () => screen.getByPlaceholderText("Client token");

beforeEach(() => {
  localStorage.clear();
  window.location.hash = "";
  document.head.querySelector('meta[name="borg-auth"]')?.remove();
});

function setAuthMeta(content: string) {
  const meta = document.createElement("meta");
  meta.name = "borg-auth";
  meta.content = content;
  document.head.append(meta);
}

describe("TokenGate behind a sign-in proxy", () => {
  it("lets the app through with no token to ask for", () => {
    // A hosted Borg: the organization signed the person in, and the gateway
    // checks who they are on every call.
    setAuthMeta("proxy");
    renderGate();
    expect(screen.getByText("the app")).toBeTruthy();
    expect(screen.queryByText("Sign in to Borg.")).toBeNull();
  });

  it("keeps a token from the hash out of storage", () => {
    // There is nothing to sign in to; a token in the address bar is not kept.
    setAuthMeta("proxy");
    window.location.hash = "#/?token=tok_from_cli";
    renderGate();
    expect(localStorage.getItem(STORAGE_KEYS.token)).toBeNull();
  });

  it("asks for a token when the page says token", () => {
    setAuthMeta("token");
    renderGate();
    expect(screen.getByText("Sign in to Borg.")).toBeTruthy();
  });
});

describe("TokenGate when the sign-in ends", () => {
  it("takes the app down and offers one way back", () => {
    // The edge's sign-in lapsed. The app is unmounted so nothing keeps calling
    // (each call would restart a login the person may be finishing elsewhere).
    setAuthMeta("proxy");
    const signIn = createSignIn(null);
    renderGate(signIn);
    expect(screen.getByText("the app")).toBeTruthy();

    act(() => signIn.end());

    expect(screen.queryByText("the app")).toBeNull();
    expect(screen.getByText("You've been signed out.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Sign in again" })).toBeTruthy();
  });

  it("tells the page once, however many calls are refused", () => {
    const tabs = browser();
    const signIn = createSignIn(tabs.channel());
    let told = 0;
    signIn.subscribe(() => told++);

    signIn.end();
    signIn.end();

    expect(told).toBe(1);
    expect(signIn.ended()).toBe(true);
    expect(tabs.posted).toHaveLength(1);
  });

  it("ends every other tab's sign-in at once, so none calls during the next one", () => {
    // A background tab that has not called since the sign-in lapsed would
    // otherwise make its first call while the person is signing in again,
    // and the edge would replace that login with a new one.
    setAuthMeta("proxy");
    const tabs = browser();
    const here = createSignIn(tabs.channel());
    const background = createSignIn(tabs.channel());
    renderGate(background);

    act(() => here.end());

    expect(background.ended()).toBe(true);
    expect(screen.getByText("You've been signed out.")).toBeTruthy();
    // The news is not passed on again: one tab says it, once.
    expect(tabs.posted).toHaveLength(1);
  });

  it("ignores news of a refusal sent before this page loaded", () => {
    // A background tab Chrome froze wakes after the person signed in again
    // elsewhere, and reports a request it sent before that sign-in.
    setAuthMeta("proxy");
    const tabs = browser();
    const stale = createSignIn(tabs.channel());
    const fresh = createSignIn(tabs.channel());
    renderGate(fresh);

    act(() => stale.end(Date.now() - 60_000));

    expect(fresh.ended()).toBe(false);
    expect(screen.getByText("the app")).toBeTruthy();
  });
});

/**
 * The tabs of one browser: each `channel()` is a tab's end of a
 * BroadcastChannel, delivering what one posts to every other.
 */
function browser() {
  const ends: EventTarget[] = [];
  const posted: unknown[] = [];
  return {
    posted,
    channel() {
      const end = new EventTarget() as EventTarget & { postMessage: (data: unknown) => void };
      end.postMessage = (data) => {
        posted.push(data);
        for (const other of ends) {
          if (other !== end) other.dispatchEvent(new MessageEvent("message", { data }));
        }
      };
      ends.push(end);
      return end as unknown as BroadcastChannel;
    },
  };
}

describe("TokenGate", () => {
  it("holds the app back until a token exists", () => {
    // The browser has no unix socket to prove itself with.
    renderGate();
    expect(screen.queryByText("the app")).toBeNull();
    expect(screen.getByText("Sign in to Borg.")).toBeTruthy();
  });

  it("names the commands that get someone in", () => {
    // This is the only setup step the web surface has; a gate that does not say
    // where the token comes from is a dead end.
    renderGate();
    const command = screen.getByText("borg client-token issue web");
    // The sentence must stay readable — the commands are separate JSX
    // children, so the spaces around them are easy to lose.
    expect(command.parentElement?.textContent).toBe(
      "Run borg web to open this page signed in, or paste a token from borg client-token issue web.",
    );
  });

  it("takes the token borg web put in the hash, stores it, and strips it", () => {
    // The token must leave the address bar: a shared screenshot or a
    // bookmark would otherwise carry a live credential.
    window.location.hash = "#/?token=tok_from_cli";
    renderGate();
    expect(screen.getByText("the app")).toBeTruthy();
    expect(localStorage.getItem(STORAGE_KEYS.token)).toBe("tok_from_cli");
    expect(window.location.hash).toBe("#/");
  });

  it("keeps the rest of the route when it strips the token", () => {
    window.location.hash = "#/settings?token=tok_x&tab=advanced";
    renderGate();
    expect(window.location.hash).toBe("#/settings?tab=advanced");
    expect(localStorage.getItem(STORAGE_KEYS.token)).toBe("tok_x");
  });

  it("ignores a hash without a token, and a blank one", () => {
    window.location.hash = "#/sessions?token=";
    renderGate();
    expect(screen.queryByText("the app")).toBeNull();
    expect(localStorage.getItem(STORAGE_KEYS.token)).toBeNull();
    expect(window.location.hash).toBe("#/sessions?token=");
  });

  it("starts with an empty box", () => {
    renderGate();
    expect((box() as HTMLInputElement).value).toBe("");
  });

  it("lets a stored token straight through", () => {
    localStorage.setItem(STORAGE_KEYS.token, "tok_live");
    renderGate();
    expect(screen.getByText("the app")).toBeTruthy();
    expect(screen.queryByText("Sign in to Borg.")).toBeNull();
  });

  it("stores the pasted token and opens the app", () => {
    renderGate();
    fireEvent.change(box(), { target: { value: "tok_live" } });
    fireEvent.click(screen.getByText("Continue"));

    expect(localStorage.getItem(STORAGE_KEYS.token)).toBe("tok_live");
    expect(screen.getByText("the app")).toBeTruthy();
  });

  it("accepts the token on Enter", () => {
    renderGate();
    fireEvent.change(box(), { target: { value: "tok_live" } });
    fireEvent.keyDown(box(), { key: "Enter" });
    expect(screen.getByText("the app")).toBeTruthy();
  });

  it("only submits on Enter, not on other keys", () => {
    // Submitting mid-typing would store a half-pasted token.
    renderGate();
    fireEvent.change(box(), { target: { value: "tok_live" } });
    fireEvent.keyDown(box(), { key: "a" });
    expect(localStorage.getItem(STORAGE_KEYS.token)).toBeNull();
    expect(screen.queryByText("the app")).toBeNull();
  });

  it("trims a token pasted with surrounding whitespace", () => {
    // Copying from a terminal picks up a trailing newline, and the gateway
    // rejects the token that results.
    renderGate();
    fireEvent.change(box(), { target: { value: "  tok_live\n" } });
    fireEvent.keyDown(box(), { key: "Enter" });
    expect(localStorage.getItem(STORAGE_KEYS.token)).toBe("tok_live");
  });

  it("ignores an empty submission rather than storing a blank token", () => {
    // A stored empty string would look like a token and fail every call.
    renderGate();
    fireEvent.change(box(), { target: { value: "   " } });
    fireEvent.click(screen.getByText("Continue"));

    expect(localStorage.getItem(STORAGE_KEYS.token)).toBeNull();
    expect(screen.queryByText("the app")).toBeNull();
  });

  it("keeps the token out of the page as readable text", () => {
    renderGate();
    expect(box().getAttribute("type")).toBe("password");
  });

  it("focuses the box, since it is the only thing to do here", () => {
    renderGate();
    expect(document.activeElement).toBe(box());
  });
});

/** The two shapes an input method's Enter takes; neither one means "submit". */
const IME_ENTERS: [string, { key: string; isComposing?: boolean; keyCode?: number }][] = [
  ["while a word is still being composed", { key: "Enter", isComposing: true }],
  ["that confirms a candidate after composition ended", { key: "Enter", keyCode: 229 }],
];

describe("TokenGate and an input method", () => {
  it.each(IME_ENTERS)("does not sign in on an Enter %s", (_name, init) => {
    renderGate();
    fireEvent.change(box(), { target: { value: "tok_live" } });

    fireEvent.keyDown(box(), init);

    expect(localStorage.getItem(STORAGE_KEYS.token)).toBeNull();
    expect(screen.queryByText("the app")).toBeNull();
  });
});
