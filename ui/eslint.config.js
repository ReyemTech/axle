import js from "@eslint/js";
import jsxA11y from "eslint-plugin-jsx-a11y";
import reactHooks from "eslint-plugin-react-hooks";
import { defineConfig, globalIgnores } from "eslint/config";
import globals from "globals";
import tseslint from "typescript-eslint";

// Native widgets look and behave differently in every browser and break the design system:
// outside src/components/ui/ every control is a primitive from there (AGENTS.md, Web UI).
const nativeWidgets = [
  {
    selector:
      "JSXOpeningElement[name.name=/^(select|dialog|details|summary|input|textarea|button)$/]",
    message:
      "Use the primitive from src/components/ui/ (Select, Dialog, Collapsible, Input, Textarea, Checkbox, RadioGroup, Switch, Button), not a native element.",
  },
  {
    selector: "JSXOpeningElement[name.name=/^[a-z]/] > JSXAttribute[name.name='title']",
    message:
      "No native title tooltips: use the Tooltip primitive, and put needed words in the page.",
  },
  {
    selector: "CallExpression[callee.name=/^(alert|confirm|prompt)$/]",
    message: "No browser dialogs: use ConfirmDialog or a Toast.",
  },
  {
    selector:
      "CallExpression[callee.object.name=/^(window|globalThis)$/][callee.property.name=/^(alert|confirm|prompt|fetch)$/]",
    message: "No browser dialogs (ConfirmDialog, Toast) and no fetch outside src/api/client.ts.",
  },
];

// Only the Markdown pattern sets HTML, and only the server's rendered (sanitised) markdown.
const rawHtml = {
  selector: "JSXAttribute[name.name='dangerouslySetInnerHTML']",
  message: "Render server markdown with the Markdown pattern; never set HTML anywhere else.",
};

export default defineConfig([
  globalIgnores([
    "dist/**",
    "coverage/**",
    "node_modules/**",
    "playwright-report/**",
    "test-results/**",
    "src/api/schema.ts",
  ]),
  js.configs.recommended,
  tseslint.configs.strictTypeChecked,
  tseslint.configs.stylisticTypeChecked,
  reactHooks.configs.flat["recommended-latest"],
  jsxA11y.flatConfigs.strict,
  {
    languageOptions: {
      globals: { ...globals.browser, ...globals.node },
      parserOptions: { projectService: true, tsconfigRootDir: import.meta.dirname },
    },
    rules: {
      "@typescript-eslint/no-explicit-any": "error",
      "@typescript-eslint/no-confusing-void-expression": ["error", { ignoreArrowShorthand: true }],
      "jsx-a11y/label-has-associated-control": [
        "error",
        { controlComponents: ["Checkbox", "Switch", "Input", "Textarea"], depth: 3 },
      ],
      "@typescript-eslint/restrict-template-expressions": ["error", { allowNumber: true }],
      "no-restricted-globals": [
        "error",
        {
          name: "fetch",
          message: "Only src/api/client.ts talks to the server; use the generated client.",
        },
      ],
      "no-restricted-syntax": ["error", ...nativeWidgets, rawHtml],
    },
  },
  {
    files: ["src/components/patterns/markdown.tsx"],
    rules: { "no-restricted-syntax": ["error", ...nativeWidgets] },
  },
  {
    // The primitives wrap the native elements and Base UI; the client is the one fetch.
    files: ["src/components/ui/**"],
    rules: { "no-restricted-syntax": "off" },
  },
  {
    files: ["src/api/client.ts"],
    rules: { "no-restricted-globals": "off" },
  },
  {
    // Layers: pages compose patterns; patterns compose primitives; only primitives (and the
    // app root's CSPProvider) touch Base UI.
    files: ["src/pages/**"],
    rules: {
      "no-restricted-imports": [
        "error",
        {
          patterns: [
            {
              group: ["@base-ui/*"],
              message: "Pages compose src/components/patterns/, never Base UI.",
            },
            {
              group: ["@/components/ui/*", "**/components/ui/*"],
              message: "Pages compose src/components/patterns/, never primitives.",
            },
          ],
        },
      ],
    },
  },
  {
    files: ["src/components/patterns/**", "src/dev/**", "src/api/**", "src/lib/**"],
    rules: {
      "no-restricted-imports": [
        "error",
        {
          patterns: [
            { group: ["@base-ui/*"], message: "Only src/components/ui/ imports Base UI." },
          ],
        },
      ],
    },
  },
  {
    files: ["*.config.{js,ts}", "scripts/**", "*.test.ts", "preview-proxy.ts"],
    ...tseslint.configs.disableTypeChecked,
  },
]);
