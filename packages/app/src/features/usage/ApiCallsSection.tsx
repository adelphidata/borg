import { useState } from "react";
import { Link } from "react-router-dom";
import {
  ChevronDownIcon,
  ChevronIcon,
  SECTION_LABEL_TEXT,
  STORAGE_KEYS,
  SearchIcon,
  useIsMobile,
} from "@borg/ui";
import {
  formatClock,
  formatCost,
  formatElapsed,
  formatTimestamp,
  formatTokens,
} from "../../lib/format";
import { useApiCalls, type ApiCallView } from "./useApiCalls";

const EXACT = new Intl.NumberFormat();

function readOpen(): boolean {
  try {
    return globalThis.sessionStorage?.getItem(STORAGE_KEYS.usageCalls) === "open";
  } catch {
    return false;
  }
}

function writeOpen(open: boolean) {
  try {
    globalThis.sessionStorage?.setItem(STORAGE_KEYS.usageCalls, open ? "open" : "closed");
  } catch {
    // Storage refused (private mode): the fold simply resets on reload.
  }
}

/**
 * Every model call Borg made, one row each: when, which model, tokens, time and
 * cost. Folded away by default — the month's totals answer the common question,
 * and the per-call list is for whoever is chasing a bill or a provider ticket.
 */
export function ApiCallsSection({ refreshKey }: { refreshKey?: unknown }) {
  const [open, setOpen] = useState(readOpen);
  const list = useApiCalls(open, [refreshKey]);
  const searching = list.search.trim() !== "";
  const toggle = () => {
    writeOpen(!open);
    setOpen(!open);
  };

  return (
    <section className="mt-9">
      <button
        type="button"
        aria-expanded={open}
        onClick={toggle}
        className={`${SECTION_LABEL_TEXT} flex min-h-6 cursor-pointer items-center gap-1.5 border-0 bg-transparent p-0 hover:text-ink2`}
      >
        {open ? <ChevronDownIcon size={12} /> : <ChevronIcon size={12} />}
        API calls
      </button>

      {open && (
        <div className="mt-3.5">
          <div className="mb-3 flex items-center gap-2 rounded-[10px] border border-field bg-surface2 px-3 py-2 focus-within:border-focus">
            <SearchIcon size={14} />
            <input
              type="search"
              className="min-w-0 flex-1 border-0 bg-transparent text-[13px] text-ink outline-none select-text placeholder:text-ink3"
              placeholder="Search by model, provider, conversation or request ID"
              aria-label="Search API calls"
              value={list.search}
              onChange={(e) => list.setSearch(e.target.value)}
            />
          </div>

          {list.error && (
            <div role="alert" className="mb-3 text-[11.5px] leading-[1.4] text-alert">
              Could not load API calls. {list.error}
            </div>
          )}

          {list.state === "ready" && list.calls.length === 0 && searching && (
            <div className="py-6 text-center text-[13px] text-ink3">
              Nothing matches “{list.search.trim()}”.
            </div>
          )}

          {list.calls.length > 0 && (
            <ul
              aria-label="API calls"
              className="m-0 list-none rounded-[10px] border border-line2 p-0"
            >
              {list.calls.map((call) => (
                <CallRow key={call.id} call={call} />
              ))}
            </ul>
          )}

          {list.hasMore && (
            <button
              type="button"
              disabled={list.loadingMore}
              onClick={list.loadMore}
              className="mt-3 cursor-pointer rounded-lg border border-line2 bg-transparent px-3 py-1.5 text-[12px] text-ink2 hover:text-ink disabled:cursor-default disabled:opacity-60"
            >
              {list.loadingMore ? "Loading…" : "Show older calls"}
            </button>
          )}
        </div>
      )}
    </section>
  );
}

function CallRow({ call }: { call: ApiCallView }) {
  const [expanded, setExpanded] = useState(false);
  const isMobile = useIsMobile();
  const cost = call.costUsd === undefined ? "—" : formatCost(call.costUsd);
  const tokens = `${formatTokens(call.inputTokens)} in · ${formatTokens(call.outputTokens)} out`;

  return (
    <li className="border-b border-line2 last:border-b-0">
      <button
        type="button"
        aria-expanded={expanded}
        onClick={() => setExpanded(!expanded)}
        title={formatTimestamp(call.atMs)}
        className="flex w-full cursor-pointer items-center gap-3 border-0 bg-transparent px-3.5 py-2.5 text-left hover:bg-surface2"
      >
        {expanded ? <ChevronDownIcon size={11} /> : <ChevronIcon size={11} />}
        <span className="w-[120px] flex-none text-[12px] text-ink3 tabular-nums">
          {formatClock(call.atMs)}
        </span>
        <span className="min-w-0 flex-1">
          <span className="block truncate text-[13px] text-ink">
            {call.model || "Unknown model"}
          </span>
          <span className="block truncate text-[11.5px] text-ink3">
            {call.provider || "Unknown provider"}
            {isMobile && ` · ${tokens}`}
          </span>
        </span>
        {!isMobile && (
          <span className="w-[130px] flex-none text-right text-[12px] text-ink2 tabular-nums">
            {tokens}
          </span>
        )}
        {!isMobile && (
          <span className="w-[56px] flex-none text-right text-[12px] text-ink3 tabular-nums">
            {call.durationMs === undefined ? "" : formatElapsed(call.durationMs)}
          </span>
        )}
        <span className="w-[64px] flex-none text-right text-[13px] text-ink tabular-nums">
          {cost}
        </span>
      </button>

      {expanded && <CallDetails call={call} />}
    </li>
  );
}

function CallDetails({ call }: { call: ApiCallView }) {
  const rows: [string, React.ReactNode][] = [
    ["Time", formatTimestamp(call.atMs)],
    ["Provider", call.provider || "Unknown"],
    ["Model", call.model || "Unknown"],
    [
      "Input tokens",
      call.cacheReadTokens || call.cacheWriteTokens
        ? `${EXACT.format(call.inputTokens)} (${EXACT.format(call.cacheReadTokens)} from cache, ${EXACT.format(call.cacheWriteTokens)} written to cache)`
        : EXACT.format(call.inputTokens),
    ],
    ["Output tokens", EXACT.format(call.outputTokens)],
    ["Duration", call.durationMs === undefined ? "Not recorded" : formatElapsed(call.durationMs)],
    ["Cost", call.costUsd === undefined ? "No price for this model" : formatCost(call.costUsd)],
  ];
  if (call.conversation) {
    rows.push([
      "Conversation",
      <Link
        to={`/c/${call.conversation.id}`}
        className="text-ink underline-offset-2 hover:underline"
      >
        {call.conversation.title || "Untitled conversation"}
      </Link>,
    ]);
  }
  if (call.requestId) rows.push(["Request ID", <Id value={call.requestId} />]);
  if (call.responseId) rows.push(["Response ID", <Id value={call.responseId} />]);

  return (
    <dl className="m-0 grid grid-cols-[max-content_1fr] gap-x-5 gap-y-1.5 px-[38px] pt-0.5 pb-3.5 text-[12px]">
      {rows.map(([label, value]) => (
        <div key={label} className="contents">
          <dt className="text-ink3">{label}</dt>
          <dd className="m-0 min-w-0 break-all text-ink2 select-text">{value}</dd>
        </div>
      ))}
    </dl>
  );
}

function Id({ value }: { value: string }) {
  return <span className="font-mono text-[11.5px]">{value}</span>;
}
