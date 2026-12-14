import { createContext, useCallback, useContext, useMemo, useState, type ReactNode } from "react";
import { AgentImageSource } from "@borg/ui";
import { useMutation, useQuery } from "./useDaemon";

/**
 * What the file picker offers. The daemon decides by the bytes, not by this
 * or the file's name; the list only keeps the picker honest.
 */
export const ACCEPTED_IMAGE_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/** The daemon's upload cap, checked here first so a huge file is not sent for nothing. */
export const MAX_IMAGE_BYTES = 2 * 1024 * 1024;

/**
 * Why a picked file will not do, in the daemon's own words, or undefined to
 * send it. A quick look at what the browser says about the file; the daemon
 * checks the bytes either way.
 */
export function precheckImage(file: Blob): string | undefined {
  if (!ACCEPTED_IMAGE_TYPES.includes(file.type)) {
    return "That file isn't a PNG, JPEG, GIF or WebP image.";
  }
  if (file.size > MAX_IMAGE_BYTES) return "That image is over 2 MB. Pick a smaller one.";
  return undefined;
}

/**
 * The stored PNG as a URL an `<img>` can show, or undefined when there is none.
 *
 * A data URL with the type spelled out: the daemon only ever stores a PNG it
 * drew itself, and an `<img>` never runs what it shows.
 */
export function pngDataUrl(png: Uint8Array): string | undefined {
  if (png.length === 0) return undefined;
  let binary = "";
  // Chunked: spreading a megabyte into one call overflows the argument limit.
  for (let i = 0; i < png.length; i += 0x8000) {
    binary += String.fromCharCode(...png.subarray(i, i + 0x8000));
  }
  return `data:image/png;base64,${btoa(binary)}`;
}

interface AgentImageContextValue {
  /** The chosen picture as a URL, or undefined while the Borg head shows. */
  src: string | undefined;
  /** Sends a picked file; true once it is the picture. */
  upload: (file: Blob) => Promise<boolean>;
  /** Goes back to the Borg head. */
  reset: () => Promise<boolean>;
  pending: boolean;
  /** Why the last upload or reset failed, in words to show. */
  error: string | undefined;
  /** Forgets `error`, for a page that should not open on an old failure. */
  resetError: () => void;
}

const AgentImageContext = createContext<AgentImageContextValue | null>(null);

/**
 * Loads the agent's picture once and hands it to every `BorgHead` below.
 *
 * A daemon that cannot answer (an older one without the call, a dropped
 * connection) leaves the Borg head up: it is decoration, and the head is
 * the right picture for "nothing chosen" as much as for "not known".
 */
export function AgentImageProvider({ children }: { children: ReactNode }) {
  const image = useQuery(async (borg) => pngDataUrl((await borg.admin.getAgentImage({})).png));
  const [refused, setRefused] = useState<string>();

  const write = useMutation(
    (borg, file: Uint8Array | null) =>
      file === null ? borg.admin.clearAgentImage({}) : borg.admin.setAgentImage({ data: file }),
    { onSuccess: () => image.refetch() },
  );
  const { run, reset: resetWrite } = write;

  const upload = useCallback(
    async (file: Blob) => {
      const why = precheckImage(file);
      setRefused(why);
      if (why) return false;
      const bytes = new Uint8Array(await file.arrayBuffer());
      return (await run(bytes)) !== undefined;
    },
    [run],
  );
  const reset = useCallback(async () => {
    setRefused(undefined);
    return (await run(null)) !== undefined;
  }, [run]);

  const resetError = useCallback(() => {
    setRefused(undefined);
    resetWrite();
  }, [resetWrite]);

  const src = image.state === "ready" ? image.data : undefined;
  const value = useMemo(
    () => ({
      src,
      upload,
      reset,
      pending: write.pending,
      error: refused ?? write.error?.message,
      resetError,
    }),
    [src, upload, reset, write.pending, refused, write.error, resetError],
  );

  return (
    <AgentImageContext.Provider value={value}>
      <AgentImageSource src={src}>{children}</AgentImageSource>
    </AgentImageContext.Provider>
  );
}

export function useAgentImage(): AgentImageContextValue {
  const ctx = useContext(AgentImageContext);
  if (!ctx) throw new Error("useAgentImage must be used within AgentImageProvider");
  return ctx;
}
