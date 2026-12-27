// The helper's status page: polls /api/status and shows it. Its only actions manage the apps connected to the helper
// (allow, remove, replace the connection key) and, with the library in Dropbox, the connection to it; all need a
// browser the owner signed in. Its session is kept in this page's own storage, which (unlike a cookie) no other service
// on the NAS's address can read, and sent as a bearer token.
"use strict";

const $ = (id) => document.getElementById(id);
const SESSION = "photoflock-owner-session";
// Read for each request, never cached: another tab may have signed in or out meanwhile.
function stored() {
  const session = localStorage.getItem(SESSION) || "";
  return /^[0-9a-f]{64}$/.test(session) ? session : "";
}
const authorization = (session) => (session ? { Authorization: `Bearer ${session}` } : {});
// Forgets `sent`, the session a request carried, after the helper answered it as not signed in. Only that exact session,
// and only while it's still the one kept: an answer to a request sent before a sign-in (here or in another tab) must
// not throw away the session that sign-in made.
function forget(sent) {
  if (sent && stored() === sent) localStorage.removeItem(SESSION);
}

function bytes(n) {
  if (n == null) return "—";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1000 && i < units.length - 1) { n /= 1000; i++; }
  return `${n.toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}
const count = (n) => (n == null ? "—" : n.toLocaleString());
function duration(s) {
  if (s == null) return "—";
  if (s < 60) return `${Math.round(s)} s`;
  if (s < 3600) return `${Math.round(s / 60)} min`;
  const h = Math.floor(s / 3600), m = Math.round((s % 3600) / 60);
  return h < 48 ? `${h} h ${m} min` : `${Math.round(h / 24)} days`;
}
function ago(t, now) {
  if (t == null) return "—";
  const s = now - t;
  if (Math.abs(s) < 5) return "just now";
  return s > 0 ? `${duration(s)} ago` : `in ${duration(-s)}`;
}
const when = (t) => new Date(t * 1000).toLocaleString();

// Text only: every value is set as text, never as markup.
function facts(dl, rows) {
  dl.replaceChildren(...rows.filter(Boolean).flatMap(([k, v, cls]) => {
    const dt = document.createElement("dt"); dt.textContent = k;
    const dd = document.createElement("dd"); dd.textContent = v;
    if (cls) dd.className = cls;
    return [dt, dd];
  }));
}
function outcomeClass(text) {
  if (!text) return "";
  return /^saved|^unchanged/.test(text) ? "ok" : /held|waiting|fuller/.test(text) ? "wait" : "";
}

// The folder a pass is reading, for the progress line.
function folderName(folder, capital) {
  const name = folder === "Library" ? "library's photos" : "photo folder";
  return capital ? name[0].toUpperCase() + name.slice(1) : name;
}

// Whether the Inbox is watched for changes (with the library in Dropbox), and when it last changed.
function inboxLine(s) {
  if (!s.inbox) return null;
  return ["Inbox", s.inbox.text + (s.inbox.changedAt ? ` · last change ${ago(s.inbox.changedAt, s.now)}` : "")];
}

// `sent`: the session the request for `s` carried.
function render(s, sent) {
  $("name").textContent = s.name;
  $("identity").textContent = `Device ${s.device} · version ${s.version} · up ${duration(s.now - s.startedAt)}`;
  $("security-code").hidden = !s.securityCode;
  $("security-code").textContent = `Security code ${s.securityCode} (the PhotoFlock app may ask for it if this helper was reset)`;
  $("phase").textContent = s.phase;
  $("phase").className = `phase ${s.phase}`;

  const p = s.progress;
  $("progress-card").hidden = !p;
  if (p) {
    const done = s.phase === "thumbnails" ? (p.thumbnailsToMake ? p.thumbnailsMade / p.thumbnailsToMake : 1)
      : s.phase === "previews" ? (p.previewsToMake ? p.previewsMade / p.previewsToMake : 1)
      : p.toReadBytes ? p.readBytes / p.toReadBytes : s.phase === "listing" ? 0 : 1;
    $("bar-fill").style.width = `${Math.min(100, done * 100).toFixed(1)}%`;
    $("progress-line").textContent = s.phase === "thumbnails"
      ? `Making grid thumbnails: ${count(p.thumbnailsMade)} of ${count(p.thumbnailsToMake)}`
      : s.phase === "previews"
      ? `Previews: ${count(p.previewsMade)} of ${count(p.previewsToMake)} photos decided`
      : s.phase === "listing"
      ? `Listing the ${folderName(p.folder)}: ${count(p.listed)} files, ${bytes(p.listedBytes)} so far`
      : `${folderName(p.folder, true)}: ${count(p.read)} of ${count(p.toRead)} changed files read · ${bytes(p.readBytes)} of ${bytes(p.toReadBytes)}`;
    facts($("progress-facts"), [
      ["Pass", p.pass ? `#${p.pass}, started ${ago(p.startedAt, s.now)}` : `the Inbox changed: started ${ago(p.startedAt, s.now)}`],
      ["Files in the folder", `${count(p.listed)} (${bytes(p.listedBytes)})`],
      ["Unchanged since last read", count(p.reused)],
      ["Hashing rate", p.bytesPerSecond ? `${bytes(p.bytesPerSecond)}/s` : "—"],
      ["Time left", p.etaSeconds != null ? `about ${duration(p.etaSeconds)}` : "—"],
      p.unreadable ? ["Couldn't read (kept as before)", count(p.unreadable), "wait"] : null,
      p.inFlux ? ["Changing while read (next pass)", count(p.inFlux), "wait"] : null,
    ]);
  }

  const l = s.lastPass;
  facts($("last"), l ? [
    ["Finished", `${ago(l.at, s.now)} (${duration(l.seconds)})`],
    ["Files", `${count(l.files)} (${count(l.read)} read)`],
    ["Complete", l.complete ? "yes" : "no", l.complete ? "ok" : "wait"],
    ["Archive", l.archive || "none yet"],
    ["Digest lists", l.facts || "—", outcomeClass(l.facts)],
    ["Browse index", l.browseIndex || "—", outcomeClass(l.browseIndex)],
    ...(l.library ? [
      ["Library's photos", `${count(l.library.files)} files (${count(l.library.read)} read)` +
        (l.library.mirrored || l.library.fromDropbox || l.library.notRead
          ? ` · ${count(l.library.mirrored)} indexed from the folder, ${count(l.library.fromDropbox)} through Dropbox` +
            (l.library.downloaded ? ` (${count(l.library.downloaded)} downloaded this pass)` : "") +
            (l.library.notRead ? `, ${count(l.library.notRead)} not read yet` : "")
          : "")],
      ["Library's digest list", l.library.facts || "—", outcomeClass(l.library.facts)],
      ["Library's browse index", l.library.browseIndex || l.library.note || "—", l.library.browseIndex ? outcomeClass(l.library.browseIndex) : "wait"],
    ] : []),
    ...(l.folders || []).map((f) => [
      f.folder,
      `${count(f.indexed)} of ${count(f.listed)} indexed` + (f.downloaded ? ` (${count(f.downloaded)} downloaded this pass)` : "") +
        ` · browse index ${f.browseIndex || f.note || "—"}`,
      f.browseIndex ? outcomeClass(f.browseIndex) : "wait",
    ]),
    ["Next pass", s.nextPassAt ? ago(s.nextPassAt, s.now) : s.progress ? "running now" : "—"],
    inboxLine(s),
  ] : [["Finished", "no pass yet"], inboxLine(s)]);
  $("last-note").hidden = !(l && l.note);
  $("last-note").textContent = (l && l.note) || "";

  const w = s.lastWritten;
  facts($("written"), w ? [
    ["When", `${when(w.at)} (${ago(w.at, s.now)})`],
    ["Device file", `devices/${s.device}.json`],
    ["Digest lists", w.facts ? `facts/${s.device}/ · ${w.facts}` : "—"],
    ["Browse index", w.archive ? `index/${w.archive}.base/ · ${w.browseIndex}` : "—"],
    w.library && w.library.id ? ["Library's browse index", `index/${w.library.id}.base/ · ${w.library.browseIndex || "—"}`] : null,
    ["Lease", s.lease || "—"],
  ] : [["When", "nothing written yet"], ["Lease", s.lease || "—"]]);

  $("devices").replaceChildren(...(s.devices.length ? s.devices : [null]).map((d) => {
    const tr = document.createElement("tr");
    const cells = d ? [d.name || d.id, d.kind === "helper" ? "Helper" : "Mac", ago(d.seenAt, s.now), d.digests == null ? "—" : count(d.digests),
      [d.active ? "active" : "inactive", d.archiveOwner ? "Archive's Mac" : null].filter(Boolean).join(" · ")] : ["No other devices yet", "", "", "", ""];
    cells.forEach((text) => { const td = document.createElement("td"); td.textContent = text; tr.append(td); });
    return tr;
  }));

  renderOwner(s, sent);
  renderConnect(s);
  renderLibrary(s);

  $("problems").replaceChildren(...(s.problems.length ? s.problems : [null]).map((p) => {
    const li = document.createElement("li");
    if (!p) { li.textContent = "None."; return li; }
    const time = document.createElement("time"); time.textContent = ago(p.at, s.now);
    li.append(time, document.createTextNode(p.text));
    return li;
  }));
  renderPreviews(s);
  $("footer").textContent = `Catalog: ${count(s.catalogFiles)} files · updated ${new Date().toLocaleTimeString()}`;
}

// What the previews store holds: made ones, the NAS's own thumbnails found, and photos with none by why.
function renderPreviews(s) {
  const v = s.previews;
  $("previews-card").hidden = !v;
  if (!v) return;
  const why = {
    "no-nas-thumbnail": "no NAS thumbnail newer than the photo", format: "a format the helper can't decode (HEIC, PNG, CR3, video) and no NAS thumbnail",
    "small-preview": "a RAW with only a small embedded preview, and no NAS thumbnail", undecodable: "couldn't be decoded, and no NAS thumbnail",
    "too-large": "too large to read, and no NAS thumbnail", limit: "over the size limit, and no NAS thumbnail", unwritable: "couldn't be written",
  };
  const mode = v.mode === "generate"
    ? `made by the helper, ${v.edge} px${v.limitBytes ? `, at most ${bytes(v.limitBytes)}` : ""}; the NAS's own thumbnails otherwise`
    : "the NAS's own thumbnails (Synology Photos' 1280 px), nothing stored";
  facts($("previews"), [
    ["Previews", mode],
    v.generated || v.mode === "generate" ? ["Made by the helper", `${count(v.generated)} (${bytes(v.bytes)})`] : null,
    ["The NAS's thumbnails", count(v.nas)],
    v.heldOut ? ["Held out by the size limit", count(v.heldOut), "wait"] : null,
    ...Object.entries(v.missing || {}).map(([reason, n]) => [`None: ${why[reason] || reason}`, count(n), "wait"]),
  ]);
}

function renderConnect(s) {
  const c = s.connect;
  $("connect-card").hidden = !c;
  if (!c) return;
  const parts = [];
  if (!c.autoConnect) {
    parts.push("Automatic connection is off: apps can't connect with the library's key.");
  } else {
    parts.push("Apps that can open this library connect automatically at home, with a key the helper keeps in it and replaces daily. A new one waits here to be allowed before it works away from home or can change these settings.");
    if (c.keyCreatedAt) parts.push(`Key made ${ago(c.keyCreatedAt, s.now)}, next replaced ${ago(c.nextRotationAt, s.now)}.`);
    if (c.previousAcceptedUntil) parts.push(`The key before is still accepted until ${when(c.previousAcceptedUntil)}.`);
    if (!c.published) parts.push("The key isn't in the library yet: see Problems.");
  }
  if (!c.canManage) parts.push("Sign in (above) to manage apps from this page.");
  $("connect-line").textContent = parts.join(" ");
  $("rotate").hidden = !(c.canManage && c.autoConnect);

  const { devices = [], review = false } = s.paired || {};
  $("review").hidden = !(review && c.canManage);
  $("paired").replaceChildren(...(devices.length ? devices : [null]).map((d) => {
    const tr = document.createElement("tr");
    if (!d) {
      const td = document.createElement("td"); td.colSpan = 5; td.textContent = "No apps have connected yet."; tr.append(td);
      return tr;
    }
    [KINDS[d.kind] ? `${d.name} (${KINDS[d.kind]})` : d.name, when(d.joinedAt), ago(d.seenAt, s.now), standing(d)].forEach((text) => {
      const td = document.createElement("td"); td.textContent = text; tr.append(td);
    });
    if (d.state === "waiting") tr.children[3].className = "wait";
    const td = document.createElement("td");
    if (c.canManage && d.id) {
      const button = (title, question, path, more = {}) => {
        const button = document.createElement("button");
        button.type = "button";
        button.textContent = title;
        button.setAttribute("aria-label", `${title}: ${d.name}`);
        button.addEventListener("click", () => { if (confirm(question)) act(path, { device: d.id, ...more }); });
        td.append(button, " ");
      };
      if (d.state === "waiting") {
        button("Allow", `Allow ${d.name}? It will be able to see your photos at home and away, change this server's settings and allow other devices.${warning(d)}`, "/api/devices/allow");
      }
      if (d.edits !== undefined && !COMPUTERS.includes(d.kind)) {
        button(d.edits ? "Stop changes" : "Allow changes", d.edits
          ? `Stop taking changes from ${d.name}? Favorites, ratings, rotations and photos marked for the Trash on it no longer reach your Macs. What it already sent stays.`
          : `Take changes from ${d.name}? Favorites and ratings made on it show on your Macs, and rotations and photos marked for the Trash wait there for you to apply.`,
          "/api/devices/edits", { edits: !d.edits });
      }
      const others = " Anyone the library is still shared with can connect another device at home, which then waits here.";
      button("Remove", d.state === "waiting"
        ? `Remove ${d.name}? It can't see any photos from then on. If it keeps trying, it isn't shown here again for a day.${others}`
        : `Remove ${d.name}? It stops working right away, at home too. If it tries to connect again, it shows up here for you to allow or remove.${others}`, "/api/devices/remove");
    }
    tr.append(td);
    return tr;
  }));
}

// They send no changes this way. One of no known kind may.
const COMPUTERS = ["mac", "windows"];
const KINDS = { mac: "Mac", iphone: "iPhone", ipad: "iPad", windows: "Windows PC", android: "Android" };

// Where a device stands. Its name and kind are its own words, so another with the same name is said.
function standing(d) {
  if (d.again) return `wants to connect again. You removed it, so it can't see any photos.${warning(d)}`;
  if (d.state === "waiting") return `works at home only: not allowed yet.${warning(d)}`;
  const how = {
    first: "the first device to connect", before: "connected before this server asked", paired: d.by ? `paired by ${d.by}` : "paired",
    device: d.by ? `allowed by ${d.by}` : "allowed on another device", page: "allowed on this page", machine: "allowed on this machine",
  }[d.how];
  return `allowed${how ? ` (${how})` : ""}${d.edits === false ? ", but can't make changes" : ""}`;
}
function warning(d) {
  if (d.contested) return " Two are asking as the same device, so one may not be yours. If you're not sure which is, remove both, and pair that device with a new code.";
  if (d.replaces) return " It says it's a device already in this list. If you just set that device up again, allow this one: it takes the other's place. If not, remove it.";
  if (d.sameName) return " Another device has the same name.";
  return "";
}

function renderOwner(s, sent) {
  const o = s.owner;
  $("owner-card").hidden = !o;
  if (!o) return;
  // A session the helper no longer knows (signed out, or signed out everywhere elsewhere).
  if (!o.signedIn) forget(sent);
  $("owner-signin").hidden = o.signedIn;
  $("owner-signed-in").hidden = !o.signedIn;
  if (o.signedIn) {
    $("owner-line").textContent = o.browsers > 1 ? `This browser is signed in, with ${o.browsers - 1} other.` : "This browser is signed in.";
  } else {
    $("owner-pairing").hidden = true;
  }
}

function renderLibrary(s) {
  const l = s.library;
  const undecided = l?.kind === "undecided";
  $("library-card").hidden = !undecided && l?.kind !== "dropbox";
  $("library-title").textContent = undecided ? "Where is the library?" : "Library in Dropbox";
  if (undecided) {
    $("library-line").textContent = `The helper ${l.problem}.`;
    for (const id of ["library-problem", "library-connect", "library-folder", "dropbox-disconnect"]) $(id).hidden = true;
    return;
  }
  if (l?.kind !== "dropbox") return;
  // The account is left out of the status for a browser not signed in.
  const who = l.account ? ` as ${l.account}${l.email ? ` (${l.email})` : ""}` : "";
  let line;
  if (!l.connected) line = "Not connected: the helper reads the photos but writes nothing to the library until Dropbox is connected.";
  else if (!l.ready) line = l.folder ? `Connected${who}. Looking for the library in ${l.folder}…` : `Connected${who}. Choose the library's folder.`;
  else line = `Connected${who}, ${ago(l.connectedAt, s.now)}. Library: ${l.folder === "/" ? "" : l.folder}/.photoflock`;
  if (!l.canManage) line += " Sign in (above) to connect Dropbox from this page.";
  $("library-line").textContent = line;
  $("library-problem").hidden = !l.problem;
  $("library-problem").textContent = l.problem || "";
  // Connect again after Dropbox refused the token, too.
  $("library-connect").hidden = !l.canManage || l.connected;
  $("library-folder").hidden = !l.canManage || !l.connected;
  // Don't overwrite what's being typed.
  if (document.activeElement !== $("dropbox-folder") && !$("dropbox-folder").value && l.folder) $("dropbox-folder").value = l.folder;
  $("dropbox-disconnect").hidden = !l.canManage || !l.connected;
  renderInboxChoices(s.inboxChoices || []);
  if (!l.awaitingCode) $("dropbox-link").hidden = true;
}

// The Dropbox folders the Macs name as Inboxes, each allowed or not. Drawn again only when they change, so a button
// keeps the keyboard focus.
let inboxChoices = "";
function renderInboxChoices(choices) {
  $("inbox-choices").hidden = !choices.length;
  if (JSON.stringify(choices) === inboxChoices) return;
  inboxChoices = JSON.stringify(choices);
  $("inbox-folders").replaceChildren(...choices.map(({ folder, allowed }) => {
    const item = document.createElement("li");
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = allowed ? "Stop allowing" : "Allow";
    button.setAttribute("aria-label", `${button.textContent} ${folder}`);
    button.addEventListener("click", () => act("/api/inbox/allow", { folder, allowed: !allowed }));
    item.append(`${folder} `, button);
    return item;
  }));
}

// `renders`: whether the answer is the status (or carries it). A pairing code isn't.
async function act(path, body, { renders = true } = {}) {
  const sent = stored();
  try {
    const response = await fetch(path, {
      method: "POST",
      headers: { "Content-Type": "application/json", ...authorization(sent) },
      body: JSON.stringify(body),
      cache: "no-store",
    });
    if (!response.ok) {
      alert(`The helper refused: ${(await response.text()).trim()}`);
      return null;
    }
    const answer = await response.json();
    if (answer.session) localStorage.setItem(SESSION, answer.session);
    if (renders) render(answer.status || answer, answer.session || sent);
    return answer;
  } catch (e) {
    alert("Can't reach the helper.");
    return null;
  }
}

// The page can't send the person to Dropbox and back (the NAS has no address Dropbox could return to), so it opens
// Dropbox's page in a new tab, where Dropbox shows a code to paste here.
$("dropbox-begin").addEventListener("click", async () => {
  const opened = window.open("", "_blank");
  const answer = await act("/api/dropbox/begin", {});
  const url = answer && answer.authorizeURL;
  if (!url || !url.startsWith("https://")) {
    if (opened) opened.close();
    return;
  }
  if (opened) {
    opened.opener = null;
    opened.location = url;
  }
  $("dropbox-link").href = url;
  $("dropbox-link").hidden = false;
  $("dropbox-code").focus();
});
$("dropbox-finish").addEventListener("click", async () => {
  const code = $("dropbox-code").value.trim();
  if (!code) return;
  if (await act("/api/dropbox/finish", { code })) $("dropbox-code").value = "";
});
$("dropbox-choose").addEventListener("click", () => {
  const folder = $("dropbox-folder").value.trim();
  if (folder) act("/api/dropbox/library", { folder });
});
$("dropbox-disconnect").addEventListener("click", () => {
  if (confirm("Disconnect Dropbox? The helper stops writing to the library until it's connected again. What it wrote stays there.")) {
    act("/api/dropbox/disconnect", {});
  }
});

$("reviewed").addEventListener("click", () => act("/api/devices/reviewed", {}));
$("rotate").addEventListener("click", () => {
  if (confirm("Replace the connection key now? Apps already connected keep working. The old key stops working at once, so an app that hasn't synced the library since can't connect until it has.")) {
    act("/api/key/rotate", {});
  }
});

$("owner-code-button").addEventListener("click", async () => {
  const code = $("owner-code").value.trim();
  if (code && (await act("/api/owner/code", { code }))) $("owner-code").value = "";
});
$("owner-code").addEventListener("keydown", (e) => { if (e.key === "Enter") $("owner-code-button").click(); });
$("owner-pair").addEventListener("click", async () => {
  const answer = await act("/api/owner/pair", {}, { renders: false });
  if (!answer) return;
  $("owner-pairing").textContent = `In the other browser, open this page and enter ${answer.code}. It works once, until ${new Date(answer.expiresAt * 1000).toLocaleTimeString()}.`;
  $("owner-pairing").hidden = false;
});
$("owner-signout").addEventListener("click", () => act("/api/owner/signout", { everywhere: false }));
$("owner-signout-all").addEventListener("click", async () => {
  if (confirm("Sign out every browser, this one included? To sign in again, open the helper from the PhotoFlock app or use the code in the helper's log.")) {
    act("/api/owner/signout", { everywhere: true });
  }
});

async function poll() {
  let next = 5000;
  try {
    const sent = stored();
    const status = await (await fetch("/api/status", { headers: authorization(sent), cache: "no-store" })).json();
    render(status, sent);
    if (status.progress) next = 2000;
  } catch (e) {
    $("identity").textContent = "Can't reach the helper: retrying…";
  }
  setTimeout(poll, next);
}

// Opened from the app: its one-time ticket is in the fragment (never sent to a server). Used, then dropped from the
// address bar and history, before the first look at the status.
async function start() {
  const ticket = new URLSearchParams(location.hash.slice(1)).get("signin");
  if (ticket) {
    history.replaceState(null, "", location.pathname);
    await act("/api/owner/ticket", { ticket });
  }
  poll();
}
start();
