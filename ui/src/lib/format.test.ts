import { describe, expect, it } from "vitest";
import { compact, exact, notPriced, percent, rowCost, totalCost, usd, utcDay } from "./format";

describe("format", () => {
  it("writes token counts as the classic page does", () => {
    expect(compact(-3)).toBe("0");
    expect(compact(950)).toBe("950");
    expect(compact(1_234)).toBe("1.2k");
    expect(compact(3_400_000)).toBe("3.40M");
    expect(compact(1_200_000_000)).toBe("1.20B");
  });

  it("writes dollars from micro-dollars", () => {
    expect(usd(0)).toBe("$0.00");
    expect(usd(5_000)).toBe("<$0.01");
    expect(usd(3_400_000)).toBe("$3.40");
    expect(usd(1_234_560_000)).toBe("$1,234.56");
  });

  it("writes exact counts, UTC days and shares", () => {
    expect(exact(1_234_567.4)).toBe("1,234,567");
    expect(utcDay("2026-12-21")).toBe("Mon 21 Dec");
    expect(utcDay("not a day")).toBe("not a day");
    expect(percent(1, 0)).toBe("0%");
    expect(percent(1, 1000)).toBe("<1%");
    expect(percent(1, 3)).toBe("33%");
  });
});

describe("costs with unpriced requests", () => {
  const priced = { cost_micros: 3_400_000, requests: 4, unpriced: 0 };
  const partly = { cost_micros: 3_400_000, requests: 4, unpriced: 2 };
  const none = { cost_micros: 0, requests: 4, unpriced: 4 };

  it("writes a fully priced cost as dollars", () => {
    expect(notPriced(priced)).toBe(false);
    expect(rowCost(priced)).toBe("$3.40");
    expect(totalCost(priced)).toBe("$3.40");
    expect(totalCost({ cost_micros: 0, requests: 0, unpriced: 0 })).toBe("$0.00");
  });

  it("says a partly priced cost leaves requests out", () => {
    expect(rowCost(partly)).toBe("$3.40 + 2 not priced");
    expect(totalCost(partly)).toBe("≥ $3.40 (some models unpriced)");
    expect(totalCost(partly, 500_000)).toBe("≥ $0.50 (some models unpriced)");
  });

  it("never writes $0.00 for a cost with no price", () => {
    expect(notPriced(none)).toBe(true);
    expect(rowCost(none)).toBe("Not priced");
    expect(totalCost(none)).toBe("Not priced");
  });
});
