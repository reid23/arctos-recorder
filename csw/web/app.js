"use strict";

// The camera's page: what it is doing, previews and controls for the device
// in control, and its recordings. One WebSocket carries, in order, the
// camera's status (JSON, at least every couple of seconds), previews (a side
// byte, then a JPEG) and commands, each answered by the status that follows
// it. The page says when it has shown each preview, and the camera sends
// only a few ahead, so a slow link slows the previews, not the answers.
//
// The page shows only what the camera last said, and says so when it can't
// hear the camera.

const $ = (id) => document.getElementById(id);

// Which device this is, kept across reloads so a reload keeps control.
const client =
  sessionStorage.getItem("arctos-client") ||
  (() => {
    const id = Math.random().toString(36).slice(2) + Date.now().toString(36);
    sessionStorage.setItem("arctos-client", id);
    return id;
  })();

// Without word from the camera for this long, the connection is taken as
// lost.
const SILENCE_MS = 6000;
// A command not answered within this long is given up on.
const ANSWER_MS = 10000;

let socket = null;
// Whether the camera has been heard from lately on the open socket.
let live = false;
let lastHeard = 0;
let status = null;
// The command sent and not yet answered: its id and name.
let pending = null;
let nextCommand = 1;
// The camera's clock minus this device's, in microseconds.
let cameraAhead = 0;
let controlling = false;
// Which control prompt is showing, if any: "taken", "busy" or "free".
let prompt = null;
let showingRecordings = false;
const previewUrls = [null, null];

// Connection

function connect() {
  const opened = new WebSocket(`ws://${location.host}/api/live?client=${encodeURIComponent(client)}`);
  opened.binaryType = "arraybuffer";
  opened.onmessage = (event) => {
    if (opened !== socket) return;
    lastHeard = Date.now();
    if (!live) {
      live = true;
      renderConnection();
    }
    if (typeof event.data === "string") {
      onStatus(JSON.parse(event.data));
    } else {
      onPreview(event.data);
    }
  };
  opened.onclose = () => {
    if (opened === socket) lost();
  };
  socket = opened;
  lastHeard = Date.now();
}

// Drops the socket, however it went, and tries again.
function lost() {
  const old = socket;
  socket = null;
  live = false;
  if (old) {
    old.onclose = null;
    old.close();
  }
  if (pending) {
    answered(pending.id, "The connection to the camera dropped before it answered. Check what it is doing above before trying again.");
  }
  renderConnection();
  setTimeout(() => {
    if (!socket) connect();
  }, 1000);
}

setInterval(() => {
  if (socket && Date.now() - lastHeard > SILENCE_MS) lost();
}, 1000);

function renderConnection() {
  $("link").classList.toggle("up", live);
  $("offline").hidden = live;
  $("offline-network").textContent = status ? `“${status.camera}”` : "the camera's";
  if (status) render();
}

function onPreview(data) {
  const from = socket;
  const bytes = new Uint8Array(data);
  const side = bytes[0];
  const url = URL.createObjectURL(new Blob([bytes.subarray(1)], { type: "image/jpeg" }));
  const image = new Image();
  image.src = url;
  image
    .decode()
    .then(() => {
      if (!controlling || from !== socket) {
        URL.revokeObjectURL(url);
        return;
      }
      $(`preview-${side}`).src = url;
      if (previewUrls[side]) URL.revokeObjectURL(previewUrls[side]);
      previewUrls[side] = url;
    })
    .catch(() => URL.revokeObjectURL(url))
    .finally(() => {
      if (from === socket && from.readyState === WebSocket.OPEN) from.send(JSON.stringify({ type: "shown" }));
    });
}

function clearPreviews() {
  for (const side of [0, 1]) {
    $(`preview-${side}`).removeAttribute("src");
    if (previewUrls[side]) URL.revokeObjectURL(previewUrls[side]);
    previewUrls[side] = null;
  }
}

function onStatus(next) {
  status = next;
  cameraAhead = status.now - Date.now() * 1000;
  if (status.answer) answered(status.answer.id, status.answer.error);
  $("camera-name").textContent = status.camera;
  document.title = `Arctos ${status.camera}`;
  followControl();
  render();
  if (showingRecordings) loadRecordings();
}

// Control

function followControl() {
  if (status.you_control) {
    if (prompt) closeDialog();
    if (!controlling) {
      controlling = true;
      setClocks();
    }
    return;
  }
  if (controlling) {
    controlling = false;
    clearPreviews();
    askAboutControl("taken");
  } else if (!prompt) {
    askAboutControl(status.controlled ? "busy" : "free");
  }
}

function askAboutControl(kind) {
  const titles = {
    taken: "Another device took control",
    busy: "Another device is using this camera",
    free: "No device is controlling this camera",
  };
  const texts = {
    taken: "You can take back control, which will show them this message.",
    busy: "Take control here, and the other device can only look on until it takes control back.",
    free: "Take control to see the cameras and record.",
  };
  showDialog(titles[kind], texts[kind], [
    { label: kind === "taken" ? "Take control back" : "Take control", kind: "primary", action: takeControl, keepOpen: true },
  ]);
  prompt = kind;
}

function takeControl() {
  $("dialog-text").textContent = command("take_control")
    ? "Taking control…"
    : "Not connected to the camera yet. Try again in a moment.";
}

// The camera's clock is set from Arctos's, as this device measures it, or
// else from this device's.
async function setClocks() {
  $("clock-text").textContent = "Setting…";
  let arctosAhead = null;
  let roundTrip = null;
  for (let probe = 0; probe < 3; probe++) {
    const abort = new AbortController();
    const timeout = setTimeout(() => abort.abort(), 3000);
    try {
      const sent = Date.now();
      const response = await fetch(`${status.arctos_url}/_api/server-time`, { signal: abort.signal, cache: "no-store" });
      const body = await response.json();
      const received = Date.now();
      if (roundTrip === null || received - sent < roundTrip) {
        roundTrip = received - sent;
        arctosAhead = body.server_time * 1000 - (sent + received) / 2;
      }
    } catch {
      break;
    } finally {
      clearTimeout(timeout);
    }
  }
  const now = Date.now();
  try {
    await send("/api/clock", {
      client,
      device: now * 1000,
      arctos: arctosAhead === null ? null : Math.round((now + arctosAhead) * 1000),
      arctos_round_trip: roundTrip === null ? null : roundTrip * 1000,
    });
  } catch (error) {
    $("clock-text").textContent = error.message;
  }
}

// Recording

// Sends a command unless one is waiting for its answer or the camera
// can't be heard. Whether it was sent.
function command(name) {
  if (pending || !live) return false;
  const id = nextCommand++;
  socket.send(JSON.stringify({ type: "command", id, command: name }));
  pending = {
    id,
    name,
    timer: setTimeout(() => {
      if (pending && pending.id === id) lost();
    }, ANSWER_MS),
  };
  $("control-error").hidden = true;
  render();
  return true;
}

function answered(id, error) {
  if (!pending || pending.id !== id) return;
  clearTimeout(pending.timer);
  const name = pending.name;
  pending = null;
  if (!error) return;
  if (name === "take_control") {
    $("dialog-text").textContent = error;
  } else {
    $("control-error").textContent = error;
    $("control-error").hidden = false;
  }
}

const PENDING_LABELS = { start: "Starting…", pause: "Pausing…", resume: "Resuming…", stop: "Stopping…" };
const BUTTON_LABELS = { start: "Start recording", pause: "Pause", resume: "Resume", stop: "Stop" };

$("start").onclick = () => command("start");
$("pause").onclick = () => command("pause");
$("resume").onclick = () => command("resume");
$("stop").onclick = () =>
  showDialog("Stop this recording?", "This ends the recording. A new one can start afterwards.", [
    {
      label: "Yes, stop",
      kind: "primary",
      action: () => {
        if (command("stop")) return;
        $("control-error").textContent = "Not connected to the camera, so it is still recording.";
        $("control-error").hidden = false;
      },
    },
    { label: "Continue this recording", kind: "plain" },
  ]);

function render() {
  const session = status.session;
  $("base-notice").hidden = !status.base_connected;

  const state = session ? session.state : null;
  $("status-card").classList.toggle("stale", !live);
  $("state-dot").className = "dot" + (state === "recording" ? " recording" : state === "paused" ? " paused" : "");
  $("previews").classList.toggle("stale", !live);
  $("state-label").textContent = state === "recording" ? "Recording" : state === "paused" ? "Paused" : "Ready";
  $("session-name").textContent = [live ? "" : "Last known", session ? session.id : ""].filter(Boolean).join(" · ");
  $("interrupted").hidden = !status.interrupted;
  if (status.interrupted) $("interrupted-start").textContent = when(status.interrupted.events[0].at);
  renderElapsed();

  const locked = !status.you_control || !live || pending !== null;
  $("start").hidden = Boolean(session);
  $("pause").hidden = state !== "recording";
  $("resume").hidden = state !== "paused";
  $("stop").hidden = !session;
  for (const name of ["start", "pause", "resume", "stop"]) {
    const button = $(name);
    const waiting = pending && pending.name === name;
    button.disabled = locked || (name === "start" && status.base_connected);
    button.classList.toggle("waiting", Boolean(waiting));
    button.textContent = waiting ? PENDING_LABELS[name] : BUTTON_LABELS[name];
  }

  if (status.disk) {
    const free = status.disk.total - status.disk.used;
    $("disk-text").textContent = `${bytes(free)} of ${bytes(status.disk.total)}`;
    $("disk-meter").style.width = `${(100 * status.disk.used) / status.disk.total}%`;
    $("disk-meter").classList.toggle("low", free < status.disk.total / 10);
  }

  const reading = status.clock;
  if (!reading) {
    $("clock-text").textContent = controlling ? "Setting…" : "Not set";
  } else if (reading.set_to === "arctos") {
    $("clock-text").textContent = "Set from Arctos";
  } else if (reading.set_to === "device") {
    $("clock-text").textContent = "Set from a phone (Arctos unreachable)";
  } else {
    $("clock-text").textContent = "Kept while recording";
  }
}

// Microseconds recorded so far, pauses left out.
function recorded(events, now) {
  let total = 0;
  let since = null;
  for (const event of events) {
    if (event.action === "start" || event.action === "resume") {
      since = event.at;
    } else if (since !== null) {
      total += event.at - since;
      since = null;
    }
  }
  return since === null ? total : total + (now - since);
}

function renderElapsed() {
  const session = status && status.session;
  $("elapsed").textContent = session ? clock(recorded(session.events, Date.now() * 1000 + cameraAhead)) : "";
}

setInterval(renderElapsed, 250);

// Recordings

$("tab-camera").onclick = () => showTab(false);
$("tab-recordings").onclick = () => showTab(true);

function showTab(recordings) {
  showingRecordings = recordings;
  $("camera-view").hidden = recordings;
  $("recordings-view").hidden = !recordings;
  $("tab-camera").classList.toggle("selected", !recordings);
  $("tab-recordings").classList.toggle("selected", recordings);
  $("tab-camera").setAttribute("aria-selected", String(!recordings));
  $("tab-recordings").setAttribute("aria-selected", String(recordings));
  if (recordings) loadRecordings();
}

let loading = false;

async function loadRecordings() {
  if (loading) return;
  loading = true;
  try {
    const response = await fetch("/api/recordings", { cache: "no-store" });
    if (response.ok) renderRecordings(await response.json());
  } finally {
    loading = false;
  }
}

function renderRecordings(sessions) {
  const list = $("recordings");
  list.replaceChildren();
  $("recordings-empty").hidden = sessions.length > 0;
  for (const session of sessions) {
    const open = session.state === "recording" || session.state === "paused";
    const started = session.events.length ? session.events[0].at : 0;
    const end = open ? Date.now() * 1000 + cameraAhead : session.events[session.events.length - 1].at;
    const pauses = session.events.filter((event) => event.action === "pause").length;

    const card = element("div", "session");
    const title = element("h3", "", when(started));
    if (session.state !== "stopped") {
      const labels = { recording: "Recording", paused: "Paused", interrupted: "Interrupted" };
      title.append(element("span", open ? "badge live" : "badge", labels[session.state]));
    }
    card.append(title);
    const parts = [`${duration(recorded(session.events, end))} recorded`];
    if (pauses) parts.push(pauses === 1 ? "1 pause" : `${pauses} pauses`);
    parts.push(bytes(session.bytes));
    card.append(element("div", "details", parts.join(" · ")));

    const actions = element("div", "actions");
    const download = element("a", "action" + (open ? " disabled" : ""), "Download");
    download.href = `/api/recordings/${encodeURIComponent(session.id)}/archive`;
    download.setAttribute("download", `${session.id}.tar`);
    const remove = element("button", "action danger", "Delete");
    remove.disabled = open || !status || !status.you_control;
    remove.onclick = () =>
      showDialog(
        "Delete this recording?",
        `${when(started)}, ${bytes(session.bytes)}. It can't be brought back.`,
        [
          { label: "Delete", kind: "primary", action: () => deleteRecording(session.id) },
          { label: "Keep it", kind: "plain" },
        ],
      );
    actions.append(download, remove);
    card.append(actions);
    list.append(card);
  }
}

async function deleteRecording(id) {
  try {
    await send(`/api/recordings/${encodeURIComponent(id)}?client=${encodeURIComponent(client)}`, null, "DELETE");
  } catch (error) {
    showDialog("Couldn't delete it", error.message, [{ label: "OK", kind: "plain" }]);
  }
  loadRecordings();
}

// Dialogs, made here rather than with the browser's, which some block.

function showDialog(title, text, buttons) {
  prompt = null;
  $("dialog-title").textContent = title;
  $("dialog-text").textContent = text;
  const row = $("dialog-buttons");
  row.replaceChildren();
  for (const button of buttons) {
    const element = document.createElement("button");
    element.className = button.kind;
    element.textContent = button.label;
    element.onclick = () => {
      if (!button.keepOpen) closeDialog();
      if (button.action) button.action();
    };
    row.append(element);
  }
  $("dialog").hidden = false;
}

function closeDialog() {
  $("dialog").hidden = true;
  prompt = null;
}

// Helpers

async function send(path, body, method = "POST") {
  const response = await fetch(path, {
    method,
    headers: body === null ? {} : { "Content-Type": "application/json" },
    body: body === null ? undefined : JSON.stringify(body),
  });
  if (!response.ok) throw new Error((await response.text()) || `The camera answered ${response.status}.`);
  return response.status === 204 ? null : response.json();
}

function element(tag, className, text) {
  const made = document.createElement(tag);
  if (className) made.className = className;
  if (text !== undefined) made.textContent = text;
  return made;
}

function bytes(count) {
  if (count >= 1e9) return `${(count / 1e9).toFixed(1)} GB`;
  if (count >= 1e6) return `${Math.round(count / 1e6)} MB`;
  return `${Math.round(count / 1e3)} kB`;
}

function clock(micros) {
  const seconds = Math.max(0, Math.floor(micros / 1e6));
  const two = (n) => String(n).padStart(2, "0");
  const hours = Math.floor(seconds / 3600);
  const rest = `${two(Math.floor(seconds / 60) % 60)}:${two(seconds % 60)}`;
  return hours ? `${hours}:${rest}` : rest;
}

function duration(micros) {
  const seconds = Math.round(micros / 1e6);
  if (seconds < 60) return `${seconds} s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} min ${seconds % 60} s`;
  return `${Math.floor(minutes / 60)} h ${minutes % 60} min`;
}

function when(micros) {
  return new Date(micros / 1000).toLocaleString([], {
    weekday: "short",
    day: "numeric",
    month: "short",
    hour: "numeric",
    minute: "2-digit",
  });
}

$("page-link").href = location.origin + "/";
$("page-link").textContent = location.origin;
connect();
