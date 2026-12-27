import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { ArtifactCard, cardSubtitle } from "./ArtifactCard";
import { OpenArtifactContext } from "./openArtifact";

const artifact = { id: "abc", version: 1, kind: "view", title: "Q1 sales" };

describe("ArtifactCard", () => {
  it("opens its artifact, at the version the call saved", () => {
    const open = vi.fn();
    render(
      <OpenArtifactContext.Provider value={open}>
        <ArtifactCard artifact={{ ...artifact, version: 3 }} />
      </OpenArtifactContext.Provider>,
    );
    fireEvent.click(screen.getByRole("button", { name: /Q1 sales/ }));
    expect(open).toHaveBeenCalledWith({ ...artifact, version: 3 });
  });

  it("is plain, not a button that does nothing, with no conversation to open it in", () => {
    render(<ArtifactCard artifact={artifact} />);
    expect(screen.getByText("Q1 sales")).toBeTruthy();
    expect(screen.queryByRole("button")).toBeNull();
  });

  it("names an artifact that has no title", () => {
    render(<ArtifactCard artifact={{ ...artifact, title: "" }} />);
    expect(screen.getByText("Untitled")).toBeTruthy();
  });

  it("says which version a later card is, and nothing for the first", () => {
    expect(cardSubtitle(artifact)).toBe("View");
    expect(cardSubtitle({ ...artifact, version: 4 })).toBe("View · version 4");
    expect(cardSubtitle({ ...artifact, kind: "page", version: 2 })).toBe("Page · version 2");
    // A kind from a newer daemon still reads as something.
    expect(cardSubtitle({ ...artifact, kind: "hologram" })).toBe("View");
  });
});
