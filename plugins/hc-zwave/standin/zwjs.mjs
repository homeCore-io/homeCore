#!/usr/bin/env node
// A zwave-js-server stand-in: its web socket with a made-up network, so
// hc-zwave is never tested against a real Z-Wave network. Development only.
//
//   node standin/zwjs.mjs [--port 3055]
//
// Answers the handshake (version, set_api_schema, start_listening with a
// controller and fourteen nodes: mains repeaters, battery sensors, a lock,
// one dead, one weak), says yes to every other command, and sends a
// `statistics updated` for a random node every few seconds so pages have
// something live to draw. No dependencies: the web socket framing is below.

import { createHash } from "node:crypto";
import { createServer } from "node:http";

const port = Number(process.argv[process.argv.indexOf("--port") + 1] || 3055) || 3055;

const stat = (rssi, repeaters = [], extra = {}) => ({
  commandsTX: 240, commandsRX: 310, commandsDroppedTX: 1, commandsDroppedRX: 0, timeoutResponse: 0, rtt: 28 + repeaters.length * 35,
  rssi, lwr: { protocolDataRate: 3, repeaters, rssi, repeaterRSSI: repeaters.map(() => rssi + 4), routeFailedBetween: [] }, ...extra,
});
const val = (commandClass, property, value, metadata = {}) => ({ commandClass, endpoint: 0, property, value, metadata });
const now = Date.now();
const seen = (min) => new Date(now - min * 60_000).toISOString();
// [id, name, room, maker, model, kind, rssi, repeaters, battery %, status (4 alive, 1 asleep, 3 dead)]
const NODES = [
  [2, "Kitchen Dimmer", "Kitchen", "Zooz", "ZEN77", "dimmer", -58, [], null, 4],
  [3, "Hall Switch", "Hall", "Zooz", "ZEN76", "switch", -64, [], null, 4],
  [5, "Porch Plug", "Porch", "Aeotec", "ZW096", "plug", -71, [3], null, 4],
  [8, "Garage Relay", "Garage", "Zooz", "ZEN16", "switch", -76, [3, 5], null, 4],
  [12, "Bedroom Dimmer", "Bedroom", "Inovelli", "LZW31", "dimmer", -67, [2], null, 4],
  [23, "Front Door Lock", "Entry", "Schlage", "BE469ZP", "lock", -74, [3], 82, 4],
  [38, "Back Door Sensor", "Kitchen", "Ring", "4SD2SZ", "contact", -80, [2], 64, 1],
  [39, "Basement Leak", "Basement", "Zooz", "ZSE42", "leak", -91, [3, 5, 8], 12, 1],
  [40, "Stairs Motion", "Hall", "Zooz", "ZSE18", "motion", -69, [], 100, 1],
  [41, "Attic Temp", "Attic", "Aeotec", "ZWA039", "temp", -84, [2, 12], 47, 1],
  [45, "Shed Switch", "Shed", "GE", "14291", "switch", -95, [3, 5], null, 3],
  [46, "Office Blind", "Office", "iBlinds", "V3", "cover", -62, [], 71, 4],
  [47, "Thermostat", "Living", "Honeywell", "T6 Pro", "thermostat", -66, [2], null, 4],
];
const VALUES = {
  dimmer: () => [val(38, "currentValue", 60, { max: 99 }), val(38, "targetValue", 60, { writeable: true, max: 99 })],
  switch: () => [val(37, "currentValue", true), val(37, "targetValue", true, { writeable: true })],
  plug: () => [val(37, "currentValue", false), val(37, "targetValue", false, { writeable: true }), val(50, "value", 0, { unit: "W" })],
  lock: () => [val(98, "currentMode", 255), val(98, "targetMode", 255, { writeable: true })],
  contact: () => [val(113, "Access Control", 23)],
  leak: () => [val(113, "Water Alarm", 0)],
  motion: () => [val(113, "Home Security", 0)],
  temp: () => [val(49, "Air temperature", 18.5, { unit: "°C" }), val(49, "Humidity", 44, { unit: "%" })],
  cover: () => [val(38, "currentValue", 50, { max: 99 }), val(38, "targetValue", 50, { writeable: true, max: 99 })],
  thermostat: () => [val(49, "Air temperature", 20.5, { unit: "°C" }), val(64, "mode", 1, { states: { 0: "Off", 1: "Heat" } }), val(67, "setpoint", 21, { unit: "°C" })],
};
const GENERIC = { dimmer: "Multilevel Switch", switch: "Binary Switch", plug: "Binary Switch", lock: "Entry Control", contact: "Notification Sensor", leak: "Notification Sensor", motion: "Notification Sensor", temp: "Multilevel Sensor", cover: "Multilevel Switch", thermostat: "Thermostat" };
const node = ([id, name, location, manufacturer, label, kind, rssi, repeaters, battery, status]) => ({
  nodeId: id, name, location, status, ready: true, isListening: battery === null, isFrequentListening: kind === "lock" ? "1000ms" : false,
  manufacturer, label, firmwareVersion: "1.4", deviceConfig: { manufacturer, label, description: `${manufacturer} ${label}` },
  deviceClass: { generic: { label: GENERIC[kind] }, specific: { label: GENERIC[kind] } }, interviewStage: 5, highestSecurityClass: kind === "lock" ? 2 : 1, isSecure: true,
  isControllerNode: false, lastSeen: seen(status === 3 ? 60 * 26 : battery === null ? 1 : 40),
  statistics: stat(rssi, repeaters, status === 3 ? { commandsTX: 60, timeoutResponse: 22 } : rssi <= -90 ? { commandsDroppedTX: 30 } : {}),
  values: [...VALUES[kind](), ...(battery !== null ? [val(128, "level", battery, { unit: "%" }), ...(kind === "lock" ? [] : [val(132, "wakeUpInterval", 3600)])] : [])],
});
const controller = {
  nodeId: 1, name: "Controller", location: "Office", status: 4, ready: true, isListening: true, isFrequentListening: false, manufacturer: "Zooz", label: "ZST39 LR",
  firmwareVersion: "1.50", deviceConfig: { manufacturer: "Zooz", label: "ZST39 LR", description: "800 Series Long Range USB Controller" }, deviceClass: { generic: { label: "Static Controller" } },
  interviewStage: 5, isControllerNode: true, statistics: {}, values: [],
};
const state = () => ({
  driver: { logConfig: {}, statisticsEnabled: false },
  controller: { homeId: 0xe3a17c40, ownNodeId: 1, sdkVersion: "7.22.1", firmwareVersion: "1.50", rfRegion: 1, inclusionState: 0, isRebuildingRoutes: false,
    statistics: { messagesTX: 18230, messagesRX: 22410, messagesDroppedRX: 12, NAK: 3, CAN: 41, timeoutACK: 2, timeoutResponse: 5, timeoutCallback: 9, messagesDroppedTX: 4, backgroundRSSI: { channel0: { average: -98, current: -99 }, channel1: { average: -101, current: -100 }, timestamp: now } } },
  nodes: [controller, ...NODES.map(node)],
});

// ── web socket framing (text frames only) ───────────────────────────────────
const frame = (text) => {
  const body = Buffer.from(text);
  const head = body.length < 126 ? Buffer.from([0x81, body.length]) : body.length < 65536 ? Buffer.from([0x81, 126, body.length >> 8, body.length & 255]) : Buffer.concat([Buffer.from([0x81, 127]), (() => { const b = Buffer.alloc(8); b.writeBigUInt64BE(BigInt(body.length)); return b; })()]);
  return Buffer.concat([head, body]);
};
function reader(onText, onClose) {
  let buf = Buffer.alloc(0);
  return (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    for (;;) {
      if (buf.length < 2) return;
      const op = buf[0] & 15;
      let len = buf[1] & 127, at = 2;
      if (len === 126) { if (buf.length < 4) return; len = buf.readUInt16BE(2); at = 4; }
      else if (len === 127) { if (buf.length < 10) return; len = Number(buf.readBigUInt64BE(2)); at = 10; }
      const masked = buf[1] & 128;
      if (buf.length < at + (masked ? 4 : 0) + len) return;
      const mask = masked ? buf.subarray(at, at + 4) : null;
      at += masked ? 4 : 0;
      const body = Buffer.from(buf.subarray(at, at + len));
      if (mask) for (let i = 0; i < body.length; i++) body[i] ^= mask[i % 4];
      buf = buf.subarray(at + len);
      if (op === 8) return onClose();
      if (op === 1) onText(body.toString());
    }
  };
}

const sockets = new Set();
const server = createServer((_, res) => res.writeHead(426).end());
server.on("upgrade", (req, socket) => {
  const accept = createHash("sha1").update(req.headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64");
  socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
  const send = (o) => socket.writable && socket.write(frame(JSON.stringify(o)));
  sockets.add(send);
  socket.on("close", () => sockets.delete(send));
  socket.on("error", () => sockets.delete(send));
  send({ type: "version", driverVersion: "15.3.0", serverVersion: "3.0.2", homeId: 0xe3a17c40, minSchemaVersion: 0, maxSchemaVersion: 44 });
  socket.on("data", reader((text) => {
    const m = JSON.parse(text);
    const ok = (result = {}) => send({ type: "result", success: true, messageId: m.messageId, result });
    if (m.command === "start_listening") return ok({ state: state() });
    if (m.command === "node.get_state") { const n = state().nodes.find((x) => x.nodeId === m.nodeId); return n ? ok({ state: n }) : send({ type: "result", success: false, messageId: m.messageId, errorCode: "node_not_found" }); }
    if (m.command === "node.ping") return ok({ responded: NODES.find((n) => n[0] === m.nodeId)?.[9] !== 3 });
    return ok();
  }, () => socket.end()));
});
// Something live: a node's figures move a little every few seconds.
setInterval(() => {
  const n = NODES[Math.floor(Math.random() * NODES.length)];
  if (n[9] === 3) return;
  const rssi = n[6] + Math.round(Math.random() * 6 - 3);
  for (const send of sockets) send({ type: "event", event: { source: "node", event: "statistics updated", nodeId: n[0], statistics: stat(rssi, n[7], { commandsTX: 240 + Math.floor((Date.now() - now) / 3000) }) } });
}, 3000).unref?.();
server.listen(port, "127.0.0.1", () => console.log(`zwave-js-server stand-in on ws://127.0.0.1:${port} with ${NODES.length} nodes`));
