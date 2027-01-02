import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { StateLabel, type Aspect } from "./state-label";

describe("StateLabel", () => {
  it("shows the word beside the glyph for every aspect", () => {
    const aspects: Aspect[] = ["red", "green", "amber", "neutral"];
    render(
      <>
        {aspects.map((a) => (
          <StateLabel key={a} aspect={a} label={`state ${a}`} />
        ))}
      </>
    );
    for (const a of aspects) expect(screen.getByText(`state ${a}`)).toBeVisible();
  });

  it("refuses a glyph without a word", () => {
    expect(() => render(<StateLabel aspect="red" label="  " />)).toThrow("visible word");
  });
});
