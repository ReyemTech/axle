#!/usr/bin/env node
// Fails when a source file in ui/ passes 500 lines, unless .line-limit-exceptions.json names
// it with a reason, an owner and a higher cap. Adapted from HivePipe's
// scripts/check-file-line-limits.mjs. Run from ui/.

import { existsSync, readFileSync, readdirSync } from "node:fs";
import { extname, join, relative } from "node:path";

const SOURCE_EXTENSIONS = new Set([".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".css"]);
const SKIP_DIRS = new Set(["node_modules", ".git", "coverage", "dist"]);
// Generated from openapi.json; its size follows the API, not us.
const GENERATED = new Set(["src/api/schema.ts"]);
const DEFAULT_LIMIT = 500;
const CONFIG_PATH = ".line-limit-exceptions.json";

function walkFiles(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) return SKIP_DIRS.has(entry.name) ? [] : walkFiles(path);
    return SOURCE_EXTENSIONS.has(extname(entry.name)) ? [path] : [];
  });
}

function countLines(path) {
  const content = readFileSync(path, "utf8");
  return content.length === 0 ? 0 : content.split("\n").length;
}

function loadExceptions() {
  if (!existsSync(CONFIG_PATH)) return new Map();
  const parsed = JSON.parse(readFileSync(CONFIG_PATH, "utf8"));
  return new Map((parsed.exceptions ?? []).map((e) => [e.path, e]));
}

function validateException(path, e) {
  const errors = [];
  if (typeof e.reason !== "string" || !e.reason) errors.push(`${path}: missing non-empty 'reason'`);
  if (typeof e.owner !== "string" || !e.owner) errors.push(`${path}: missing non-empty 'owner'`);
  if (typeof e.maxLines !== "number" || e.maxLines < DEFAULT_LIMIT) {
    errors.push(`${path}: 'maxLines' must be a number >= ${DEFAULT_LIMIT}`);
  }
  return errors;
}

const root = process.cwd();
const exceptions = loadExceptions();
const stale = new Set(exceptions.keys());
const violations = [];

for (const absolute of walkFiles(root)) {
  const path = relative(root, absolute);
  if (GENERATED.has(path)) continue;
  const lines = countLines(absolute);
  const exception = exceptions.get(path);
  if (exception) {
    stale.delete(path);
    violations.push(...validateException(path, exception));
    if (lines > exception.maxLines) {
      violations.push(
        `${path}: ${lines} lines exceeds exception cap ${exception.maxLines} (reason: ${exception.reason})`
      );
    }
  } else if (lines > DEFAULT_LIMIT) {
    violations.push(
      `${path}: ${lines} lines exceeds ${DEFAULT_LIMIT}; split it or add an exception in ${CONFIG_PATH}`
    );
  }
}
for (const path of stale)
  violations.push(`${path}: listed in ${CONFIG_PATH} but missing; remove the entry`);

if (violations.length > 0) {
  console.error("File line limit check failed:\n");
  for (const v of violations) console.error(`- ${v}`);
  process.exit(1);
}
console.log("File line limit check passed.");
