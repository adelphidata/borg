import { useEffect, useId, useRef, useState, type KeyboardEvent } from "react";
import { CloseIcon, CopyField } from "@borg/ui";
import {
  useCreateShare,
  useExportArtifact,
  useRevokeShare,
  useShareChecks,
  useShareReach,
  useShares,
  type Share,
} from "./useArtifacts";

/** How long a link can be made to last. `0` is no end. */
const SPANS = [1, 7, 30, 0];

function spanLabel(days: number): string {
  if (days === 0) return "No end";
  return days === 1 ? "1 day" : `${days} days`;
}

function day(seconds: number): string {
  return new Date(seconds * 1000).toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
  });
}

/** The longest password a link takes (`MAX_PASSWORD_CHARS` in the daemon). */
const MAX_PASSWORD = 128;

/** One line for a link that stands: what it shows, until when, how often opened. */
export function shareLine(share: Share): string {
  const parts = [share.version > 0 ? `Version ${share.version}` : "Newest version"];
  if (share.hasPassword) parts.push("with a password");
  if (share.allowRequests) parts.push("takes requests");
  parts.push(share.expiresAt > 0 ? `until ${day(share.expiresAt)}` : "no end");
  parts.push(
    share.openCount === 0
      ? "not opened yet"
      : `opened ${share.openCount} ${share.openCount === 1 ? "time" : "times"}`,
  );
  return parts.join(" · ");
}

const button =
  "h-8 flex-none cursor-pointer rounded-[8px] border border-field bg-surface px-3 text-[12.5px] font-medium text-ink hover:border-focus disabled:cursor-default disabled:opacity-50";
/** What Tab can land on inside the dialog. */
const FOCUSABLE = "button:not(:disabled), select, input, [href]";

const primary =
  "h-8 flex-none cursor-pointer rounded-[8px] border-0 bg-neon px-3.5 text-[12.5px] font-medium text-on-neon disabled:cursor-default disabled:opacity-50";

/**
 * Share one version of a view with someone who has no Borg: by a link they
 * open in a browser, or by a file.
 *
 * The owner makes the link here. The agent cannot: it has no tool for it.
 */
export function ShareDialog({
  id,
  kind,
  title,
  version,
  onClose,
}: {
  id: string;
  /** `view` or `page`. Only a view has a layout somebody can ask to change. */
  kind: string;
  title: string;
  /** The version on screen, which a link shows unless it follows the newest. */
  version: number;
  onClose: () => void;
}) {
  const heading = useId();
  const reach = useShareReach();
  const checks = useShareChecks(id, version);
  const shares = useShares(id);
  const [days, setDays] = useState<number>();
  const [follow, setFollow] = useState(false);
  const [password, setPassword] = useState("");
  const [requests, setRequests] = useState(false);
  const create = useCreateShare(() => shares.refetch());
  const revoke = useRevokeShare((taken) => {
    // The address of a link that was taken back opens nothing: do not offer it.
    if (taken === create.data?.id) {
      create.reset();
      setPassword("");
    }
    shares.refetch();
  });
  const save = useExportArtifact();
  const panel = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const onKey = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  // The dialog takes the keyboard while it is open, and gives it back to
  // whatever had it.
  useEffect(() => {
    const before = document.activeElement;
    panel.current?.focus();
    return () => {
      if (before instanceof HTMLElement && before.isConnected) before.focus();
    };
  }, []);

  /** Tab goes round the dialog and not on to the page under it. */
  const keepInside = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "Tab" || !panel.current) return;
    const stops = [...panel.current.querySelectorAll<HTMLElement>(FOCUSABLE)];
    const first = stops[0];
    const last = stops[stops.length - 1];
    if (!first || !last) {
      event.preventDefault();
      return;
    }
    const at = document.activeElement;
    if (event.shiftKey && (at === first || at === panel.current)) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && at === last) {
      event.preventDefault();
      first.focus();
    }
  };

  const ready = reach.state === "ready" ? reach.data : undefined;
  const picked = days ?? ready?.defaultExpiryDays ?? 7;
  const spans = SPANS.includes(picked) ? SPANS : [...SPANS, picked].sort((a, b) => a - b);
  const findings = checks.state === "ready" ? checks.data : [];
  // Nothing leaves before the checks have had their say.
  const checking = checks.state === "loading";
  const standing = shares.state === "ready" ? shares.data : [];
  const failure = create.error ?? revoke.error ?? save.error;

  return (
    <div
      className="fixed inset-0 z-50 flex items-start justify-center overflow-y-auto bg-black/40 px-4 py-[10vh]"
      onClick={onClose}
    >
      <div
        ref={panel}
        role="dialog"
        aria-modal="true"
        aria-labelledby={heading}
        tabIndex={-1}
        onClick={(e) => e.stopPropagation()}
        onKeyDown={keepInside}
        className="flex w-[min(520px,100%)] flex-col gap-4 rounded-[14px] border border-line bg-surface p-5 shadow-(--frameShadow) outline-none"
      >
        <div className="flex items-start gap-3">
          <h2 id={heading} className="m-0 min-w-0 flex-1 text-[15px] font-semibold text-ink">
            Share {title}
          </h2>
          <button
            type="button"
            aria-label="Close"
            onClick={onClose}
            className="flex h-6 w-6 flex-none cursor-pointer items-center justify-center rounded border-0 bg-transparent text-ink3 hover:text-ink"
          >
            <CloseIcon size={13} />
          </button>
        </div>

        {findings.length > 0 && (
          <div
            role="alert"
            className="rounded-[10px] border border-alert bg-alert-soft px-4 py-3 text-[12.5px] leading-[1.5] text-ink"
          >
            <p className="m-0 font-medium">Look at this before you share</p>
            <ul className="m-0 mt-1 list-disc pl-4 text-ink2">
              {findings.map((finding) => (
                <li key={finding.kind}>{finding.text}</li>
              ))}
            </ul>
          </div>
        )}

        {checks.state === "error" && (
          <p role="alert" className="m-0 text-[12.5px] leading-[1.5] text-ink2">
            Borg could not check this for passwords or private data. Look at it yourself before you
            share it.
          </p>
        )}

        {ready?.linksOffered && !ready.enabled && (
          <p className="m-0 text-[12.5px] leading-[1.5] text-ink2">
            Sharing by link is off. Turn it on in Settings, under Views.
          </p>
        )}

        {ready?.enabled && (
          <>
            {!ready.public && (
              <p className="m-0 text-[12.5px] leading-[1.5] text-ink2">
                A link from this Borg opens on this computer only. To send the view to someone, save
                it as a file.
              </p>
            )}
            {create.data ? (
              <>
                <CopyField label="Link" value={create.data.url} />
                {/* The password is kept nowhere: this is the one time it can be copied. */}
                {create.data.password && (
                  <CopyField label="Password" value={create.data.password} />
                )}
                {create.data.passwordNotSet && (
                  <p role="alert" className="m-0 text-[12.5px] leading-[1.5] text-alert">
                    This link has no password: this Borg is too old to set one. Take the link back
                    if it needs one.
                  </p>
                )}
              </>
            ) : (
              <div className="flex flex-wrap items-end gap-x-4 gap-y-3">
                <label className="flex flex-col gap-1 text-[12px] text-ink2">
                  Link lasts
                  <select
                    value={picked}
                    onChange={(e) => setDays(Number(e.target.value))}
                    className="h-8 rounded-[8px] border border-field bg-surface px-2 text-[12.5px] text-ink outline-none focus:border-focus"
                  >
                    {spans.map((span) => (
                      <option key={span} value={span}>
                        {spanLabel(span)}
                      </option>
                    ))}
                  </select>
                </label>
                <label className="flex h-8 items-center gap-2 text-[12.5px] text-ink">
                  <input
                    type="checkbox"
                    checked={follow}
                    onChange={(e) => setFollow(e.target.checked)}
                  />
                  Show later versions too
                </label>
                {ready.requestsOffered && kind === "view" && (
                  <label className="flex h-8 basis-full items-center gap-2 text-[12.5px] text-ink">
                    <input
                      type="checkbox"
                      checked={requests}
                      onChange={(e) => setRequests(e.target.checked)}
                    />
                    Let people ask for other layouts
                  </label>
                )}
                <label className="flex basis-full flex-col gap-1 text-[12px] text-ink2">
                  Password (optional)
                  <input
                    type="text"
                    value={password}
                    maxLength={MAX_PASSWORD}
                    autoComplete="off"
                    spellCheck={false}
                    disabled={create.pending}
                    onChange={(e) => setPassword(e.target.value)}
                    className="h-8 rounded-[8px] border border-field bg-surface px-2 text-[12.5px] text-ink outline-none focus:border-focus"
                  />
                </label>
                <button
                  type="button"
                  className={`${primary} ml-auto`}
                  disabled={create.pending || checking}
                  onClick={() =>
                    void create.run({
                      artifactId: id,
                      version: follow ? 0 : version,
                      expiresInDays: picked,
                      password: password.trim(),
                      allowRequests: requests && ready.requestsOffered && kind === "view",
                    })
                  }
                >
                  Create link
                </button>
              </div>
            )}
          </>
        )}

        {failure && (
          <p role="alert" className="m-0 text-[12.5px] leading-[1.5] text-alert">
            {failure.message}
          </p>
        )}

        {standing.length > 0 && (
          <ul aria-label="Links" className="m-0 flex list-none flex-col gap-2 p-0">
            {standing.map((share) => (
              <li
                key={share.id}
                className="flex items-center gap-3 rounded-[10px] border border-line2 bg-surface2 px-3 py-2"
              >
                <span className="min-w-0 flex-1 text-[12.5px] text-ink2">{shareLine(share)}</span>
                <button
                  type="button"
                  className={button}
                  disabled={revoke.pending}
                  onClick={() => void revoke.run(share.id)}
                >
                  Take back
                </button>
              </li>
            ))}
          </ul>
        )}

        {ready?.canExport && (
          <div className="flex justify-start">
            <button
              type="button"
              className={button}
              disabled={save.pending || checking}
              onClick={() => void save.run({ id, version })}
            >
              Save as a file
            </button>
          </div>
        )}
      </div>
    </div>
  );
}
