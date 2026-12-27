import type { artifacts } from "@borg/client";
import { showNotice } from "../../lib/notice";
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

export type ShareReach = artifacts.ShareReach;
export type ShareFinding = artifacts.ShareFinding;
export type Share = artifacts.Share;

/** Whether links can be made here, where they start and who can reach that. */
export function useShareReach(): QueryResult<ShareReach> {
  return useQuery((borg) => borg.artifacts.getShareReach({}), []);
}

/** What to look at before one version is shared. `0` is the newest. */
export function useShareChecks(id: string, version: number): QueryResult<ShareFinding[]> {
  return useQuery(
    async (borg) => (await borg.artifacts.checkShare({ id, version })).findings,
    [id, version],
  );
}

/** The links of one artifact that still open, the newest first. */
export function useShares(id: string): QueryResult<Share[]> {
  return useQuery(
    async (borg) => (await borg.artifacts.listShares({ id })).shares.filter((s) => s.live),
    [id],
  );
}

export interface NewShare {
  artifactId: string;
  /** The version to show and keep showing. `0` follows the newest. */
  version: number;
  /** `0`: until it is taken back. */
  expiresInDays: number;
  /** What whoever opens the link must type first. Empty: nothing. */
  password: string;
  /** Whether whoever opens the link may ask for another layout. */
  allowRequests: boolean;
}

/** A link as it was made: its address is given this once. */
export interface MadeShare {
  id: string;
  url: string;
  /** The password the link was made with, as it was sent. Empty: it has none. */
  password: string;
  /** A password was asked for and the daemon did not set one. */
  passwordNotSet: boolean;
}

export function useCreateShare(onDone: () => void): Mutation<NewShare, MadeShare> {
  return useMutation(
    async (borg, vars: NewShare) => {
      const made = await borg.artifacts.createShare(vars);
      // The daemon says whether the link asks for a password: a daemon older
      // than the app knows no such field and makes a link with none.
      const set = made.share?.hasPassword === true;
      return {
        id: made.share?.id ?? "",
        url: made.url,
        password: set ? vars.password : "",
        passwordNotSet: vars.password !== "" && !set,
      };
    },
    { onSuccess: onDone },
  );
}

/** Takes a link back. `onDone` is told which. */
export function useRevokeShare(onDone: (id: string) => void): Mutation<string, unknown> {
  return useMutation((borg, id: string) => borg.artifacts.revokeShare({ id }), {
    onSuccess: (_, id) => onDone(id),
  });
}

/** Saves one version as a file that opens with no Borg. */
export function useExportArtifact(): Mutation<{ id: string; version: number }, string> {
  return useMutation(
    async (borg, vars: { id: string; version: number }) => {
      const file = await borg.artifacts.exportArtifact(vars);
      const url = URL.createObjectURL(new Blob([file.html], { type: "text/html" }));
      const link = document.createElement("a");
      link.href = url;
      link.download = file.fileName || "view.html";
      link.click();
      // `click()` only schedules the download; the address must outlive it.
      setTimeout(() => URL.revokeObjectURL(url), 30_000);
      return link.download;
    },
    { onSuccess: (name) => showNotice(`Saved ${name}`) },
  );
}
