const { test: base, expect } = require("@playwright/test");
const { TOKEN } = require("./house.js");

const AUTH = { Authorization: `Bearer ${TOKEN}` };
const THERMOSTAT = "z2m.0x0c4314fffe000001.occupied_heating_setpoint";
const LOCK = "z2m.0x0c4314fffe000002.lock";
const BULB = "z2m.0x90fd9ffffe6494fc.state";

const test = base.extend({
  /** Whether the browser knows the token. */
  known: [true, { option: true }],
  page: async ({ page, known }, use) => {
    // Nothing may go wrong unseen, a breach of the security policy included.
    const problems = [];
    page.on("console", (message) => message.type() === "error" && problems.push(message.text()));
    page.on("pageerror", (error) => problems.push(String(error)));
    if (known) await page.addInitScript((token) => localStorage.setItem("casita.token", token), TOKEN);
    await page.goto("/");
    await expect(page.locator(`[data-id="${LOCK}"]`)).toBeVisible();
    await use(page);
    expect(problems).toEqual([]);
  },
});

const tile = (page, id) => page.locator(`[data-id="${id}"]`);
const commands = async (request) => (await (await request.get("/commands?limit=100")).json()).commands;

test("rooms show what the devices report", async ({ page }) => {
  await expect(page.getByRole("heading", { name: "Bathroom", exact: true })).toBeVisible();
  await expect(tile(page, "z2m.0x00124b002f8a11d2.temperature")).toContainText("21,5");
  await expect(tile(page, "z2m.0x0c4314fffe000001.running_state")).toContainText("Heizen");
  await expect(tile(page, "z2m.0x0c4314fffe000002.lock_state")).toContainText("Verriegelt");
});

test.describe("without the token", () => {
  test.use({ known: false });
  test("nothing is sent", async ({ page, request }) => {
    const before = (await commands(request)).length;
    await tile(page, "z2m.0x0c4314fffe000003.fan_state").click();
    await expect(page.getByRole("alert")).toContainText("API-Token");
    expect(await commands(request)).toHaveLength(before);
  });
});

test("a switch follows what the device says", async ({ page }) => {
  const fan = tile(page, "z2m.0x0c4314fffe000003.fan_state");
  await expect(fan).toHaveAttribute("aria-checked", "false");
  await fan.click();
  await expect(fan).toContainText("Warte auf das Gerät");
  await expect(fan).toHaveAttribute("aria-checked", "true");
});

test("a lamp is switched and dimmed", async ({ page }) => {
  const lamp = tile(page, BULB);
  await expect(lamp).toContainText("Ein, 50 %");
  const slider = lamp.getByRole("slider");
  await slider.focus();
  await slider.press("ArrowRight");
  await slider.press("ArrowRight");
  await expect(lamp).toContainText("Ein, 52 %");
  await lamp.getByRole("switch").click();
  await expect(lamp).toContainText("Aus");
});

test("a thermostat takes several taps as one command", async ({ page, request }) => {
  const thermostat = tile(page, THERMOSTAT);
  await expect(thermostat).toContainText("Solltemperatur 21 °C");
  const before = (await commands(request)).length;
  const warmer = thermostat.getByRole("button", { name: "wärmer" });
  await warmer.click();
  await warmer.click();
  await warmer.click();
  await expect(thermostat).toContainText("Solltemperatur 22,5 °C");
  await expect
    .poll(async () => (await (await request.get(`/entities/${THERMOSTAT}`)).json()).state.value)
    .toBe(22.5);
  expect(await commands(request)).toHaveLength(before + 1);
});

test("a door is only unlocked after a second yes", async ({ page, request }) => {
  const lock = tile(page, LOCK);
  const unlock = lock.getByRole("button", { name: "Entriegeln" });
  const before = (await commands(request)).length;
  page.once("dialog", (dialog) => dialog.dismiss());
  await unlock.click();
  expect(await commands(request)).toHaveLength(before);
  page.once("dialog", (dialog) => dialog.accept());
  await unlock.click();
  await expect(lock.locator(".doing")).toHaveText("Entriegelt");
  await lock.getByRole("button", { name: "Verriegeln" }).click();
  await expect(lock.locator(".doing")).toHaveText("Verriegelt");
});

test("a refusal says why", async ({ page }) => {
  // The dashboard does not know the thermostat's limits; the hub does.
  const answer = await page.request.post(`/entities/${THERMOSTAT}/command`, {
    headers: AUTH,
    data: { action: "set_temperature", temperature: 40 },
  });
  expect(answer.status()).toBe(502);
  expect((await answer.json()).error).toContain("4 to 35");
});

test("messages arrive and are counted", async ({ page, request }) => {
  await request.post("/push/test", { headers: AUTH });
  await page.goto("/#messages");
  await expect(page.getByText("Testbenachrichtigung von deinem Hub.").first()).toBeVisible();
});

for (const [name, viewport] of Object.entries({ phone: { width: 360, height: 740 }, desktop: { width: 1440, height: 900 } })) {
  test(`nothing sticks out on a ${name}`, async ({ page }) => {
    await page.setViewportSize(viewport);
    for (const view of ["", "#cameras", "#messages", "#more", "#automations", "#log", "#settings"]) {
      await page.goto(`/${view}`);
      const over = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
      expect(over, view).toBeLessThanOrEqual(0);
    }
  });
}
