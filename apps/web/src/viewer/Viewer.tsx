import { Component, useEffect, useMemo, useState, type ReactNode } from "react";
import { PageFrame, parseView, ViewRenderer, type PageTheme, type ViewSpec } from "@borg/ui";

/** The element of the file that holds the artifact as JSON. */
export const DATA_ELEMENT = "borg-artifact";

/** One version of an artifact, as the file carries it. */
export interface Carried {
  kind: string;
  title: string;
  /** A view as JSON, or a page's HTML. */
  content: string;
  /** For a page: the policy its frame is held to. */
  policy: string;
  /**
   * For a view behind a link made for it: the ticket the file sends back
   * when its reader asks for another layout. A saved file has none.
   */
  ticket?: string;
}

/** What the file carries, or `null` when it carries nothing that reads. */
export function readCarried(doc: Document): Carried | null {
  const text = doc.getElementById(DATA_ELEMENT)?.textContent;
  if (!text) return null;
  let data: unknown;
  try {
    data = JSON.parse(text);
  } catch {
    return null;
  }
  if (typeof data !== "object" || data === null) return null;
  const { kind, title, content, policy, requests } = data as Record<string, unknown>;
  if (typeof kind !== "string" || typeof content !== "string") return null;
  const ticket =
    typeof requests === "object" && requests !== null
      ? (requests as Record<string, unknown>).ticket
      : undefined;
  return {
    kind,
    content,
    title: typeof title === "string" ? title : "",
    policy: typeof policy === "string" ? policy : "",
    ...(typeof ticket === "string" && ticket !== "" ? { ticket } : {}),
  };
}

/** The longest request (`MAX_REQUEST_CHARS` in the daemon). */
const MAX_REQUEST = 200;
const NOT_NOW = "This cannot be planned right now. Try again later.";

/**
 * Where a file opened at `href` asks for another layout: the link it came
 * from, and `/plan`. `null` for a file that came from no link (a copy saved
 * to disk), which has nobody to ask.
 */
export function planAddress(href: string): string | null {
  let url: URL;
  try {
    url = new URL(href);
  } catch {
    return null;
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") return null;
  return `${url.origin}${url.pathname.replace(/\/+$/, "")}/plan`;
}

/** The widgets and filters of a layout, when `data` holds one that reads. */
function layoutOf(data: unknown): Pick<ViewSpec, "widgets" | "filters"> | null {
  if (typeof data !== "object" || data === null) return null;
  const { widgets, filters } = data as Record<string, unknown>;
  const reads =
    Array.isArray(widgets) &&
    widgets.every(
      (w) =>
        typeof w === "object" && w !== null && typeof (w as { type?: unknown }).type === "string",
    );
  if (!reads) return null;
  return { widgets, filters: Array.isArray(filters) ? filters : [] } as Pick<
    ViewSpec,
    "widgets" | "filters"
  >;
}

/**
 * A line for the reader of a shared view to say what they want to see. The
 * daemon answers with another layout of the data the file already holds; it
 * is shown in place of the first one and kept nowhere.
 */
function RequestBox({
  address,
  ticket,
  changed,
  onLayout,
}: {
  address: string;
  ticket: string;
  /** Whether a layout that was asked for is on screen. */
  changed: boolean;
  onLayout: (layout: Pick<ViewSpec, "widgets" | "filters"> | null) => void;
}) {
  const [text, setText] = useState("");
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState("");

  const ask = async () => {
    const request = text.trim();
    if (request === "" || pending) return;
    setPending(true);
    setFailure("");
    try {
      const answer = await fetch(address, {
        method: "POST",
        // Plain text: the browser then asks nothing first.
        body: JSON.stringify({ request, ticket }),
        credentials: "omit",
        cache: "no-store",
        referrerPolicy: "no-referrer",
      });
      const data: unknown = await answer.json().catch(() => null);
      const layout = answer.ok ? layoutOf(data) : null;
      if (layout) {
        onLayout(layout);
      } else {
        const said = (data as { error?: unknown } | null)?.error;
        setFailure(typeof said === "string" && said !== "" ? said : NOT_NOW);
      }
    } catch {
      setFailure(NOT_NOW);
    } finally {
      setPending(false);
    }
  };

  return (
    <div className="mb-4 flex flex-col gap-2">
      <div className="flex flex-wrap items-center gap-2">
        <input
          type="text"
          aria-label="What do you want to see?"
          placeholder="What do you want to see?"
          value={text}
          maxLength={MAX_REQUEST}
          readOnly={pending}
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") void ask();
          }}
          className="h-9 min-w-0 flex-1 rounded-[8px] border border-field bg-surface px-3 text-[13px] text-ink outline-none focus:border-focus"
        />
        <button
          type="button"
          disabled={pending || text.trim() === ""}
          onClick={() => void ask()}
          className="h-9 flex-none cursor-pointer rounded-[8px] border-0 bg-neon px-4 text-[13px] font-medium text-on-neon disabled:cursor-default disabled:opacity-50"
        >
          Show
        </button>
        {changed && (
          <button
            type="button"
            disabled={pending}
            onClick={() => {
              setFailure("");
              onLayout(null);
            }}
            className="h-9 flex-none cursor-pointer rounded-[8px] border border-field bg-surface px-3 text-[13px] font-medium text-ink hover:border-focus disabled:cursor-default disabled:opacity-50"
          >
            First layout
          </button>
        )}
      </div>
      {failure && (
        <p role="alert" className="m-0 text-[12.5px] leading-[1.5] text-alert">
          {failure}
        </p>
      )}
    </div>
  );
}

const DARK = "(prefers-color-scheme: dark)";

/** The theme of the reader's system, kept on `<html>` for the style sheet. */
export function useSystemTheme(): PageTheme {
  const [dark, setDark] = useState(() => window.matchMedia(DARK).matches);
  useEffect(() => {
    const query = window.matchMedia(DARK);
    const onChange = () => setDark(query.matches);
    query.addEventListener("change", onChange);
    return () => query.removeEventListener("change", onChange);
  }, []);
  const theme: PageTheme = dark ? "dark" : "light";
  useEffect(() => {
    document.documentElement.dataset.theme = theme;
  }, [theme]);
  return theme;
}

function CannotShow() {
  return (
    <p role="alert" className="m-0 p-6 text-[13px] leading-[1.5] text-ink2">
      This cannot be shown here.
    </p>
  );
}

/** A view that fails to draw costs its own place, not a blank file. */
class DrawGuard extends Component<{ children: ReactNode }, { failed: boolean }> {
  state = { failed: false };

  static getDerivedStateFromError(): { failed: boolean } {
    return { failed: true };
  }

  render() {
    return this.state.failed ? <CannotShow /> : this.props.children;
  }
}

/**
 * An artifact outside the apps: behind a share link, or in an exported file.
 *
 * There is no conversation here, so a form is shown and cannot be sent, and
 * a page has nobody to offer text to.
 */
export function Viewer({
  carried,
  href = window.location.href,
}: {
  carried: Carried | null;
  /** The address the file was opened at. */
  href?: string;
}) {
  const theme = useSystemTheme();
  const first = useMemo(
    () => (carried?.kind === "view" ? parseView(carried.content) : null),
    [carried],
  );
  // A layout the reader asked for: the same data, drawn another way.
  const [asked, setAsked] = useState<Pick<ViewSpec, "widgets" | "filters"> | null>(null);
  const spec = useMemo(() => (first && asked ? { ...first, ...asked } : first), [first, asked]);
  const address = carried?.ticket ? planAddress(href) : null;
  if (carried?.kind === "page" && carried.policy.trim() !== "") {
    return (
      <div className="flex h-dvh flex-col bg-canvas text-ink">
        <Title text={carried.title} />
        <div className="min-h-0 flex-1 bg-surface">
          <PageFrame
            html={carried.content}
            policy={carried.policy}
            title={carried.title || "Page"}
            theme={theme}
          />
        </div>
      </div>
    );
  }
  if (!spec) return <CannotShow />;
  return (
    <div className="min-h-dvh bg-canvas text-ink">
      <Title text={carried?.title ?? ""} />
      <main className="mx-auto max-w-[1100px] px-4 pb-10">
        {address && carried?.ticket && (
          <RequestBox
            address={address}
            ticket={carried.ticket}
            changed={asked !== null}
            onLayout={setAsked}
          />
        )}
        {/* A layout that fails to draw goes with the next one, not with the page. */}
        <DrawGuard key={asked === null ? "first" : JSON.stringify(asked.widgets)}>
          <ViewRenderer spec={spec} />
        </DrawGuard>
      </main>
    </div>
  );
}

function Title({ text }: { text: string }) {
  if (text.trim() === "") return null;
  return (
    <header className="mx-auto w-full max-w-[1100px] flex-none px-4 py-4">
      <h1 className="m-0 text-[17px] font-semibold leading-[1.3] text-ink">{text}</h1>
    </header>
  );
}
