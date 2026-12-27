import { createContext, useContext } from "react";
import type { ArtifactRef } from "./artifactRef";

/**
 * How a card in the transcript opens its artifact.
 *
 * The conversation decides where: the panel beside it when there is room, the
 * artifact's own page on a phone. A card drawn with no conversation around it
 * (a test, a preview) has nothing to open and is plain.
 */
export const OpenArtifactContext = createContext<((ref: ArtifactRef) => void) | undefined>(
  undefined,
);

export function useOpenArtifact(): ((ref: ArtifactRef) => void) | undefined {
  return useContext(OpenArtifactContext);
}
