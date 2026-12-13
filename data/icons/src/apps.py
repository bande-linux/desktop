import math

from common import (EMBER, INK, PAPER, accent, circle, fmt, gradient, mix, path, rect,
                    stroke, svg, tone)

LIFT = ('<filter id="lift" x="-20%" y="-20%" width="140%" height="150%">'
        '<feDropShadow dx="0" dy="0.9" stdDeviation="0.6" flood-color="#000" flood-opacity="0.24"/></filter>')


def tile(top, bottom, body, edge=None, extra_defs=''):
    edge = edge or ('#000000', 0.10)
    defs = gradient('field', top, bottom) + LIFT + extra_defs
    out = rect(2, 2, 44, 44, 10, 'url(#field)')
    out += rect(2.5, 2.5, 43, 43, 9.5, 'none', f'stroke="{edge[0]}" stroke-opacity="{edge[1]}" stroke-width="1"')
    out += f'<g filter="url(#lift)">{body}</g>'
    return svg(48, out, defs)


def hue_field(hue, lightness, chroma):
    return tone(hue, lightness + 0.07, chroma * 0.85), tone(hue, lightness - 0.03, chroma)


def files():
    blue = accent('ultramarine')
    back = mix(PAPER, blue, 0.28)
    body = (path('M11 15.5a2.5 2.5 0 0 1 2.5-2.5h7.2l2.8 2.8h11a2.5 2.5 0 0 1 2.5 2.5V33a2.5 2.5 0 0 1-2.5 2.5h-21A2.5 2.5 0 0 1 11 33Z', back)
            + path('M11 20.5a2.5 2.5 0 0 1 2.5-2.5h21a2.5 2.5 0 0 1 2.5 2.5V33a2.5 2.5 0 0 1-2.5 2.5h-21A2.5 2.5 0 0 1 11 33Z', PAPER)
            + rect(11, 22, 26, 1.4, 0, blue, 'opacity="0.22"'))
    return tile(*hue_field(272, 0.56, 0.19), body)


def terminal():
    body = (rect(9.5, 12, 29, 24, 4, '#000000', 'opacity="0.22"')
            + stroke('M15 18.5l5 4.5-5 4.5', PAPER, 2.6)
            + rect(22.5, 26.4, 9, 2.6, 1.3, PAPER, 'opacity="0.78"')
            + rect(33, 16, 2.6, 6.5, 0.6, EMBER))
    return tile(tone(80, 0.36, 0.008), tone(80, 0.22, 0.008), body, ('#FFFFFF', 0.12))


def settings():
    track = tone(80, 0.36, 0.01)
    body = ''
    for index, (y, knob) in enumerate(((16, 29), (24, 18.5), (32, 25.5))):
        body += rect(12, y - 1.3, 24, 2.6, 1.3, track, 'opacity="0.55"')
        body += rect(12, y - 1.3, knob - 12, 2.6, 1.3, PAPER, 'opacity="0.9"')
        fill = EMBER if index == 1 else PAPER
        body += circle(knob, y, 3.9, fill)
        body += circle(knob, y, 3.9, 'none', f'stroke="{track}" stroke-opacity="0.35" stroke-width="0.8"')
    return tile(tone(80, 0.70, 0.012), tone(80, 0.54, 0.014), body)


def monitor():
    moss_top, moss_bottom = hue_field(160, 0.62, 0.13)
    line = [(11, 30), (16.5, 25), (21, 28), (27, 18), (31.5, 23), (37, 15)]
    area = 'M' + ' L'.join(f'{x} {y}' for x, y in line) + ' L37 35 L11 35Z'
    body = (path(area, PAPER, 'opacity="0.28"')
            + stroke('M' + ' L'.join(f'{x} {y}' for x, y in line), PAPER, 2.5)
            + rect(11, 35, 26, 1.6, 0.8, PAPER, 'opacity="0.55"')
            + rect(35.2, 13.2, 3.6, 3.6, 0.4, EMBER))
    return tile(moss_top, moss_bottom, body)


def installer():
    top, bottom = hue_field(70, 0.62, 0.11)
    seam = f'stroke="{bottom}" stroke-opacity="0.45" stroke-width="1.2"'
    body = (path('M10 19 L24 13 L38 19 L38 33 L24 39 L10 33Z', PAPER)
            + path('M10 19 L24 25 L38 19', 'none', seam + ' stroke-linejoin="round"')
            + path('M24 25 L24 39', 'none', seam)
            + stroke('M24 4.5 L24 15', PAPER, 2.5)
            + stroke('M19.5 11 L24 15.5 L28.5 11', PAPER, 2.5))
    return tile(top, bottom, body)


def archives():
    top, bottom = hue_field(250, 0.60, 0.07)
    body = rect(11, 15, 26, 22, 3, PAPER) + rect(9.5, 11, 29, 6.5, 2, PAPER)
    body += rect(9.5, 16.2, 29, 1.3, 0, bottom, 'opacity="0.35"')
    for index in range(7):
        x = 22.6 if index % 2 == 0 else 24.4
        body += rect(x, 12 + index * 3, 1.0, 2.2, 0.5, INK, 'opacity="0.55"')
    body += rect(21.8, 32.5, 4.4, 4.2, 1.2, EMBER)
    return tile(top, bottom, body)


def velox():
    top, bottom = hue_field(230, 0.58, 0.15)
    rib = f'stroke="{bottom}" stroke-opacity="0.35" stroke-width="1.1" stroke-linecap="round"'

    def container(x, y, width, height, fill):
        ribs = ''.join(path(f'M{fmt(x + step)} {fmt(y + 2.6)}V{fmt(y + height - 2.6)}', 'none', rib)
                       for step in range(4, int(width) - 1, 4))
        return rect(x, y, width, height, 1.6, fill) + ribs

    body = (container(15.5, 26, 22, 10.5, PAPER)
            + container(19, 14, 18.5, 10.5, mix(PAPER, top, 0.18))
            + rect(7.5, 15.4, 7.5, 2.3, 1.15, PAPER, 'opacity="0.9"')
            + rect(5, 20, 10, 2.3, 1.15, PAPER, 'opacity="0.7"')
            + rect(8.5, 30, 4.5, 2.3, 1.15, EMBER))
    return tile(top, bottom, body)


def disks():
    top, bottom = hue_field(80, 0.40, 0.012)
    tube = tone(80, 0.88, 0.006)
    body = (rect(8, 25, 32, 13, 3, PAPER)
            + rect(8, 25, 32, 3.2, 1.6, mix(PAPER, top, 0.25))
            + rect(12, 31.4, 12, 2, 1, top, 'opacity="0.3"')
            + circle(34.5, 32.4, 1.6, EMBER)
            + stroke('M14 8.5v5a6 6 0 0 0 12 0v-5', tube, 2)
            + stroke('M20 19.5v1.5a7 7 0 0 0 14 0v-1', tube, 2)
            + circle(34, 17.5, 3.4, tube) + circle(34, 17.5, 1.5, top)
            + circle(14, 8.5, 1.4, tube) + circle(26, 8.5, 1.4, tube))
    return tile(top, bottom, body, ('#FFFFFF', 0.12))


def mark_shape(color, dot, width=3.6):
    return (stroke('M16.5 13.5v10a7.5 7.5 0 0 0 15 0v-10', color, width)
            + circle(24, 24, 2.7, dot))


def launcher():
    return tile(tone(80, 0.995, 0.002), tone(80, 0.93, 0.006), mark_shape(INK, accent('ultramarine')), ('#000000', 0.14))


def about():
    return tile(*hue_field(272, 0.56, 0.19), mark_shape(PAPER, EMBER))


def screenshot():
    body = rect(15, 15, 18, 18, 1.5, PAPER, 'opacity="0.22"')
    for sx, sy in ((1, 1), (-1, 1), (1, -1), (-1, -1)):
        cx, cy = 24 - sx * 12, 24 - sy * 12
        body += stroke(f'M{cx} {cy + sy * 6}V{cy}H{cx + sx * 6}', PAPER, 2.6)
    body += rect(21.5, 21.5, 5, 5, 0.6, EMBER)
    return tile(*hue_field(320, 0.54, 0.16), body)


def text_editor():
    lines = tone(65, 0.42, 0.09)
    body = rect(12, 10, 24, 28, 3, PAPER, 'opacity="0.95"')
    for index, width in enumerate((16, 16, 11, 14)):
        body += rect(16, 15.5 + index * 4.8, width, 2.1, 1.05, lines, 'opacity="0.75"')
    body += rect(28.5, 27.5, 2.2, 7.5, 0.4, EMBER)
    return tile(tone(88, 0.90, 0.13), tone(78, 0.80, 0.15), body)


def notes():
    band = tone(78, 0.78, 0.15)
    lines = tone(70, 0.45, 0.06)
    body = (rect(11, 11, 26, 26, 3.5, PAPER)
            + path('M11 14.5a3.5 3.5 0 0 1 3.5-3.5h19a3.5 3.5 0 0 1 3.5 3.5V18H11Z', band))
    for index, width in enumerate((18, 18, 12)):
        body += rect(15, 22 + index * 4.5, width, 1.8, 0.9, lines, 'opacity="0.6"')
    return tile(tone(96, 0.93, 0.07), tone(86, 0.84, 0.10), body)


def image_viewer():
    moss = accent('moss')
    body = (rect(10, 12.5, 28, 23, 3, PAPER)
            + '<clipPath id="photo"><rect x="12.5" y="15" width="23" height="18" rx="1.5"/></clipPath>'
            + f'<g clip-path="url(#photo)">{rect(12.5, 15, 23, 18, 0, tone(230, 0.86, 0.05))}'
            + path('M12.5 29l6-7 4.6 4.8 3-3 9.4 8.2V33h-23Z', moss)
            + path('M12.5 33v-2.4l7.5-4.3 6 3.7 4-1.8 5.5 2.4V33Z', mix(moss, '#000000', 0.25))
            + '</g>'
            + rect(28.5, 17.5, 3.8, 3.8, 0.4, EMBER))
    return tile(*hue_field(195, 0.60, 0.11), body)


def document_viewer():
    body = (rect(15, 9.5, 21, 27, 2.5, PAPER, 'opacity="0.55"')
            + rect(12, 12, 21, 27, 2.5, PAPER))
    for index, width in enumerate((13, 13, 9, 13)):
        body += rect(15.5, 16.5 + index * 3.6, width, 1.6, 0.8, INK, 'opacity="0.45"')
    body += rect(15.5, 31, 13, 3.4, 0.6, accent('amber'), 'opacity="0.55"')
    return tile(tone(25, 0.68, 0.16), tone(25, 0.53, 0.19), body)


def video_player():
    frame = tone(285, 0.30, 0.06)
    body = rect(9.5, 13, 29, 22, 3.5, PAPER, 'opacity="0.96"')
    for index in range(5):
        body += rect(11.4 + index * 5.6, 14.6, 3, 2.2, 0.5, frame, 'opacity="0.35"')
        body += rect(11.4 + index * 5.6, 31.2, 3, 2.2, 0.5, frame, 'opacity="0.35"')
    body += path('M21 19.2v9.6a.8.8 0 0 0 1.2.7l8-4.8a.8.8 0 0 0 0-1.4l-8-4.8a.8.8 0 0 0-1.2.7Z', frame)
    return tile(*hue_field(5, 0.58, 0.18), body)


def screen_sharing():
    body = rect(8, 11, 24, 17, 2.5, PAPER, 'opacity="0.55"')
    body += rect(16, 18, 24, 17, 2.5, PAPER, 'opacity="0.96"')
    body += rect(18.2, 20.2, 19.6, 12.6, 1.2, INK, 'opacity="0.16"')
    body += stroke('M23 26.5h9.2M28.6 22.9l3.6 3.6-3.6 3.6', EMBER, 2)
    body += rect(25, 36.5, 6, 1.6, 0.8, PAPER, 'opacity="0.85"')
    return tile(*hue_field(215, 0.46, 0.1), body)


def calculator():
    body = rect(12, 10, 24, 7.5, 2, PAPER, 'opacity="0.9"')
    body += rect(25, 12.6, 8, 2.4, 1.2, INK, 'opacity="0.55"')
    for row in range(3):
        for column in range(3):
            fill, opacity = PAPER, 0.85 if column < 2 else 0.55
            if row == 2 and column == 2:
                fill, opacity = EMBER, 1
            body += rect(12 + column * 8.6, 20 + row * 6.3, 6.8, 4.9, 1.5, fill, f'opacity="{opacity}"')
    return tile(tone(80, 0.38, 0.01), tone(80, 0.24, 0.01), body, ('#FFFFFF', 0.12))


def clocks():
    face = PAPER
    body = circle(24, 24, 15, face) + circle(24, 24, 15, 'none', f'stroke="{INK}" stroke-opacity="0.12" stroke-width="1"')
    for hour in range(12):
        angle = math.radians(hour * 30)
        inner = 11.6 if hour % 3 == 0 else 12.6
        x1, y1 = 24 + inner * math.sin(angle), 24 - inner * math.cos(angle)
        x2, y2 = 24 + 13.4 * math.sin(angle), 24 - 13.4 * math.cos(angle)
        body += stroke(f'M{fmt(x1)} {fmt(y1)}L{fmt(x2)} {fmt(y2)}', INK, 1.3 if hour % 3 == 0 else 0.9, 'opacity="0.55"')
    body += stroke('M24 24L24 15.5', INK, 2.2) + stroke('M24 24L30 27.5', INK, 2.2)
    body += stroke('M24 24L17.5 31', EMBER, 1.1) + circle(24, 24, 1.8, EMBER)
    return tile(*hue_field(255, 0.46, 0.12), body)


def browser():
    top, bottom = hue_field(170, 0.44, 0.09)
    lattice = ('M20 9.5C16 14.7 16 33.3 20 38.5M28 9.5C32 14.7 32 33.3 28 38.5'
               'M9.5 19.5C14.7 17.5 33.3 17.5 38.5 19.5M9.5 28.5C14.7 30.5 33.3 30.5 38.5 28.5')
    body = (rect(9.5, 9.5, 29, 29, 7.5, PAPER)
            + '<clipPath id="sheet"><rect x="9.5" y="9.5" width="29" height="29" rx="7.5"/></clipPath>'
            + f'<g clip-path="url(#sheet)">{stroke(lattice, bottom, 2.6)}</g>'
            + rect(21.3, 21.3, 5.4, 5.4, 0.7, EMBER))
    return tile(top, bottom, body)


def software():
    fold = '#2A62B0'
    body = (path('M13 18h22l-2 18a2 2 0 0 1-2 1.8H17a2 2 0 0 1-2-1.8z', '#FFFFFF')
            + path('M19 18v-2a5 5 0 0 1 10 0v2', 'none', 'stroke="#FFFFFF" stroke-width="2.4" stroke-linecap="round"')
            + stroke('M24 22v9m-4-4 4 4 4-4', fold, 2.2))
    return tile('#4C8DDB', fold, body)


def mail():
    loop = 'M30 19.5V25a2.75 2.75 0 0 0 5.5 0V20a7.5 7.5 0 0 0-7.5-7.5h-8A7.5 7.5 0 0 0 12.5 20v8a7.5 7.5 0 0 0 7.5 7.5h8.5'
    body = stroke(loop, PAPER, 3.6) + rect(20.2, 20.6, 6.8, 6.8, 1, EMBER)
    return tile(*hue_field(285, 0.42, 0.13), body)


def calendar():
    red = '#D23F2C'
    days = ((13, 22), (19, 22), (25, 22), (31, 22), (13, 27.5), (25, 27.5), (31, 27.5))
    cells = ''.join(f'<rect x="{x}" y="{y}" width="4" height="3.4" rx="1"/>' for x, y in days)
    cells += '<rect x="13" y="33" width="4" height="1.6" rx="0.8"/><rect x="19" y="33" width="4" height="1.6" rx="0.8"/>'
    body = (rect(10, 12, 28, 25, 4, PAPER)
            + path('M10 16a4 4 0 0 1 4-4h20a4 4 0 0 1 4 4v3H10Z', PAPER, 'opacity="0.55"')
            + rect(16, 9, 2.4, 6, 1.2, PAPER)
            + rect(29.6, 9, 2.4, 6, 1.2, PAPER)
            + f'<g fill="{red}" opacity="0.32">{cells}</g>'
            + rect(18.4, 26.9, 5.2, 4.6, 1.3, red))
    return tile('#F27463', red, body)


def contacts():
    top, bottom = hue_field(195, 0.60, 0.11)
    body = (rect(11, 10, 26, 28, 4, PAPER)
            + rect(37, 15, 2.4, 5, 1.2, PAPER, 'opacity="0.7"')
            + rect(37, 22, 2.4, 5, 1.2, PAPER, 'opacity="0.7"')
            + rect(37, 29, 2.4, 5, 1.2, EMBER)
            + circle(24, 20.5, 4.6, bottom, 'opacity="0.85"')
            + path('M15.5 33.5a8.5 7 0 0 1 17 0Z', bottom, 'opacity="0.85"'))
    return tile(top, bottom, body)


def tasks():
    top, bottom = hue_field(150, 0.58, 0.14)
    body = rect(11, 10, 26, 28, 4, PAPER)
    for row, y in enumerate((17, 24, 31)):
        if row == 0:
            body += circle(16.5, y, 2.6, bottom)
            body += stroke(f'M15.2 {y}l1 1 2-2.1', PAPER, 1.1)
        else:
            body += circle(16.5, y, 2.6, 'none', f'stroke="{bottom}" stroke-width="1.2"')
        body += rect(21, y - 0.8, 12, 1.6, 0.8, bottom, 'opacity="0.55"' if row else 'opacity="0.3"')
    return tile(top, bottom, body)


ICONS = {
    'org.bande.Files': files,
    'org.bande.Terminal': terminal,
    'org.bande.Settings': settings,
    'org.bande.SystemMonitor': monitor,
    'org.bande.Installer': installer,
    'org.bande.Archives': archives,
    'org.bande.Velox': velox,
    'org.bande.Disks': disks,
    'org.bande.Calculator': calculator,
    'org.bande.ScreenSharing': screen_sharing,
    'org.bande.Viewer': image_viewer,
    'org.bande.Player': video_player,
    'org.bande.Launcher': launcher,
    'org.bande.About': about,
    'org.bande.Screenshot': screenshot,
    'org.bande.TextEditor': text_editor,
    'org.gnome.TextEditor': text_editor,
    'org.gnome.Loupe': image_viewer,
    'org.gnome.Papers': document_viewer,
    'org.gnome.Showtime': video_player,
    'org.gnome.Calculator': calculator,
    'org.bande.Clock': clocks,
    'org.bande.Browser': browser,
    'org.bande.Software': software,
    'org.bande.Mail': mail,
    'org.bande.Notes': notes,
    'org.bande.Calendar': calendar,
    'org.bande.Contacts': contacts,
    'org.bande.Tasks': tasks,
}

HICOLOR = {
    'org.bande.Archives': 'crates/apps/archive/data/org.bande.Archives.svg',
    'org.bande.Calculator': 'crates/apps/calculator/data/org.bande.Calculator.svg',
    'org.bande.Calendar': 'crates/apps/calendar/data/org.bande.Calendar.svg',
    'org.bande.Clock': 'crates/apps/clock/data/org.bande.Clock.svg',
    'org.bande.Contacts': 'crates/apps/contacts/data/org.bande.Contacts.svg',
    'org.bande.Disks': 'crates/apps/disks/data/org.bande.Disks.svg',
    'org.bande.Files': 'crates/apps/files/data/org.bande.Files.svg',
    'org.bande.Installer': 'crates/apps/installer/data/org.bande.Installer.svg',
    'org.bande.Mail': 'crates/apps/mail/data/org.bande.Mail.svg',
    'org.bande.Notes': 'crates/apps/notes/data/org.bande.Notes.svg',
    'org.bande.Player': 'crates/apps/player/data/org.bande.Player.svg',
    'org.bande.ScreenSharing': 'crates/apps/screen-viewer/data/org.bande.ScreenSharing.svg',
    'org.bande.Settings': 'crates/apps/settings/data/org.bande.Settings.svg',
    'org.bande.Software': 'crates/apps/software/data/org.bande.Software.svg',
    'org.bande.SystemMonitor': 'crates/apps/monitor/data/org.bande.SystemMonitor.svg',
    'org.bande.Tasks': 'crates/apps/tasks/data/org.bande.Tasks.svg',
    'org.bande.Terminal': 'crates/apps/terminal/data/org.bande.Terminal.svg',
    'org.bande.TextEditor': 'crates/apps/text-editor/data/org.bande.TextEditor.svg',
    'org.bande.Velox': 'crates/apps/velox/data/org.bande.Velox.svg',
    'org.bande.Viewer': 'crates/apps/viewer/data/org.bande.Viewer.svg',
}
