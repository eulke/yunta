import { expect, it } from "vitest";
import { formatQuantity } from "./settingsQuantities";

it("displays equivalent raw quantities in the same unit", () => {
  expect(formatQuantity("16MiB", "bytes")).toBe("16 MiB");
  expect(formatQuantity("16777216", "bytes")).toBe("16 MiB");
  expect(formatQuantity("10m", "duration")).toBe("10 m");
  expect(formatQuantity("600s", "duration")).toBe("10 m");
  expect(formatQuantity("1h 30m", "duration")).toBe("90 m");
  expect(formatQuantity("1 hour 30 minutes", "duration")).toBe("90 m");
  expect(formatQuantity("1M", "duration")).toBe("1M");
  expect(formatQuantity("1.5 GB", "bytes")).toBe("1.5 GB");
  expect(formatQuantity("40000000", "tokens")).toBe("40M");
  expect(formatQuantity("0.5", "money")).toBe("$0.50");
});
