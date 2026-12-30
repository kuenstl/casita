// casita dashboard. Plain JavaScript, no build step, no dependencies.
// Everything shown is what the hub reports; nothing is assumed.
"use strict";

const $ = (id) => document.getElementById(id);
const TOKEN_KEY = "casita.token";
// Time of the newest message this browser has shown.
const SEEN_KEY = "casita.seen";
const LOCALE = "de";
const SVG = "http://www.w3.org/2000/svg";

const state = {
  entities: new Map(),
  rooms: [],
  // covers that are moved together: { name, entities }
  groups: [],
  health: null,
  runs: [],
  online: false,
  // entity id -> timer, while a command waits for the device to report
  pending: new Map(),
  // id of the cover whose slider is being dragged
  dragging: null,
  // "<adapter>.<device>" -> what can be controlled on it
  controls: new Map(),
  view: "home",
  // how far down the home view was when it was left
  homeScroll: 0,
  // name of the room jumped to, until the reader scrolls on
  jumped: null,
  cameras: [],
  // the last attempt to connect failed
  unreachable: false,
};

// ---------- small helpers ----------

/** Builds an element. Text always goes in as text, never as HTML. */
function h(tag, attrs = {}, ...children) {
  const el = tag === "svg" || attrs.svg ? document.createElementNS(SVG, tag) : document.createElement(tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (key === "svg" || value === false || value == null) continue;
    if (key.startsWith("on")) el.addEventListener(key.slice(2), value);
    else if (key === "text") el.textContent = value;
    else el.setAttribute(key, value === true ? "" : value);
  }
  el.append(...children.filter((child) => child != null));
  return el;
}

/** Over the plain home network the hub only shows; it takes the token only through Tailscale. */
const onlyShows = () => Boolean(state.health && state.health.control === false);
const storedToken = () => localStorage.getItem(TOKEN_KEY) || "";
/** The token, once the hub has said that it takes it here. Until then it is not sent. */
const token = () => (state.health && !onlyShows() ? storedToken() : "");

class ApiError extends Error {
  constructor(status, body) {
    super((body && body.error) || `Der Hub hat mit ${status} geantwortet`);
    this.status = status;
    this.code = body && body.code;
  }
}

async function api(path, { method = "GET", body, auth = false } = {}) {
  const headers = {};
  if (body !== undefined) headers["Content-Type"] = "application/json";
  if (auth) headers.Authorization = `Bearer ${token()}`;
  let response;
  try {
    response = await fetch(path, { method, headers, body: body === undefined ? undefined : JSON.stringify(body) });
  } catch {
    throw new Error("Der Hub ist nicht erreichbar");
  }
  const data = await response.json().catch(() => null);
  if (!response.ok) throw new ApiError(response.status, data);
  return data;
}

let toastTimer;
function hideToast() {
  clearTimeout(toastTimer);
  $("toast").hidden = true;
}

/** A short message. Confirmations leave by themselves. */
function toast(message, { stay = false } = {}) {
  const el = $("toast");
  $("toast-text").textContent = message;
  el.classList.toggle("problem", stay);
  el.hidden = false;
  clearTimeout(toastTimer);
  if (!stay) toastTimer = setTimeout(hideToast, 5000);
}

/** Something went wrong: stays until dismissed or until something works. */
const problem = (message) => toast(message, { stay: true });

function explain(error) {
  if (error.status === 401) return "Das API-Token fehlt oder ist falsch. Bitte unter „Mehr“ in den Einstellungen prüfen.";
  if (error.code === "read_only") return "Der Hub ist im Nur-Lese-Modus und sendet keine Befehle.";
  if (error.code === "tailscale_only") return "Steuern geht nur über die Tailscale-Adresse des Hubs.";
  if (error.code === "unavailable") return "Das Gerät ist gerade nicht erreichbar.";
  if (error.code === "timeout") return "Das Gerät hat nicht rechtzeitig geantwortet.";
  return error.message;
}

const timeFormat = new Intl.DateTimeFormat(LOCALE, { hour: "2-digit", minute: "2-digit" });
const dayTimeFormat = new Intl.DateTimeFormat(LOCALE, {
  weekday: "short",
  day: "numeric",
  month: "short",
  hour: "2-digit",
  minute: "2-digit",
});
const dayFormat = new Intl.DateTimeFormat(LOCALE, { weekday: "short", day: "numeric" });

function ago(ms) {
  if (!ms) return "nie";
  const seconds = Math.max(0, (Date.now() - ms) / 1000);
  if (seconds < 60) return "gerade eben";
  if (seconds < 3600) return `vor ${Math.floor(seconds / 60)} Min.`;
  if (seconds < 86400) return `vor ${Math.floor(seconds / 3600)} Std.`;
  return dayTimeFormat.format(ms);
}

function number(value) {
  const digits = Math.abs(value) >= 100 ? 0 : 1;
  return value.toLocaleString(LOCALE, { maximumFractionDigits: digits });
}

const ACTION_WORDS = {
  turn_on: "Einschalten",
  turn_off: "Ausschalten",
  toggle: "Umschalten",
  open: "Öffnen",
  close: "Schließen",
  stop: "Stopp",
  set_position: "Position setzen",
  play: "Radio einschalten",
  set_volume: "Lautstärke setzen",
  set_source: "Quelle wählen",
  set_brightness: "Helligkeit setzen",
  set_temperature: "Solltemperatur setzen",
  lock: "Verriegeln",
  unlock: "Entriegeln",
};

// What thermostats, locks and fans report, where it is one of a few words.
const STATE_WORDS = {
  off: "Aus",
  on: "Ein",
  auto: "Automatik",
  heat: "Heizen",
  cool: "Kühlen",
  idle: "Ruht",
  low: "Niedrig",
  medium: "Mittel",
  high: "Hoch",
  locked: "Verriegelt",
  unlocked: "Entriegelt",
  not_fully_locked: "Nicht ganz verriegelt",
};

/** What an entity's state reads as: { value, unit } */
function reading(entity) {
  const s = entity.state;
  if (!s) return { value: "Noch kein Messwert" };
  switch (s.kind) {
    case "switch":
      return { value: s.on ? "Ein" : "Aus" };
    case "light":
      return { value: s.on ? (s.brightness == null ? "Ein" : `Ein, ${s.brightness} %`) : "Aus" };
    case "lock":
      return { value: s.locked ? "Verriegelt" : "Entriegelt" };
    case "binary_sensor":
      if (ALARMS.has(classOf(entity))) return { value: s.on ? "Alarm" : "Kein Alarm" };
      return { value: s.on ? "Ja" : "Nein" };
    case "cover": {
      const words = { open: "Offen", closed: "Geschlossen", opening: "Öffnet", closing: "Schließt", stopped: "Angehalten" };
      const settled = s.motion === "stopped" || s.motion === "open";
      const partly = settled && s.position != null && s.position > 0 && s.position < 100;
      return { value: partly ? `${s.position} % offen` : words[s.motion] };
    }
    case "sensor":
      return typeof s.value === "number"
        ? { value: number(s.value), unit: entity.unit }
        : { value: STATE_WORDS[s.value] || String(s.value) };
    default:
      return { value: "?" };
  }
}

/** No commands from here: controls show their state but cannot be used. */
const readOnly = () => Boolean(state.health && state.health.read_only) || onlyShows();

const isOn = (entity) => Boolean(entity.state && entity.state.on);

// Yes/no sensors whose "yes" means danger.
const ALARMS = new Set(["smoke", "gas", "carbon_monoxide", "water_leak"]);
/** What a sensor measures: its class, or else the last part of its id. */
const classOf = (entity) =>
  entity.class || entity.id.slice(entity.id.lastIndexOf(".") + 1).replace(/^[a-z]+_\d+_/, "");
const isAlarm = (entity) =>
  entity.kind === "binary_sensor" && entity.available && isOn(entity) && ALARMS.has(classOf(entity));
const can = (entity, action) => (entity.commands || []).includes(action);
const isNumeric = (entity) => entity.kind === "sensor" && entity.state && typeof entity.state.value === "number";

// ---------- commands ----------

function setPending(id, on) {
  clearTimeout(state.pending.get(id));
  if (on) {
    // The device normally reports within a second or two. If it stays
    // silent, stop waiting; the tile keeps showing the last report.
    state.pending.set(id, setTimeout(() => setPending(id, false), 8000));
  } else {
    state.pending.delete(id);
  }
  renderTile(id);
}

const command = (entity, body) => commandAll([entity], body);

/** The same command to several devices at once. Each answers for itself. */
async function commandAll(entities, body) {
  if (!state.health) return problem("Der Hub ist noch nicht verbunden.");
  if (!token()) {
    problem("Zum Steuern der Geräte das API-Token unter „Mehr“ in den Einstellungen eintragen.");
    return;
  }
  // What went wrong -> the names of the devices where it did
  const failed = new Map();
  await Promise.all(
    entities.map(async (entity) => {
      setPending(entity.id, true);
      try {
        await api(`/entities/${entity.id}/command`, { method: "POST", body, auth: true });
      } catch (error) {
        setPending(entity.id, false);
        const reason = explain(error);
        failed.set(reason, [...(failed.get(reason) || []), nameOf(entity)]);
      }
    }),
  );
  if (failed.size) problem([...failed].map(([reason, names]) => `${names.join(", ")}: ${reason}`).join(" "));
  else if ($("toast").classList.contains("problem")) hideToast();
}

let positionTimer;
let positionSend = null;
/** Whose command is waiting. */
let positionFor = null;

function sendPositionNow() {
  clearTimeout(positionTimer);
  const send = positionSend;
  positionSend = null;
  if (send) send();
}

function sendSoon(entity, body) {
  // Another device's command is not replaced by this one.
  if (positionFor !== entity.id) sendPositionNow();
  positionFor = entity.id;
  clearTimeout(positionTimer);
  positionSend = () => {
    state.dragging = null;
    command(entity, body);
  };
  positionTimer = setTimeout(sendPositionNow, 700);
}

// ---------- home view ----------

const deviceOf = (id) => id.slice(0, id.lastIndexOf("."));

/** Splits "bathroom Humidity" into the device and what is measured. */
function label(entity) {
  const device = (entity.device && entity.device.name) || "";
  const name = entity.name;
  if (device && name.length > device.length && name.toLowerCase().startsWith(device.toLowerCase())) {
    const what = name.slice(device.length).trim();
    if (what) return { device, what: german(what) };
  }
  return { what: name };
}

// The hub names measurements in English ("power", "Humidity", "Switch 1").
const WORDS = {
  action: "Aktion",
  battery: "Batterie",
  bolt: "Riegel",
  fan: "Ventilator",
  heating: "Heizung",
  lock: "Schloss",
  mode: "Modus",
  speed: "Stufe",
  "target temperature": "Solltemperatur",
  "target cooling temperature": "Solltemperatur Kühlen",
  "battery low": "Batterie schwach",
  "carbon monoxide": "Kohlenmonoxid",
  fault: "Störung",
  gas: "Gas",
  smoke: "Rauch",
  source: "Quelle",
  tamper: "Sabotage",
  "water leak": "Wasserleck",
  contact: "Kontakt",
  cover: "Rollladen",
  current: "Strom",
  energy: "Energie",
  humidity: "Luftfeuchtigkeit",
  illuminance: "Helligkeit",
  input: "Eingang",
  light: "Licht",
  linkquality: "Signalqualität",
  motion: "Bewegung",
  occupancy: "Anwesenheit",
  person: "Person",
  power: "Leistung",
  pressure: "Luftdruck",
  rain: "Regen",
  "rain next hour": "Regen nächste Stunde",
  switch: "Schalter",
  temperature: "Temperatur",
  voltage: "Spannung",
  volume: "Lautstärke",
};

function german(what) {
  const whole = WORDS[what.toLowerCase()];
  if (whole) return whole;
  // "Switch Kitchen 0 power": the first and the last word are the hub's.
  const words = what.split(" ");
  for (const i of new Set([0, words.length - 1])) {
    const known = WORDS[words[i].toLowerCase()];
    if (known) words[i] = known;
  }
  const text = words.join(" ");
  return text[0].toUpperCase() + text.slice(1);
}

/** The entity's name as shown: device first, then what it is. */
function nameOf(entity) {
  const { device, what } = label(entity);
  return device ? `${device} ${what}` : what;
}

/** The control a reading belongs to, on a device that has any. */
function controlOf(entity) {
  const controls = state.controls.get(deviceOf(entity.id)) || [];
  const named = controls.filter((control) => entity.name.startsWith(`${control.name} `));
  if (named.length) return named.reduce((a, b) => (b.name.length > a.name.length ? b : a));
  return controls.length === 1 ? controls[0] : null;
}

/** What a reading measures, without repeating what stands above it. */
function measured(entity) {
  const control = controlOf(entity);
  if (control && entity.name.startsWith(`${control.name} `)) return german(entity.name.slice(control.name.length + 1));
  const { device, what } = label(entity);
  // "Eingang Test Name 0" on the device "Test Name"
  return device ? what.replace(` ${device} `, " ") : what;
}

/** The second part of a control's name, if it says more than its kind. */
function partOf(entity) {
  const { device, what } = label(entity);
  if (!device) return "";
  const alone = (state.controls.get(deviceOf(entity.id)) || []).length < 2;
  // "Schalter Test Name 0" on the device "Test Name" says nothing new.
  const rest = what.toLowerCase().replace(device.toLowerCase(), "").replace(/\s+/g, " ").trim();
  return alone && /^(schalter|licht|rollladen|ventilator|schloss)( 0)?$/.test(rest) ? "" : what;
}

function heading(entity, tag) {
  const { device, what } = label(entity);
  const part = partOf(entity);
  return h(tag, { class: "name" }, device || what, part ? h("span", { class: "part", text: ` ${part}` }) : null);
}

/** A window with the blind drawn as far down as the device reports. */
function windowDrawing(entity) {
  const s = entity.state;
  const open = s && (s.position ?? { open: 100, closed: 0 }[s.motion]);
  const drawing = h(
    "svg",
    { class: "window", viewBox: "0 0 44 52", width: 44, height: 52, "aria-hidden": "true" },
    h("path", { svg: true, class: "bars", d: "M22 4v44M4 20h36" }),
    h("path", { svg: true, class: "frame", d: "M3 3h38v46H3z" }),
  );
  if (open == null) return drawing;
  const drop = (44 * (100 - open)) / 100;
  drawing.append(h("rect", { svg: true, class: "blind", x: 4, y: 4, width: 36, height: drop }));
  for (let y = 9; y < 4 + drop; y += 5) {
    drawing.append(h("line", { svg: true, class: "slat", x1: 4, x2: 40, y1: y, y2: y }));
  }
  return drawing;
}

/** Never heard from, and not reachable now. */
const isSilent = (entity) => !entity.available && !entity.state;

/** One entity as it is shown: a switch, a cover or a reading. */
function tile(entity) {
  let { value, unit } = reading(entity);
  // Nothing to show and no way to get it: say that once.
  const silent = isSilent(entity);
  if (silent) value = "Nicht verfügbar";
  const pending = state.pending.has(entity.id);
  const classes = [entity.kind];
  if (!entity.available) classes.push("away");
  if (!entity.state) classes.push("blank");
  if (isOn(entity) && entity.kind !== "binary_sensor") classes.push("lit");
  if (pending) classes.push("pending");
  if (isAlarm(entity)) classes.push("alarm");
  const attrs = (kind) => ({ class: [kind, ...classes].join(" "), "data-id": entity.id });
  const doing = () =>
    h("span", {
      class: "doing",
      text: pending ? "Warte auf das Gerät" : entity.available || silent ? value : `${value}, nicht verfügbar`,
    });

  if (isTap(entity)) {
    const button = (own) => h(
      "button",
      {
        ...own,
        type: "button",
        role: "switch",
        "aria-label": nameOf(entity),
        "aria-checked": String(isOn(entity)),
        // Not `disabled`: the keyboard must still be able to land on it
        // to learn that it is unavailable.
        "aria-disabled": entity.available ? null : "true",
        "aria-readonly": readOnly() ? "true" : null,
        onclick: () => {
          if (!entity.available) toast(`${nameOf(entity)} ist gerade nicht erreichbar.`);
          else if (!readOnly()) command(entity, { action: isOn(entity) ? "turn_off" : "turn_on" });
        },
      },
      heading(entity, "span"),
      doing(),
      h("span", { class: "toggle" }),
    );
    if (!can(entity, "set_brightness")) return button(attrs("device"));
    const { class: classes, ...rest } = attrs("dimmer");
    return h("div", { class: classes, ...rest }, button({ class: classes.replace("dimmer", "device") }), brightnessSlider(entity));
  }

  if (entity.kind === "lock") {
    const button = (action, text) =>
      can(entity, action)
        ? h("button", {
            type: "button",
            text,
            "aria-label": `${nameOf(entity)}: ${text}`,
            disabled: !entity.available || readOnly(),
            onclick: () => {
              // A slip of the finger must not open the door.
              if (action === "unlock" && !confirm(`${nameOf(entity)} wirklich entriegeln?`)) return;
              command(entity, { action });
            },
          })
        : null;
    return h(
      "div",
      attrs("device"),
      heading(entity, "h3"),
      doing(),
      h("div", { class: "controls" }, button("lock", "Verriegeln"), button("unlock", "Entriegeln")),
    );
  }

  if (entity.kind === "cover") {
    const button = (action, label) =>
      can(entity, action)
        ? h("button", {
            type: "button",
            text: label,
            "aria-label": `${nameOf(entity)}: ${label}`,
            disabled: !entity.available || readOnly(),
            onclick: () => command(entity, { action }),
          })
        : null;
    const position = entity.state && entity.state.position;
    let slider = null;
    if (can(entity, "set_position")) {
      const input = h("input", {
        type: "range",
        min: 0,
        max: 100,
        step: 5,
        value: position == null ? 0 : position,
        disabled: !entity.available || readOnly(),
        "aria-valuetext": position == null ? "unbekannt" : `${position} % offen`,
        // Not redrawn while the slider is in use.
        onpointerdown: () => (state.dragging = entity.id),
        onpointercancel: () => (state.dragging = null),
        oninput: (event) => {
          state.dragging = entity.id;
          event.target.closest(".device").querySelector(".doing").textContent = `Position: ${event.target.value} % offen`;
          event.target.style.setProperty("--fill", `${event.target.value}%`);
        },
        // One command for where the slider ends up: arrow keys fire
        // a change per step, and each command would start the motor.
        onchange: (event) => sendSoon(entity, { action: "set_position", position: Number(event.target.value) }),
        onblur: () => sendPositionNow(),
      });
      input.style.setProperty("--fill", `${position || 0}%`);
      slider = h(
        "label",
        { class: "slider" },
        h("span", { class: "sr-only", text: "Position" }),
        input,
      );
    }
    return h(
      "div",
      attrs("device"),
      heading(entity, "h3"),
      doing(),
      windowDrawing(entity),
      h("div", { class: "controls" }, button("open", "Öffnen"), button("stop", "Stopp"), button("close", "Schließen")),
      slider,
    );
  }

  if (can(entity, "set_source")) return sourceChoice(entity, attrs("setting"));
  if (can(entity, "set_volume")) return volumeSlider(entity, attrs("setting"));
  if (can(entity, "set_temperature")) return temperatureSteps(entity, attrs("setting"));

  // Everything else is only read. A number opens its history.
  const numeric = isNumeric(entity);
  return h(
    numeric ? "button" : "div",
    {
      ...attrs("reading"),
      ...(numeric && {
        type: "button",
        "aria-label": `${nameOf(entity)}: ${value}${unit ? ` ${unit}` : ""}${entity.available ? "" : ", nicht verfügbar"}. Verlauf anzeigen`,
        onclick: () => openChart(entity.id),
      }),
    },
    h(
      "span",
      { class: "value" },
      h("span", { class: "figure", text: value }),
      unit ? h("span", { class: "unit-sign", text: ` ${unit}` }) : null,
    ),
    h("span", { class: "what", text: measured(entity) }),
    entity.available || silent ? null : h("span", { class: "status", text: "Nicht verfügbar" }),
  );
}

// What a radio can be switched to; the hub knows these two by name.
const SOURCES = { internet_radio: "Internetradio", spotify: "Spotify" };

/** Two buttons, the playing source pressed. Any other source is named. */
function sourceChoice(entity, attrs) {
  const now = entity.state && entity.state.value;
  return h(
    "div",
    { ...attrs, role: "group", "aria-label": nameOf(entity) },
    h(
      "div",
      { class: "controls choice" },
      ...Object.entries(SOURCES).map(([source, text]) =>
        h("button", {
          type: "button",
          text,
          "aria-pressed": String(entity.available && now === source),
          disabled: !entity.available || readOnly(),
          onclick: () => now !== source && command(entity, { action: "set_source", input: source }),
        }),
      ),
    ),
    now && !SOURCES[now] ? h("p", { class: "hint", text: `Gerade: ${now}` }) : null,
  );
}

function volumeSlider(entity, attrs) {
  const volume = (entity.state && entity.state.value) ?? 0;
  const words = (percent) => `Lautstärke ${percent} %`;
  const input = h("input", {
    type: "range",
    min: 0,
    max: 100,
    step: 1,
    value: volume,
    disabled: !entity.available || readOnly(),
    "aria-label": nameOf(entity),
    "aria-valuetext": `${volume} %`,
    onpointerdown: () => (state.dragging = entity.id),
    onpointercancel: () => (state.dragging = null),
    oninput: (event) => {
      state.dragging = entity.id;
      event.target.closest(".setting").querySelector(".what").textContent = words(event.target.value);
      event.target.style.setProperty("--fill", `${event.target.value}%`);
    },
    onchange: (event) => sendSoon(entity, { action: "set_volume", volume: Number(event.target.value) }),
    onblur: () => sendPositionNow(),
  });
  input.style.setProperty("--fill", `${volume}%`);
  return h(
    "div",
    attrs,
    h("span", { class: "what", text: entity.state ? words(volume) : "Lautstärke unbekannt" }),
    h("div", { class: "slider" }, input),
  );
}

function brightnessSlider(entity) {
  const brightness = (entity.state && entity.state.brightness) ?? 0;
  const input = h("input", {
    type: "range",
    min: 1,
    max: 100,
    step: 1,
    value: brightness,
    disabled: !entity.available || readOnly(),
    "aria-label": `${nameOf(entity)}: Helligkeit`,
    "aria-valuetext": `${brightness} %`,
    onpointerdown: () => (state.dragging = entity.id),
    onpointercancel: () => (state.dragging = null),
    oninput: (event) => {
      state.dragging = entity.id;
      event.target.closest(".dimmer").querySelector(".doing").textContent = `Helligkeit: ${event.target.value} %`;
      event.target.style.setProperty("--fill", `${event.target.value}%`);
    },
    onchange: (event) => sendSoon(entity, { action: "set_brightness", brightness: Number(event.target.value) }),
    onblur: () => sendPositionNow(),
  });
  input.style.setProperty("--fill", `${brightness}%`);
  return h("div", { class: "slider" }, input);
}

/** Half a degree at a time. The thermostat knows its limits and says so. */
function temperatureSteps(entity, attrs) {
  const now = entity.state && entity.state.value;
  const shown = (degrees) => `${measured(entity)} ${number(degrees)} °C`;
  let wanted = now;
  const step = (by, text) =>
    h("button", {
      type: "button",
      text: by < 0 ? "−" : "+",
      "aria-label": `${nameOf(entity)}: ${text}`,
      disabled: !entity.available || readOnly() || typeof now !== "number",
      onclick: (event) => {
        // Several taps are one command, for where they end up.
        state.dragging = entity.id;
        wanted = Math.round(wanted * 2 + by) / 2;
        event.target.closest(".setting").querySelector(".what").textContent = shown(wanted);
        sendSoon(entity, { action: "set_temperature", temperature: wanted });
      },
    });
  return h(
    "div",
    attrs,
    h("span", { class: "what", role: "status", text: typeof now === "number" ? shown(now) : `${measured(entity)} unbekannt` }),
    h("div", { class: "controls" }, step(-1, "kälter"), step(1, "wärmer")),
  );
}

/** They have a control of their own under the device's. */
const isSetting = (entity) => ["set_source", "set_volume", "set_temperature"].some((action) => can(entity, action));

/** Switched by a tap. */
const isTap = (entity) => (entity.kind === "switch" || entity.kind === "light") && can(entity, "toggle");

/** What a room shows: each control with its own readings under
    it, then the readings that belong to no control, by device. */
function units(entities) {
  const isControl = (entity) => entity.kind === "cover" || entity.kind === "lock" || isTap(entity);
  const blocks = new Map();
  for (const entity of entities) {
    const control = isControl(entity) ? entity : controlOf(entity);
    const owner = control && isControl(control) && entities.includes(control) ? control : null;
    const key = owner ? owner.id : deviceOf(entity.id);
    if (!blocks.has(key)) blocks.set(key, { control: owner, readings: [] });
    if (entity !== owner) blocks.get(key).readings.push(entity);
  }
  return [...blocks.values()].map(({ control, readings }) => {
    const named = !control && readings.map(label).find((part) => part.device);
    // Readings that never came are named in one line. When one arrives it
    // has no place yet, and the rooms are drawn again.
    const missing = readings.filter(isSilent).map(measured);
    const known = readings.filter((entity) => !isSilent(entity));
    const settings = known.filter(isSetting);
    const plain = known.filter((entity) => !isSetting(entity));
    return h(
      "div",
      { class: "unit" },
      control ? tile(control) : named ? h("h3", { class: "name", text: named.device }) : null,
      ...settings.map(tile),
      plain.length ? h("div", { class: control ? "readings" : "readings main" }, ...plain.map(tile)) : null,
      missing.length ? h("p", { class: "missing", text: `Nicht verfügbar: ${[...new Set(missing)].join(", ")}` }) : null,
    );
  });
}

function renderTile(id) {
  if (state.groups.some((group) => group.entities.includes(id))) renderGroups();
  const old = document.querySelector(`[data-id="${CSS.escape(id)}"]`);
  const entity = state.entities.get(id);
  if (!old || !entity) return false;
  // Do not pull a slider out from under a finger; it is redrawn on release.
  if (state.dragging === id) return true;
  // Keep keyboard focus on the same control across the redraw.
  const controls = (root) => [root, ...root.querySelectorAll("button, input")];
  const focused = controls(old).indexOf(document.activeElement);
  const fresh = tile(entity);
  old.replaceWith(fresh);
  if (focused >= 0) controls(fresh)[focused]?.focus();
  showAlarms();
  markRooms();
  return true;
}

/** Names every sensor in alarm at the top of every view. */
function showAlarms() {
  const names = [...state.entities.values()].filter(isAlarm).map(nameOf).sort().join(", ");
  const text = names && `Alarm: ${names}`;
  // Only touch it on a change, so a screen reader announces it once.
  if ($("alarm").textContent !== text) $("alarm").textContent = text;
  $("alarm").hidden = !names;
}

// ---------- groups of covers ----------

/** What the covers of a group do, as far as they have reported. */
function groupReading(covers) {
  const all = (is) => covers.every((entity) => entity.state && is(entity.state));
  const some = (motion) => covers.some((entity) => entity.available && entity.state && entity.state.motion === motion);
  const isClosed = (s) => s.motion === "closed" || s.position === 0;
  const away = covers.filter((entity) => !entity.available).length;
  const [opening, closing] = [some("opening"), some("closing")];
  let words;
  if (opening || closing) words = opening && closing ? "In Bewegung" : opening ? "Öffnet" : "Schließt";
  // Only while nothing moves: one that is there already never reports.
  else if (covers.some((entity) => state.pending.has(entity.id))) return "Warte auf die Geräte";
  else if (all(isClosed)) words = "Alle geschlossen";
  else if (all((s) => s.position === 100 || (s.motion === "open" && s.position == null))) words = "Alle offen";
  else words = `${covers.filter((entity) => entity.state && isClosed(entity.state)).length} von ${covers.length} geschlossen`;
  return away ? `${words}, ${away} nicht verfügbar` : words;
}

function groupTile(group) {
  const covers = group.entities.map((id) => state.entities.get(id)).filter(Boolean);
  const button = (action, label) => {
    const able = covers.filter((entity) => can(entity, action));
    return able.length
      ? h("button", {
          type: "button",
          text: label,
          "aria-label": `${group.name}, alle: ${label}`,
          disabled: readOnly() || !able.some((entity) => entity.available),
          // Also to those that are away: the answer names them.
          onclick: () => commandAll(able, { action }),
        })
      : null;
  };
  return h(
    "div",
    { class: "device cover group" },
    h("h2", { class: "name", text: group.name }),
    h("span", {
      class: "doing",
      text: covers.length ? groupReading(covers) : "Hier ist noch kein Rollladen. Die Gruppe in casita.toml prüfen.",
    }),
    covers.length
      ? h("div", { class: "controls" }, button("open", "Öffnen"), button("stop", "Stopp"), button("close", "Schließen"))
      : null,
  );
}

function renderGroups() {
  const container = $("groups");
  container.hidden = !state.groups.length;
  // Keep keyboard focus on the same button across the redraw.
  const buttons = () => [...container.querySelectorAll("button")];
  const focused = buttons().indexOf(document.activeElement);
  container.replaceChildren(...state.groups.map(groupTile));
  if (focused >= 0) buttons()[focused]?.focus();
}

// ---------- the bar of rooms ----------

const roomName = (room) => (room.name === "Other" ? "Sonstiges" : room.name);

/** One button per room. Not links: jumping is no page to go back to. */
function renderRoomBar() {
  const bar = $("room-bar");
  const names = state.rooms.map(roomName);
  // Left alone while the rooms stay the same, to keep focus and position.
  if (JSON.stringify(names) !== bar.dataset.names) {
    bar.dataset.names = JSON.stringify(names);
    bar.replaceChildren(
      ...names.map((name, index) =>
        h(
          "button",
          { type: "button", onclick: () => jumpTo(index) },
          h("span", { class: "dot" }),
          name,
          h("span", { class: "sr-only" }),
        ),
      ),
    );
  }
  showRoomBar();
  markRooms();
}

function showRoomBar() {
  $("room-bar").hidden = state.view !== "home" || state.rooms.length < 2;
}

/** Shows on the bar in which rooms something is on or in alarm. */
function markRooms() {
  const buttons = $("room-bar").children;
  state.rooms.forEach((room, index) => {
    const button = buttons[index];
    if (!button) return;
    const entities = room.entities.map((id) => state.entities.get(id)).filter(Boolean);
    const alarm = entities.some(isAlarm);
    const on = entities.some((entity) => isOn(entity) && entity.kind !== "binary_sensor");
    button.classList.toggle("alarm", alarm);
    button.classList.toggle("lit", on);
    const words = alarm ? ", Alarm" : on ? ", etwas ist an" : "";
    const spoken = button.querySelector(".sr-only");
    if (spoken.textContent !== words) spoken.textContent = words;
  });
}

const gently = () => (matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth");

function jumpTo(index) {
  const room = document.querySelectorAll(".room")[index];
  if (!room) return;
  // The last rooms may not reach the top; the one asked for is still "here".
  state.jumped = roomName(state.rooms[index]);
  markHere();
  room.querySelector(".room-name").focus({ preventScroll: true });
  room.scrollIntoView({ behavior: gently(), block: "start" });
}

/** Marks the room at the top of the screen, and keeps its button in sight. */
function markHere() {
  const bar = $("room-bar");
  if (bar.hidden) return;
  const rooms = [...document.querySelectorAll(".room")];
  let here = state.rooms.findIndex((room) => roomName(room) === state.jumped);
  if (here < 0) {
    const root = document.documentElement;
    const atEnd = scrollY > 0 && scrollY + root.clientHeight >= root.scrollHeight - 2;
    const line = bar.getBoundingClientRect().bottom + 8;
    here = atEnd ? rooms.length - 1 : rooms.findIndex((room) => room.getBoundingClientRect().bottom > line);
  }
  [...bar.children].forEach((button, index) => {
    if (index !== here) return button.removeAttribute("aria-current");
    if (button.hasAttribute("aria-current")) return;
    button.setAttribute("aria-current", "location");
    bar.scrollTo({ left: button.offsetLeft - (bar.clientWidth - button.offsetWidth) / 2, behavior: gently() });
  });
}

const ORDER = { switch: 0, light: 0, cover: 1, lock: 1, binary_sensor: 2, sensor: 3 };

/** Controls first, each followed by its own readings; then plain sensors. */
function byDevice(a, b) {
  const [da, db] = [deviceOf(a.id), deviceOf(b.id)];
  const [ca, cb] = [state.controls.has(da), state.controls.has(db)];
  if (ca !== cb) return ca ? -1 : 1;
  if (da !== db) return da.localeCompare(db);
  return ORDER[a.kind] - ORDER[b.kind] || a.name.localeCompare(b.name, LOCALE);
}

function renderRooms() {
  showAlarms();
  renderGroups();
  const container = $("rooms");
  renderRoomBar();
  if (!state.rooms.length) {
    container.replaceChildren(
      h("p", {
        class: "empty",
        text: state.online ? "Noch keine Geräte. Sie erscheinen hier, sobald der Hub sie findet." : state.unreachable ? UNREACHABLE : "Geräte werden geladen",
      }),
    );
    return;
  }
  state.controls = new Map();
  for (const entity of state.entities.values()) {
    if (!(entity.commands || []).length || isSetting(entity)) continue;
    const device = deviceOf(entity.id);
    state.controls.set(device, [...(state.controls.get(device) || []), entity]);
  }
  container.replaceChildren(
    ...state.rooms.map((room) => {
      const entities = room.entities
        .map((id) => state.entities.get(id))
        .filter(Boolean)
        .sort(byDevice);
      return h(
        "section",
        { class: "room" },
        h("h2", { class: "room-name", tabindex: -1, text: roomName(room) }),
        entities.length
          ? h("div", {}, ...units(entities))
          : h("p", { class: "empty", text: "Hier ist noch nichts. Die Zuordnung des Raums in casita.toml prüfen." }),
      );
    }),
  );
  markHere();
}

let roomsTimer;
function loadRoomsSoon() {
  clearTimeout(roomsTimer);
  roomsTimer = setTimeout(async () => {
    try {
      ({ rooms: state.rooms, groups: state.groups } = await api("/rooms"));
      renderRooms();
    } catch {
      /* the next change tries again */
    }
  }, 150);
}

// ---------- live connection ----------

const UNREACHABLE =
  "Der Hub ist nicht erreichbar. Unterwegs braucht es die Verbindung nach Hause (zum Beispiel Tailscale). Die Geräte erscheinen, sobald er antwortet.";
// Away from home nothing answers, not even with a refusal.
const CONNECT_MS = 10000;
// Waiting for the next attempt to connect.
let reconnect = null;

function setOnline(online) {
  state.online = online;
  state.unreachable = !online;
  const link = $("link");
  link.textContent = online ? "Verbunden" : "Verbinde neu";
  // Said aloud, but only shown while it is missing.
  link.classList.toggle("on", online);
}

/** The phone was woken or has a network again: do not sit out the wait. */
function connectNow() {
  if (reconnect === null) return;
  clearTimeout(reconnect);
  connect();
}

function connect(attempt = 0) {
  reconnect = null;
  const scheme = location.protocol === "https:" ? "wss" : "ws";
  const socket = new WebSocket(`${scheme}://${location.host}/ws`);
  let opened = false;
  const giveUp = setTimeout(() => socket.close(), CONNECT_MS);
  socket.onopen = () => {
    clearTimeout(giveUp);
    opened = true;
    setOnline(true);
    loadHealth();
    // The hub may have been set up differently since, or be a new version.
    loadCameras();
    loadNotifications();
    if (!push.hub) refreshPush();
    if (push.registration) push.registration.update().catch(() => {});
  };
  socket.onmessage = (event) => {
    const message = JSON.parse(event.data);
    if (message.type === "snapshot") {
      state.entities = new Map(message.entities.map((entity) => [entity.id, entity]));
      loadRoomsSoon();
    } else if (message.type === "changed") {
      const entity = message.entity;
      const before = state.entities.get(entity.id);
      state.entities.set(entity.id, entity);
      // A report from the device ends the wait for it.
      if (state.pending.has(entity.id) && before && JSON.stringify(before.state) !== JSON.stringify(entity.state)) {
        clearTimeout(state.pending.get(entity.id));
        state.pending.delete(entity.id);
      }
      if (!before || !renderTile(entity.id)) loadRoomsSoon();
      chartEntityChanged(entity);
    } else if (message.type === "removed") {
      state.entities.delete(message.id);
      loadRoomsSoon();
    }
  };
  socket.onclose = () => {
    clearTimeout(giveUp);
    setOnline(false);
    if (!state.entities.size) renderRooms();
    const wait = Math.min(15000, 1000 * 2 ** (opened ? 0 : attempt));
    reconnect = setTimeout(() => connect(opened ? 0 : attempt + 1), wait);
  };
}

async function loadHealth() {
  const before = readOnly();
  const tokenBefore = token();
  try {
    state.health = await api("/health");
    if (state.view === "settings") state.runs = (await api("/status")).runs;
  } catch {
    return;
  }
  // The rooms may have been drawn before the mode was known.
  if (readOnly() !== before) renderRooms();
  renderSettings();
  // The same goes for everything that needs the token.
  playCameras();
  if (token() !== tokenBefore) {
    loadNotifications();
    refreshPush();
    if (state.view === "cameras") loadRecordings();
  }
}

// ---------- cameras ----------

// iPhones only have the "managed" kind.
const VideoSource = window.ManagedMediaSource || window.MediaSource;
// The camera's large picture is H.265, which not every browser plays.
const H265 = 'video/mp4; codecs="hvc1.1.6.L150"';
// Seconds behind the newest picture: a little, so that it runs smoothly.
const BEHIND = 1;
const TOO_FAR_BEHIND = 3;
// Without a new picture for so long, it is no longer live.
const SILENCE_MS = 8000;

/** One lens's live picture, from `start` until `stop`. */
class LivePicture {
  constructor(camera, lens, elements) {
    this.path = `/cameras/${encodeURIComponent(camera.id)}/${lens}/live`;
    this.video = elements.video;
    this.status = elements.status;
    this.note = elements.note;
    this.small = !VideoSource || !VideoSource.isTypeSupported(H265);
    this.running = false;
    this.attempt = 0;
    // While playing: { buffer, queue, url }
    this.player = null;
    this.video.addEventListener("error", () => {
      if (this.running && this.player) this.cannotPlay();
    });
  }

  say(text, live = false) {
    if (this.status.textContent !== text) this.status.textContent = text;
    this.status.classList.toggle("off", !live);
  }

  start() {
    if (this.running) return;
    if (!VideoSource) return this.say("Dieser Browser kann keine Livebilder zeigen");
    this.running = true;
    this.attempt = 0;
    this.connect();
  }

  stop() {
    this.running = false;
    clearTimeout(this.retry);
    this.hangUp();
    this.say("Angehalten");
  }

  hangUp() {
    clearTimeout(this.silence);
    const socket = this.socket;
    this.socket = null;
    if (socket) socket.close();
    this.endPlayer();
  }

  connect() {
    this.say("Verbinde");
    this.note.hidden = !this.small;
    const scheme = location.protocol === "https:" ? "wss" : "ws";
    const socket = new WebSocket(`${scheme}://${location.host}${this.path}${this.small ? "?size=small" : ""}`);
    socket.binaryType = "arraybuffer";
    this.socket = socket;
    socket.onopen = () => {
      socket.send(JSON.stringify({ token: token() }));
      this.expect();
    };
    socket.onmessage = (event) => {
      if (socket !== this.socket) return;
      if (typeof event.data === "string") return this.begin(JSON.parse(event.data));
      this.expect();
      if (!this.player) return;
      this.player.queue.push(event.data);
      this.feed();
    };
    socket.onclose = (event) => {
      if (socket !== this.socket) return;
      this.hangUp();
      if (event.code === 4401 || event.code === 4403) {
        this.running = false;
        this.say("Kein Zugriff");
        return cameraNotice(TOKEN_WRONG);
      }
      this.say(event.code === 1013 ? "Zu viele Zuschauer" : "Verbinde neu");
      this.again();
    };
  }

  again() {
    clearTimeout(this.retry);
    this.retry = setTimeout(() => this.connect(), Math.min(15000, 1000 * 2 ** this.attempt++));
  }

  /** Something should arrive now and then. */
  expect() {
    clearTimeout(this.silence);
    this.silence = setTimeout(() => this.say("Kein Bild von der Kamera"), SILENCE_MS);
  }

  /** A video begins, or begins anew. */
  begin(message) {
    const type = `video/mp4; codecs="${message.codec}"`;
    if (!VideoSource.isTypeSupported(type)) return this.cannotPlay();
    this.endPlayer();
    const source = new VideoSource();
    const player = { buffer: null, queue: [], url: URL.createObjectURL(source) };
    this.player = player;
    source.addEventListener(
      "sourceopen",
      () => {
        if (player !== this.player) return;
        player.buffer = source.addSourceBuffer(type);
        player.buffer.addEventListener("updateend", () => {
          if (player !== this.player) return;
          this.follow();
          this.feed();
        });
        this.feed();
      },
      { once: true },
    );
    // Otherwise the managed kind never opens.
    this.video.disableRemotePlayback = true;
    this.video.src = player.url;
  }

  endPlayer() {
    if (!this.player) return;
    URL.revokeObjectURL(this.player.url);
    this.player = null;
    this.video.removeAttribute("src");
    this.video.load();
  }

  /** The large picture may still work elsewhere; here the small one has to do. */
  cannotPlay() {
    this.hangUp();
    if (this.small) {
      this.say("Bild nicht abspielbar");
      return this.again();
    }
    this.small = true;
    this.connect();
  }

  /** Hands the next piece to the player, one at a time. */
  feed() {
    const { buffer, queue } = this.player;
    if (!buffer || buffer.updating || !queue.length) return;
    try {
      buffer.appendBuffer(queue[0]);
      queue.shift();
    } catch (error) {
      if (error.name !== "QuotaExceededError" || !buffer.buffered.length) return this.cannotPlay();
      // Full: drop what has been shown, then go on.
      const shown = this.video.currentTime - 1;
      if (shown > buffer.buffered.start(0)) buffer.remove(0, shown);
      else this.cannotPlay();
    }
  }

  /** Stays close to the newest picture and forgets the old ones. */
  follow() {
    const { buffer } = this.player;
    const { video } = this;
    const parts = buffer.buffered;
    if (!parts.length) return;
    const newest = parts.end(parts.length - 1);
    const oldest = parts.start(parts.length - 1);
    if (video.currentTime < oldest || newest - video.currentTime > TOO_FAR_BEHIND) {
      video.currentTime = Math.max(oldest, newest - BEHIND);
    }
    // Catches up a little faster than life, which nobody notices.
    video.playbackRate = newest - video.currentTime > BEHIND + 0.5 ? 1.1 : 1;
    if (video.paused) video.play().catch(() => {});
    if (video.currentTime - parts.start(0) > 30 && !buffer.updating) {
      buffer.remove(0, video.currentTime - 10);
    }
    this.attempt = 0;
    this.say("Live", true);
  }
}

const TOKEN_MISSING = "Livebilder und Aufnahmen gibt es nur mit API-Token. Bitte unter „Mehr“ in den Einstellungen eintragen.";
const TAILSCALE_ONLY = "Livebilder und Aufnahmen gibt es nur über die Tailscale-Adresse des Hubs.";
const TOKEN_WRONG = "Das API-Token fehlt oder ist falsch. Bitte unter „Mehr“ in den Einstellungen prüfen.";
const livePictures = [];

function cameraNotice(text) {
  $("cameras-notice").hidden = !text;
  $("cameras-notice").textContent = text || "";
}

function fullscreen(video) {
  // iPhones only know the second way.
  if (video.requestFullscreen) video.requestFullscreen().catch(() => {});
  else if (video.webkitEnterFullscreen) video.webkitEnterFullscreen();
}

function cameraFigure(camera, lens) {
  const label = camera.lenses > 1 ? `Linse ${lens}` : "Livebild";
  const video = h("video", { muted: true, playsinline: true, "aria-label": `${camera.name}, ${label}` });
  // The attribute alone does not count for elements made by a script.
  video.muted = true;
  const status = h("span", { class: "link off", role: "status", text: "Verbinde" });
  const note = h("p", { class: "hint", hidden: true, text: "Kleines Bild: Dieser Browser spielt das große (H.265) nicht ab." });
  livePictures.push(new LivePicture(camera, lens, { video, status, note }));
  return h(
    "figure",
    { class: "camera" },
    video,
    h(
      "figcaption",
      {},
      h("strong", { text: label }),
      status,
      h("button", {
        type: "button",
        text: "Vollbild",
        "aria-label": `${camera.name}, ${label}: Vollbild`,
        onclick: () => fullscreen(video),
      }),
    ),
    note,
  );
}

async function loadCameras() {
  try {
    state.cameras = (await api("/cameras")).cameras;
  } catch {
    return;
  }
  $("tab-cameras").hidden = !state.cameras.length;
  livePictures.splice(0).forEach((picture) => picture.stop());
  $("cameras").replaceChildren(
    ...state.cameras.map((camera) => {
      const lenses = Array.from({ length: camera.lenses }, (_, index) => cameraFigure(camera, index + 1));
      return h("section", {}, h("h2", { text: camera.name }), h("div", { class: "cameras" }, ...lenses));
    }),
  );
  playCameras();
}

/** Live pictures run only while somebody can see them. */
function playCameras() {
  // One picture is enough while a recording is being watched.
  const seen = state.view === "cameras" && document.visibilityState === "visible" && !$("clip").open;
  if (seen) {
    const missing = onlyShows() ? TAILSCALE_ONLY : state.health ? TOKEN_MISSING : "";
    cameraNotice(!state.cameras.length ? "Keine Kamera mit Livebild eingerichtet." : token() ? "" : missing);
  }
  for (const picture of livePictures) {
    if (seen && token()) picture.start();
    else picture.stop();
  }
}

// ---------- recordings ----------

const RECORDINGS_STEP = 20;
// How many are shown, and what was last drawn.
const recorded = { limit: RECORDINGS_STEP, drawn: "" };

function clipLength(seconds) {
  if (seconds < 60) return `${seconds}\u00a0Sek.`;
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}\u00a0Min.`;
}

async function loadRecordings() {
  // Only for the token, like all pictures; the live ones say what is missing.
  if (!token()) {
    $("recorded").hidden = true;
    return;
  }
  let data;
  try {
    data = await api(`/recordings?limit=${recorded.limit}`, { auth: true });
  } catch {
    return;
  }
  $("recorded").hidden = false;
  const drawn = JSON.stringify(data);
  // Drawing the same again would only take the focus away.
  if (drawn === recorded.drawn) return;
  recorded.drawn = drawn;
  $("recordings-more").hidden = data.recordings.length >= data.total;
  const items = data.recordings.map((recording) =>
    h(
      "li",
      {},
      h(
        "button",
        { type: "button", "data-recording": recording.id, onclick: () => openClip(recording) },
        h("strong", { text: dayTimeFormat.format(recording.at) }),
        h("span", { text: `${recording.name}, ${clipLength(recording.seconds)}` }),
      ),
    ),
  );
  keepFocus($("recordings"), items.length ? items : [h("li", { class: "empty", text: "Noch keine Aufnahmen." })]);
}

/** Replaces a list, and leaves the focus on the recording it was on. */
function keepFocus(list, items) {
  const focused = list.contains(document.activeElement) && document.activeElement.dataset.recording;
  list.replaceChildren(...items);
  if (!focused) return;
  const again = [...list.querySelectorAll("[data-recording]")].find((button) => button.dataset.recording === focused);
  if (again) again.focus({ preventScroll: true });
}

function openClip(recording) {
  $("clip-title").textContent = recording.name;
  $("clip-when").textContent = `${dayTimeFormat.format(recording.at)}, ${clipLength(recording.seconds)}`;
  $("clip-lenses").hidden = recording.lenses.length < 2;
  $("clip-lenses").replaceChildren(
    ...recording.lenses.map((lens) =>
      h("button", { type: "button", "data-lens": lens, text: `Linse ${lens}`, onclick: () => playClip(recording, lens) }),
    ),
  );
  $("clip").showModal();
  playCameras();
  playClip(recording, recording.lenses[0]);
}

function playClip(recording, lens) {
  const video = $("clip-video");
  for (const button of $("clip-lenses").children) {
    button.setAttribute("aria-pressed", String(button.dataset.lens === String(lens)));
  }
  // The other lens goes on at the same moment.
  const at = video.getAttribute("src") && !video.ended ? video.currentTime : 0;
  const path = `/recordings/${recording.id}/${lens}.mp4`;
  const day = new Date(recording.at);
  const two = (n) => String(n).padStart(2, "0");
  const when = `${day.getFullYear()}-${two(day.getMonth() + 1)}-${two(day.getDate())} ${two(day.getHours())}-${two(day.getMinutes())}`;
  $("clip-save").href = path;
  $("clip-save").download = `${recording.name} ${when}${recording.lenses.length > 1 ? ` Linse ${lens}` : ""}.mp4`;
  $("clip-note").hidden = true;
  video.src = at ? `${path}#t=${at.toFixed(1)}` : path;
  // If the browser does not let it start, there is still the button.
  video.play().catch(() => {});
}

$("clip-video").addEventListener("error", () => {
  const { error } = $("clip-video");
  if (!error || !$("clip-video").getAttribute("src")) return;
  $("clip-note").textContent =
    error.code === MediaError.MEDIA_ERR_NETWORK
      ? "Die Aufnahme konnte nicht geladen werden."
      : "Dieser Browser kann die Aufnahme nicht abspielen, vermutlich wegen des Formats (H.265). Heruntergeladen lässt sie sich zum Beispiel mit VLC ansehen.";
  $("clip-note").hidden = false;
});
$("clip").addEventListener("close", () => {
  $("clip-video").removeAttribute("src");
  $("clip-video").load();
  playCameras();
});
$("clip").addEventListener("click", (event) => {
  if (event.target === $("clip")) $("clip").close();
});
$("clip-close").addEventListener("click", () => $("clip").close());
$("recordings-more").addEventListener("click", () => {
  recorded.limit += RECORDINGS_STEP;
  loadRecordings();
});

// ---------- history chart ----------

const chart = { id: null, hours: 24, points: [], request: 0 };

function openChart(id) {
  chart.id = id;
  $("chart").showModal();
  loadChart();
}

function chartEntityChanged(entity) {
  if (chart.id !== entity.id || !$("chart").open) return;
  if (entity.state && typeof entity.state.value === "number" && entity.available) {
    chart.points.push({ t: entity.last_changed || Date.now(), v: entity.state.value });
  }
  drawChart();
}

async function loadChart() {
  const entity = state.entities.get(chart.id);
  if (!entity) return;
  $("chart-title").textContent = nameOf(entity);
  const request = ++chart.request;
  const to = Date.now();
  const from = to - chart.hours * 3600 * 1000;
  $("plot").replaceChildren(h("p", { class: "empty", text: "Verlauf wird geladen" }));
  let data;
  try {
    data = await api(`/entities/${chart.id}/history?from=${from}&to=${to}&limit=10000`);
  } catch (error) {
    if (request === chart.request) $("plot").replaceChildren(h("p", { class: "empty", text: explain(error) }));
    return;
  }
  if (request !== chart.request) return;
  // A null value marks a stretch where the device was unavailable.
  chart.points = data.points.map((point) => ({
    t: point.ts,
    v: point.available && point.state && typeof point.state.value === "number" ? point.state.value : null,
  }));
  drawChart();
}

/** Round axis steps: 1, 2 or 5 times a power of ten. */
function ticks(min, max, count) {
  const span = max - min || 1;
  const raw = span / count;
  const power = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 5, 10].map((m) => m * power).find((s) => s >= raw);
  const out = [];
  for (let v = Math.ceil(min / step) * step; v <= max + step * 1e-6; v += step) out.push(Number(v.toFixed(10)));
  return { step, values: out };
}

function drawChart() {
  const entity = state.entities.get(chart.id);
  if (!entity) return;
  const unit = entity.unit ? ` ${entity.unit}` : "";
  const current = reading(entity);
  $("chart-now").textContent = entity.available
    ? `Jetzt ${current.value}${unit}`
    : `Nicht verfügbar. Letzter Messwert ${current.value}${unit}`;

  const plot = $("plot");
  const to = Date.now();
  let from = to - chart.hours * 3600 * 1000;
  const points = chart.points.filter((p) => p.t >= from);
  const values = points.filter((p) => p.v != null);
  // With less history than the range asks for, show what there is
  // instead of a sliver at the right edge.
  if (values.length && values[0].t > from) from = Math.min(values[0].t, to - 60000);
  fillTable(values, unit);
  if (values.length < 2) {
    plot.replaceChildren(
      h("p", {
        class: "empty",
        text: values.length
          ? "Nur ein Messwert in diesem Zeitraum. Die Linie erscheint, sobald sich der Wert ändert."
          : "Keine Messwerte in diesem Zeitraum.",
      }),
    );
    return;
  }

  const width = Math.max(300, plot.clientWidth);
  const height = 220;
  const pad = { left: 48, right: 12, top: 10, bottom: 24 };
  let low = Math.min(...values.map((p) => p.v));
  let high = Math.max(...values.map((p) => p.v));
  if (low === high) {
    low -= 1;
    high += 1;
  }
  const axis = ticks(low, high, 4);
  low = Math.min(low, axis.values[0]);
  high = Math.max(high, axis.values[axis.values.length - 1]);
  const margin = (high - low) * 0.06;
  low -= margin;
  high += margin;
  const x = (t) => pad.left + ((t - from) / (to - from)) * (width - pad.left - pad.right);
  const y = (v) => pad.top + (1 - (v - low) / (high - low)) * (height - pad.top - pad.bottom);

  const svg = h("svg", { viewBox: `0 0 ${width} ${height}`, width, height, role: "img", "aria-label": `${nameOf(entity)} in den letzten ${chart.hours === 24 ? "24 Stunden" : "7 Tagen"}` });
  for (const value of axis.values) {
    svg.append(
      h("line", { svg: true, class: "grid", x1: pad.left, x2: width - pad.right, y1: y(value), y2: y(value) }),
      h("text", { svg: true, class: "tick", x: pad.left - 8, y: y(value) + 4, "text-anchor": "end", text: number(value) }),
    );
  }
  const byDay = to - from > 2 * 86400 * 1000;
  const xTicks = Math.max(2, Math.min(byDay ? 7 : 4, Math.floor((width - pad.left - pad.right) / 90)));
  for (let i = 0; i <= xTicks; i++) {
    const t = from + ((to - from) * i) / xTicks;
    const anchor = i === 0 ? "start" : i === xTicks ? "end" : "middle";
    const label = i === xTicks ? "jetzt" : byDay ? dayFormat.format(t) : timeFormat.format(t);
    svg.append(h("text", { svg: true, class: "tick", x: x(t), y: height - 6, "text-anchor": anchor, text: label }));
  }

  // The value holds until the next report, so the line runs level and
  // then steps; it breaks where the device was unavailable.
  let path = "";
  let open = false;
  let last = null;
  for (const point of points) {
    if (point.v == null) {
      if (open) path += `H${x(point.t).toFixed(1)}`;
      open = false;
      continue;
    }
    path += open ? `H${x(point.t).toFixed(1)}V${y(point.v).toFixed(1)}` : `M${x(point.t).toFixed(1)},${y(point.v).toFixed(1)}`;
    open = true;
    last = point;
  }
  if (open && entity.available) path += `H${x(to).toFixed(1)}`;
  svg.append(h("path", { svg: true, class: "series", d: path }));
  if (last && open && entity.available) {
    svg.append(h("circle", { svg: true, class: "end", cx: x(to), cy: y(last.v), r: 4 }));
  }

  const cross = h("line", { svg: true, class: "cross", y1: pad.top, y2: height - pad.bottom, visibility: "hidden" });
  const dot = h("circle", { svg: true, class: "end", r: 4, visibility: "hidden" });
  svg.append(cross, dot);
  const tip = h("div", { class: "tip", hidden: true });

  const show = (clientX) => {
    const box = svg.getBoundingClientRect();
    const t = from + ((clientX - box.left - pad.left) / (width - pad.left - pad.right)) * (to - from);
    // The reading in force at that moment: the last one at or before it.
    let hit = null;
    for (const point of points) {
      if (point.t > t) break;
      hit = point;
    }
    if (!hit || hit.v == null) return hide();
    const cx = Math.min(Math.max(x(t), pad.left), width - pad.right);
    for (const mark of [cross, dot]) mark.setAttribute("visibility", "visible");
    cross.setAttribute("x1", cx);
    cross.setAttribute("x2", cx);
    dot.setAttribute("cx", cx);
    dot.setAttribute("cy", y(hit.v));
    tip.replaceChildren(
      h("strong", { text: `${number(hit.v)}${unit}` }),
      h("span", { text: dayTimeFormat.format(Math.min(Math.max(t, from), to)) }),
    );
    tip.hidden = false;
    const half = tip.offsetWidth / 2;
    tip.style.left = `${Math.min(Math.max(cx, half), width - half)}px`;
  };
  const hide = () => {
    for (const mark of [cross, dot]) mark.setAttribute("visibility", "hidden");
    tip.hidden = true;
  };
  svg.addEventListener("pointermove", (event) => show(event.clientX));
  svg.addEventListener("pointerdown", (event) => show(event.clientX));
  svg.addEventListener("pointerleave", hide);
  plot.replaceChildren(svg, tip);
}

function fillTable(values, unit) {
  // At most 60 rows, evenly picked, newest first.
  const step = Math.ceil(values.length / 60) || 1;
  const rows = values.filter((_, i) => (values.length - 1 - i) % step === 0).reverse();
  $("chart-rows").replaceChildren(
    h("thead", {}, h("tr", {}, h("th", { text: "Zeit" }), h("th", { text: "Messwert" }))),
    h(
      "tbody",
      {},
      ...rows.map((p) => h("tr", {}, h("td", { text: dayTimeFormat.format(p.t) }), h("td", { text: `${number(p.v)}${unit}` }))),
    ),
  );
}

// ---------- automations and command log ----------

function entityName(id) {
  const entity = state.entities.get(id);
  return entity ? nameOf(entity) : id;
}

const RESULT_WORDS = {
  ok: "Gesendet",
  dry_run: "Probelauf",
  read_only: "Abgelehnt: Nur-Lese-Modus",
  unavailable: "Gerät nicht verfügbar",
  timeout: "Keine Antwort",
  rejected: "Vom Gerät abgelehnt",
  unsupported: "Nicht unterstützt",
  unknown_entity: "Unbekanntes Gerät",
  no_adapter: "Keine Verbindung",
  invalid: "Ungültig",
};

async function loadAutomations() {
  let automations;
  try {
    automations = await api("/automations");
  } catch (error) {
    $("rules").replaceChildren(h("li", { class: "empty", text: explain(error) }));
    return;
  }
  $("dry-run").hidden = !automations.dry_run || !automations.automations.length;
  const rules = automations.automations.map((rule) =>
    h(
      "li",
      { class: rule.enabled ? "" : "off" },
      h("strong", { text: rule.name }),
      h("span", {
        text: rule.enabled
          ? rule.fired
            ? `Zuletzt ausgeführt ${ago(rule.last_fired)}, ${rule.fired}-mal seit dem Start des Hubs`
            : "Seit dem Start des Hubs nicht ausgeführt"
          : `Aus: ${rule.disabled_reason || "deaktiviert"}`,
      }),
    ),
  );
  $("rules").replaceChildren(
    ...(rules.length
      ? rules
      : [h("li", { class: "empty", text: "Noch keine Automatisierungen. [[automation]]-Blöcke in casita.toml anlegen." })]),
  );
}

async function loadLog() {
  let commands;
  try {
    commands = await api("/commands?limit=50");
  } catch (error) {
    $("commands").replaceChildren(h("tbody", {}, h("tr", {}, h("td", { class: "empty", text: explain(error) }))));
    return;
  }
  const rows = commands.commands.map((record) => {
    let action = ACTION_WORDS[record.action] || record.action;
    if (record.action === "set_position") action = `Position ${record.position} %`;
    if (record.action === "set_volume") action = `Lautstärke ${record.volume} %`;
    if (record.action === "set_brightness") action = `Helligkeit ${record.brightness} %`;
    if (record.action === "set_temperature") action = `Solltemperatur ${number(record.temperature)} °C`;
    if (record.action === "set_source") action = `Quelle ${SOURCES[record.input] || ""}`.trim();
    if (record.action === "play") {
      if (record.preset != null) action += `, Sender ${record.preset}`;
      if (record.volume != null) action += `, Lautstärke ${record.volume} %`;
    }
    const source = record.source.startsWith("automation:") ? record.source.slice(11) : "Dashboard oder API";
    return h(
      "tr",
      {},
      h("td", { text: dayTimeFormat.format(record.at) }),
      h("td", { text: entityName(record.entity) }),
      h("td", { "data-label": "Befehl", text: action }),
      h("td", { "data-label": "Von", text: source }),
      h("td", { "data-label": "Ergebnis", text: RESULT_WORDS[record.result] || record.result, title: record.detail || null }),
    );
  });
  $("commands").replaceChildren(
    h("thead", {}, h("tr", {}, ...["Zeit", "Gerät", "Befehl", "Von", "Ergebnis"].map((text) => h("th", { text })))),
    h("tbody", {}, ...(rows.length ? rows : [h("tr", {}, h("td", { colspan: 5, class: "empty", text: "Noch keine Befehle." }))])),
  );
}

// ---------- the installed app ----------

const IDLE_MS = 60000;
const app = {
  // what the browser hands over when it can install the dashboard
  prompt: null,
  touched: -IDLE_MS,
  // this page is older than the files the service worker now has
  outdated: false,
};

const isInstalled = () => matchMedia("(display-mode: standalone)").matches || navigator.standalone === true;
// iPads call themselves Macs, but no Mac has a touch screen.
const isApple = () =>
  /iPhone|iPad|iPod/.test(navigator.userAgent) || (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1);

function renderInstall() {
  $("install").hidden = isInstalled();
  $("install-start").hidden = !app.prompt;
  $("install-state").textContent = installHint();
}

function installHint() {
  if (app.prompt) return "Als App hat das Dashboard ein eigenes Symbol und ein eigenes Fenster.";
  if (!window.isSecureContext) {
    return "Als App installieren lässt sich das Dashboard nur über HTTPS. Dazu seine https-Adresse öffnen (zum Beispiel mit tailscale serve).";
  }
  if (isApple()) return "Zum Installieren „Teilen“ und dann „Zum Home-Bildschirm“ wählen.";
  return "Zum Installieren im Menü des Browsers „Installieren“ oder „Zum Startbildschirm hinzufügen“ wählen. Wenn beides fehlt, ist die App schon installiert, oder dieser Browser kann es nicht.";
}

/**
 * Changes to a new version of the dashboard by reloading, but only while
 * nobody is using it: in the background, or untouched for a minute.
 */
function renewWhenIdle() {
  const idle = document.visibilityState !== "visible" || performance.now() - app.touched >= IDLE_MS;
  if (!idle || $("token").value || $("clip").open) return;
  if (app.outdated) location.reload();
  else if (push.registration && push.registration.waiting) push.registration.waiting.postMessage("activate");
}

function watchForUpdates(registration) {
  const watch = (worker) => worker && worker.addEventListener("statechange", renewWhenIdle);
  watch(registration.installing);
  registration.addEventListener("updatefound", () => watch(registration.installing));
  // The very first worker takes over a page that is as new as itself.
  let first = !navigator.serviceWorker.controller;
  navigator.serviceWorker.addEventListener("controllerchange", () => {
    app.outdated = !first;
    first = false;
    renewWhenIdle();
  });
  renewWhenIdle();
}

// ---------- messages, more and settings ----------

const push = { supported: false, hub: null, subscription: null, registration: null };

function keyBytes(base64url) {
  const text = atob(base64url.replace(/-/g, "+").replace(/_/g, "/"));
  return Uint8Array.from(text, (c) => c.charCodeAt(0));
}

async function initPush() {
  push.supported = "serviceWorker" in navigator && "PushManager" in window && "Notification" in window;
  if ("serviceWorker" in navigator && window.isSecureContext) {
    try {
      push.registration = await navigator.serviceWorker.register("/sw.js");
      watchForUpdates(push.registration);
    } catch {
      push.supported = false;
    }
  }
  await refreshPush();
}

async function refreshPush() {
  try {
    push.hub = await api("/push/key");
  } catch {
    push.hub = null;
  }
  if (push.supported && push.registration) {
    push.subscription = await push.registration.pushManager.getSubscription().catch(() => null);
    // Tell the hub again; it may have lost the subscription (new database).
    if (push.subscription && token() && push.hub && push.hub.enabled) {
      api("/push/subscriptions", { method: "POST", body: push.subscription.toJSON(), auth: true }).catch(() => {});
    }
  }
  renderSettings();
}

async function enablePush() {
  if ((await Notification.requestPermission()) !== "granted") {
    problem("Benachrichtigungen sind für diese Seite blockiert. Bitte in den Browser-Einstellungen erlauben.");
    return renderSettings();
  }
  const options = { userVisibleOnly: true, applicationServerKey: keyBytes(push.hub.public_key) };
  let subscription;
  try {
    subscription = await push.registration.pushManager.subscribe(options);
  } catch {
    // Subscribed earlier with another hub key: start over.
    const old = await push.registration.pushManager.getSubscription();
    if (old) await old.unsubscribe();
    subscription = await push.registration.pushManager.subscribe(options);
  }
  try {
    await api("/push/subscriptions", { method: "POST", body: subscription.toJSON(), auth: true });
  } catch (error) {
    await subscription.unsubscribe();
    throw error;
  }
  push.subscription = subscription;
  toast("Benachrichtigungen sind für dieses Gerät eingeschaltet.");
}

async function disablePush() {
  const endpoint = push.subscription.endpoint;
  await push.subscription.unsubscribe();
  push.subscription = null;
  await api("/push/subscriptions", { method: "DELETE", body: { endpoint }, auth: true }).catch(() => {});
  toast("Benachrichtigungen sind für dieses Gerät ausgeschaltet.");
}

function pushStatus() {
  const toggle = $("push-toggle");
  toggle.hidden = true;
  if (!push.hub) return "Wird geprüft";
  if (!push.hub.enabled) {
    return "Push ist auf dem Hub nicht eingerichtet (CASITA_VAPID_PRIVATE_KEY). Benachrichtigungen erscheinen unter „Meldungen“, werden aber nicht an deine Geräte gesendet.";
  }
  if (onlyShows()) return "Benachrichtigungen lassen sich nur über die Tailscale-Adresse des Hubs einschalten.";
  if (!window.isSecureContext) {
    return "Browser erlauben Push nur über HTTPS. Das Dashboard über seine https-Adresse öffnen (zum Beispiel mit tailscale serve).";
  }
  if (!push.supported || !push.registration) {
    return "Dieser Browser kann hier keine Push-Nachrichten empfangen. Auf iPhone oder iPad das Dashboard zuerst zum Home-Bildschirm hinzufügen und von dort öffnen.";
  }
  if (Notification.permission === "denied") {
    return "Benachrichtigungen sind für diese Seite blockiert. Bitte in den Browser-Einstellungen erlauben.";
  }
  if (!token()) return "Oben das API-Token eintragen, um Benachrichtigungen für dieses Gerät einzuschalten.";
  toggle.hidden = false;
  toggle.textContent = push.subscription ? "Benachrichtigungen ausschalten" : "Benachrichtigungen einschalten";
  return push.subscription
    ? "Dieses Gerät erhält Benachrichtigungen vom Hub."
    : "Dieses Gerät erhält noch keine Benachrichtigungen.";
}

/** Counts what came since this browser last showed the messages. */
function countUnread(notifications) {
  const newest = Math.max(0, ...notifications.map((note) => note.at));
  const looking = state.view === "messages" && document.visibilityState === "visible";
  // On the first visit the old ones are not news.
  if (looking || localStorage.getItem(SEEN_KEY) == null) localStorage.setItem(SEEN_KEY, String(newest));
  const seen = Number(localStorage.getItem(SEEN_KEY));
  const unread = notifications.filter((note) => note.at > seen).length;
  $("unread").hidden = !unread;
  $("unread").textContent = unread > 9 ? "9+" : String(unread);
  $("unread-words").textContent = unread ? `, ${unread > 9 ? "mehr als 9" : unread} neu` : "";
}

async function loadNotifications() {
  let data;
  try {
    // Pictures are only listed for the token.
    data = await api("/notifications?limit=30", { auth: Boolean(token()) });
  } catch {
    return;
  }
  countUnread(data.notifications);
  const items = data.notifications.map((note) =>
    h(
      "li",
      {},
      h("strong", { text: note.title }),
      h("span", { text: note.body }),
      note.picture
        ? h("img", {
            src: `/pictures/${note.picture}`,
            alt: `Bild zu: ${note.title}, ${note.body}`,
            loading: "lazy",
            decoding: "async",
          })
        : null,
      note.recording
        ? h("button", {
            type: "button",
            text: "Aufnahme ansehen",
            "data-recording": note.recording.id,
            "aria-label": `Aufnahme ansehen: ${note.recording.name}, ${dayTimeFormat.format(note.recording.at)}`,
            onclick: () => openClip(note.recording),
          })
        : null,
      h("time", { datetime: new Date(note.at).toISOString(), text: ago(note.at) }),
    ),
  );
  keepFocus(
    $("notifications"),
    items.length ? items : [h("li", { class: "empty", text: "Noch keine Meldungen. Hier steht, was der Hub gemeldet hat." })],
  );
}

// What the hub depends on, by its name in /health.
const PARTS = {
  backup: "Sicherung",
  history: "Datenbank",
  mqtt: "MQTT-Broker",
  recordings: "Aufnahmen",
  somfy: "Somfy-Bridge",
  weather: "Wettervorhersage",
  z2m: "Zigbee2MQTT",
};

function troubles(problems) {
  if (!problems.length) return "Keine";
  return problems.map(({ name, since }) => `${PARTS[name] ?? name} seit ${dayTimeFormat.format(since)}`).join("; ");
}

/** How often the hub ended without being asked to, as far as it remembers. */
function breakdowns(runs) {
  if (!runs.length) return "Unbekannt";
  const broken = runs.filter(({ outcome }) => outcome === "failed" || outcome === "lost");
  const starts = runs.length === 1 ? "beim letzten Start" : `bei den letzten ${runs.length} Starts`;
  if (!broken.length) return `Keine ${starts}`;
  return `${broken.length} ${starts}, zuletzt ${dayTimeFormat.format(broken[0].last_alive)}`;
}

function renderSettings() {
  const elsewhere = onlyShows();
  $("token-state").textContent = elsewhere
    ? "Im Heimnetz zeigt das Dashboard nur an. Zum Steuern und für Kamerabilder die Tailscale-Adresse des Hubs (https) öffnen." +
      (storedToken() ? " In diesem Browser ist noch ein Token gespeichert, das hier nicht gebraucht wird." : "")
    : storedToken()
      ? "In diesem Browser ist ein Token gespeichert. Damit lassen sich Geräte steuern, Kamerabilder und Aufnahmen ansehen und Benachrichtigungen verwalten."
      : "Ohne Token zeigt das Dashboard nur an, und Kamerabilder fehlen. Das Token wird nur in diesem Browser gespeichert.";
  $("token-entry").hidden = elsewhere;
  $("token-save").hidden = elsewhere;
  $("token-remove").hidden = !storedToken();
  renderInstall();
  $("push-state").textContent = pushStatus();
  $("push-test").hidden = !token();
  const health = state.health;
  const facts = health
    ? [
        ["Version", health.version],
        ["Modus", health.read_only ? "Nur lesen" : elsewhere ? "Befehle nur über Tailscale" : "Befehle erlaubt"],
        ["Geräte", `${health.available} von ${health.entities} Werten verfügbar`],
        ["Automatisierungen", String(health.automations)],
        ["Läuft seit", dayTimeFormat.format(health.started)],
        ["Störungen", troubles(health.problems)],
        ["Abbrüche", breakdowns(state.runs)],
        ["Verbindung", state.online ? "Verbunden" : "Verbinde neu"],
      ]
    : [["Verbindung", "Verbinde neu"]];
  $("facts").replaceChildren(...facts.flatMap(([term, value]) => [h("dt", { text: term }), h("dd", { text: value })]));
}

// ---------- wiring ----------

// Each view with its title, and the tab it belongs to if it has none itself.
const VIEWS = {
  home: { title: "Zuhause" },
  cameras: { title: "Kameras" },
  messages: { title: "Meldungen" },
  more: { title: "Mehr" },
  automations: { title: "Automatisierungen", tab: "more" },
  log: { title: "Befehlsprotokoll", tab: "more" },
  settings: { title: "Einstellungen", tab: "more" },
};

function showView() {
  const wanted = location.hash.slice(1);
  const before = state.view;
  state.view = Object.hasOwn(VIEWS, wanted) ? wanted : "home";
  const changed = state.view !== before;
  if (changed && before === "home") state.homeScroll = scrollY;
  const { title, tab: parent } = VIEWS[state.view];
  document.title = state.view === "home" ? "casita" : `${title} – casita`;
  for (const view of document.querySelectorAll(".view")) view.hidden = view.id !== `view-${state.view}`;
  for (const tab of document.querySelectorAll(".tabs a")) {
    if (tab.dataset.view === state.view) tab.setAttribute("aria-current", "page");
    else if (tab.dataset.view === parent) tab.setAttribute("aria-current", "true");
    else tab.removeAttribute("aria-current");
  }
  showRoomBar();
  if (changed) {
    // The link just followed is gone with its view: go on in the new one.
    if (!document.activeElement || document.activeElement === document.body || document.activeElement.closest("[hidden]")) {
      $("content").focus({ preventScroll: true });
    }
    // Back home is back to where it was left; everything else starts at the top.
    scrollTo(0, state.view === "home" ? state.homeScroll : 0);
    markHere();
  }
  playCameras();
  refreshView();
  if (state.view === "more" || state.view === "settings") {
    loadHealth();
    renderSettings();
  }
}

/** What changes on the hub without being announced. */
function refreshView() {
  if (state.view === "automations") loadAutomations();
  if (state.view === "log") loadLog();
  if (state.view === "cameras") loadRecordings();
  // In every view: the tab says how many are new.
  loadNotifications();
}

$("token-form").addEventListener("submit", (event) => {
  event.preventDefault();
  const value = $("token").value.trim();
  if (!value) return problem("Bitte zuerst das Token eingeben.");
  localStorage.setItem(TOKEN_KEY, value);
  $("token").value = "";
  toast("Token in diesem Browser gespeichert.");
  refreshPush();
  loadNotifications();
});

$("token-remove").addEventListener("click", () => {
  localStorage.removeItem(TOKEN_KEY);
  toast("Token aus diesem Browser entfernt.");
  renderSettings();
  loadNotifications();
});

window.addEventListener("beforeinstallprompt", (event) => {
  // The button in the settings asks instead of the browser.
  event.preventDefault();
  app.prompt = event;
  renderInstall();
});
window.addEventListener("appinstalled", () => {
  app.prompt = null;
  renderInstall();
});
$("install-start").addEventListener("click", async () => {
  // Good for one question only; the browser hands over a new one.
  const { prompt } = app;
  app.prompt = null;
  await prompt.prompt();
  renderInstall();
});

$("push-toggle").addEventListener("click", async (event) => {
  event.target.disabled = true;
  try {
    await (push.subscription ? disablePush() : enablePush());
  } catch (error) {
    problem(explain(error));
  }
  event.target.disabled = false;
  renderSettings();
});

$("push-test").addEventListener("click", async () => {
  try {
    await api("/push/test", { method: "POST", auth: true });
    toast(push.subscription ? "Testbenachrichtigung gesendet." : "Testbenachrichtigung zur Liste hinzugefügt.");
    setTimeout(loadNotifications, 500);
  } catch (error) {
    problem(explain(error));
  }
});

$("chart-close").addEventListener("click", () => $("chart").close());
$("toast-close").addEventListener("click", hideToast);
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && !$("toast").hidden && !$("chart").open && !$("clip").open) hideToast();
});
$("chart").addEventListener("click", (event) => {
  if (event.target === $("chart")) $("chart").close();
});
for (const button of document.querySelectorAll(".ranges button")) {
  button.addEventListener("click", () => {
    chart.hours = Number(button.dataset.hours);
    for (const other of document.querySelectorAll(".ranges button")) {
      other.setAttribute("aria-pressed", String(other === button));
    }
    loadChart();
  });
}

// The view already open: its tab leads to the top.
for (const tab of document.querySelectorAll(".tabs a, .brand")) {
  tab.addEventListener("click", () => {
    if ((tab.dataset.view || "home") !== state.view) return;
    state.jumped = null;
    scrollTo({ top: 0, behavior: gently() });
  });
}

// Once the reader scrolls, where they are counts, not where they jumped.
for (const event of ["wheel", "touchmove", "pointerdown", "keydown"]) {
  window.addEventListener(event, () => (state.jumped = null), { passive: true });
}
let hereFrame;
window.addEventListener(
  "scroll",
  () => {
    cancelAnimationFrame(hereFrame);
    hereFrame = requestAnimationFrame(markHere);
  },
  { passive: true },
);
// What is scrolled to must not end up under the bar at the top.
new ResizeObserver(() => {
  const top = $("top");
  const covers = getComputedStyle(top).position === "sticky" ? top.offsetHeight : 0;
  document.documentElement.style.setProperty("--top", `${covers}px`);
}).observe($("top"));

for (const event of ["pointerdown", "keydown"]) {
  window.addEventListener(event, () => (app.touched = performance.now()), { passive: true, capture: true });
}
window.addEventListener("online", connectNow);
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") connectNow();
  else renewWhenIdle();
});
setInterval(renewWhenIdle, 15000);

// Each view has its own idea of where it should open.
history.scrollRestoration = "manual";
window.addEventListener("hashchange", showView);
window.addEventListener("resize", () => $("chart").open && drawChart());
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") showView();
  else playCameras();
});
setInterval(() => {
  if (document.visibilityState === "visible") refreshView();
}, 15000);

showView();
connect();
initPush();
