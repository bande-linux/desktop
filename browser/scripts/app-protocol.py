#!/usr/bin/env python3
# app-protocol.py [--check]: writes protocol/bande-app-v1.xml, the bande_app_v1 interface of the desktop's
# bande-shell-v1.xml, from which prepare.sh generates the browser's client code; with --check it fails when
# the file differs from what it would write.
import os
import re
import sys

BROWSER = os.path.dirname(os.path.dirname(os.path.realpath(__file__)))
SOURCE = os.path.join(os.path.dirname(BROWSER), 'crates/platform/protocols/protocols/bande-shell-v1.xml')
TARGET = os.path.join(BROWSER, 'protocol/bande-app-v1.xml')


def protocol():
    with open(SOURCE) as source:
        text = source.read()
    copyright_notice = re.search(r'  <copyright>.*?</copyright>\n', text, re.S)
    interface = re.search(r'  <interface name="bande_app_v1".*?</interface>\n', text, re.S).group(0)
    interface = re.sub(r' enum="bande_shell_v1\.\w+"', '', interface)
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n<protocol name="bande_app_v1">\n'
        + (copyright_notice.group(0) if copyright_notice else '')
        + interface + '</protocol>\n'
    )


def main():
    with open(TARGET, 'w') as out:
        out.write(protocol())


def check():
    try:
        with open(TARGET) as current:
            if current.read() == protocol():
                return 0
    except FileNotFoundError:
        pass
    print(f'{os.path.relpath(TARGET)} is out of date: run browser/scripts/app-protocol.py', file=sys.stderr)
    return 1


if sys.argv[1:] == ['--check']:
    sys.exit(check())
if sys.argv[1:]:
    sys.exit(f'usage: {sys.argv[0]} [--check]')
sys.exit(main())
