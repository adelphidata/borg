import { useCallback, useEffect, useRef, useState } from "react";
import type { BorgClient } from "@borg/client";
import { asBorgError, useBorg } from "../../lib/useDaemon";

/** One recorded model call: what it was and what it cost, never its content. */
export interface ApiCallView {
  id: number;
  /** When the call finished, epoch ms. */
  atMs: number;
  provider: string;
  model: string;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  /** Undefined when the model has no price: unknown, not free. */
  costUsd: number | undefined;
  /** Undefined for calls recorded before durations were. */
  durationMs: number | undefined;
  conversation: { id: string; title: string } | undefined;
  /** The provider's request id, the one its support asks for. */
  requestId: string;
  /** The provider's id for the answer itself (`msg_…`, `chatcmpl-…`). */
  responseId: string;
}

export const PAGE_SIZE = 50;
/** Typing pauses this long before the daemon is asked. */
export const SEARCH_DEBOUNCE_MS = 250;

type ApiCallsResponse = Awaited<ReturnType<BorgClient["admin"]["listApiCalls"]>>;

function toView(call: ApiCallsResponse["calls"][number]): ApiCallView {
  return {
    id: call.id,
    atMs: call.timestampUnix * 1000,
    provider: call.provider,
    model: call.model,
    inputTokens: call.promptTokens,
    outputTokens: call.completionTokens,
    cacheReadTokens: call.cachedInputTokens,
    cacheWriteTokens: call.cacheCreationTokens,
    costUsd: call.costPresent ? call.costUsd : undefined,
    durationMs: call.durationPresent ? call.durationMs : undefined,
    conversation: call.sessionId ? { id: call.sessionId, title: call.sessionTitle } : undefined,
    requestId: call.requestId,
    responseId: call.responseId,
  };
}

export interface ApiCalls {
  search: string;
  setSearch: (search: string) => void;
  /** `loading` only until the first page of a new search lands. */
  state: "idle" | "loading" | "ready" | "error";
  calls: ApiCallView[];
  error: string | undefined;
  hasMore: boolean;
  loadingMore: boolean;
  loadMore: () => void;
}

/**
 * The recorded model calls, newest first, searched on the daemon.
 *
 * Nothing is fetched until `enabled`, so a collapsed list costs no call. A new
 * search replaces the list; an answer to an older search that lands late is
 * dropped rather than shown under the new one.
 */
export function useApiCalls(enabled: boolean, deps: unknown[] = []): ApiCalls {
  const borg = useBorg();
  const [search, setSearch] = useState("");
  const [state, setState] = useState<ApiCalls["state"]>("idle");
  const [calls, setCalls] = useState<ApiCallView[]>([]);
  const [error, setError] = useState<string>();
  const [hasMore, setHasMore] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  // Bumped by every new search; a reply carries the number it was asked under.
  const generation = useRef(0);
  // The search the list on screen answers; older pages continue it, never
  // a newer search still waiting for its first page.
  const loaded = useRef("");
  const query = search.trim();

  useEffect(() => {
    if (!enabled) return;
    const asked = ++generation.current;
    setHasMore(false);
    setState((prev) => (prev === "ready" ? prev : "loading"));
    const timer = setTimeout(
      () => {
        borg.admin.listApiCalls({ query, beforeId: 0, limit: PAGE_SIZE }).then(
          (page) => {
            if (asked !== generation.current) return;
            loaded.current = query;
            setCalls(page.calls.map(toView));
            setHasMore(page.hasMore);
            setError(undefined);
            setState("ready");
          },
          (e: unknown) => {
            if (asked !== generation.current) return;
            setCalls([]);
            setHasMore(false);
            setError(asBorgError(e).message);
            setState("error");
          },
        );
      },
      query === "" ? 0 : SEARCH_DEBOUNCE_MS,
    );
    return () => clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- `deps` is the caller's refetch key
  }, [borg, enabled, query, ...deps]);

  const loadMore = useCallback(() => {
    const last = calls.at(-1);
    if (!last || loadingMore) return;
    const asked = generation.current;
    setLoadingMore(true);
    borg.admin
      .listApiCalls({ query: loaded.current, beforeId: last.id, limit: PAGE_SIZE })
      .then(
        (page) => {
          if (asked !== generation.current) return;
          setCalls((prev) => [...prev, ...page.calls.map(toView)]);
          setHasMore(page.hasMore);
          setError(undefined);
        },
        (e: unknown) => {
          if (asked === generation.current) setError(asBorgError(e).message);
        },
      )
      .finally(() => setLoadingMore(false));
  }, [borg, calls, loadingMore]);

  return { search, setSearch, state, calls, error, hasMore, loadingMore, loadMore };
}
