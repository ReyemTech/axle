import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { renderApp } from "@/test/render";
import { Composer, QuickReplies } from "./composer";

afterEach(() => window.localStorage.clear());

describe("Composer", () => {
  it("sends with Ctrl+Enter, adds a line with Enter, and clears the draft", async () => {
    const onSend = vi.fn(() => Promise.resolve());
    renderApp(<Composer label="Message mac" draftKey="chat:a" onSend={onSend} />);
    const box = screen.getByRole("textbox", { name: "Message mac" });
    expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
    await userEvent.type(box, "first{Enter}second");
    expect(onSend).not.toHaveBeenCalled();
    expect(box).toHaveValue("first\nsecond");
    expect(window.localStorage.getItem("axl.draft.chat:a")).toBe("first\nsecond");
    await userEvent.keyboard("{Control>}{Enter}{/Control}");
    expect(onSend).toHaveBeenCalledWith("first\nsecond");
    expect(box).toHaveValue("");
    expect(window.localStorage.getItem("axl.draft.chat:a")).toBeNull();
    // ⌘ + Enter sends too.
    await userEvent.type(box, "third");
    await userEvent.keyboard("{Meta>}{Enter}{/Meta}");
    expect(onSend).toHaveBeenLastCalledWith("third");
  });

  it("keeps a draft per conversation", async () => {
    window.localStorage.setItem("axl.draft.chat:b", "saved for b");
    const onSend = vi.fn(() => Promise.resolve());
    const { rerender } = renderApp(<Composer label="Message" draftKey="chat:a" onSend={onSend} />);
    await userEvent.type(screen.getByRole("textbox"), "for a");
    rerender(<Composer label="Message" draftKey="chat:b" onSend={onSend} />);
    expect(screen.getByRole("textbox")).toHaveValue("saved for b");
    rerender(<Composer label="Message" draftKey="chat:a" onSend={onSend} />);
    expect(screen.getByRole("textbox")).toHaveValue("for a");
  });

  it("locks while sending and keeps the text when it fails", async () => {
    let fail: (e: Error) => void = () => undefined;
    const onSend = vi.fn(
      () =>
        new Promise((_, reject) => {
          fail = reject;
        })
    );
    renderApp(<Composer label="Message" draftKey="chat:c" onSend={onSend} />);
    const box = screen.getByRole("textbox");
    await userEvent.type(box, "hello");
    await userEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(screen.getByRole("button", { name: "Sending…" })).toBeDisabled();
    expect(box).toHaveAttribute("readonly");
    fail(new Error("agent not found"));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Not sent: agent not found. Your text is kept."
    );
    expect(box).toHaveValue("hello");
    expect(box).toHaveAttribute("aria-invalid", "true");
    expect(screen.getByRole("button", { name: "Send" })).toBeEnabled();
  });

  it("says how to send, with a hint", () => {
    renderApp(
      <Composer label="Message" draftKey="x" onSend={() => Promise.resolve()} hint="Queued." />
    );
    expect(screen.getByText(/\+ Enter sends; Enter adds a line\. Queued\./)).toBeInTheDocument();
  });
});

describe("QuickReplies", () => {
  it("is a labelled group of buttons, nothing without options", async () => {
    const onPick = vi.fn();
    const { rerender } = renderApp(<QuickReplies options={["Yes", "No"]} onPick={onPick} />);
    const group = screen.getByRole("group", { name: "Quick replies" });
    await userEvent.click(screen.getByRole("button", { name: "No" }));
    expect(onPick).toHaveBeenCalledWith("No");
    expect(group).toBeInTheDocument();
    rerender(<QuickReplies options={[]} onPick={onPick} />);
    expect(screen.queryByRole("group")).toBeNull();
  });
});
