import { useState } from "react";
import { Link } from "react-router-dom";
import { CloseIcon } from "@borg/ui";
import { artifactPath, type ArtifactRef } from "./artifactRef";
import { ArtifactView, VersionPicker } from "./ArtifactView";
import { ShareDialog } from "./ShareDialog";
import { useArtifact } from "./useArtifacts";

/**
 * A view, open beside the conversation that made it.
 *
 * A panel and not a page: the person asks for a change in the conversation and
 * sees the view change here. The caller gives it a key of the artifact and its
 * version, so a new version from the agent shows at once, also when an older
 * one was picked.
 */
export function ArtifactPanel({
  artifact,
  onClose,
  onSubmit,
  onDraft,
}: {
  artifact: ArtifactRef;
  onClose: () => void;
  /** Sends a filled form into the conversation. */
  onSubmit?: (message: string) => void;
  /** Puts text a page offers into the message box. */
  onDraft?: (text: string) => void;
}) {
  const detail = useArtifact(artifact.id, artifact.version);
  const [picked, setPicked] = useState(artifact.version);
  const [sharing, setSharing] = useState(false);
  const versions = detail.state === "ready" ? detail.data.versions : [];
  const title = versions.find((v) => v.version === picked)?.title || artifact.title || "Untitled";

  return (
    <aside
      aria-label={title}
      className="flex w-[min(50%,760px)] min-w-[380px] flex-none flex-col border-l border-line2 bg-surface2"
    >
      <div className="flex h-14 flex-none items-center gap-2 border-b border-line2 px-4">
        <h2 className="m-0 min-w-0 flex-1 truncate text-[13.5px] font-medium text-ink">{title}</h2>
        <VersionPicker versions={versions} value={picked} onChange={setPicked} />
        <button
          type="button"
          onClick={() => setSharing(true)}
          className="flex-none cursor-pointer border-0 bg-transparent p-0 text-[12px] text-ink2 underline-offset-2 hover:text-ink hover:underline"
        >
          Share
        </button>
        <Link
          to={artifactPath(artifact.id, picked)}
          className="flex-none text-[12px] text-ink2 underline-offset-2 hover:text-ink hover:underline"
        >
          Full page
        </Link>
        <button
          type="button"
          aria-label="Close view"
          onClick={onClose}
          className="flex h-6 w-6 flex-none cursor-pointer items-center justify-center rounded border-0 bg-transparent text-ink3 hover:text-ink"
        >
          <CloseIcon size={13} />
        </button>
      </div>
      {/* A page is a frame that fills the panel and scrolls in itself. */}
      <div
        className={
          artifact.kind === "page" ? "min-h-0 flex-1" : "min-h-0 flex-1 overflow-y-auto p-4"
        }
      >
        <ArtifactView id={artifact.id} version={picked} onSubmit={onSubmit} onDraft={onDraft} />
      </div>
      {sharing && (
        <ShareDialog
          id={artifact.id}
          kind={artifact.kind}
          title={title}
          version={picked}
          onClose={() => setSharing(false)}
        />
      )}
    </aside>
  );
}
