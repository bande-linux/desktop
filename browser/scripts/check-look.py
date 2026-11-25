#!/usr/bin/env python3
"""check-look.py [browser]: under scripts/session.sh: fails when the window's colours aren't Datum's, when
anything but empty title bar lies under the compositor's control well, or when the menu button isn't
beside it, or when full screen leaves the well room or has no button to leave it: light and dark, buttons
on each side the desktop offers, changed while the browser runs, in both writing directions, with vertical
tabs and full screen. Also fails when the New Tab page isn't Datum's, its sites aren't an even grid of short
names, or the browser doesn't keep running without windows until Quit."""
import os
import re
import subprocess
import sys
import time

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
from drive import Browser, shot

THEME = os.path.join(os.path.dirname(os.path.dirname(os.path.realpath(__file__))), "theme")
LOOK = """
const at = e => { const r = e.getBoundingClientRect(); return [r.left, r.top, r.right, r.bottom]; };
const box = document.createXULElement("box");
document.documentElement.append(box);
box.style.backgroundColor = "AccentColor";
const accent = getComputedStyle(box).backgroundColor;
box.remove();
const under = [];
for (let x = arguments[0]; x < arguments[1]; x += 3) {
  const hit = document.elementFromPoint(x, arguments[2] / 2);
  const held = hit?.closest("toolbarbutton, toolbaritem, tab, .toolbar-items, input");
  if (held) under.push(held.id || held.className);
}
const popup = document.getElementById("appMenu-popup");
const content = popup.shadowRoot?.querySelector("[part=content]");
const item = popup.querySelector(".subviewbutton");
return {
  accent,
  under: [...new Set(under)],
  menu: at(document.querySelector("#PanelUI-menu-button > .toolbarbutton-badge-stack")),
  window: getComputedStyle(document.body).backgroundColor,
  tab: getComputedStyle(gBrowser.selectedTab.querySelector(".tab-background")).backgroundColor,
  panel: content && getComputedStyle(content).backgroundColor,
  item: item && getComputedStyle(item).color,
};
"""
FULL_SCREEN = """
const row = document.getElementById(arguments[0]);
const style = getComputedStyle(row);
return {
  space: Math.max(parseFloat(style.paddingLeft), parseFloat(style.paddingRight)) >= arguments[1],
  restore: row.querySelector(".titlebar-restore").getBoundingClientRect().width > 0,
};
"""
SEED = """
const done = arguments[arguments.length - 1];
const { PlacesUtils } = ChromeUtils.importESModule("resource://gre/modules/PlacesUtils.sys.mjs");
const visits = [...Array(5).keys()].map(hours => ({ date: new Date(Date.now() - 3600000 * (hours + 1)) }));
PlacesUtils.history.insertMany([...Array(12).keys()].map(site => ({
  url: `https://site${site}.example/page`, title: "A very long title ".repeat(20), visits,
}))).then(() => done(true), error => done(String(error)));
"""
NEW_TAB = """
const page = gBrowser.contentDocument;
const tiles = [...page.querySelectorAll("#sites li")].filter(tile => tile.getClientRects().length);
const boxes = tiles.map(tile => tile.getBoundingClientRect());
return {
  background: page.body && gBrowser.contentWindow.getComputedStyle(page.body).backgroundColor,
  field: page.querySelectorAll("input").length,
  tiles: tiles.length,
  sizes: new Set(boxes.map(box => `${box.width}x${box.height}`)).size,
  rows: new Set(boxes.map(box => box.top)).size,
  lines: Math.max(0, ...tiles.map(tile => tile.querySelector(".name").getClientRects().length)),
  names: tiles.filter(tile => tile.querySelector(".name").textContent.length > 24).length,
  tooltips: tiles.filter(tile => tile.querySelector("a").title).length,
};
"""
PAGE = "return getComputedStyle(document.documentElement).backgroundColor;"
failures = []


def declared(sheet):
    with open(os.path.join(THEME, sheet)) as source:
        text = source.read()
    light, _, rest = text.partition("@media (prefers-color-scheme: dark)")
    find = lambda part: dict(re.findall(r"--bande-([\w-]+): ([^;]+);", part))
    return find(light), {**find(light), **find(rest.partition("}")[0])}


def rgb(value):
    return "rgb({}, {}, {})".format(*(int(value[i : i + 2], 16) for i in (1, 3, 5)))


def settle(read, good):
    for _ in range(40):
        value = read()
        if good(value):
            return value
        time.sleep(0.25)
    return value


def expect(case, what, got, wanted):
    if got != wanted:
        failures.append(f"{case}: {what} is {got}, not {wanted}")


def dbus(name, path, method, *arguments):
    return subprocess.run(
        ["dbus-send", "--session", "--print-reply=literal", f"--dest={name}", path, method, *arguments],
        check=True, capture_output=True, text=True,
    ).stdout


def config(name, value):
    dbus("org.bande.Config", "/org/bande/Config", "org.freedesktop.DBus.Properties.Set",
         "string:org.bande.Config", f"string:{name}", f"variant:string:{value}")


def portal(namespace, key):
    return dbus("org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
                "org.freedesktop.portal.Settings.ReadOne", f"string:{namespace}", f"string:{key}")


def portal_accent():
    reply = portal("org.freedesktop.appearance", "accent-color")
    return "rgb({}, {}, {})".format(*(round(float(part) * 255) for part in re.findall(r"double ([\d.]+)", reply)))


def offered_sides():
    settings = dbus("org.bande.Config", "/org/bande/Config", "org.freedesktop.DBus.Introspectable.Introspect")
    if 'name="WindowButtons"' in settings:
        return ("left", "right")
    left, _, _ = portal("org.gnome.desktop.wm.preferences", "button-layout").partition(":")
    return ("left",) if "close" in left else ("right",)


def place_buttons(side):
    if len(SIDES) > 1:
        config("WindowButtons", side)


def check_row(browser, case, side):
    width = browser.js("return innerWidth;")
    span, height, size, gap = (SIZES[name] for name in ("well-span", "row-height", "menu-size", "menu-gap"))
    well = (width - span, width) if side == "right" else (0, span)
    left = well[0] - gap - size if side == "right" else well[1] + gap
    top = (height - size) / 2
    wanted = [left, top, left + size, top + size]
    good = lambda look: all(abs(a - b) < 1 for a, b in zip(look["menu"], wanted)) and not look["under"]
    look = settle(lambda: browser.js(LOOK, *well, height), good)
    if not good(look):
        expect(case, "the menu button", look["menu"], wanted)
        expect(case, "what lies under the well", look["under"], [])
    return look


def check_colors(browser, case, scheme):
    tokens = declared("colors.css")[scheme == "dark"]
    wanted = {
        "window": rgb(tokens["chassis"]), "tab": rgb(tokens["well"]), "panel": rgb(tokens["overlay"]),
        "item": rgb(tokens["ink"]), "accent": portal_accent(),
    }
    read = lambda: browser.js(LOOK, 0, 0, 0)
    look = settle(read, lambda look: all(look[name] == value for name, value in wanted.items()))
    for name, value in wanted.items():
        expect(case, name, look[name], value)
    browser.content()
    expect(case, "the Settings page", browser.js(PAGE), rgb(tokens["sheet"]))
    browser.chrome()


def check_full_screen(browser, case, row):
    browser.js("window.fullScreen = true;")
    good = lambda look: look["restore"] and not look["space"]
    look = settle(lambda: browser.js(FULL_SCREEN, row, SIZES["well-span"]), good)
    expect(case, "room left for the well", look["space"], False)
    expect(case, "a button to leave it", look["restore"], True)
    browser.js("window.fullScreen = false;")
    time.sleep(1)


def check_new_tab(browser, case):
    browser.js("openTrustedLinkIn('about:newtab', 'tab');")
    empty = settle(lambda: browser.js(NEW_TAB), lambda look: look["field"] == 1)
    expect(case, "the number of fields on an empty New Tab page", empty["field"], 1)
    expect(case, "the number of sites on an empty New Tab page", empty["tiles"], 0)
    expect(case, "the New Tab page's background", empty["background"], rgb(declared("colors.css")[1]["sheet"]))
    expect(case, "history", browser.js(SEED), True)
    browser.js("openTrustedLinkIn('about:newtab', 'tab');")
    wanted = {"tiles": 8, "sizes": 1, "rows": 2, "lines": 1, "names": 0, "tooltips": 8}

    def reloaded():
        browser.js("gBrowser.reload();")
        time.sleep(1)
        return browser.js(NEW_TAB)

    look = settle(reloaded, lambda look: look["tiles"] == wanted["tiles"])
    for name, value in wanted.items():
        expect(case, f"the New Tab page's {name}", look[name], value)


def windows(browser):
    handles = browser.send("WebDriver:GetWindowHandles")
    return handles if isinstance(handles, list) else handles["value"]


def check_kept_running():
    case = "without windows"
    browser = Browser(BINARY, {"bande.search.asked": True})
    browser.chrome()
    browser.js("setTimeout(() => window.close(), 0);")
    try:
        browser.process.wait(5)
    except subprocess.TimeoutExpired:
        pass
    expect(case, "the exit status after the last window closed", browser.process.poll(), None)
    if browser.process.poll() is not None:
        return
    subprocess.run([BINARY, "--profile", browser.profile], timeout=30)
    opened = settle(lambda: len(windows(browser)), lambda count: count == 1)
    expect(case, "the number of windows after a second launch", opened, 1)
    browser.send("WebDriver:SwitchToWindow", {"handle": windows(browser)[0]})
    browser.js("setTimeout(() => Services.obs.notifyObservers(null, 'bande-app', 'quit'), 0);")
    try:
        expect(case, "the exit status after Quit", browser.process.wait(30), 0)
    except subprocess.TimeoutExpired:
        failures.append(f"{case}: Quit doesn't end the browser")
        browser.quit()


def check(direction, shots):
    prefs = {"bande.search.asked": True}
    if direction == "rtl":
        prefs["intl.l10n.pseudo"] = "bidi"
    place_buttons(SIDES[0])
    browser = Browser(BINARY, prefs)
    try:
        browser.go("about:preferences")
        browser.chrome()
        browser.js("for (let i = 0; i < 12; i++) gBrowser.addTrustedTab('about:blank');")
        for side in SIDES:
            place_buttons(side)
            for scheme in ("light", "dark"):
                config("Appearance", scheme)
                case = f"{direction}, buttons {side}, {scheme}"
                check_row(browser, case, side)
                browser.js("window.PanelUI.show();")
                check_colors(browser, case, scheme)
                if shots:
                    shot(os.path.join(shots, f"{direction}-{side}-{scheme}.png"))
                browser.js("window.PanelUI.hide();")
                time.sleep(1)
            browser.js("Services.prefs.setBoolPref('sidebar.verticalTabs', true);")
            check_row(browser, f"{direction}, buttons {side}, vertical tabs", side)
            check_full_screen(browser, f"{direction}, buttons {side}, full screen with vertical tabs", "nav-bar")
            browser.js("Services.prefs.setBoolPref('sidebar.verticalTabs', false);")
            check_full_screen(browser, f"{direction}, buttons {side}, full screen", "TabsToolbar")
        check_new_tab(browser, direction)
    finally:
        browser.quit()


BINARY = sys.argv[1] if len(sys.argv) > 1 else "/usr/lib/bande-browser/bande-browser"
SIZES = {name: float(value[:-2]) for name, value in declared("controls.css")[0].items() if value.endswith("px")}
SIDES = offered_sides()
for direction in ("ltr", "rtl"):
    check(direction, os.environ.get("LOOK_SHOTS"))
check_kept_running()
if failures:
    sys.exit("check-look: " + "\ncheck-look: ".join(failures))
