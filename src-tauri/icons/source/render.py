#!/usr/bin/env python3
"""Renders the icon PNGs in src-tauri/icons/ from the SVGs next to this script.

    python3 src-tauri/icons/source/render.py

Needs librsvg's GObject bindings (openSUSE: python3-gobject typelib-1_0-Rsvg-2_0;
Fedora: python3-gobject librsvg2; Debian/Ubuntu: python3-gi gir1.2-rsvg-2.0).
"""

import re
import sys
from pathlib import Path

import gi

gi.require_version("Rsvg", "2.0")
gi.require_version("GdkPixbuf", "2.0")
from gi.repository import GdkPixbuf, Rsvg  # noqa: E402

SOURCE = Path(__file__).resolve().parent
ICONS = SOURCE.parent

# output file -> (source SVG, size in px)
OUTPUTS = {
    "icon.png": ("icon.svg", 256),
    "128x128.png": ("icon.svg", 128),
    "32x32.png": ("icon.svg", 32),
    "tray-connected.png": ("tray-connected.svg", 64),
    "tray-connecting.png": ("tray-connecting.svg", 64),
    "tray-disconnected.png": ("tray-disconnected.svg", 64),
}


def render(svg: Path, size: int) -> GdkPixbuf.Pixbuf:
    # Render at the target size directly (not a downscaled bitmap) for crisp edges.
    text = svg.read_text()
    text = re.sub(r'(<svg[^>]*?)\swidth="[^"]*"', rf'\1 width="{size}"', text, count=1)
    text = re.sub(r'(<svg[^>]*?)\sheight="[^"]*"', rf'\1 height="{size}"', text, count=1)
    handle = Rsvg.Handle.new_from_data(text.encode())
    pixbuf = handle.get_pixbuf()
    if pixbuf.get_width() != size or pixbuf.get_height() != size:
        sys.exit(f"{svg.name}: rendered {pixbuf.get_width()}x{pixbuf.get_height()}, expected {size}")
    return pixbuf


for name, (source, size) in OUTPUTS.items():
    render(SOURCE / source, size).savev(str(ICONS / name), "png", [], [])
    print(f"{name}: {source} at {size}px")
