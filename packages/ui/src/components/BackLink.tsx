import { Link } from "react-router-dom";
import { ChevronIcon } from "./icons";

/** "‹ Connections"-style return link at the top of a detail page. */
export function BackLink({ to, label }: { to: string; label: string }) {
  return (
    <Link
      to={to}
      className="flex min-h-6 cursor-pointer self-start no-underline items-center gap-[7px] text-[11px] leading-none font-medium tracking-[0.12em] uppercase text-ink3 hover:text-ink"
    >
      <ChevronIcon size={12} style={{ transform: "rotate(180deg)" }} />
      <span>{label}</span>
    </Link>
  );
}
