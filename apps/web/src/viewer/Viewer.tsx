import { Component, useEffect, useMemo, useState, type ReactNode } from "react";
import { PageFrame, parseView, ViewRenderer, type PageTheme } from "@borg/ui";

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
  const { kind, title, content, policy } = data as Record<string, unknown>;
  if (typeof kind !== "string" || typeof content !== "string") return null;
  return {
    kind,
    content,
    title: typeof title === "string" ? title : "",
    policy: typeof policy === "string" ? policy : "",
  };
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
export function Viewer({ carried }: { carried: Carried | null }) {
  const theme = useSystemTheme();
  const spec = useMemo(
    () => (carried?.kind === "view" ? parseView(carried.content) : null),
    [carried],
  );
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
        <DrawGuard>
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
