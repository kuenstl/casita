// Starts the pretend house and a hub that may switch it.
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const TOKEN = "0123456789abcdef0123";
const PORTS = [18883, 18081, 18082, 18083];

const target = path.join(process.env.CARGO_TARGET_DIR || path.join(__dirname, "..", "target"), "debug");

async function until(what, check) {
  for (let tries = 0; tries < 100; tries++) {
    if (await check()) return;
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  throw new Error(`timed out waiting for ${what}`);
}

module.exports = async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "casita-web-"));
  const simulator = spawn(path.join(target, "examples", "simulator"), PORTS.map(String));
  let config = "";
  simulator.stdout.on("data", (data) => (config += data));
  simulator.stderr.resume();
  await until("the simulator", () => config.includes("[[group]]") && config.endsWith("\n"));
  // Its rules would switch things while the tests look at them.
  config = config
    .replace("read_only = true", "read_only = false")
    .replace(/\[\[automation\]\][^]*?(?=\[dashboard\])/, "");
  const file = path.join(dir, "casita.toml");
  fs.writeFileSync(
    file,
    `${config}\n[api]\nlisten = "127.0.0.1:18080"\n[history]\npath = ${JSON.stringify(path.join(dir, "casita.db"))}\n`,
  );
  const log = fs.openSync(path.join(dir, "casita.log"), "w");
  const hub = spawn(path.join(target, "casita"), ["--config", file], {
    env: { ...process.env, CASITA_API_TOKEN: TOKEN },
    stdio: ["ignore", log, log],
  });
  const stop = () => {
    hub.kill();
    simulator.kill();
    fs.rmSync(dir, { recursive: true, force: true });
  };
  try {
    await until("the hub", async () => {
      const lock = await fetch("http://127.0.0.1:18080/entities/z2m.0x0c4314fffe000002.lock").catch(() => null);
      return lock && lock.ok && (await lock.json()).available;
    });
  } catch (error) {
    error.message += `\n${fs.readFileSync(path.join(dir, "casita.log"))}`;
    stop();
    throw error;
  }
  return stop;
};
module.exports.TOKEN = TOKEN;
