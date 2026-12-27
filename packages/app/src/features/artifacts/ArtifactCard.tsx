import { ViewsIcon } from "@borg/ui";
import type { ArtifactRef } from "./artifactRef";
import { useOpenArtifact } from "./openArtifact";

/** What each kind is called on a card. A kind this app does not know is a view. */
const KIND_LABEL: Record<string, string> = { view: "View", page: "Page" };

/** The line under a card's title: what it is, and which version when not the first. */
export function cardSubtitle(artifact: ArtifactRef): string {
  const kind = KIND_LABEL[artifact.kind] ?? "View";
  return artifact.version > 1 ? `${kind} · version ${artifact.version}` : kind;
}

/**
 * A saved view in the transcript, in place of the tool call that made it.
 *
 * The tool row would say "used artifact" and hide the one thing the turn
 * produced. The card names it and opens it.
 */
export function ArtifactCard({ artifact }: { artifact: ArtifactRef }) {
  const open = useOpenArtifact();
  const body = (
    <>
      <span className="flex h-9 w-9 flex-none items-center justify-center rounded-[9px] bg-surface3 text-ink2">
        <ViewsIcon size={17} />
      </span>
      <span className="block min-w-0 flex-1">
        <span className="block truncate text-[13.5px] leading-[1.35] font-medium text-ink">
          {artifact.title || "Untitled"}
        </span>
        <span className="mt-[2px] block text-[11.5px] leading-[1.35] text-ink3">
          {cardSubtitle(artifact)}
        </span>
      </span>
    </>
  );
  const frame =
    "flex w-full max-w-[420px] items-center gap-3 rounded-[12px] border border-line bg-surface2 px-3.5 py-3 text-left";
  if (!open) return <div className={frame}>{body}</div>;
  return (
    <button
      type="button"
      onClick={() => open(artifact)}
      className={`${frame} cursor-pointer hover:border-field`}
    >
      {body}
    </button>
  );
}
