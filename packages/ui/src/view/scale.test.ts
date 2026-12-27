import { describe, expect, it } from "vitest";
import { clip, niceTicks } from "./scale";

describe("niceTicks", () => {
  it.each([
    // [min, max, expected]
    [0, 100, [0, 20, 40, 60, 80, 100]],
    [0, 2400, [0, 500, 1000, 1500, 2000, 2500]],
    [3, 97, [0, 20, 40, 60, 80, 100]],
    [-40, 60, [-40, -20, 0, 20, 40, 60]],
    [0, 0.4, [0, 0.1, 0.2, 0.3, 0.4]],
    [1200, 1300, [1200, 1220, 1240, 1260, 1280, 1300]],
  ])("covers %d…%d with round steps", (min, max, expected) => {
    expect(niceTicks(min, max)).toEqual(expected);
  });

  it("covers the whole span, whatever the numbers", () => {
    for (const [min, max] of [
      [0.37, 9.2],
      [-1234, 88],
      [17, 18],
      [1e6, 7.3e6],
    ]) {
      const ticks = niceTicks(min, max);
      expect(ticks[0]).toBeLessThanOrEqual(min);
      expect(ticks[ticks.length - 1]).toBeGreaterThanOrEqual(max);
      expect(ticks.length).toBeGreaterThanOrEqual(4);
      expect(ticks.length).toBeLessThanOrEqual(8);
    }
  });

  it.each([
    [5, 5, 0, 5],
    [-5, -5, -5, 0],
    [0, 0, 0, 1],
  ])("gives one value %d a span from zero", (min, max, first, last) => {
    const ticks = niceTicks(min, max);
    expect([ticks[0], ticks[ticks.length - 1]]).toEqual([first, last]);
  });

  it("takes the ends in either order, and survives a number that is not one", () => {
    expect(niceTicks(100, 0)).toEqual(niceTicks(0, 100));
    expect(niceTicks(Number.NaN, 4)).toEqual([0, 1]);
  });
});

describe("clip", () => {
  it("cuts a long label to the length and marks the cut", () => {
    expect(clip("Northern Territories", 10)).toBe("Northern …");
    expect(clip("East", 10)).toBe("East");
  });
});
