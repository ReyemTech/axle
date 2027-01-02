/// <reference types="vitest/config" />
import { fileURLToPath } from "node:url";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, loadEnv } from "vite";
import { PAGE_CSP, allowedHosts, previewProxy } from "./preview-proxy.ts";

const here = fileURLToPath(new URL(".", import.meta.url));

export default defineConfig(({ mode }) => {
  // AXL_-prefixed variables for the proxy only; client code sees VITE_ ones alone.
  const env = loadEnv(mode, process.env.AXL_PREVIEW_ENV_DIR ?? here, "AXL_");
  const proxy = previewProxy(env);
  return {
    base: "/ui/",
    plugins: [react(), tailwindcss()],
    resolve: { alias: { "@": fileURLToPath(new URL("./src", import.meta.url)) } },
    build: {
      // Stable names, one chunk: src/ui/assets.rs hashes contents into the URL itself
      // (build.rs embeds every file here). No code splitting: a lazy chunk imports the entry
      // by its plain name, a second copy of the app beside the hashed one. The gallery is
      // left out instead unless VITE_GALLERY=1 (the preview and the Playwright build).
      assetsInlineLimit: 0,
      cssCodeSplit: false,
      chunkSizeWarningLimit: 1000,
      rolldownOptions: {
        output: {
          entryFileNames: "app.js",
          assetFileNames: (info) =>
            info.names.some((n) => n.endsWith(".css")) ? "app.css" : "[name][extname]",
          codeSplitting: false,
        },
      },
    },
    // Relative links from app.css (`url(./font.woff2)`): the server serves the bundle under
    // /ui/static/react/ and rewrites each to its hashed name; the preview serves it at /ui/.
    experimental: {
      renderBuiltUrl: (_file: string, { hostType }: { hostType: string }) =>
        hostType === "css" ? { relative: true } : undefined,
    },
    server: { proxy },
    preview: {
      proxy,
      headers: { "Content-Security-Policy": PAGE_CSP },
      allowedHosts: allowedHosts(env),
    },
    test: {
      environment: "jsdom",
      setupFiles: ["src/test/setup.ts"],
      include: ["src/**/*.test.{ts,tsx}", "*.test.ts"],
      coverage: {
        provider: "v8",
        include: ["src/components/**", "src/api/**", "src/lib/**"],
        exclude: ["src/api/schema.ts", "**/*.test.{ts,tsx}"],
        thresholds: { statements: 90, lines: 90, functions: 90, branches: 85 },
      },
    },
  };
});
