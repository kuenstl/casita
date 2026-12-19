// casita dashboard. Plain JavaScript, no build step, no dependencies.
// Everything shown is what the hub reports; nothing is assumed.
"use strict";

const $ = (id) => document.getElementById(id);
const TOKEN_KEY = "casita.token";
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
    super((body && body.error) || `The hub answered ${status}`);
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
    throw new Error("The hub cannot be reached");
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
  if (error.status === 401) return "The API token is missing or wrong. Check it in Settings.";
  if (error.code === "read_only") return "The hub is read-only, so it sends no commands.";
  if (error.code === "unavailable") return "The device is not reachable right now.";
  if (error.code === "timeout") return "The device did not answer in time.";
  return error.message;
}

const timeFormat = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit" });
const dayTimeFormat = new Intl.DateTimeFormat(undefined, {
  weekday: "short",
  day: "numeric",
  month: "short",
  hour: "2-digit",
  minute: "2-digit",
});
const dayFormat = new Intl.DateTimeFormat(undefined, { weekday: "short", day: "numeric" });

function ago(ms) {
  if (!ms) return "never";
  const seconds = Math.max(0, (Date.now() - ms) / 1000);
  if (seconds < 60) return "just now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)} min ago`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)} h ago`;
  return dayTimeFormat.format(ms);
}

function number(value) {
  const digits = Math.abs(value) >= 100 ? 0 : 1;
  return value.toLocaleString(undefined, { maximumFractionDigits: digits });
}

const ACTION_WORDS = {
  turn_on: "Turn on",
  turn_off: "Turn off",
  toggle: "Toggle",
  open: "Open",
  close: "Close",
  stop: "Stop",
  set_position: "Set position",
};

/** What an entity's state reads as: { value, unit } */
function reading(entity) {
  const s = entity.state;
  if (!s) return { value: "No reading yet" };
  switch (s.kind) {
    case "switch":
    case "light":
      return { value: s.on ? "On" : "Off" };
    case "binary_sensor":
      return { value: s.on ? "Yes" : "No" };
    case "cover": {
      const words = { open: "Open", closed: "Closed", opening: "Opening", closing: "Closing", stopped: "Stopped" };
      const settled = s.motion === "stopped" || s.motion === "open";
      const partly = settled && s.position != null && s.position > 0 && s.position < 100;
      return { value: partly ? `${s.position} % open` : words[s.motion] };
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
    problem("To control devices, add the API token in Settings.");
    return;
  }
  setPending(entity.id, true);
  try {
    await api(`/entities/${entity.id}/command`, { method: "POST", body, auth: true });
    if ($("toast").classList.contains("problem")) hideToast();
  } catch (error) {
    setPending(entity.id, false);
    problem(`${entity.name}: ${explain(error)}`);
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
    if (what) return { device, what: what[0].toUpperCase() + what.slice(1) };
  }
  return { what: name };
}

function tile(entity) {
  let { value, unit } = reading(entity);
  // Nothing to show and no way to get it: say that once.
  const silent = !entity.available && !entity.state;
  if (silent) value = "Unavailable";
  const pending = state.pending.has(entity.id);
  const classes = ["tile", entity.kind];
  if (isDetail(entity)) classes.push("detail");
  if (!entity.available) classes.push("away");
  if (!entity.state) classes.push("blank");
  if (isOn(entity) && entity.kind !== "binary_sensor") classes.push("lit");
  if (pending) classes.push("pending");

  const { device, what } = label(entity);
  const name = h(
    "span",
    { class: "name" },
    device ? h("span", { class: "device", text: device }) : null,
    h("span", { class: "what", text: what }),
  );
  if (isNumeric(entity)) {
    // Marks the tiles that open a history chart.
    name.lastChild.append(
      h("svg", { class: "more", viewBox: "0 0 8 12", width: 8, height: 12, "aria-hidden": "true" },
        h("path", { svg: true, d: "M1.5 1.5 6 6l-4.5 4.5" })),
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
      ? h("span", { class: "status", text: "Waiting for the device" })
      : null
    : silent
      ? null
      : h("span", { class: "status", text: "Unavailable" });
  const attrs = { class: classes.join(" "), "data-id": entity.id };

  if (entity.kind === "switch" && can(entity, "toggle")) {
    return h(
      "button",
      {
        ...attrs,
        type: "button",
        role: "switch",
        "aria-label": entity.name,
        "aria-checked": String(isOn(entity)),
        // Not `disabled`: the keyboard must still be able to land on it
        // to learn that it is unavailable.
        "aria-disabled": entity.available ? null : "true",
        onclick: () =>
          entity.available
            ? command(entity, { action: isOn(entity) ? "turn_off" : "turn_on" })
            : toast(`${entity.name} is not reachable right now.`),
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
            "aria-label": `${label} ${entity.name}`,
            disabled: !entity.available,
            onclick: () => command(entity, { action }),
          })
        : null;
    const position = entity.state && entity.state.position;
    const slider = can(entity, "set_position")
      ? h(
          "label",
          { class: "slider" },
          h("span", { text: position == null ? "Position" : `Position: ${position} % open` }),
          h("input", {
            type: "range",
            min: 0,
            max: 100,
            step: 5,
            value: position == null ? 0 : position,
            disabled: !entity.available,
            "aria-valuetext": position == null ? "unknown" : `${position} % open`,
            // The tile is not redrawn while the slider is in use.
            onpointerdown: () => (state.dragging = entity.id),
            onpointercancel: () => (state.dragging = null),
            oninput: (event) => {
              state.dragging = entity.id;
              event.target.previousElementSibling.textContent = `Position: ${event.target.value} % open`;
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
      h("div", { class: "controls" }, button("open", "Open"), button("stop", "Stop"), button("close", "Close")),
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
        "aria-label": `${entity.name}: ${value}${unit ? ` ${unit}` : ""}. Show history`,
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
  return true;
}

const ORDER = { switch: 0, light: 0, cover: 1, binary_sensor: 2, sensor: 3 };

/** Controls first, each followed by its own readings; then plain sensors. */
function byDevice(a, b) {
  const [da, db] = [deviceOf(a.id), deviceOf(b.id)];
  const [ca, cb] = [state.controlled.has(da), state.controlled.has(db)];
  if (ca !== cb) return ca ? -1 : 1;
  if (da !== db) return da.localeCompare(db);
  return ORDER[a.kind] - ORDER[b.kind] || a.name.localeCompare(b.name);
}

function renderRooms() {
  const container = $("rooms");
  if (!state.rooms.length) {
    container.replaceChildren(
      h("p", {
        class: "empty",
        text: state.online ? "No devices yet. They appear here as soon as the hub finds them." : "Loading devices",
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
        h("h2", { class: "room-name", text: room.name }),
        entities.length
          ? h("div", { class: "tiles" }, ...entities.map(tile))
          : h("p", { class: "empty", text: "Nothing here yet. Check the room's members in casita.toml." }),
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
  link.textContent = online ? "Live" : "Reconnecting";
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
  mode.textContent = "The hub is read-only: you can watch, but it sends no commands.";
  renderSettings();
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
  $("chart-title").textContent = entity.name;
  const request = ++chart.request;
  const to = Date.now();
  const from = to - chart.hours * 3600 * 1000;
  $("plot").replaceChildren(h("p", { class: "empty", text: "Loading history" }));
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
    ? `Now ${current.value}${unit}`
    : `Unavailable. Last reading ${current.value}${unit}`;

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
          ? "Only one reading in this period. The line appears once the value changes."
          : "No readings in this period.",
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

  const svg = h("svg", { viewBox: `0 0 ${width} ${height}`, width, height, role: "img", "aria-label": `${entity.name} over the last ${chart.hours === 24 ? "24 hours" : "7 days"}` });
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
    const label = i === xTicks ? "now" : byDay ? dayFormat.format(t) : timeFormat.format(t);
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
    h("thead", {}, h("tr", {}, h("th", { text: "Time" }), h("th", { text: "Reading" }))),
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
  return entity ? entity.name : id;
}

const RESULT_WORDS = {
  ok: "Sent",
  dry_run: "Dry run",
  read_only: "Refused: read-only",
  unavailable: "Device unavailable",
  timeout: "No answer",
  rejected: "Device refused",
  unsupported: "Not supported",
  unknown_entity: "Unknown device",
  no_adapter: "No connection",
  invalid: "Invalid",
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
            ? `Last ran ${ago(rule.last_fired)}, ${rule.fired} ${rule.fired === 1 ? "time" : "times"} since the hub started`
            : "Has not run since the hub started"
          : `Off: ${rule.disabled_reason || "disabled"}`,
      }),
    ),
  );
  $("rules").replaceChildren(
    ...(rules.length
      ? rules
      : [h("li", { class: "empty", text: "No automations yet. Add [[automation]] blocks to casita.toml." })]),
  );

  const rows = commands.commands.map((record) => {
    const action = record.action === "set_position"
      ? `Set position ${record.position} %`
      : ACTION_WORDS[record.action] || record.action;
    const source = record.source.startsWith("automation:") ? record.source.slice(11) : "Dashboard or API";
    return h(
      "tr",
      {},
      h("td", { text: dayTimeFormat.format(record.at) }),
      h("td", { text: entityName(record.entity) }),
      h("td", { "data-label": "Command", text: action }),
      h("td", { "data-label": "From", text: source }),
      h("td", { "data-label": "Result", text: RESULT_WORDS[record.result] || record.result, title: record.detail || null }),
    );
  });
  $("commands").replaceChildren(
    h("thead", {}, h("tr", {}, ...["Time", "Device", "Command", "From", "Result"].map((text) => h("th", { text })))),
    h("tbody", {}, ...(rows.length ? rows : [h("tr", {}, h("td", { colspan: 5, class: "empty", text: "No commands yet." }))])),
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
    problem("Notifications are blocked for this site. Allow them in the browser settings.");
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
  toast("Notifications are on for this device.");
}

async function disablePush() {
  const endpoint = push.subscription.endpoint;
  await push.subscription.unsubscribe();
  push.subscription = null;
  await api("/push/subscriptions", { method: "DELETE", body: { endpoint }, auth: true }).catch(() => {});
  toast("Notifications are off for this device.");
}

function pushStatus() {
  const toggle = $("push-toggle");
  toggle.hidden = true;
  if (!push.hub) return "Checking";
  if (!push.hub.enabled) {
    return "Push is not set up on the hub (CASITA_VAPID_PRIVATE_KEY). Notifications are listed here, but not sent to your devices.";
  }
  if (!window.isSecureContext) {
    return "Browsers only allow push over HTTPS. Open the dashboard through its https address (for example with tailscale serve).";
  }
  if (!push.supported || !push.registration) {
    return "This browser cannot receive push here. On an iPhone or iPad, add the dashboard to the Home Screen first and open it from there.";
  }
  if (Notification.permission === "denied") {
    return "Notifications are blocked for this site. Allow them in the browser settings.";
  }
  if (!token()) return "Add the API token above to turn on notifications for this device.";
  toggle.hidden = false;
  toggle.textContent = push.subscription ? "Turn off notifications" : "Turn on notifications";
  return push.subscription
    ? "This device receives notifications from the hub."
    : "This device does not receive notifications yet.";
}

async function loadNotifications() {
  let data;
  try {
    data = await api("/notifications?limit=30");
  } catch {
    return;
  }
  const items = data.notifications.map((note) =>
    h(
      "li",
      {},
      h("strong", { text: note.title }),
      h("span", { text: note.body }),
      h("time", { datetime: new Date(note.at).toISOString(), text: ago(note.at) }),
    ),
  );
  $("notifications").replaceChildren(
    ...(items.length ? items : [h("li", { class: "empty", text: "No notifications yet." })]),
  );
}

function renderSettings() {
  $("token-state").textContent = token()
    ? "A token is saved in this browser. It can control devices and manage notifications."
    : "Without a token this dashboard only shows. The token is kept in this browser only.";
  $("token-remove").hidden = !token();
  $("push-state").textContent = pushStatus();
  $("push-test").hidden = !token();
  const health = state.health;
  const facts = health
    ? [
        ["Version", health.version],
        ["Mode", health.read_only ? "Read-only" : "Commands allowed"],
        ["Devices", `${health.available} of ${health.entities} values available`],
        ["Automations", String(health.automations)],
        ["Connection", state.online ? "Live" : "Reconnecting"],
      ]
    : [["Connection", "Reconnecting"]];
  $("facts").replaceChildren(...facts.flatMap(([term, value]) => [h("dt", { text: term }), h("dd", { text: value })]));
}

// ---------- wiring ----------

function showView() {
  const wanted = location.hash.slice(1);
  state.view = ["home", "automations", "settings"].includes(wanted) ? wanted : "home";
  for (const view of document.querySelectorAll(".view")) view.hidden = view.id !== `view-${state.view}`;
  for (const tab of document.querySelectorAll(".tabs a")) {
    if (tab.dataset.view === state.view) tab.setAttribute("aria-current", "page");
    else tab.removeAttribute("aria-current");
  }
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
  if (!value) return problem("Enter the token first.");
  localStorage.setItem(TOKEN_KEY, value);
  $("token").value = "";
  toast("Token saved in this browser.");
  refreshPush();
});

$("token-remove").addEventListener("click", () => {
  localStorage.removeItem(TOKEN_KEY);
  toast("Token removed from this browser.");
  renderSettings();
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
    toast(push.subscription ? "Test notification sent." : "Test notification added to the list.");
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
});
setInterval(() => {
  if (document.visibilityState !== "visible") return;
  if (state.view === "automations") loadAutomations();
  if (state.view === "settings") loadNotifications();
}, 15000);

showView();
connect();
initPush();
