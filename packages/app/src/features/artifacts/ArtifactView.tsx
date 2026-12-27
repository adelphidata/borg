import { Component, useMemo, type ErrorInfo, type ReactNode } from "react";
import { PageFrame, parseView, useTheme, ViewRenderer } from "@borg/ui";
import { DaemonState } from "../../components/DaemonState";
import { useArtifactContent, type ArtifactContent, type ArtifactVersion } from "./useArtifacts";

/**
 * One version of an artifact, drawn.
 *
 * `version` 0 is the newest. `onSubmit` gets a filled form as a message; leave
 * it out where there is no conversation to send to, and forms cannot be sent.
 * A page fills the height it is given, so give it one.
 */
export function ArtifactView({
  id,
  version,
  onSubmit,
  sendHint,
  onDraft,
}: {
  id: string;
  version: number;
  onSubmit?: (message: string) => void;
  /** Where a form can be sent, said under one that cannot be sent here. */
  sendHint?: string;
  /** Takes text a page offers for the message box. */
  onDraft?: (text: string) => void;
}) {
  const content = useArtifactContent(id, version);
  return (
    <DaemonState query={content} label="this view">
      {(loaded) => (
        // Keyed on the version: another version is another view, so what was
        // filtered, sorted, typed or sent in one does not carry to the next,
        // and one that failed to draw does not hide the next.
        <DrawGuard key={`${loaded.id}@${loaded.version}`}>
          <ArtifactBody
            content={loaded}
            onSubmit={onSubmit}
            sendHint={sendHint}
            onDraft={onDraft}
          />
        </DrawGuard>
      )}
    </DaemonState>
  );
}

/** What stands in for a view this app cannot draw. The way out is a newer app. */
function CannotShow() {
  return (
    <div role="alert" className="text-[13px] leading-[1.5] text-ink2">
      This app cannot show this yet. Update Borg to open it.
    </div>
  );
}

/**
 * Keeps a view that fails to draw from taking the page with it.
 *
 * The daemon checks every view it saves, but a newer daemon may save a shape
 * this app does not know. That costs the view, never the conversation
 * beside it.
 */
class DrawGuard extends Component<{ children: ReactNode }, { failed: boolean }> {
  state = { failed: false };

  static getDerivedStateFromError(): { failed: boolean } {
    return { failed: true };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error("view failed to draw", error, info.componentStack);
  }

  render() {
    return this.state.failed ? <CannotShow /> : this.props.children;
  }
}

function ArtifactBody({
  content,
  onSubmit,
  sendHint,
  onDraft,
}: {
  content: ArtifactContent;
  onSubmit?: (message: string) => void;
  sendHint?: string;
  onDraft?: (text: string) => void;
}) {
  const spec = useMemo(
    () => (content.kind === "view" ? parseView(content.content) : null),
    [content],
  );
  if (content.kind === "page") return <PageBody content={content} onDraft={onDraft} />;
  // A kind or a shape from a newer daemon.
  if (!spec) return <CannotShow />;
  return <ViewRenderer spec={spec} onSubmit={onSubmit} sendHint={sendHint} />;
}

function PageBody({
  content,
  onDraft,
}: {
  content: ArtifactContent;
  onDraft?: (text: string) => void;
}) {
  const { theme } = useTheme();
  // The policy is what keeps a page off the network. A page that comes with
  // none is not shown.
  if (content.policy.trim() === "") return <CannotShow />;
  return (
    <PageFrame
      html={content.content}
      policy={content.policy}
      title={content.title || "Page"}
      theme={theme}
      onDraft={onDraft}
    />
  );
}

/** Picks one of an artifact's versions. Nothing to pick from one. */
export function VersionPicker({
  versions,
  value,
  onChange,
}: {
  /** Newest first. */
  versions: ArtifactVersion[];
  value: number;
  onChange: (version: number) => void;
}) {
  if (versions.length < 2) return null;
  return (
    <select
      aria-label="Version"
      value={value}
      onChange={(e) => onChange(Number(e.target.value))}
      className="h-7 flex-none rounded-[7px] border border-field bg-surface px-1.5 text-[12px] text-ink outline-none focus:border-focus"
    >
      {versions.map((v) => (
        <option key={v.version} value={v.version}>
          Version {v.version}
        </option>
      ))}
    </select>
  );
}
