import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { framedPage, MAX_DRAFT_CHARS, PAGE_BRIDGE, PAGE_SANDBOX, PageFrame } from "./PageFrame";

const POLICY = "default-src 'none'; script-src 'unsafe-inline'";
const PAGE =
  '<!doctype html><html lang="en"><head><title>Clock</title></head><body><h1>12:00</h1></body></html>';

function frame(): HTMLIFrameElement {
  return screen.getByTitle("Clock") as HTMLIFrameElement;
}

/** A message as a window receives it, from `source`. */
function message(source: unknown, data: unknown) {
  const event = new MessageEvent("message", { data });
  Object.defineProperty(event, "source", { value: source });
  window.dispatchEvent(event);
}

describe("the frame of a page", () => {
  it("gives the page no origin, no popup and no way to the top window", () => {
    render(<PageFrame html={PAGE} policy={POLICY} title="Clock" theme="dark" />);
    const allowed = (frame().getAttribute("sandbox") ?? "").split(" ");
    expect(allowed).toContain("allow-scripts");
    for (const never of [
      "allow-same-origin",
      "allow-popups",
      "allow-popups-to-escape-sandbox",
      "allow-top-navigation",
      "allow-top-navigation-by-user-activation",
      // A page could save a file of its own making with no click.
      "allow-downloads",
    ]) {
      expect(allowed).not.toContain(never);
    }
    expect(PAGE_SANDBOX).toBe(frame().getAttribute("sandbox"));
    // The page is given as text. An address would be a load the policy of the
    // app refuses.
    expect(frame().hasAttribute("src")).toBe(false);
    expect(frame().getAttribute("referrerpolicy")).toBe("no-referrer");
  });

  it("puts the policy in front of everything the page wrote", () => {
    const hostile = `<script>steal()</script>${PAGE}`;
    const framed = framedPage(hostile, POLICY, "dark");
    const policyAt = framed.indexOf('http-equiv="Content-Security-Policy"');
    expect(policyAt).toBeGreaterThan(0);
    expect(policyAt).toBeLessThan(framed.indexOf("steal()"));
    expect(framed.endsWith(hostile)).toBe(true);
    // The policy is in the head the browser parses, as the daemon gave it.
    const parsed = new DOMParser().parseFromString(framed, "text/html");
    const meta = parsed.head.querySelector('meta[http-equiv="Content-Security-Policy"]');
    expect(meta?.getAttribute("content")).toBe(POLICY);
    expect(parsed.head.firstElementChild).toBe(meta);
    expect(parsed.querySelector("h1")?.textContent).toBe("12:00");
  });

  it("keeps a policy with a quote in it inside its attribute", () => {
    const framed = framedPage(PAGE, `default-src 'none'"><script>x()</script>`, "light");
    const parsed = new DOMParser().parseFromString(framed, "text/html");
    const meta = parsed.head.querySelector('meta[http-equiv="Content-Security-Policy"]');
    expect(meta?.getAttribute("content")).toBe(`default-src 'none'"><script>x()</script>`);
    expect(parsed.querySelectorAll("script")).toHaveLength(1);
  });

  it("starts the page in the theme of the app", () => {
    for (const theme of ["dark", "light"] as const) {
      const parsed = new DOMParser().parseFromString(framedPage(PAGE, POLICY, theme), "text/html");
      expect(parsed.documentElement.getAttribute("data-theme")).toBe(theme);
      expect(parsed.querySelector('meta[name="color-scheme"]')?.getAttribute("content")).toBe(
        theme,
      );
      // The page's own `<html>` attributes are kept beside it.
      expect(parsed.documentElement.getAttribute("lang")).toBe("en");
    }
  });

  it("tells the page a new theme and keeps its document", () => {
    const { rerender } = render(
      <PageFrame html={PAGE} policy={POLICY} title="Clock" theme="dark" />,
    );
    const before = frame().getAttribute("srcdoc");
    const post = vi.spyOn(frame().contentWindow!, "postMessage");
    rerender(<PageFrame html={PAGE} policy={POLICY} title="Clock" theme="light" />);
    expect(post).toHaveBeenLastCalledWith({ borg: "theme", theme: "light" }, "*");
    // A new document would throw away what the person did in the page.
    expect(frame().getAttribute("srcdoc")).toBe(before);
    // A page that loads late still learns the theme of the moment.
    post.mockClear();
    fireEvent.load(frame());
    expect(post).toHaveBeenCalledWith({ borg: "theme", theme: "light" }, "*");
  });

  it("takes text for the message box from its own page and from nothing else", () => {
    const onDraft = vi.fn();
    render(<PageFrame html={PAGE} policy={POLICY} title="Clock" theme="dark" onDraft={onDraft} />);
    const page = frame().contentWindow;

    // The person is elsewhere (in the message box, say): the page may not
    // add to what they type.
    message(page, { borg: "draft", text: "while the person types" });
    expect(onDraft).not.toHaveBeenCalled();
    // They work in the page.
    frame().focus();
    expect(document.activeElement).toBe(frame());

    message(window, { borg: "draft", text: "from the app itself" });
    message(null, { borg: "draft", text: "from nowhere" });
    message(page, { borg: "theme", text: "another word" });
    message(page, { borg: "draft", text: { toString: () => "not text" } });
    message(page, { borg: "draft", text: "   " });
    message(page, "draft");
    message(page, null);
    expect(onDraft).not.toHaveBeenCalled();

    message(page, { borg: "draft", text: "  What moved the West region?  " });
    expect(onDraft).toHaveBeenCalledWith("What moved the West region?");

    message(page, { borg: "draft", text: "x".repeat(MAX_DRAFT_CHARS + 50) });
    expect(onDraft.mock.calls[1]?.[0]).toHaveLength(MAX_DRAFT_CHARS);

    // They went back to the app: the page is not heard again.
    const box = document.createElement("textarea");
    document.body.append(box);
    box.focus();
    message(page, { borg: "draft", text: "after they left the page" });
    expect(onDraft).toHaveBeenCalledTimes(2);
    box.remove();
  });

  it("says so when the page went to an address and was stopped, and shows it again on request", () => {
    render(<PageFrame html={PAGE} policy={POLICY} title="Clock" theme="dark" />);
    const given = frame().getAttribute("srcdoc");
    // The one load of the document it was given is no cause for alarm.
    fireEvent.load(frame());
    expect(screen.queryByRole("alert")).toBeNull();
    // A second load: the browser emptied the frame after a refused address.
    fireEvent.load(frame());
    expect(screen.getByRole("alert").textContent).toContain("tried to open another address");
    expect(screen.queryByTitle("Clock")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Show the page again" }));
    expect(screen.queryByRole("alert")).toBeNull();
    expect(frame().getAttribute("srcdoc")).toBe(given);
    // The page it shows again is watched like the first.
    fireEvent.load(frame());
    expect(screen.queryByRole("alert")).toBeNull();
    fireEvent.load(frame());
    expect(screen.getByRole("alert")).toBeTruthy();
  });

  it("takes the load of a new document it was given for what it is", () => {
    const { rerender } = render(
      <PageFrame html={PAGE} policy={POLICY} title="Clock" theme="dark" />,
    );
    fireEvent.load(frame());
    rerender(<PageFrame html="<p>next</p>" policy={POLICY} title="Clock" theme="dark" />);
    fireEvent.load(frame());
    expect(screen.queryByRole("alert")).toBeNull();
    expect(frame().getAttribute("srcdoc")).toContain("<p>next</p>");
  });
});

describe("what a page gets from the app", () => {
  /** Runs the bridge as a page would, with stand-ins for its window. */
  function page(body = "") {
    const parent = { postMessage: vi.fn() };
    const root = document.implementation.createHTMLDocument("page");
    root.head.innerHTML = '<meta name="color-scheme" content="dark">';
    root.documentElement.setAttribute("data-theme", "dark");
    root.body.innerHTML = body;
    const win: Record<string, unknown> & { borg?: { send: (text: unknown) => void } } = {
      RTCPeerConnection: function () {},
      webkitRTCPeerConnection: function () {},
      RTCDataChannel: function () {},
    };
    const listeners: Record<string, (event: never) => void> = {};
    /** The events the bridge hears before the page's own handlers. */
    const first: string[] = [];
    const addEventListener = (type: string, fn: (event: never) => void, capture?: boolean) => {
      listeners[type] = fn;
      if (capture === true) first.push(type);
    };
    // Stand-ins, so the test's own forms and elements keep what they have.
    const forms = { prototype: { submit: (): string => "sent" } };
    const elements = {
      prototype: {
        attachShadow(this: Element, init: ShadowRootInit) {
          return Element.prototype.attachShadow.call(this, init);
        },
      },
    };
    new Function(
      "window",
      "parent",
      "document",
      "addEventListener",
      "HTMLFormElement",
      "Element",
      PAGE_BRIDGE,
    )(win, parent, root, addEventListener, forms, elements);
    const hear = (source: unknown, data: unknown) => listeners.message!({ source, data } as never);
    /** A click on the element `selector` names. Returns whether the page stays. */
    const click = (selector: string) => {
      const event = { target: root.querySelector(selector), preventDefault: vi.fn() };
      listeners.click!(event as never);
      return event.preventDefault.mock.calls.length > 0;
    };
    /** A form is sent. Returns whether the page stays. */
    const submit = () => {
      const event = { preventDefault: vi.fn() };
      listeners.submit!(event as never);
      return event.preventDefault.mock.calls.length > 0;
    };
    return { parent, root, win, hear, click, submit, forms, elements, first };
  }

  it("offers text to the app and nothing but text", () => {
    const { parent, win } = page();
    win.borg!.send("Explain this result");
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { borg: "draft", text: "Explain this result" },
      "*",
    );
    win.borg!.send({ toString: () => "y".repeat(MAX_DRAFT_CHARS + 9) });
    const sent = parent.postMessage.mock.calls[1]?.[0] as { text: string };
    expect(typeof sent.text).toBe("string");
    expect(sent.text).toHaveLength(MAX_DRAFT_CHARS);
  });

  it("takes the theme from its parent only", () => {
    const { parent, root, hear } = page();
    const scheme = () => root.querySelector('meta[name="color-scheme"]')?.getAttribute("content");

    hear({}, { borg: "theme", theme: "light" });
    expect(root.documentElement.getAttribute("data-theme")).toBe("dark");

    hear(parent, { borg: "theme", theme: "light" });
    expect(root.documentElement.getAttribute("data-theme")).toBe("light");
    expect(scheme()).toBe("light");

    // A word that is no theme is the light one, never an attribute of its own.
    hear(parent, { borg: "theme", theme: 'dark" onload="x' });
    expect(root.documentElement.getAttribute("data-theme")).toBe("light");
    hear(parent, { borg: "theme", theme: "dark" });
    expect(scheme()).toBe("dark");
    hear(parent, null);
    hear(parent, { borg: "other" });
    expect(root.documentElement.getAttribute("data-theme")).toBe("dark");
  });

  it("keeps a click on a link from taking the page away", () => {
    const { click } = page(`
      <a id="out" href="https://example.com/read"><b id="inner">Read more</b></a>
      <a id="rel" href="other.html">Next</a>
      <a id="top" href="https://example.com/" target="_top">Top</a>
      <a id="save" href="data:text/csv,a" download="rows.csv">Save</a>
      <a id="js" href="  JavaScript:go()">Go</a>
      <a id="bare">no address</a>
      <button id="plain">A button</button>
    `);
    // The click may land on what is inside the link.
    expect(click("#out")).toBe(true);
    expect(click("#inner")).toBe(true);
    expect(click("#rel")).toBe(true);
    expect(click("#top")).toBe(true);
    // A frame that may not save a file would try the address in its place.
    expect(click("#save")).toBe(true);
    // What goes nowhere is left as the page wrote it.
    expect(click("#js")).toBe(false);
    expect(click("#bare")).toBe(false);
    expect(click("#plain")).toBe(false);
  });

  it("sends a form nowhere, by the person or by script", () => {
    const { submit, forms } = page();
    expect(submit()).toBe(true);
    expect(forms.prototype.submit()).toBeUndefined();
  });

  it("hears a click and a form before the page's own handlers can stop them", () => {
    // A handler of the page that stops the event must not keep the bridge
    // from it: the navigation would then go ahead.
    expect(page().first.sort()).toEqual(["click", "submit"]);
  });

  it("gives the page no peer connection, which no policy holds", () => {
    const { win } = page();
    for (const name of ["RTCPeerConnection", "webkitRTCPeerConnection", "RTCDataChannel"]) {
      expect(win[name], name).toBeUndefined();
      // The page cannot put one back under the name.
      expect(() => {
        "use strict";
        win[name] = function () {};
      }, name).toThrow(TypeError);
      expect(Object.getOwnPropertyDescriptor(win, name)?.configurable, name).toBe(false);
    }
  });

  it("takes out a frame the page makes, before it loads", async () => {
    // A frame in the page is a new window this script never ran in, with
    // every object it took away.
    const { root, elements } = page("<main></main>");
    const main = root.querySelector("main")!;
    const added = () => new Promise((resolve) => setTimeout(resolve, 0));

    main.innerHTML = '<p>kept</p><div><iframe srcdoc="<script>x()</script>"></iframe></div>';
    main.append(root.createElement("iframe"), root.createElement("object"));
    main.insertAdjacentHTML("beforeend", "<embed><frame>");
    await added();
    expect(root.querySelectorAll("iframe, frame, object, embed")).toHaveLength(0);
    expect(main.querySelector("p")?.textContent).toBe("kept");

    // A shadow tree is out of sight of the document, so it is watched too.
    const host = root.createElement("div");
    main.append(host);
    const shadow = elements.prototype.attachShadow.call(host, { mode: "closed" });
    shadow.innerHTML = "<span>kept</span><iframe></iframe>";
    await added();
    expect(shadow.querySelector("iframe")).toBeNull();
    expect(shadow.querySelector("span")?.textContent).toBe("kept");
  });

  it("scrolls to a place in the page a link names, in place of loading it", () => {
    const { root, click } = page(`
      <a id="byId" href="#notes">Notes</a>
      <a id="byName" href="#old%20anchor">Old</a>
      <a id="up" href="#">Top</a>
      <a id="missing" href="#nowhere">Nowhere</a>
      <a id="odd" href="#100%">Odd</a>
      <h2 id="notes">Notes</h2>
      <a name="old anchor"></a>
    `);
    const scrolled: string[] = [];
    const watch = (el: Element, name: string) => {
      (el as HTMLElement).scrollIntoView = () => scrolled.push(name);
    };
    watch(root.getElementById("notes")!, "notes");
    watch(root.getElementsByName("old anchor")[0]!, "old anchor");
    watch(root.documentElement, "top");

    for (const link of ["#byId", "#byName", "#up", "#missing", "#odd"]) {
      // None of them is a load: the frame has no address to add a place to.
      expect(click(link), link).toBe(true);
    }
    expect(scrolled).toEqual(["notes", "old anchor", "top"]);
  });
});
