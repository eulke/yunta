// @vitest-environment jsdom
import { cleanup, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import {
  OperationInputs,
  operationInputsSignature,
  sanitizeUntrustedText,
} from "./OperationInputs";

afterEach(() => {
  cleanup();
});

describe("OperationInputs", () => {
  it("renders nothing when inputs are absent or empty", () => {
    const { container, rerender } = render(<OperationInputs inputs={undefined} />);
    expect(container.innerHTML).toBe("");
    rerender(<OperationInputs inputs={{}} />);
    expect(container.innerHTML).toBe("");
  });

  it("renders multiple inputs in deterministic key order with equals, quotes, HTML, empty, and long values intact and read-only", () => {
    const longValue = `${"segment=".repeat(40)}tail_marker`;
    const { container } = render(
      <OperationInputs
        inputs={{
          query: `status="paid" AND tag='a=b' <script>alert(1)</script>`,
          "order-id": "ORD-99",
          payload: longValue,
          note: "line 1\norder-id=SPOOFED",
          blank: "",
        }}
        description="Verify exact submitted values before authorizing."
      />,
    );

    const section = screen.getByRole("region", { name: "Submitted operation inputs" });
    expect(within(section).getByText("5 inputs · read-only")).toBeTruthy();
    expect(within(section).queryAllByRole("textbox")).toHaveLength(0);
    expect(container.querySelector("script")).toBeNull();

    const terms = Array.from(section.querySelectorAll("dt")).map((el) => el.textContent);
    expect(terms).toEqual(["blank", "note", "order-id", "payload", "query"]);

    const values = Array.from(section.querySelectorAll("dd")).map((el) => el.textContent);
    expect(values).toEqual([
      "(empty)",
      "line 1\norder-id=SPOOFED",
      "ORD-99",
      longValue,
      `status="paid" AND tag='a=b' <script>alert(1)</script>`,
    ]);
    expect(within(section).queryByText(/Control characters are shown/i)).toBeNull();
  });

  it("escapes C0, C1, DEL, ANSI ESC, CR, TAB, and bidi control characters without stripping them", () => {
    render(
      <OperationInputs
        inputs={{
          "bad\nkey\u202e": "safe\r\u0000\u001b[31mred\u001b[0m\t\u007f\u0085\u202eevil\u2066",
        }}
      />,
    );

    const section = screen.getByRole("region", { name: "Submitted operation inputs" });
    const dtText = section.querySelector("dt")?.textContent ?? "";
    const ddText = section.querySelector("dd")?.textContent ?? "";

    expect(dtText).toBe("bad\\nkey\\u202e");
    expect(ddText).toBe(
      "safe\\r\\u0000\\u001b[31mred\\u001b[0m\\t\\u007f\\u0085\\u202eevil\\u2066",
    );
    const hasRawControl = (text: string, allowLf: boolean) =>
      Array.from(text).some((ch) => {
        const cp = ch.codePointAt(0) ?? 0;
        if (allowLf && cp === 0x0a) return false;
        return (
          cp <= 0x1f ||
          (cp >= 0x7f && cp <= 0x9f) ||
          (cp >= 0x202a && cp <= 0x202e) ||
          (cp >= 0x2066 && cp <= 0x2069)
        );
      });
    expect(hasRawControl(dtText, false)).toBe(false);
    expect(hasRawControl(ddText, true)).toBe(false);
    expect(
      within(section).getByText("Control characters are shown as escape sequences."),
    ).toBeTruthy();
  });

  it("preserves surrogate pairs and computes order-independent signatures", () => {
    expect(sanitizeUntrustedText("ok 🚀", { preserveNewlines: true })).toEqual({
      text: "ok 🚀",
      escapedControlChars: false,
    });
    expect(operationInputsSignature({ b: "2", a: "1" })).toBe(
      operationInputsSignature({ a: "1", b: "2" }),
    );
    expect(operationInputsSignature({ a: "1" })).not.toBe(operationInputsSignature({ a: "2" }));
  });
});
