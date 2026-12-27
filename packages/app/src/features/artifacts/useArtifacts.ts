import type { artifacts } from "@borg/client";
import { useMutation, useQuery, type Mutation, type QueryResult } from "../../lib/useDaemon";

export type ArtifactSummary = artifacts.ArtifactSummary;
export type ArtifactVersion = artifacts.ArtifactVersion;
export type ArtifactContent = artifacts.ArtifactContent;

export interface ArtifactDetail {
  summary: ArtifactSummary;
  /** Newest first. */
  versions: ArtifactVersion[];
}

/** Every artifact, newest change first. */
export function useArtifactList(deps: unknown[] = []): QueryResult<ArtifactSummary[]> {
  return useQuery(
    async (borg) => (await borg.artifacts.listArtifacts({ sessionId: "", limit: 200 })).artifacts,
    deps,
  );
}

/**
 * One artifact and its versions. `refresh` is anything that changes when the
 * artifact may have a new version (the version a tool call just saved).
 */
export function useArtifact(id: string, refresh?: unknown): QueryResult<ArtifactDetail> {
  return useQuery(
    async (borg) => {
      const found = await borg.artifacts.getArtifact({ id });
      if (!found.summary) throw new Error("the daemon sent an artifact with no summary");
      return { summary: found.summary, versions: found.versions };
    },
    [id, refresh],
  );
}

/** The content of one version. `0` is the newest. */
export function useArtifactContent(id: string, version: number): QueryResult<ArtifactContent> {
  return useQuery((borg) => borg.artifacts.getArtifactContent({ id, version }), [id, version]);
}

export function useDeleteArtifact(onDone: () => void): Mutation<string, unknown> {
  return useMutation((borg, id: string) => borg.artifacts.deleteArtifact({ id }), {
    onSuccess: onDone,
  });
}
