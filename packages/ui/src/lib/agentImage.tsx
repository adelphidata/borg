import { createContext, useContext, type ReactNode } from "react";

const AgentImageContext = createContext<string | undefined>(undefined);

/**
 * The picture the owner chose for the agent, as a URL every `BorgHead` under
 * it shows instead of the Borg head. Absent or undefined keeps the default.
 */
export function AgentImageSource({ src, children }: { src?: string; children: ReactNode }) {
  return <AgentImageContext.Provider value={src}>{children}</AgentImageContext.Provider>;
}

/** The chosen picture's URL, or undefined for the Borg head. */
export function useAgentImageSrc(): string | undefined {
  return useContext(AgentImageContext);
}
