// Needs the programs: cargo build --bin casita --example simulator
const { defineConfig } = require("@playwright/test");

module.exports = defineConfig({
  testMatch: "*.spec.js",
  // All tests share one pretend house.
  workers: 1,
  timeout: 30_000,
  forbidOnly: Boolean(process.env.CI),
  use: {
    baseURL: "http://127.0.0.1:18080",
    locale: "de-AT",
    // The browser of the machine, instead of downloading one.
    ...(process.env.CHROMIUM ? { launchOptions: { executablePath: process.env.CHROMIUM } } : { channel: "chrome" }),
  },
  globalSetup: "./house.js",
});
