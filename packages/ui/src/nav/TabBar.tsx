import { NavLink } from "react-router-dom";
import type { AppRoute } from "../types";

/** Bottom tab bar shown on phone-sized windows. */
export function TabBar({ routes }: { routes: AppRoute[] }) {
  return (
    <nav className="flex h-[72px] flex-none items-stretch justify-between border-t border-line2 bg-surface px-[14px] pb-[env(safe-area-inset-bottom)]">
      {routes
        .filter((r) => r.nav?.tabBar !== false)
        .map((r) => (
          <NavLink
            key={r.id}
            to={r.path}
            end={r.path === "/"}
            className="flex min-w-14 cursor-pointer flex-col items-center gap-[7px] pt-[13px]"
          >
            {({ isActive }) => (
              <>
                <span
                  className={`h-1.5 w-1.5 rounded-full ${
                    isActive ? "bg-neon shadow-(--glow)" : "bg-transparent"
                  }`}
                />
                <span
                  className={`text-[11px] leading-none font-medium tracking-[0.06em] uppercase ${
                    isActive ? "text-ink" : "text-ink3"
                  }`}
                >
                  {r.tabLabel}
                </span>
              </>
            )}
          </NavLink>
        ))}
    </nav>
  );
}
