// @vitest-environment jsdom
import { cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Button } from "./ui";

afterEach(cleanup);

describe("Button", () => {
  it("withheld with aria-disabled, stays in the Tab order, says why and ignores a press", async () => {
    const onClick = vi.fn();
    render(
      <form onSubmit={onClick}>
        <Button type="submit" aria-disabled aria-describedby="why" onClick={onClick}>
          Start run
        </Button>
        <p id="why">Choose a workflow to start.</p>
      </form>,
    );
    const user = userEvent.setup();

    await user.tab();
    const button = screen.getByRole("button", {
      name: "Start run",
      description: "Choose a workflow to start.",
    });
    expect(document.activeElement).toBe(button);
    await user.keyboard("{Enter}");
    await user.click(button);
    expect(onClick).not.toHaveBeenCalled();
  });
});
