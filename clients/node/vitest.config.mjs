import { defineConfig } from "vitest/config";

export default defineConfig({
  test: {
    globalSetup: ["./test/global-setup.mjs"],
    // Each test talks to one shared server; the driver itself is not thread-safe
    // across files, and the suite is small, so run files one at a time.
    fileParallelism: false,
    testTimeout: 30_000,
  },
});
