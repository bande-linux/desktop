/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

const { PlacesUtils } = ChromeUtils.importESModule(
  "resource://gre/modules/PlacesUtils.sys.mjs"
);

const SHOWN = "bande.newtab.sites";
const PINNED = "bande.newtab.pinned";
const REMOVED = "bande.newtab.removed";
const MOST_SITES = 8;
const FEWEST_VISITS = 3;
const LONGEST_NAME = 24;
const PLACES_READ = 400;
const UNDO_MS = 10000;

const list = document.getElementById("sites");
const menu = document.getElementById("menu");
const query = document.getElementById("query");
const undo = document.getElementById("undo");
let menuSite = null;
let menuButton = null;
let undoTimer = 0;

const chromeWindow = () => window.browsingContext.topChromeWindow;

function stored(pref) {
  try {
    const value = JSON.parse(Services.prefs.getStringPref(pref, "[]"));
    return Array.isArray(value) ? value : [];
  } catch (error) {
    console.error(error);
    return [];
  }
}

function store(pref, value) {
  Services.prefs.setStringPref(pref, JSON.stringify(value));
}

function pinnedExcept(site) {
  return stored(PINNED).filter(entry => siteOf(entry?.url) != site);
}

function siteOf(url) {
  const parsed = URL.parse(url);
  return parsed && /^https?:$/.test(parsed.protocol) ? parsed.host.replace(/^www\./, "") : null;
}

function nameOf(site, siteName) {
  const name = siteName?.trim();
  return name && name.length <= LONGEST_NAME ? name : site;
}

async function visitedSites() {
  const db = await PlacesUtils.promiseDBConnection();
  const rows = await db.executeCached(
    `SELECT url, title, site_name, visit_count FROM moz_places
     WHERE hidden = 0 AND visit_count > 0 AND frecency <> 0 AND url LIKE :web
     ORDER BY frecency DESC, visit_count DESC LIMIT :most`,
    { web: "http%", most: PLACES_READ }
  );
  const sites = new Map();
  for (const row of rows) {
    const url = row.getResultByName("url");
    const site = siteOf(url);
    if (!site) {
      continue;
    }
    const known = sites.get(site);
    if (known) {
      known.visits += row.getResultByName("visit_count");
      known.name ??= row.getResultByName("site_name");
    } else {
      sites.set(site, {
        site,
        url,
        title: row.getResultByName("title") || url,
        name: row.getResultByName("site_name"),
        visits: row.getResultByName("visit_count"),
      });
    }
  }
  return [...sites.values()].filter(({ visits }) => visits >= FEWEST_VISITS);
}

async function shownSites() {
  if (!Services.prefs.getBoolPref(SHOWN, true)) {
    return [];
  }
  const pinned = stored(PINNED).filter(entry => siteOf(entry?.url));
  const left = new Set([...stored(REMOVED), ...pinned.map(({ url }) => siteOf(url))]);
  const visited = await visitedSites();
  return [
    ...pinned.map(entry => ({ ...entry, site: siteOf(entry.url), pinned: true })),
    ...visited.filter(({ site }) => !left.has(site)),
  ].slice(0, MOST_SITES);
}

function tile(entry) {
  const name = nameOf(entry.site, entry.name);
  const link = document.createElement("a");
  link.href = entry.url;
  link.title = `${entry.title}\n${entry.url}`;
  link.setAttribute("aria-keyshortcuts", "Delete");
  if (entry.pinned) {
    document.l10n.setAttributes(link, "bande-newtab-pinned-site", { name });
  } else {
    link.setAttribute("aria-label", name);
  }
  const icon = document.createElement("span");
  icon.className = "icon";
  const image = document.createElement("img");
  image.alt = "";
  image.src = `page-icon:${entry.url}`;
  icon.append(image);
  const label = document.createElement("span");
  label.className = "name";
  label.dir = "auto";
  label.textContent = name;
  link.append(icon, label);
  link.addEventListener("click", event => {
    event.preventDefault();
    const target = chromeWindow().BrowserUtils.whereToOpenLink(event, false, true);
    chromeWindow().openTrustedLinkIn(entry.url, target);
  });
  link.addEventListener("keydown", event => {
    if (event.key == "Delete") {
      remove(entry);
    }
  });
  const more = document.createElement("button");
  more.className = "more";
  more.type = "button";
  more.setAttribute("aria-haspopup", "menu");
  more.setAttribute("aria-expanded", "false");
  document.l10n.setAttributes(more, "bande-newtab-more", { name });
  more.addEventListener("click", () => {
    const { left, right, bottom } = more.getBoundingClientRect();
    openMenu(entry, more, more.matches(":dir(rtl)") ? right : left, bottom + 2);
  });
  const item = document.createElement("li");
  item.dataset.site = entry.site;
  item.append(link, more);
  item.addEventListener("contextmenu", event => {
    event.preventDefault();
    if (event.button == 2) {
      const { clientX, clientY } = event;
      if (Services.prefs.getBoolPref("ui.context_menus.after_mouseup", false)) {
        openMenu(entry, more, clientX, clientY);
        return;
      }
      const openOnRelease = release => release.button == 2 && openMenu(entry, more, clientX, clientY);
      window.addEventListener("pointerup", openOnRelease, { once: true });
      return;
    }
    const { left, right, bottom } = link.getBoundingClientRect();
    openMenu(entry, more, link.matches(":dir(rtl)") ? right : left, bottom);
  });
  return item;
}

function openMenu(entry, button, x, y) {
  menuButton?.setAttribute("aria-expanded", "false");
  menuSite = entry;
  menuButton = button;
  document.l10n.setAttributes(
    menu.querySelector("[data-action=pin]"),
    entry.pinned ? "bande-newtab-unpin" : "bande-newtab-pin"
  );
  button.setAttribute("aria-expanded", "true");
  menu.showPopover();
  const { width, height } = menu.getBoundingClientRect();
  const start = menu.matches(":dir(rtl)") ? x - width : x;
  menu.style.left = `${Math.max(4, Math.min(start, innerWidth - width - 4))}px`;
  menu.style.top = `${Math.max(4, Math.min(y, innerHeight - height - 4))}px`;
  menu.querySelector("button").focus();
}

function act(action, entry) {
  switch (action) {
    case "tab":
      chromeWindow().openTrustedLinkIn(entry.url, "tab");
      break;
    case "private":
      chromeWindow().openTrustedLinkIn(entry.url, "window", { private: true });
      break;
    case "pin": {
      const { site, url, title, name } = entry;
      const rest = pinnedExcept(site);
      store(PINNED, entry.pinned ? rest : [...rest, { url, title, name }]);
      show(site);
      break;
    }
    case "remove":
      remove(entry);
      break;
  }
}

function remove(entry) {
  const pinned = stored(PINNED);
  const pinnedAt = pinned.findIndex(other => siteOf(other?.url) == entry.site);
  const index = [...list.children].findIndex(item => item.contains(document.activeElement));
  store(PINNED, pinnedExcept(entry.site));
  store(REMOVED, [...new Set([...stored(REMOVED), entry.site])]);
  announce("bande-newtab-removed", nameOf(entry.site, entry.name), () => {
    store(REMOVED, stored(REMOVED).filter(site => site != entry.site));
    if (pinnedAt >= 0) {
      store(PINNED, pinnedExcept(entry.site).toSpliced(pinnedAt, 0, pinned[pinnedAt]));
    }
    show(entry.site);
  });
  show(null, Math.max(0, index));
}

function announce(id, name, restore) {
  document.l10n.setAttributes(document.querySelector("#status span"), id, { name });
  undo.hidden = false;
  undo.onclick = () => {
    quiet();
    restore();
  };
  quietLater();
}

function quietLater() {
  clearTimeout(undoTimer);
  undoTimer = setTimeout(() => (undo.matches(":focus") ? quietLater() : quiet()), UNDO_MS);
}

function quiet() {
  const text = document.querySelector("#status span");
  text.removeAttribute("data-l10n-id");
  text.textContent = "";
  undo.hidden = true;
}

async function show(focusSite = null, focusIndex = null) {
  const sites = await shownSites();
  if (focusSite === null && focusIndex === null && document.hasFocus()) {
    focusSite = document.activeElement?.closest("#sites li")?.dataset.site ?? null;
  }
  list.replaceChildren(...sites.map(tile));
  list.hidden = !sites.length;
  const at = focusSite ? sites.findIndex(({ site }) => site == focusSite) : focusIndex;
  if (at !== null && at >= 0) {
    (list.children[Math.min(at, sites.length - 1)]?.querySelector("a") ?? query).focus();
  }
}

function showPlaceholder() {
  const searches = Services.prefs.getBoolPref("keyword.enabled", false);
  document.l10n.setAttributes(query, searches ? "bande-newtab-search" : "bande-newtab-address");
}

document.getElementById("search").addEventListener("submit", event => {
  event.preventDefault();
  const text = query.value.trim();
  if (text) {
    const { gURLBar } = chromeWindow();
    gURLBar.value = text;
    gURLBar.handleCommand(event);
  }
});

menu.addEventListener("click", event => {
  const action = event.target.closest("button")?.dataset.action;
  if (action) {
    const entry = menuSite;
    menu.hidePopover();
    act(action, entry);
  }
});

menu.addEventListener("keydown", event => {
  const items = [...menu.querySelectorAll("button")];
  const at = items.indexOf(document.activeElement);
  const next = {
    ArrowDown: (at + 1) % items.length,
    ArrowUp: (at - 1 + items.length) % items.length,
    Home: 0,
    End: items.length - 1,
  }[event.key];
  if (next !== undefined) {
    event.preventDefault();
    items[next].focus();
  } else if (event.key == "Tab") {
    event.preventDefault();
    menu.hidePopover();
  }
});

menu.addEventListener("toggle", event => {
  if (event.newState == "closed") {
    menuButton?.setAttribute("aria-expanded", "false");
    if (menu.contains(document.activeElement) || document.activeElement == document.body) {
      menuButton?.focus();
    }
  }
});

document.addEventListener("visibilitychange", () => {
  if (!document.hidden) {
    show();
    showPlaceholder();
  }
});

showPlaceholder();
show();
