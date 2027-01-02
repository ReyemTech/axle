// Numbers as the classic Usage page writes them (src/ui/usage.rs `compact`,
// src/usage/money.rs `usd`), so both pages read the same while they coexist.

/** A token count in at most four significant figures: `950`, `1.2k`, `3.40M`, `1.20B`. */
export function compact(n: number): string {
  const v = Math.max(0, n);
  if (v < 999.5) return v.toFixed(0);
  if (v < 999_950) return `${(v / 1e3).toFixed(1)}k`;
  if (v < 999_995_000) return `${(v / 1e6).toFixed(2)}M`;
  return `${(v / 1e9).toFixed(2)}B`;
}

/** Dollars from micro-dollars: `$0.00`, `<$0.01`, `$1,234.56`. */
export function usd(micros: number): string {
  const v = Math.max(0, micros);
  if (v === 0) return "$0.00";
  if (v < 10_000) return "<$0.01";
  const cents = Math.round(v / 10_000);
  const dollars = Math.floor(cents / 100).toLocaleString("en-US");
  return `$${dollars}.${String(cents % 100).padStart(2, "0")}`;
}

/** The exact count, grouped: `1,234,567`. */
export function exact(n: number): string {
  return Math.round(Math.max(0, n)).toLocaleString("en-US");
}

/** `2026-12-21` as `Mon 21 Dec`, read as a UTC day. */
export function utcDay(day: string): string {
  const d = new Date(`${day}T00:00:00Z`);
  if (Number.isNaN(d.getTime())) return day;
  return d.toLocaleDateString("en-GB", {
    weekday: "short",
    day: "numeric",
    month: "short",
    timeZone: "UTC",
  });
}

/** `part` of `whole` as a whole percent (`<1%` for a sliver, `0%` for nothing). */
export function percent(part: number, whole: number): string {
  if (whole <= 0 || part <= 0) return "0%";
  const p = (part / whole) * 100;
  return p < 1 ? "<1%" : `${Math.round(p)}%`;
}

/** What a cost sums: the priced micro-dollars, and how many of its requests had no price. */
export interface Priced {
  cost_micros: number;
  requests: number;
  unpriced: number;
}

/** Whether nothing in it has a price (requests, all unpriced): its cost is unknown, not $0. */
export function notPriced(r: Priced): boolean {
  return r.requests > 0 && r.unpriced >= r.requests;
}

/**
 * A row's cost, as the classic Usage page words it: "Not priced" when none of its requests
 * has a price, "$3.40 + 2 not priced" when some do not, else "$3.40".
 */
export function rowCost(r: Priced): string {
  if (notPriced(r)) return "Not priced";
  const dollars = usd(r.cost_micros);
  return r.unpriced > 0 ? `${dollars} + ${exact(r.unpriced)} not priced` : dollars;
}

/**
 * A summed cost: "Not priced" when nothing in it has a price, "≥ $X (some models unpriced)"
 * when only some requests do (the sum is then a lower bound), else "$X". `micros` is the
 * part shown (the whole cost, or its subscription estimate).
 */
export function totalCost(r: Priced, micros: number = r.cost_micros): string {
  if (notPriced(r)) return "Not priced";
  return r.unpriced > 0 ? `≥ ${usd(micros)} (some models unpriced)` : usd(micros);
}
