import { useEffect, useState } from "react";
import { Pill, scrollFocus } from "@borg/ui";
import type { Cell } from "../useConversation";
import { focusComposer } from "../composerFocus";
import { KICKER } from "./styles";

/** The reply values `RespondToPrompt` takes for an approval. */
export const APPROVAL = { allow: "true", always: "always", deny: "false" } as const;

/**
 * How long a new card's buttons ignore clicks.
 *
 * The next question appears where the last one was, so its Allow lands under
 * a pointer that has just clicked Allow. Without the pause a double click
 * approves a command nobody has read.
 */
export const ARM_DELAY_MS = 500;

function useArmed(): boolean {
  const [armed, setArmed] = useState(false);
  useEffect(() => {
    const timer = setTimeout(() => setArmed(true), ARM_DELAY_MS);
    return () => clearTimeout(timer);
  }, []);
  return armed;
}

function outcome(cell: Cell & { kind: "approval" }): string | undefined {
  switch (cell.answer) {
    case APPROVAL.allow:
      return "Allowed";
    case APPROVAL.always:
      return cell.sessionScope ? `Allowed, and ${cell.sessionScope} for this chat` : "Allowed";
    case APPROVAL.deny:
      return "Denied";
    default:
      // Retired with its turn, which stopped or ended before anyone answered.
      return cell.answered ? "Not answered" : undefined;
  }
}

/**
 * The agent has stopped before an action that changes something.
 *
 * The buttons never take focus on their own: the composer keeps it, so an
 * Enter meant for a message cannot approve a command that appeared under it.
 */
export function ApprovalCell({
  cell,
  respond,
}: {
  cell: Cell & { kind: "approval" };
  respond: (promptId: string, value: string) => void;
}) {
  // The pills unmount on answer, dropping focus on <body>; the composer is
  // where the next keystrokes belong.
  const answer = (value: string) => {
    respond(cell.promptId, value);
    focusComposer();
  };
  const result = outcome(cell);
  const armed = useArmed();
  return (
    <div
      className={`rounded-xl border px-[18px] py-4 ${cell.destructive && !cell.answered ? "border-alert" : "border-line2"}`}
    >
      <div className={KICKER}>{cell.title}</div>
      <pre
        ref={scrollFocus}
        className="m-0 max-h-[240px] overflow-auto rounded-[10px] border border-line2 bg-surface3 px-3 py-2.5 text-[12.5px] leading-[1.5] whitespace-pre-wrap text-ink select-text"
      >
        {cell.detail}
      </pre>
      {cell.destructive && !cell.answered && (
        <div className="mt-2.5 text-[12.5px] leading-[1.4] text-alert">
          This may be hard to undo.
        </div>
      )}
      {!cell.answered && (
        <div className="mt-3.5 flex flex-wrap gap-2">
          {/* The glowing button is the one a hurried click lands on. */}
          <Pill
            variant={cell.destructive ? "danger" : "primary"}
            square
            disabled={!armed}
            onClick={() => answer(APPROVAL.allow)}
          >
            Allow
          </Pill>
          {cell.sessionScope && (
            <Pill square disabled={!armed} onClick={() => answer(APPROVAL.always)}>
              Allow {cell.sessionScope} in this chat
            </Pill>
          )}
          <Pill square disabled={!armed} onClick={() => answer(APPROVAL.deny)}>
            Deny
          </Pill>
        </div>
      )}
      {result && (
        <div
          className={`mt-3 text-[12.5px] leading-none ${cell.answer === APPROVAL.allow || cell.answer === APPROVAL.always ? "text-neon-ink" : "text-ink3"}`}
        >
          {result}
        </div>
      )}
    </div>
  );
}
