import { useLocation, useNavigate } from "react-router-dom";
import {
  PageChrome,
  SETTINGS_SCROLL_DESKTOP_PADDING,
  Truncated,
  scrollCol,
  useIsMobile,
} from "@borg/ui";
import { DaemonState } from "../../components/DaemonState";
import { plural } from "../../lib/format";
import { artifactPath } from "./artifactRef";
import { useArtifactList, type ArtifactSummary } from "./useArtifacts";

/** "3 Oct 2026 · 2 versions": when it last changed, and how often it has. */
export function rowSubtitle(artifact: ArtifactSummary): string {
  const day = new Date(artifact.updatedAt * 1000).toLocaleDateString(undefined, {
    day: "numeric",
    month: "short",
    year: "numeric",
  });
  return artifact.version > 1 ? `${day} · ${plural(artifact.version, "version")}` : day;
}

/** Every view Borg has made, newest change first. */
export function ArtifactsPage() {
  const navigate = useNavigate();
  const location = useLocation();
  const isMobile = useIsMobile();
  const list = useArtifactList([location.key]);

  return (
    <PageChrome title="Views" mobileBrandHeader>
      <div className={scrollCol(isMobile, SETTINGS_SCROLL_DESKTOP_PADDING)}>
        <DaemonState query={list} label="your views">
          {(artifacts) => (
            <div className="flex max-w-[720px] flex-col">
              {artifacts.map((artifact) => (
                <button
                  key={artifact.id}
                  type="button"
                  onClick={() => navigate(artifactPath(artifact.id))}
                  className="block w-full cursor-pointer rounded-[9px] border-0 bg-transparent px-3 py-2.5 text-left hover:bg-surface3"
                >
                  <Truncated className="block text-[13.5px] leading-[1.35] text-ink">
                    {artifact.title || "Untitled"}
                  </Truncated>
                  <span className="mt-[3px] block text-[11px] leading-[1.35] text-ink3">
                    {rowSubtitle(artifact)}
                  </span>
                </button>
              ))}
            </div>
          )}
        </DaemonState>
      </div>
    </PageChrome>
  );
}
