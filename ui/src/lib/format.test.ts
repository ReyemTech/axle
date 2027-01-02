import { describe, expect, it } from "vitest";
import {
  ago,
  compact,
  dayOf,
  exact,
  left,
  moment,
  notPriced,
  percent,
  rowCost,
  span,
  totalCost,
  usd,
  utcDay,
  waited,
} from "./format";

describe("format", () => {
  it("writes how long a card has waited", () => {
    const now = Date.parse("2027-01-02T12:00:00Z");
    expect(waited("2027-01-02T11:59:40Z", now)).toBe("just now");
    expect(waited("2027-01-02T11:48:00Z", now)).toBe("12 min");
    expect(waited("2027-01-02T09:00:00Z", now)).toBe("3 h");
    expect(waited("2026-12-30T12:00:00Z", now)).toBe("3 days");
    expect(waited("not a time", now)).toBe("not a time");
  });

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

  it("writes how long ago and the moment itself", () => {
    const now = Date.parse("2027-01-02T12:00:00Z");
    expect(ago("2027-01-02T11:59:30Z", now)).toBe("just now");
    expect(ago("2027-01-02T11:55:00Z", now)).toBe("5 min ago");
    expect(ago("2027-01-02T09:00:00Z", now)).toBe("3 h ago");
    expect(ago("2026-12-31T12:00:00Z", now)).toBe("2 d ago");
    expect(ago("nonsense", now)).toBe("nonsense");
    expect(moment("nonsense")).toBe("nonsense");
    expect(dayOf("nonsense")).toBe("nonsense");
    expect(moment("2027-01-02T12:00:00Z")).toMatch(/2 Jan/);
    expect(dayOf("2027-01-02T12:00:00Z")).toMatch(/January 2027/);
  });
});

describe("span and left", () => {
  const now = Date.parse("2027-01-02T12:00:00Z");
  it("says a span in the largest useful units", () => {
    expect(span(45_000)).toBe("45s");
    expect(span(38 * 60_000)).toBe("38m");
    expect(span(125 * 60_000)).toBe("2h 05m");
    expect(span(72 * 3_600_000)).toBe("3d");
  });
  it("says how long is left", () => {
    expect(left("2027-01-02T12:38:00Z", now)).toBe("38m left");
    expect(left("2027-01-02T11:00:00Z", now)).toBe("expired");
    expect(left("soon", now)).toBe("soon");
  });
});
