import { afterEach, describe, expect, it } from "vitest";
import { act, render, screen } from "@testing-library/react";
import { setHasViews, useHasViews } from "./viewsStore";

function Probe() {
  return <span>{useHasViews() ? "has views" : "no views"}</span>;
}

afterEach(() => setHasViews(false));

describe("viewsStore", () => {
  it("tells every reader when the first view exists, and when the last is gone", () => {
    render(
      <>
        <Probe />
        <Probe />
      </>,
    );
    expect(screen.getAllByText("no views")).toHaveLength(2);
    act(() => setHasViews(true));
    expect(screen.getAllByText("has views")).toHaveLength(2);
    act(() => setHasViews(false));
    expect(screen.getAllByText("no views")).toHaveLength(2);
  });

  it("gives a reader that comes later the answer already known", () => {
    // The sidebar may mount after a conversation said a view exists.
    act(() => setHasViews(true));
    render(<Probe />);
    expect(screen.getByText("has views")).toBeTruthy();
  });
});
