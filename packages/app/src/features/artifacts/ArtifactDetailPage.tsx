import { useState } from "react";
import { useNavigate, useParams, useSearchParams } from "react-router-dom";
import {
  BackLink,
  Menu,
  MoreIcon,
  PageChrome,
  ShareIcon,
  TrashIcon,
  scrollCol,
  useIsMobile,
} from "@borg/ui";
import { showNotice } from "../../lib/notice";
import { useMenuEscape } from "../sessions/SessionRowMenu";
import { ArtifactView, VersionPicker } from "./ArtifactView";
import { ShareDialog } from "./ShareDialog";
import { useArtifact, useDeleteArtifact } from "./useArtifacts";

/**
 * A view on a page of its own: from the list, from a card on a phone, or from
 * "Full page" in the panel. `?v=` picks a version; without it the newest.
 *
 * There is no conversation around it here, so a form is shown and cannot be
 * sent. The conversation it came from is one link away.
 */
export function ArtifactDetailPage() {
  const { id = "" } = useParams();
  const [params, setParams] = useSearchParams();
  const navigate = useNavigate();
  const isMobile = useIsMobile();
  const detail = useArtifact(id);
  const [menuOpen, setMenuOpen] = useState(false);
  const [sharing, setSharing] = useState(false);
  useMenuEscape(menuOpen, () => setMenuOpen(false));
  const remove = useDeleteArtifact(() => {
    showNotice("Deleted the view");
    navigate("/views");
  });

  const summary = detail.state === "ready" ? detail.data.summary : undefined;
  const versions = detail.state === "ready" ? detail.data.versions : [];
  const asked = Number(params.get("v") ?? "0");
  const version = versions.some((v) => v.version === asked) ? asked : (summary?.version ?? 0);
  const title = versions.find((v) => v.version === version)?.title || summary?.title || "View";

  const actions = summary ? (
    <div className="relative flex items-center gap-2">
      <VersionPicker
        versions={versions}
        value={version}
        onChange={(v) => setParams({ v: String(v) }, { replace: true })}
      />
      <button
        type="button"
        aria-label="View actions"
        aria-expanded={menuOpen}
        onPointerDown={(e) => e.stopPropagation()}
        onClick={() => setMenuOpen((v) => !v)}
        className="flex h-7 w-7 cursor-pointer items-center justify-center rounded border-0 bg-transparent text-ink3 hover:text-ink"
      >
        <MoreIcon size={15} />
      </button>
      <Menu
        open={menuOpen}
        onClose={() => setMenuOpen(false)}
        label="View actions"
        actions={[
          {
            id: "share",
            label: "Share",
            icon: <ShareIcon size={13} />,
            onSelect: () => setSharing(true),
          },
          {
            id: "delete",
            label: "Delete",
            icon: <TrashIcon size={13} />,
            onSelect: () => void remove.run(summary.id),
          },
        ]}
      />
    </div>
  ) : undefined;

  // A page is a frame that takes the height left under the links and scrolls
  // in itself; a view is as tall as its widgets and the column scrolls.
  const isPage = summary?.kind === "page";
  const edge = isMobile ? "px-[22px] pt-4" : "px-[38px] pt-[26px]";

  return (
    <PageChrome title={title} headerActions={actions}>
      {sharing && summary && (
        <ShareDialog
          id={summary.id}
          kind={summary.kind}
          title={title}
          version={version}
          onClose={() => setSharing(false)}
        />
      )}
      <div
        className={
          isPage
            ? "flex min-h-0 flex-1 flex-col"
            : scrollCol(isMobile, "px-[38px] pt-[26px] pb-[38px]")
        }
      >
        <div className={`mb-4 flex flex-none items-center gap-4 ${isPage ? edge : ""}`}>
          <BackLink to="/views" label="Views" />
          {summary && summary.sessionId !== "" && (
            <BackLink to={`/c/${summary.sessionId}`} label="Conversation" />
          )}
          {/* The header carries these on a desktop; a phone has no header. */}
          {isMobile && <div className="ml-auto">{actions}</div>}
        </div>
        {remove.error && (
          <div
            role="alert"
            className={`mb-4 flex-none rounded-[10px] border border-alert bg-alert-soft px-4 py-3 text-[12.5px] leading-[1.45] text-ink2 ${isPage ? "mx-[22px]" : ""}`}
          >
            {remove.error.message}
          </div>
        )}
        {/* Which version to draw is known only with the list of versions. A
            draw before that would show the newest, then change to the one the
            link names. A view that is gone still gets its own report. */}
        {detail.state !== "loading" && (
          <div className={isPage ? "min-h-0 flex-1 border-t border-line2" : undefined}>
            <ArtifactView
              id={id}
              version={version}
              sendHint={
                summary && summary.sessionId !== ""
                  ? "To fill this in, open it from the conversation."
                  : undefined
              }
            />
          </div>
        )}
      </div>
    </PageChrome>
  );
}
