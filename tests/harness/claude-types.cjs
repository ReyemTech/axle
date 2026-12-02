// Reduces the Claude Agent SDK's published types to the part Axle's hooks use.
//
//   node claude-types.cjs <typescript module dir> <spec.json> <file.d.ts>...
//
// The spec is {consts: {<exported const>: [value, ...]}, types: {<type>: [field, ...]}}.
// For each const (a readonly tuple such as HOOK_EVENTS) it reports whether each listed
// value is in it; for each type alias or interface it reports each listed field as
// {present, optional, type}. A union type (AgentOutput) is read member by member: a field is
// present when any member has it, optional unless every member has it as required, and its
// type is the union of the members' types. A field written `name?` reports only presence
// and optionality, for a field Axle passes through whose values change often (the Agent
// tool's `model`). Prints JSON on stdout.
"use strict";
const fs = require("fs");
const path = require("path");

const [tsDir, specFile, ...files] = process.argv.slice(2);
const ts = require(path.resolve(tsDir));
const spec = JSON.parse(fs.readFileSync(specFile, "utf8"));

const program = ts.createProgram(files, {
  noEmit: true,
  skipLibCheck: true,
  target: ts.ScriptTarget.ES2022,
  module: ts.ModuleKind.ESNext,
  moduleResolution: ts.ModuleResolutionKind.Bundler,
  types: [],
});
const checker = program.getTypeChecker();
const flags = ts.TypeFormatFlags.NoTruncation | ts.TypeFormatFlags.UseSingleQuotesForStringLiteralType;

// Every top-level declaration of the given files, by name.
const decls = new Map();
for (const f of files) {
  const sf = program.getSourceFile(f);
  if (!sf) throw new Error(`cannot read ${f}`);
  sf.forEachChild((node) => {
    if (ts.isTypeAliasDeclaration(node) || ts.isInterfaceDeclaration(node)) {
      decls.set(node.name.text, node);
    } else if (ts.isVariableStatement(node)) {
      for (const d of node.declarationList.declarations) decls.set(d.name.getText(sf), d);
    }
  });
}

// A union's members sorted, without `undefined` (an optional field's `optional` says that).
const sortUnion = (s) =>
  [...new Set(s.split(" | "))].filter((m) => m !== "undefined").sort().join(" | ");

const out = { consts: {}, types: {} };

for (const [name, want] of Object.entries(spec.consts || {})) {
  const d = decls.get(name);
  let have = [];
  if (d) {
    const t = checker.getTypeAtLocation(d);
    const args = checker.isTupleType(t) ? checker.getTypeArguments(t) : [];
    have = args.filter((a) => a.isStringLiteral()).map((a) => a.value);
  }
  out.consts[name] = Object.fromEntries(want.map((v) => [v, d ? have.includes(v) : false]));
  if (!d) out.consts[name]._missing = true;
}

for (const [name, fields] of Object.entries(spec.types || {})) {
  const d = decls.get(name);
  if (!d) {
    out.types[name] = { _missing: true };
    continue;
  }
  const t = checker.getTypeAtLocation(d);
  const members = t.isUnion() && !(t.flags & ts.TypeFlags.Boolean) ? t.types : [t];
  const entry = {};
  for (const want of fields) {
    const field = want.replace(/\?$/, "");
    const withType = field === want;
    let present = false;
    let required = members.length > 0;
    const types = new Set();
    for (const m of members) {
      const p = checker.getPropertyOfType(m, field);
      if (!p) {
        required = false;
        continue;
      }
      present = true;
      if (p.flags & ts.SymbolFlags.Optional) required = false;
      const pt = checker.getTypeOfSymbolAtLocation(p, d);
      types.add(sortUnion(checker.typeToString(pt, d, flags)));
    }
    entry[field] = !present
      ? { present: false }
      : withType
        ? { present, optional: !required, type: [...types].sort().join(" / ") }
        : { present, optional: !required };
  }
  out.types[name] = entry;
}

process.stdout.write(JSON.stringify(out, null, 2) + "\n");
