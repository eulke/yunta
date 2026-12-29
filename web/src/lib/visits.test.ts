import { expect, it } from "vitest";
import { ordinal, visited, visitedAgain } from "./visits";

it("numbers a visit as a person says it", () => {
  expect([1, 2, 3, 4, 11, 12, 13, 21, 22, 103, 111].map(ordinal)).toEqual([
    "1st",
    "2nd",
    "3rd",
    "4th",
    "11th",
    "12th",
    "13th",
    "21st",
    "22nd",
    "103rd",
    "111th",
  ]);
});

it("says nothing of a first visit, and counts the ones that went on", () => {
  expect([1, 2].map(visitedAgain)).toEqual([null, "2nd visit"]);
  expect(visited(1, false)).toBe("Visited once");
  expect(visited(4, false)).toBe("Visited 4 times");
  expect(visited(4, true)).toBe("Visit 4");
});
