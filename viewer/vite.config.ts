import { defineConfig } from "vitest/config";

// The app is served from the bundle at run time; nothing is fetched from
// the network. Assets are never inlined as data: URLs so that the content
// security policy can stay at 'self'.
export default defineConfig({
  clearScreen: false,
  server: { port: 1420, strictPort: true, host: "127.0.0.1" },
  build: {
    target: "es2022",
    assetsInlineLimit: 0,
    sourcemap: false,
  },
  test: {
    environment: "node",
    include: ["src/**/*.test.ts"],
  },
});
