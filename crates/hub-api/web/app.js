// casita dashboard. Plain JavaScript, no build step, no dependencies.
// Everything shown is what the hub reports; nothing is assumed.
"use strict";

const $ = (id) => document.getElementById(id);
const TOKEN_KEY = "casita.token";
const LOCALE = "de";
const SVG = "http://www.w3.org/2000/svg";

const state = {
  entities: new Map(),
  rooms: [],
  health: null,
  online: false,
  // entity id -> timer, while a command waits for the device to report
  pending: new Map(),
  // id of the cover whose slider is being dragged
  dragging: null,
  // "<adapter>.<device>" of every device that has something to control
  controlled: new Set(),
  view: "home",
  cameras: [],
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

const token = () => localStorage.getItem(TOKEN_KEY) || "";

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
  if (error.status === 401) return "Das API-Token fehlt oder ist falsch. Bitte in den Einstellungen prüfen.";
  if (error.code === "read_only") return "Der Hub ist im Nur-Lese-Modus und sendet keine Befehle.";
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
};

/** What an entity's state reads as: { value, unit } */
function reading(entity) {
  const s = entity.state;
  if (!s) return { value: "Noch kein Messwert" };
  switch (s.kind) {
    case "switch":
    case "light":
      return { value: s.on ? "Ein" : "Aus" };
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
        : { value: String(s.value) };
    default:
      return { value: "?" };
  }
}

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

async function command(entity, body) {
  if (!token()) {
    problem("Zum Steuern der Geräte das API-Token in den Einstellungen eintragen.");
    return;
  }
  setPending(entity.id, true);
  try {
    await api(`/entities/${entity.id}/command`, { method: "POST", body, auth: true });
    if ($("toast").classList.contains("problem")) hideToast();
  } catch (error) {
    setPending(entity.id, false);
    problem(`${nameOf(entity)}: ${explain(error)}`);
  }
}

let positionTimer;
let positionSend = null;

function sendPositionNow() {
  clearTimeout(positionTimer);
  const send = positionSend;
  positionSend = null;
  if (send) send();
}

function sendPositionSoon(entity, position) {
  clearTimeout(positionTimer);
  positionSend = () => {
    state.dragging = null;
    command(entity, { action: "set_position", position });
  };
  positionTimer = setTimeout(sendPositionNow, 700);
}

// ---------- home view ----------

const deviceOf = (id) => id.slice(0, id.lastIndexOf("."));

/** A reading of a device that is controlled by another tile: shown smaller. */
const isDetail = (entity) =>
  (entity.kind === "sensor" || entity.kind === "binary_sensor") && state.controlled.has(deviceOf(entity.id));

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
  "battery low": "Batterie schwach",
  "carbon monoxide": "Kohlenmonoxid",
  fault: "Störung",
  gas: "Gas",
  smoke: "Rauch",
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

// Drawn on a 24 grid, as outlines; the stroke comes from the style sheet.
const ICONS = {
  plug: "M9 3v5M15 3v5M6 8h12v3a6 6 0 0 1-12 0zM12 17v4",
  bulb: "M9.5 18h5M10.5 21h3M12 3a6 6 0 0 0-3.6 10.8c.7.6 1.1 1.3 1.1 2.2h5c0-.9.4-1.6 1.1-2.2A6 6 0 0 0 12 3z",
  blind: "M3 4h18M6 4v16h12V4M6 9h12M6 14h12M12 14v3",
  thermometer: "M10 14.5V5a2 2 0 0 1 4 0v9.5a4 4 0 1 1-4 0zM12 9v8",
  drop: "M12 3s6 6.5 6 11a6 6 0 0 1-12 0c0-4.5 6-11 6-11z",
  bolt: "M13 3 5 13.5h6L10 21l9-10.5h-6z",
  meter: "M4.5 17a9 9 0 1 1 15 0M12 14l4-5M11 14a1 1 0 1 0 2 0 1 1 0 1 0-2 0",
  wave: "M2 12c2.5-7 5-7 7.5 0s5 7 7.5 0 3.5-5 5-3",
  flow: "M3 8h14M13 4l4 4-4 4M21 16H7M11 12l-4 4 4 4",
  battery: "M3 8h15v8H3zM21 11v2M6.5 11v2M10 11v2",
  door: "M7 21V4h10v17M4 21h16M14 12v1.5",
  signal: "M5 20v-3M10 20v-7M15 20V9M20 20V4",
  sun: "M8 12a4 4 0 1 0 8 0 4 4 0 1 0-8 0M12 3v2M12 19v2M3 12h2M19 12h2M5.6 5.6 7 7M17 17l1.4 1.4M5.6 18.4 7 17M17 7l1.4-1.4",
  walk: "M11 5a1.5 1.5 0 1 0 3 0 1.5 1.5 0 1 0-3 0M12 9l-3 3v3M12 9v5l3 3v4M12 14l-2 3-2 3M12 10l3 2h2",
  radio: "M4 9h16v11H4zM7 9l9-5M6.5 14.5a2.5 2.5 0 1 0 5 0 2.5 2.5 0 1 0-5 0M15 13h2M15 16h2",
  rain: "M7 15a4 4 0 0 1-.5-8 5.5 5.5 0 0 1 10.6 1.2A3.5 3.5 0 0 1 17 15zM8.5 18l-1 2.5M12.5 18l-1 2.5M16.5 18l-1 2.5",
  flame: "M12 3c1 3.2 5 5.6 5 10.2a5 5 0 0 1-10 0c0-2 .9-3.6 2-4.7.3 1.6 1 2.4 2 2.6-.5-3 .2-5.7 1-8.1z",
  dot: "M4 12a8 8 0 1 0 16 0 8 8 0 1 0-16 0M10.5 12a1.5 1.5 0 1 0 3 0 1.5 1.5 0 1 0-3 0",
};

const SENSOR_ICONS = {
  temperature: "thermometer",
  humidity: "drop",
  power: "bolt",
  energy: "meter",
  voltage: "wave",
  current: "flow",
  battery: "battery",
  battery_low: "battery",
  contact: "door",
  door: "door",
  linkquality: "signal",
  illuminance: "sun",
  occupancy: "walk",
  person: "walk",
  motion: "walk",
  smoke: "flame",
  rain: "rain",
  rain_next_hour: "rain",
  gas: "flame",
  carbon_monoxide: "flame",
  water_leak: "drop",
};

function iconFor(entity) {
  if (entity.class === "radio") return "radio";
  if (entity.kind === "switch") return "plug";
  if (entity.kind === "light") return "bulb";
  if (entity.kind === "cover") return "blind";
  return SENSOR_ICONS[classOf(entity)] || "dot";
}

function icon(name) {
  return h(
    "svg",
    { class: "icon", viewBox: "0 0 24 24", width: 24, height: 24, "aria-hidden": "true" },
    h("path", { svg: true, d: ICONS[name] }),
  );
}

function tile(entity) {
  let { value, unit } = reading(entity);
  // Nothing to show and no way to get it: say that once.
  const silent = !entity.available && !entity.state;
  if (silent) value = "Nicht verfügbar";
  const pending = state.pending.has(entity.id);
  const classes = ["tile", entity.kind];
  if (isDetail(entity)) classes.push("detail");
  if (!entity.available) classes.push("away");
  if (!entity.state) classes.push("blank");
  if (isOn(entity) && entity.kind !== "binary_sensor") classes.push("lit");
  if (pending) classes.push("pending");
  if (isAlarm(entity)) classes.push("alarm");

  const { device, what } = label(entity);
  const name = h(
    "span",
    { class: "name" },
    device ? h("span", { class: "device", text: device }) : null,
    h("span", { class: "what", text: what }),
  );
  name.prepend(icon(iconFor(entity)));
  if (isNumeric(entity)) {
    // Marks the tiles that open a history chart. It stays with the last
    // word, so it never lands on a line of its own.
    const cut = what.lastIndexOf(" ") + 1;
    name.lastChild.replaceChildren(
      what.slice(0, cut),
      h(
        "span",
        { class: "keep" },
        what.slice(cut),
        h("svg", { class: "more", viewBox: "0 0 8 12", width: 8, height: 12, "aria-hidden": "true" },
          h("path", { svg: true, d: "M1.5 1.5 6 6l-4.5 4.5" })),
      ),
    );
  }
  const valueLine = h(
    "span",
    { class: "value" },
    h("span", { class: "figure", text: value }),
    unit ? h("span", { class: "unit", text: ` ${unit}` }) : null,
  );
  const status = entity.available
    ? pending
      ? h("span", { class: "status", text: "Warte auf das Gerät" })
      : null
    : silent
      ? null
      : h("span", { class: "status", text: "Nicht verfügbar" });
  const attrs = { class: classes.join(" "), "data-id": entity.id };

  if (entity.kind === "switch" && can(entity, "toggle")) {
    return h(
      "button",
      {
        ...attrs,
        type: "button",
        role: "switch",
        "aria-label": nameOf(entity),
        "aria-checked": String(isOn(entity)),
        // Not `disabled`: the keyboard must still be able to land on it
        // to learn that it is unavailable.
        "aria-disabled": entity.available ? null : "true",
        onclick: () =>
          entity.available
            ? command(entity, { action: isOn(entity) ? "turn_off" : "turn_on" })
            : toast(`${nameOf(entity)} ist gerade nicht erreichbar.`),
      },
      name,
      valueLine,
      status,
    );
  }

  if (entity.kind === "cover") {
    const button = (action, label) =>
      can(entity, action)
        ? h("button", {
            type: "button",
            text: label,
            "aria-label": `${nameOf(entity)}: ${label}`,
            disabled: !entity.available,
            onclick: () => command(entity, { action }),
          })
        : null;
    const position = entity.state && entity.state.position;
    const slider = can(entity, "set_position")
      ? h(
          "label",
          { class: "slider" },
          h("span", { text: position == null ? "Position" : `Position: ${position} % offen` }),
          h("input", {
            type: "range",
            min: 0,
            max: 100,
            step: 5,
            value: position == null ? 0 : position,
            disabled: !entity.available,
            "aria-valuetext": position == null ? "unbekannt" : `${position} % offen`,
            // The tile is not redrawn while the slider is in use.
            onpointerdown: () => (state.dragging = entity.id),
            onpointercancel: () => (state.dragging = null),
            oninput: (event) => {
              state.dragging = entity.id;
              event.target.previousElementSibling.textContent = `Position: ${event.target.value} % offen`;
            },
            // One command for where the slider ends up: arrow keys fire
            // a change per step, and each command would start the motor.
            onchange: (event) => sendPositionSoon(entity, Number(event.target.value)),
            onblur: () => sendPositionNow(),
          }),
        )
      : null;
    return h(
      "div",
      attrs,
      name,
      valueLine,
      status,
      h("div", { class: "controls" }, button("open", "Öffnen"), button("stop", "Stopp"), button("close", "Schließen")),
      slider,
    );
  }

  if (isNumeric(entity)) {
    return h(
      "button",
      {
        ...attrs,
        class: `${attrs.class} history`,
        type: "button",
        "aria-label": `${nameOf(entity)}: ${value}${unit ? ` ${unit}` : ""}. Verlauf anzeigen`,
        onclick: () => openChart(entity.id),
      },
      name,
      valueLine,
      status,
    );
  }
  return h("div", attrs, name, valueLine, status);
}

function renderTile(id) {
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
  return true;
}

/** Names every sensor in alarm at the top of the home view. */
function showAlarms() {
  const names = [...state.entities.values()].filter(isAlarm).map(nameOf).sort().join(", ");
  const text = names && `Alarm: ${names}`;
  // Only touch it on a change, so a screen reader announces it once.
  if ($("alarm").textContent !== text) $("alarm").textContent = text;
  $("alarm").hidden = !names;
}

const ORDER = { switch: 0, light: 0, cover: 1, binary_sensor: 2, sensor: 3 };

/** Controls first, each followed by its own readings; then plain sensors. */
function byDevice(a, b) {
  const [da, db] = [deviceOf(a.id), deviceOf(b.id)];
  const [ca, cb] = [state.controlled.has(da), state.controlled.has(db)];
  if (ca !== cb) return ca ? -1 : 1;
  if (da !== db) return da.localeCompare(db);
  return ORDER[a.kind] - ORDER[b.kind] || a.name.localeCompare(b.name, LOCALE);
}

function renderRooms() {
  showAlarms();
  const container = $("rooms");
  if (!state.rooms.length) {
    container.replaceChildren(
      h("p", {
        class: "empty",
        text: state.online ? "Noch keine Geräte. Sie erscheinen hier, sobald der Hub sie findet." : "Geräte werden geladen",
      }),
    );
    return;
  }
  state.controlled = new Set(
    [...state.entities.values()].filter((e) => (e.commands || []).length).map((e) => deviceOf(e.id)),
  );
  container.replaceChildren(
    ...state.rooms.map((room) => {
      const entities = room.entities
        .map((id) => state.entities.get(id))
        .filter(Boolean)
        .sort(byDevice);
      return h(
        "section",
        { class: "room" },
        h("h2", { class: "room-name", text: room.name === "Other" ? "Sonstiges" : room.name }),
        entities.length
          ? h("div", { class: "tiles" }, ...entities.map(tile))
          : h("p", { class: "empty", text: "Hier ist noch nichts. Die Zuordnung des Raums in casita.toml prüfen." }),
      );
    }),
  );
}

let roomsTimer;
function loadRoomsSoon() {
  clearTimeout(roomsTimer);
  roomsTimer = setTimeout(async () => {
    try {
      state.rooms = (await api("/rooms")).rooms;
      renderRooms();
    } catch {
      /* the next change tries again */
    }
  }, 150);
}

// ---------- live connection ----------

function setOnline(online) {
  state.online = online;
  const link = $("link");
  link.textContent = online ? "Verbunden" : "Verbinde neu";
  link.classList.toggle("off", !online);
}

function connect(attempt = 0) {
  const scheme = location.protocol === "https:" ? "wss" : "ws";
  const socket = new WebSocket(`${scheme}://${location.host}/ws`);
  let opened = false;
  socket.onopen = () => {
    opened = true;
    setOnline(true);
    loadHealth();
    // The hub may have been set up differently since.
    loadCameras();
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
    setOnline(false);
    const wait = Math.min(15000, 1000 * 2 ** (opened ? 0 : attempt));
    setTimeout(() => connect(opened ? 0 : attempt + 1), wait);
  };
}

async function loadHealth() {
  try {
    state.health = await api("/health");
  } catch {
    return;
  }
  const mode = $("mode");
  mode.hidden = !state.health.read_only;
  mode.textContent = "Der Hub ist im Nur-Lese-Modus: Er zeigt alles an, sendet aber keine Befehle.";
  renderSettings();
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

const TOKEN_MISSING = "Livebilder gibt es nur mit API-Token. Bitte in den Einstellungen eintragen.";
const TOKEN_WRONG = "Das API-Token fehlt oder ist falsch. Bitte in den Einstellungen prüfen.";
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
  const seen = state.view === "cameras" && document.visibilityState === "visible";
  if (seen) cameraNotice(!state.cameras.length ? "Keine Kamera mit Livebild eingerichtet." : token() ? "" : TOKEN_MISSING);
  for (const picture of livePictures) {
    if (seen && token()) picture.start();
    else picture.stop();
  }
}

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
  const pad = { left: 44, right: 12, top: 10, bottom: 24 };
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

// ---------- automations view ----------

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
  let automations, commands;
  try {
    [automations, commands] = await Promise.all([api("/automations"), api("/commands?limit=50")]);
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

  const rows = commands.commands.map((record) => {
    let action = ACTION_WORDS[record.action] || record.action;
    if (record.action === "set_position") action = `Position ${record.position} %`;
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

// ---------- settings view ----------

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
    return "Push ist auf dem Hub nicht eingerichtet (CASITA_VAPID_PRIVATE_KEY). Benachrichtigungen werden hier aufgelistet, aber nicht an deine Geräte gesendet.";
  }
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

async function loadNotifications() {
  let data;
  try {
    // Pictures are only listed for the token.
    data = await api("/notifications?limit=30", { auth: Boolean(token()) });
  } catch {
    return;
  }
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
      h("time", { datetime: new Date(note.at).toISOString(), text: ago(note.at) }),
    ),
  );
  $("notifications").replaceChildren(
    ...(items.length ? items : [h("li", { class: "empty", text: "Noch keine Benachrichtigungen." })]),
  );
}

function renderSettings() {
  $("token-state").textContent = token()
    ? "In diesem Browser ist ein Token gespeichert. Damit lassen sich Geräte steuern, Livebilder ansehen und Benachrichtigungen verwalten."
    : "Ohne Token zeigt das Dashboard nur an, und Kamerabilder fehlen. Das Token wird nur in diesem Browser gespeichert.";
  $("token-remove").hidden = !token();
  $("push-state").textContent = pushStatus();
  $("push-test").hidden = !token();
  const health = state.health;
  const facts = health
    ? [
        ["Version", health.version],
        ["Modus", health.read_only ? "Nur lesen" : "Befehle erlaubt"],
        ["Geräte", `${health.available} von ${health.entities} Werten verfügbar`],
        ["Automatisierungen", String(health.automations)],
        ["Verbindung", state.online ? "Verbunden" : "Verbinde neu"],
      ]
    : [["Verbindung", "Verbinde neu"]];
  $("facts").replaceChildren(...facts.flatMap(([term, value]) => [h("dt", { text: term }), h("dd", { text: value })]));
}

// ---------- wiring ----------

function showView() {
  const wanted = location.hash.slice(1);
  state.view = ["home", "cameras", "automations", "settings"].includes(wanted) ? wanted : "home";
  for (const view of document.querySelectorAll(".view")) view.hidden = view.id !== `view-${state.view}`;
  for (const tab of document.querySelectorAll(".tabs a")) {
    if (tab.dataset.view === state.view) tab.setAttribute("aria-current", "page");
    else tab.removeAttribute("aria-current");
  }
  playCameras();
  if (state.view === "automations") loadAutomations();
  if (state.view === "settings") {
    loadHealth();
    loadNotifications();
    renderSettings();
  }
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
  if (event.key === "Escape" && !$("toast").hidden && !$("chart").open) hideToast();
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

window.addEventListener("hashchange", showView);
window.addEventListener("resize", () => $("chart").open && drawChart());
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") showView();
  else playCameras();
});
setInterval(() => {
  if (document.visibilityState !== "visible") return;
  if (state.view === "automations") loadAutomations();
  if (state.view === "settings") loadNotifications();
}, 15000);

showView();
connect();
initPush();
