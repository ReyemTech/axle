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
      // Stable names, one chunk: src/ui/assets.rs hashes contents into the URL itself.
      assetsInlineLimit: 0,
      cssCodeSplit: false,
      // One bundle on purpose; revisit splitting past about 300 KB gzipped.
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
