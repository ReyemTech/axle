# Reduces Codex's app-server JSON Schema bundle to the part Axle uses.
#
#   jq -n --slurpfile b bundle.json --argjson spec "$SPEC" -f codex-schema.jq
#
# $b holds one or more bundles ({definitions: {...}}), merged left to right. $spec is
#   {methods: {<Union definition>: [method, ...]}, enums: {<Def>: [value, ...]},
#    paths: ["Def.step.step", ...]}
# `methods` and `enums` report each listed name as present or not, so a value Codex adds is
# no finding; one Axle relies on going away is.
# A path step is a property name, `[]` (array items) or `{key=value}` (the oneOf/anyOf
# branches whose `key` property is the constant `value`). A path with no steps is the
# definition itself. Every path reports {present, required, type}; `type` is a compact
# summary: a definition name, `string|null`, an enum's values.

def defs: reduce $b[] as $x ({}; . + ($x.definitions // {}));

def refname: sub("^#/definitions/"; "");

def deref($d):
  if type == "object" and has("$ref") then ($d[.["$ref"] | refname] // {}) | deref($d)
  else . end;

# The object-shaped alternatives of a node, through $ref, anyOf, oneOf and allOf.
def branches($d):
  deref($d)
  | if has("anyOf") or has("oneOf") or has("allOf") then
      ((.anyOf // []) + (.oneOf // []) + (.allOf // []))[] | branches($d)
    else . end;

def kind($d):
  if has("$ref") then .["$ref"] | refname
  elif has("enum") then .enum | map(tojson) | sort | join("|")
  elif has("const") then .const | tojson
  elif has("anyOf") or has("oneOf") then
    [((.anyOf // []) + (.oneOf // []))[] | kind($d)] | unique | join("|")
  elif has("allOf") then [.allOf[] | kind($d)] | unique | join("&")
  elif (.type | type) == "array" then .type | sort | join("|")
  else .type // "any" end;

def consts($d): deref($d) | (.enum // []) + (if has("const") then [.const] else [] end);

# One step from a list of nodes: {nodes, required}.
def step($d; $s):
  if $s == "[]" then
    {nodes: [.nodes[] | branches($d) | select(has("items")) | .items], required: .required}
  elif ($s | test("^\\{.+=.*\\}$")) then
    ($s | capture("^\\{(?<k>[^=]+)=(?<v>.*)\\}$")) as $f
    | {nodes: [.nodes[] | branches($d)
        | select(((.properties // {})[$f.k] // {}) | consts($d) | index($f.v) != null)],
       required: .required}
  else
    [.nodes[] | branches($d) | select((.properties // {}) | has($s))] as $hits
    | {nodes: [$hits[] | .properties[$s]],
       required: ($hits | length > 0 and all(.[]; (.required // []) | index($s) != null))}
  end;

def resolve($d; $path):
  ($path | split(".")) as $parts
  | if ($d | has($parts[0])) | not then {present: false}
    else
      reduce $parts[1:][] as $s ({nodes: [$d[$parts[0]]], required: true}; step($d; $s))
      | if (.nodes | length) == 0 then {present: false}
        else {present: true, required: .required, type: ([.nodes[] | kind($d)] | unique | join(" / "))}
        end
    end;

defs as $d
| {
    methods: ($spec.methods | with_entries(
      .key as $union
      | ([$d[$union].oneOf[]?.properties.method | (.enum // [.const])[]?]) as $have
      | .value |= (map(. as $n | {key: $n, value: ($have | index($n) != null)}) | from_entries))),
    enums: (($spec.enums // {}) | with_entries(
      .key as $def
      | ([$d[$def] // {} | consts($d)[]]) as $have
      | .value |= (map(. as $n | {key: $n, value: ($have | index($n) != null)}) | from_entries))),
    paths: ($spec.paths | map({key: ., value: resolve($d; .)}) | from_entries)
  }
