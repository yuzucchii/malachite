#!/usr/bin/env python3
"""Regenerate Malachite's simulator device catalog from the machine's Xcode.

Writes crates/mlc-sim/data/devices.json: one entry per iPhone and iPad simulator device type, with the numbers the
Simulator widget needs to draw the real shape of a device (screen, corner radii, cutout, bezel, hardware buttons).
The schema and the measuring methods are described in crates/mlc-sim/data/README.md.

Everything is read-only. Sources, all on a Mac with Xcode installed:

  xcrun simctl list -j devicetypes                      the list of device types
  /Library/Developer/CoreSimulator/Profiles/DeviceTypes/<name>.simdevicetype/Contents/Resources/
      profile.plist, capabilities.plist                 chrome id, model id, screen size, scale, declared corner radii
      <UUID>.pdf                                        framebuffer mask (vector shape of the screen)
      sensor_bar_class_NN.pdf                           notch shape (empty for Dynamic Island devices)
  /Library/Developer/DeviceKit/Chrome/*.devicechrome    bezel sizes, buttons, outer corner radius, rim colour
  /Library/Developer/DeviceKit/{chrome_map.plist,FramebufferMasks}   fallback for a missing mask

PDFs are rendered with `sips` into a private temporary directory that is removed on exit (nothing else is written).
Only the Python standard library is used (a small PNG reader and writer are included).

    python3 script/gen-devices.py                       # regenerate crates/mlc-sim/data/devices.json
    python3 script/gen-devices.py --check               # exit 1 when the committed file is stale
    python3 script/gen-devices.py --preview DIR         # also draw contact sheets of the catalog into DIR
    python3 script/gen-devices.py --only "iPhone 17"    # only device names containing the text (prints, no write)
"""
import argparse
import json
import math
import os
import plistlib
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "crates/mlc-sim/data/devices.json"
DEVICE_TYPES = Path("/Library/Developer/CoreSimulator/Profiles/DeviceTypes")
DEVICEKIT = Path("/Library/Developer/DeviceKit")
SCHEMA_VERSION = 1
PLACEHOLDER_HEX = "#ed4124"  # the flat orange of Xcode's "unreleased" placeholder chrome
SQRT_HALF = 1.0 - math.sqrt(0.5)  # inset of a circular corner along the 45 degree diagonal, in radii

_tmp = None
_render_cache = {}


# ----------------------------------------------------------------------------------------------------------------
# small PNG reader / writer (sips renders the PDFs as 8-bit RGBA PNGs)

def read_png(path):
    d = Path(path).read_bytes()
    if d[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError("not a png: %s" % path)
    p, idat = 8, []
    while p < len(d):
        n, t = struct.unpack(">I4s", d[p:p + 8])
        c = d[p + 8:p + 8 + n]
        p += 12 + n
        if t == b"IHDR":
            w, h, bd, ct, _, _, il = struct.unpack(">IIBBBBB", c)
        elif t == b"IDAT":
            idat.append(c)
    if bd != 8 or il != 0 or ct not in (0, 2, 4, 6):
        raise ValueError("unsupported png (depth %d, type %d, interlace %d)" % (bd, ct, il))
    ch = {0: 1, 2: 3, 4: 2, 6: 4}[ct]
    raw = zlib.decompress(b"".join(idat))
    stride = w * ch
    rows, prev, pos = [], bytearray(stride), 0
    for _ in range(h):
        f = raw[pos]
        line = bytearray(raw[pos + 1:pos + 1 + stride])
        pos += 1 + stride
        if f == 1:
            for i in range(ch, stride):
                line[i] = (line[i] + line[i - ch]) & 255
        elif f == 2:
            for i in range(stride):
                line[i] = (line[i] + prev[i]) & 255
        elif f == 3:
            for i in range(stride):
                a = line[i - ch] if i >= ch else 0
                line[i] = (line[i] + ((a + prev[i]) >> 1)) & 255
        elif f == 4:
            for i in range(stride):
                a = line[i - ch] if i >= ch else 0
                b = prev[i]
                c = prev[i - ch] if i >= ch else 0
                pa, pb, pc = abs(b - c), abs(a - c), abs(a + b - 2 * c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                line[i] = (line[i] + pr) & 255
        rows.append(line)
        prev = line
    return w, h, ch, rows


def alpha_rows(w, h, ch, rows):
    if ch == 4:
        return [bytes(r[3::4]) for r in rows]
    if ch == 2:
        return [bytes(r[1::2]) for r in rows]
    return [b"\xff" * w for _ in rows]


def write_png(path, w, h, rgba):
    raw = b"".join(b"\x00" + bytes(rgba[y * w * 4:(y + 1) * w * 4]) for y in range(h))

    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)

    Path(path).write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0))
                           + chunk(b"IDAT", zlib.compress(raw, 6)) + chunk(b"IEND", b""))


# ----------------------------------------------------------------------------------------------------------------
# PDF rendering through sips

def tmpdir():
    global _tmp
    if _tmp is None:
        _tmp = tempfile.mkdtemp(prefix="gen-devices-")
    return _tmp


def render_pdf(pdf, height=None, width=None):
    """Render the first page of a PDF to RGBA; returns (w, h, ch, rows). Cached."""
    key = (str(pdf), height, width)
    if key in _render_cache:
        return _render_cache[key]
    out = os.path.join(tmpdir(), "r%d.png" % len(_render_cache))
    cmd = ["sips", "-s", "format", "png"]
    if height:
        cmd += ["--resampleHeight", str(int(height))]
    if width:
        cmd += ["--resampleWidth", str(int(width))]
    r = subprocess.run(cmd + [str(pdf), "--out", out], capture_output=True, text=True)
    if r.returncode != 0 or not os.path.exists(out):
        raise RuntimeError("sips could not render %s: %s" % (pdf, (r.stdout + r.stderr).strip()))
    res = read_png(out)
    os.unlink(out)
    _render_cache[key] = res
    return res


_size_cache = {}


def pdf_size(pdf):
    """Page size of a PDF in its own units (points), via sips."""
    key = str(pdf)
    if key not in _size_cache:
        o = subprocess.run(["sips", "-g", "pixelWidth", "-g", "pixelHeight", key], capture_output=True, text=True,
                           check=True).stdout.split()
        _size_cache[key] = (float(o[-3]), float(o[-1]))
    return _size_cache[key]


# ----------------------------------------------------------------------------------------------------------------
# measuring

def _cross(vals):
    """Position (in pixels from the corner, pixel centres at +0.5) where alpha first crosses 128 along `vals`."""
    for i, v in enumerate(vals):
        if v >= 128:
            if i == 0:
                return 0.0
            p = vals[i - 1]
            t = (128 - p) / float(v - p)
            return (i - 1) + 0.5 + t
    return None


def corner_radius_px(a, w, h, corner):
    """Equivalent circular radius, in pixels, of one corner of an alpha mask.

    The corner is a continuous curve rather than a circle, so the radius is defined by the inset of the shape along the
    45 degree diagonal: inset = r * (1 - 1/sqrt(2)). The crossing of alpha = 128 is interpolated, so the result is
    accurate to well under a pixel."""
    n = min(w, h) // 2
    if corner == "ul":
        vals = [a[i][i] for i in range(n)]
    elif corner == "ur":
        vals = [a[i][w - 1 - i] for i in range(n)]
    elif corner == "ll":
        vals = [a[h - 1 - i][i] for i in range(n)]
    else:
        vals = [a[h - 1 - i][w - 1 - i] for i in range(n)]
    d = _cross(vals)
    return None if d is None else d / SQRT_HALF


def r2(x):
    return None if x is None else round(float(x) + 0.0, 2)


def measure_mask(pdf, screen_w_pt, screen_h_pt):
    """Corner radii (pt, order ul ur lr ll) and the notch, if the mask has one, from a framebuffer mask PDF.

    Returns (radii, notch or None, (w, h) of the render). The notch is the transparent bite out of the middle of the
    top edge: its body width and height, the width at the very top (the shoulders flare outwards there) and the
    radius of its bottom corners (same diagonal method as the screen corners, on the inverted alpha)."""
    ppp = min(2.0, 1300.0 / screen_h_pt)  # render scale in pixels per point
    w, h, ch, rows = render_pdf(pdf, height=round(screen_h_pt * ppp))
    a = alpha_rows(w, h, ch, rows)
    s = w / float(screen_w_pt)  # pixels per point of this render
    rad = {}
    for c in ("ul", "ur", "lr", "ll"):
        px = corner_radius_px(a, w, h, c)
        rad[c] = r2(px / s) if px is not None else None
    radii = [rad["ul"], rad["ur"], rad["lr"], rad["ll"]]
    notch = None
    if a[max(1, int(2 * s))][w // 2] < 128:
        def run(y):  # transparent run around the centre column on row y: (left, right) pixel indices
            row, c = a[y], w // 2
            lo = c
            while lo > 0 and row[lo - 1] < 128:
                lo -= 1
            hi = c
            while hi < w - 1 and row[hi + 1] < 128:
                hi += 1
            return lo, hi
        col = [a[y][w // 2] for y in range(h)]
        bottom = _cross(col)  # first opaque row under the notch, in pixels (interpolated)
        lo0, hi0 = run(0)
        lo, hi = run(int(bottom * 0.3))  # body: a third of the way down, the shoulders no longer flare
        sub = [bytes(255 - v for v in a[y][lo:hi + 1]) for y in range(0, max(2, round(bottom)))]
        sw, sh = hi - lo + 1, len(sub)
        rr = [v for v in (corner_radius_px(sub, sw, sh, "ll"), corner_radius_px(sub, sw, sh, "lr")) if v is not None]
        body = (hi - lo + 1) / s
        top = (hi0 - lo0 + 1) / s
        notch = {"width_pt": r2(body), "height_pt": r2(bottom / s), "x_pt": r2((lo / s + (hi + 1) / s) / 2 - body / 2),
                 "y_pt": 0.0, "radius_pt": r2(sum(rr) / len(rr) / s) if rr else 0.0,
                 "shoulder_pt": r2(max(0.0, (top - body) / 2))}
    return radii, notch, (w, h)


def measure_notch(pdf, screen_w_pt):
    """A notch from its sensor bar image (fallback when the mask has none): size, x, bottom radius (pt).

    The bar is the notch including its shoulders, centred on the screen. None when the image is empty (Dynamic
    Island devices: the OS draws the island itself)."""
    pw, ph = pdf_size(pdf)
    z = 4
    w, h, ch, rows = render_pdf(pdf, height=round(ph * z))
    a = alpha_rows(w, h, ch, rows)
    ys = [y for y in range(h) if any(a[y])]
    if not ys:
        return None
    mid = a[(max(ys) + min(ys)) // 2]  # body edges at mid height (the top shoulders flare outwards)
    xl = next(x for x in range(w) if mid[x] >= 128)
    xr = max(x for x in range(w) if mid[x] >= 128)
    sub = [bytes(r[xl:xr + 1]) for r in a[:max(ys) + 1]]
    sw, sh = xr - xl + 1, len(sub)
    rad = [v for v in (corner_radius_px(sub, sw, sh, "ll"), corner_radius_px(sub, sw, sh, "lr")) if v is not None]
    body = (xr - xl + 1) / float(z)
    return {"width_pt": r2(body), "height_pt": r2((max(ys) + 1) / float(z)), "x_pt": r2((screen_w_pt - body) / 2.0),
            "y_pt": 0.0, "radius_pt": r2(sum(rad) / len(rad) / z) if rad else 0.0,
            "shoulder_pt": r2((pw - body) / 2.0)}


def rim_of_chrome(res_dir, left_name):
    """Frame colour and rim thickness from the chrome's left edge strip (the outermost points of the device).

    The colour is the most common opaque, non-black colour in the first 12 points; the rim is the span from the first
    visible point to the first (nearly) black one, where the black bezel starts."""
    z = 4
    pdf = res_dir / (left_name + ".pdf")
    w, h, ch, rows = render_pdf(pdf, width=round(pdf_size(pdf)[0] * z))
    row = rows[h // 2]
    px = [tuple(row[i * 4:i * 4 + 4]) for i in range(w)]
    lum = lambda p: 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]
    first = next((i for i, p in enumerate(px) if p[3] > 0), None)
    if first is None:
        return None, None
    solid = [p[:3] for p in px[:12 * z] if p[3] >= 200 and lum(p) > 14]
    if not solid:
        return None, None
    color = max(set(solid), key=solid.count)
    end = next((i for i in range(first, len(px)) if px[i][3] >= 200 and lum(px[i]) <= 14), len(px))
    return "#%02x%02x%02x" % color, r2(max(0.5, (end - first) / float(z)))


# ----------------------------------------------------------------------------------------------------------------
# chrome (bezel) definitions

class Chrome:
    def __init__(self, ident, bundle):
        self.id = ident
        self.bundle = bundle
        self.res = bundle / "Contents/Resources"
        self.json = json.loads((self.res / "chrome.json").read_text())
        im = self.json["images"]
        pieces = [im.get(k) for k in ("topLeft", "top", "topRight", "right", "bottomRight", "bottom", "bottomLeft",
                                      "left")]
        self.complete = all(p and (self.res / (p + ".pdf")).exists() for p in pieces)
        self.sizing = im["sizing"]
        self.dpad = im.get("devicePadding", {"top": 0, "left": 0, "bottom": 0, "right": 0})
        self.corner = self.json["paths"]["simpleOutsideBorder"]["cornerRadiusX"]
        self._rim = None

    def rim(self):
        if self._rim is None:
            try:
                self._rim = rim_of_chrome(self.res, self.json["images"]["left"])
            except Exception:
                self._rim = (None, None)
        return self._rim

    def bezel(self):
        s = self.sizing
        return {"top": s["topHeight"], "right": s["rightWidth"], "bottom": s["bottomHeight"], "left": s["leftWidth"]}

    def has_home(self):
        return any(i["name"] == "home" for i in self.json["inputs"])

    def buttons(self, dev_w, dev_h):
        """Hardware buttons in device-frame coordinates (origin: top left of the frame, without the chrome padding)."""
        pad = self.dpad
        win_w = dev_w + pad["left"] + pad["right"]
        win_h = dev_h + pad["top"] + pad["bottom"]
        out = []
        for inp in self.json["inputs"]:
            if inp.get("type") not in ("button", "switch"):
                continue
            name = inp["name"]
            kind = {"action": "action", "mute": "mute", "volume-up": "volume_up", "volume-down": "volume_down",
                    "power": "power", "home": "home"}.get(name, name.replace("-", "_"))
            iw, ih = pdf_size(self.res / (inp["image"] + ".pdf"))
            anchor, align = inp["anchor"], inp.get("align", "leading")
            nx, ny = inp["offsets"]["normal"]["x"], inp["offsets"]["normal"]["y"]
            ro = inp["offsets"].get("rollover")
            rx, ry = (ro["x"], ro["y"]) if ro else (None, None)
            if anchor == "bottom" and align == "center":
                size = max(iw, ih)
                top = win_h + ny
                out.append({"side": "front", "kind": kind, "offset_pt": r2(dev_w / 2.0), "length_pt": r2(size),
                            "thickness_pt": r2(size), "protrude_pt": 0.0, "protrude_hover_pt": 0.0,
                            "center_from_bottom_pt": r2((win_h - pad["bottom"]) - (top + size / 2.0))})
                continue
            if anchor in ("left", "right"):
                length, thick = ih, iw
                start = ny if ny >= 0 else win_h + ny - length
                if anchor == "left":
                    pro, hov = pad["left"] - nx, (pad["left"] - rx) if rx is not None else None
                else:
                    pro, hov = nx + pad["right"], (rx + pad["right"]) if rx is not None else None
                off = start - pad["top"]
            else:  # top
                length, thick = iw, ih
                start = nx if (align == "leading" and nx >= 0) else win_w + nx - length
                pro, hov = pad["top"] - ny, (pad["top"] - ry) if ry is not None else None
                off = start - pad["left"]
            out.append({"side": anchor, "kind": kind, "offset_pt": r2(off), "length_pt": r2(length),
                        "thickness_pt": r2(thick), "protrude_pt": r2(pro),
                        "protrude_hover_pt": r2(hov if hov is not None else pro)})
        return out


def load_chromes(dirs):
    found = {}
    for d in dirs:
        for b in sorted(Path(d).glob("*.devicechrome")):
            try:
                c = Chrome(json.loads((b / "Contents/Resources/chrome.json").read_text())["identifier"], b)
            except Exception:
                continue
            found.setdefault(c.id, c)
    return found


# ----------------------------------------------------------------------------------------------------------------
# estimates (each one is labelled "estimated" in the output)

# Models with a Camera Control (not in Xcode's chrome, so estimated): iPhone 16 family, 17 family except 17e, 18 Pro.
CAMERA_CONTROL = {"iPhone17,1", "iPhone17,2", "iPhone17,3", "iPhone17,4", "iPhone18,1", "iPhone18,2", "iPhone18,3",
                  "iPhone18,4", "iPhone19,2", "iPhone19,3"}
# Dynamic Island devices whose island sits at y = 11 pt (status bar at 54 pt); the later ones sit at y = 14 pt.
ISLAND_Y11 = {"iPhone15,2", "iPhone15,3", "iPhone15,4", "iPhone15,5", "iPhone16,1", "iPhone16,2", "iPhone17,3",
              "iPhone17,4"}


def island_estimate(model_id, screen_w_pt):
    w, h = 126.0, 37.0
    y = 11.0 if model_id in ISLAND_Y11 else 14.0
    return {"kind": "island", "x_pt": r2((screen_w_pt - w) / 2.0), "y_pt": y, "width_pt": w, "height_pt": h,
            "radius_pt": h / 2.0}


def camera_control_estimate(dev_h):
    length = round(0.09 * dev_h)
    return {"side": "right", "kind": "camera_control", "offset_pt": r2(0.575 * dev_h), "length_pt": float(length),
            "thickness_pt": 4.0, "protrude_pt": 0.5, "protrude_hover_pt": 0.5, "confidence": "estimated"}


def fallback_buttons(family, home, dev_w, dev_h):
    """Generic hardware buttons for a device Xcode has no chrome for (all estimated, by family)."""
    def b(side, kind, off, ln, **kw):
        return dict({"side": side, "kind": kind, "offset_pt": r2(off), "length_pt": r2(ln), "thickness_pt": 16.0,
                     "protrude_pt": 1.0, "protrude_hover_pt": 6.0, "confidence": "estimated"}, **kw)
    if family == "ipad":
        out = [b("right", "volume_up", 0.07 * dev_h, 52), b("right", "volume_down", 0.07 * dev_h + 63, 52),
               b("top", "power", dev_w - 140, 63)]
    else:
        out = [b("left", "volume_up", 0.24 * dev_h, 68), b("left", "volume_down", 0.32 * dev_h, 68),
               b("right", "power", 0.29 * dev_h, 100)]
    if home:
        size = 44.0 if family == "ipad" else 67.0
        out.append(b("front", "home", dev_w / 2.0, size, thickness_pt=size, protrude_pt=0.0, protrude_hover_pt=0.0,
                     center_from_bottom_pt=(83.0 if family == "ipad" else 111.0) / 2.0))
    return out


def fallback_chrome_numbers(family, has_mask, screen_corner):
    """No Xcode chrome for this device: estimate by family and generation."""
    if family == "ipad":
        bezel = 46 if has_mask else 47
        top = bottom = bezel if has_mask else 83
        return {"top": top, "right": bezel, "bottom": bottom, "left": bezel}, (screen_corner + bezel if has_mask else 48)
    if has_mask:
        return {"top": 18, "right": 18, "bottom": 18, "left": 18}, screen_corner + 18
    return {"top": 111, "right": 28, "bottom": 111, "left": 28}, 61


# ----------------------------------------------------------------------------------------------------------------
# one device

def num(v):
    v = float(v)
    return int(v) if v == int(v) else v


def find_mask_pdf(res, display, profile, chrome_map_entry):
    ident = display.get("framebufferMaskIdentifier") or profile.get("framebufferMask")
    if ident:
        p = res / (ident + ".pdf")
        if p.exists():
            return p, "device bundle"
    ident = (chrome_map_entry or {}).get("FramebufferIdentifier")
    if ident:
        p = DEVICEKIT / "FramebufferMasks" / (ident + ".pdf")
        if p.exists():
            return p, "DeviceKit/FramebufferMasks"
    return None, None


def build_display(dtype, res, profile, display, chromes, chrome_map_entry, family, model_id, is_primary):
    """Everything about one physical display of a device: the part the widget draws around a screen."""
    scale = num(display["scale"])
    wpx, hpx = num(display["width"]), num(display["height"])
    wpt, hpt = wpx / float(scale), hpx / float(scale)
    ppi = display.get("hdpi") or display.get("vdpi")
    chrome_id = display.get("chromeIdentifier") or profile.get("chromeIdentifier")
    chrome = chromes.get(chrome_id)
    rel = "CoreSimulator/Profiles/DeviceTypes/%s.simdevicetype/Contents/Resources/" % Path(dtype["bundlePath"]).stem
    sources = {"profile": rel + "profile.plist", "capabilities": rel + "capabilities.plist"}
    conf = {}
    entry = {
        "screen": {"width_pt": num(wpt), "height_pt": num(hpt), "scale": scale, "width_px": wpx, "height_px": hpx,
                   "ppi": num(ppi) if ppi else None,
                   "width_mm": r2(wpx / float(ppi) * 25.4) if ppi else None,
                   "height_mm": r2(hpx / float(ppi) * 25.4) if ppi else None},
    }
    conf["screen"] = "measured"

    # corners
    declared = [display.get("cornerRadiusUL"), display.get("cornerRadiusUR"), display.get("cornerRadiusLR"),
                display.get("cornerRadiusLL")]
    declared = [r2(x) if x is not None else None for x in declared]
    mask_pdf, mask_src = find_mask_pdf(res, display, profile, chrome_map_entry)
    mask_notch = None
    if mask_pdf:
        radii, mask_notch, _ = measure_mask(mask_pdf, wpt, hpt)
        sources["framebuffer_mask"] = (rel + mask_pdf.name) if mask_src == "device bundle" \
            else "DeviceKit/FramebufferMasks/" + mask_pdf.name
        conf["corners"] = "measured"
    else:
        radii = [0.0, 0.0, 0.0, 0.0]  # no mask: Xcode draws a square screen inside the chrome
        conf["corners"] = "derived"
    entry["corner_radius_pt"] = max(radii)
    entry["corner_radii_pt"] = radii
    entry["corner_radius_declared_pt"] = declared if any(x is not None for x in declared) else None

    # cutout: a notch is baked into the mask (measured there); else a non-empty sensor bar image is a notch;
    # an empty one on a Face ID phone is a Dynamic Island, which Xcode does not draw (estimated)
    cutout = {"kind": "none", "x_pt": 0.0, "y_pt": 0.0, "width_pt": 0.0, "height_pt": 0.0, "radius_pt": 0.0,
              "shoulder_pt": 0.0}
    bar = profile.get("sensorBarImage") if is_primary else None
    bar_pdf = res / (bar + ".pdf") if bar else None
    if bar_pdf and bar_pdf.exists():
        sources["sensor_bar"] = rel + bar_pdf.name
    if mask_notch:
        cutout = dict(kind="notch", **mask_notch)
        conf["cutout"] = "measured"
    elif bar_pdf and bar_pdf.exists():
        note = measure_notch(bar_pdf, wpt)
        if note:
            cutout = dict(kind="notch", **note)
            conf["cutout"] = "measured"
        elif display.get("deviceName") == "primary" and profile.get("supportedFeatures", {}).get("com.apple.pearl-id"):
            cutout = dict(island_estimate(model_id, wpt), shoulder_pt=0.0)
            conf["cutout"] = "estimated"
            entry["cutout_note"] = ("Dynamic Island: Xcode ships an empty sensor bar image (the OS draws the island), "
                                    "size and position are estimated from public device specs")
        else:
            conf["cutout"] = "estimated"
            entry["cutout_note"] = ("empty sensor bar image and no Face ID: assumed no cutout (the bar file is a copy "
                                    "of another model's)")
    else:
        conf["cutout"] = "derived"  # no sensor bar at all: a plain screen
    entry["cutout"] = cutout
    entry["cutout_in_mask"] = bool(mask_notch)

    # chrome: bezel, outer corner, buttons, rim colour
    if chrome and chrome.complete:
        bez = chrome.bezel()
        dev_w = wpt + bez["left"] + bez["right"]
        dev_h = hpt + bez["top"] + bez["bottom"]
        entry["chrome_id"] = chrome.id
        entry["bezel"] = bez
        entry["device_corner_radius_pt"] = num(chrome.corner)
        entry["device"] = {"width_pt": r2(dev_w), "height_pt": r2(dev_h)}
        buttons = chrome.buttons(dev_w, dev_h)
        color, rim = chrome.rim()
        entry["frame_rim_pt"] = rim
        entry["home_button"] = chrome.has_home()
        sources["chrome"] = "DeviceKit/Chrome/%s/Contents/Resources/chrome.json" % chrome.bundle.name
        conf["bezel"] = conf["device_corner"] = conf["buttons"] = "measured"
        if color == PLACEHOLDER_HEX:
            # Xcode's art for a device it has no photo of yet: a flat orange frame with the word "unreleased".
            # The geometry (bezel, outer radius, buttons) is still Xcode's own, but the picture is not a device.
            entry["has_chrome_artwork"] = False
            entry["chrome_placeholder"] = True
            entry["frame_rim_pt"] = 8.0
            colors = [{"name": "default", "hex": "#2c2c2e"}]
            entry["colors_confidence"] = "estimated"
            conf["bezel"] = conf["device_corner"] = conf["buttons"] = "derived"
        else:
            entry["has_chrome_artwork"] = True
            colors = [{"name": "Xcode chrome frame", "hex": color or "#2c2c2e"}]
            entry["colors_confidence"] = "measured" if color else "estimated"
    else:
        bez, corner = fallback_chrome_numbers(family, bool(mask_pdf), max(radii))
        dev_w = wpt + bez["left"] + bez["right"]
        dev_h = hpt + bez["top"] + bez["bottom"]
        entry["chrome_id"] = chrome_id
        entry["bezel"] = bez
        entry["device_corner_radius_pt"] = corner
        entry["device"] = {"width_pt": r2(dev_w), "height_pt": r2(dev_h)}
        entry["frame_rim_pt"] = 3.0
        entry["has_chrome_artwork"] = False
        entry["home_button"] = not mask_pdf
        buttons = fallback_buttons(family, entry["home_button"], dev_w, dev_h)
        conf["bezel"] = conf["device_corner"] = conf["buttons"] = "estimated"
        colors = [{"name": "default", "hex": "#2a2a2c"}]
        entry["colors_confidence"] = "estimated"
    if is_primary and model_id in CAMERA_CONTROL:
        buttons.append(camera_control_estimate(dev_h))
    entry["buttons"] = buttons
    entry["colors"] = colors
    entry["native_rotation_deg"] = num(display.get("nativeRotation", 0))
    entry["sources"] = sources
    entry["confidence"] = conf
    return entry


def build_device(dt, chromes, chrome_map):
    res = Path(dt["bundlePath"]) / "Contents/Resources"
    profile = plistlib.loads((res / "profile.plist").read_bytes())
    caps = plistlib.loads((res / "capabilities.plist").read_bytes())["capabilities"]
    displays = [d for d in caps["displays"] if d.get("displayType") == "integrated" and "width" in d]
    primary = next((d for d in displays if d.get("deviceName") == "primary"), displays[0])
    family = "ipad" if dt["productFamily"] == "iPad" else "iphone"
    model_id = dt["modelIdentifier"]
    cm = chrome_map.get(model_id)
    e = build_display(dt, res, profile, primary, chromes, cm, family, model_id, True)
    dev = {
        "id": dt["identifier"],
        "name": dt["name"],
        "family": family,
        "model_identifier": model_id,
        "min_runtime": profile.get("minRuntimeVersion") or dt.get("minRuntimeVersionString"),
        "orientation": "portrait",
    }
    sec = [d for d in displays if d is not primary]
    dev.update(e)
    if sec:  # iPhone Duo: a second, inner display with its own chrome
        inner = []
        for d in sec:
            ie = build_display(dt, res, profile, d, chromes, cm, family, model_id, False)
            ie["role"] = "inner"
            ie["device_name"] = d.get("deviceName")
            inner.append(ie)
        dev["inner_displays"] = inner
    if len(displays) > 1:
        dev["foldable"] = True
    dev["confidence"] = e["confidence"]
    dev["sources"] = e["sources"]
    return dev


def build_catalog(chrome_dirs):
    dts = json.loads(subprocess.check_output(["xcrun", "simctl", "list", "-j", "devicetypes"]))["devicetypes"]
    dts = [d for d in dts if d["productFamily"] in ("iPhone", "iPad")]
    chromes = load_chromes(chrome_dirs)
    cmap_path = DEVICEKIT / "chrome_map.plist"
    chrome_map = plistlib.loads(cmap_path.read_bytes()) if cmap_path.exists() else {}
    xv = subprocess.run(["xcodebuild", "-version"], capture_output=True, text=True).stdout.split("\n")
    devices = []
    for dt in dts:
        devices.append(build_device(dt, chromes, chrome_map))
    return {
        "schema_version": SCHEMA_VERSION,
        "generator": "script/gen-devices.py",
        "xcode": {"version": xv[0].replace("Xcode ", "").strip() if xv else None,
                  "build": xv[1].replace("Build version ", "").strip() if len(xv) > 1 else None},
        "units": "points unless the key says px or mm; origin top left, y down",
        "source_root": "/Library/Developer (every path in `sources` is relative to it)",
        "devices": devices,
    }


# ----------------------------------------------------------------------------------------------------------------
# preview: draw the catalog numbers (not Xcode's artwork) so the numbers can be checked by eye

def _sd_rrect(px, py, x0, y0, w, h, radii):
    """Signed distance to a rounded rect with radii (tl, tr, br, bl); negative inside."""
    cx, cy = x0 + w / 2.0, y0 + h / 2.0
    dx, dy = px - cx, py - cy
    tl, tr, br, bl = radii
    r = (tl if dy < 0 else bl) if dx < 0 else (tr if dy < 0 else br)
    r = min(r, w / 2.0, h / 2.0)
    qx, qy = abs(dx) - w / 2.0 + r, abs(dy) - h / 2.0 + r
    return min(max(qx, qy), 0.0) + math.hypot(max(qx, 0.0), max(qy, 0.0)) - r


def _hex(h):
    h = h.lstrip("#")
    return [int(h[i:i + 2], 16) for i in (0, 2, 4)]


class Canvas:
    def __init__(self, w, h, bg):
        self.w, self.h = w, h
        self.px = bytearray(bytes(bg + [255]) * (w * h))

    def rrect(self, x0, y0, w, h, radii, color, scale):
        """Fill an anti-aliased rounded rect given in canvas pixels; `radii` in canvas pixels."""
        ix0, iy0 = max(0, int(x0) - 1), max(0, int(y0) - 1)
        ix1, iy1 = min(self.w, int(x0 + w) + 2), min(self.h, int(y0 + h) + 2)
        for y in range(iy0, iy1):
            for x in range(ix0, ix1):
                c = 0.5 - _sd_rrect(x + 0.5, y + 0.5, x0, y0, w, h, radii)
                if c <= 0:
                    continue
                c = min(1.0, c)
                i = (y * self.w + x) * 4
                col = color(x, y) if callable(color) else color
                for k in range(3):
                    self.px[i + k] = int(col[k] * c + self.px[i + k] * (1 - c))


def draw_device(cv, d, ox, oy, s):
    """Draw device `d` with its top left at canvas (ox, oy) at s pixels per point."""
    b, sc = d["bezel"], d["screen"]
    dw, dh = d["device"]["width_pt"] * s, d["device"]["height_pt"] * s
    for bt in d["buttons"]:  # behind the body, protruding
        if bt["side"] == "front":
            continue
        p = max(bt["protrude_pt"], 1.0) * s
        off, ln = bt["offset_pt"] * s, bt["length_pt"] * s
        col = _hex(d["colors"][0]["hex"])
        col = [min(255, c + 40) for c in col]
        if bt["side"] == "left":
            cv.rrect(ox - p, oy + off, p + 2, ln, (1, 1, 1, 1), col, s)
        elif bt["side"] == "right":
            cv.rrect(ox + dw - 2, oy + off, p + 2, ln, (1, 1, 1, 1), col, s)
        elif bt["side"] == "top":
            cv.rrect(ox + off, oy - p, ln, p + 2, (1, 1, 1, 1), col, s)
    r = d["device_corner_radius_pt"] * s
    rim = (d.get("frame_rim_pt") or 3.0) * s
    cv.rrect(ox, oy, dw, dh, (r,) * 4, _hex(d["colors"][0]["hex"]), s)
    cv.rrect(ox + rim, oy + rim, dw - 2 * rim, dh - 2 * rim, (max(0, r - rim),) * 4, [8, 8, 10], s)
    sx, sy, sw, sh = ox + b["left"] * s, oy + b["top"] * s, sc["width_pt"] * s, sc["height_pt"] * s
    ul, ur, lr, ll = d["corner_radii_pt"]

    def grad(x, y):
        t = (y - sy) / max(1.0, sh)
        return [int(30 + 40 * t), int(120 - 50 * t), int(210 - 40 * t)]

    cv.rrect(sx, sy, sw, sh, (ul * s, ur * s, lr * s, ll * s), grad, s)
    c = d["cutout"]
    if c["kind"] != "none":
        cx, cy, cw, ch = sx + c["x_pt"] * s, sy + c["y_pt"] * s, c["width_pt"] * s, c["height_pt"] * s
        rad = c["radius_pt"] * s
        radii = (0, 0, rad, rad) if c["kind"] == "notch" else (rad,) * 4
        cv.rrect(cx, cy, cw, ch, radii, [0, 0, 0], s)
    if d["home_button"]:
        hb = next((x for x in d["buttons"] if x["kind"] == "home"), None)
        if hb:
            hr = hb["length_pt"] / 2.0 * s
            hx = ox + hb["offset_pt"] * s
            hy = oy + dh - hb["center_from_bottom_pt"] * s
            cv.rrect(hx - hr, hy - hr, 2 * hr, 2 * hr, (hr,) * 4, [70, 70, 76], s)
            cv.rrect(hx - hr + 1.5, hy - hr + 1.5, 2 * hr - 3, 2 * hr - 3, (hr - 1.5,) * 4, [8, 8, 10], s)


def preview(catalog, outdir, names, s=0.5):
    outdir = Path(outdir)
    outdir.mkdir(parents=True, exist_ok=True)
    by = {d["name"]: d for d in catalog["devices"]}
    picked = [by[n] for n in names if n in by]
    pad = 24
    for group, title in (([d for d in picked if d["family"] == "iphone"], "phones"),
                         ([d for d in picked if d["family"] == "ipad"], "ipads")):
        if not group:
            continue
        W = pad + sum(int(d["device"]["width_pt"] * s) + pad for d in group)
        H = pad * 2 + max(int(d["device"]["height_pt"] * s) for d in group)
        cv = Canvas(W, H, [30, 30, 34])
        x = pad
        for d in group:
            draw_device(cv, d, x, pad, s)
            x += int(d["device"]["width_pt"] * s) + pad
        write_png(outdir / ("catalog_%s.png" % title), W, H, cv.px)
        print("wrote", outdir / ("catalog_%s.png" % title), "(%dx%d)" % (W, H), [d["name"] for d in group])


# ----------------------------------------------------------------------------------------------------------------

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", default=str(OUT))
    ap.add_argument("--check", action="store_true", help="compare with the committed file, exit 1 when stale")
    ap.add_argument("--preview", metavar="DIR", help="also draw contact sheets of a few devices into DIR")
    ap.add_argument("--names", default="iPhone 17 Pro,iPhone Air,iPhone Duo,iPhone 17e,iPhone 8,iPhone 17 Pro Max,"
                    "iPhone 11,iPad Pro 13-inch (M5),iPad mini (A17 Pro),iPad Pro 11-inch (M4),iPad (A16),"
                    "iPad Air 2")
    ap.add_argument("--only", help="only device names containing this text; prints a summary, writes nothing")
    ap.add_argument("--chrome-dir", action="append", help="chrome bundle directory (default DeviceKit/Chrome)")
    a = ap.parse_args()
    try:
        cat = build_catalog(a.chrome_dir or [str(DEVICEKIT / "Chrome")])
        if a.only:
            cat["devices"] = [d for d in cat["devices"] if a.only.lower() in d["name"].lower()]
            print(json.dumps(cat, indent=1, ensure_ascii=False))
        else:
            text = json.dumps(cat, indent=1, ensure_ascii=False) + "\n"
            if a.check:
                cur = Path(a.out).read_text() if Path(a.out).exists() else ""
                if cur != text:
                    print("%s is stale; run script/gen-devices.py" % a.out)
                    return 1
                print("up to date:", len(cat["devices"]), "devices")
            else:
                Path(a.out).parent.mkdir(parents=True, exist_ok=True)
                Path(a.out).write_text(text)
                print("wrote %s: %d devices" % (a.out, len(cat["devices"])))
        if a.preview:
            preview(cat, a.preview, [n.strip() for n in a.names.split(",")])
        return 0
    finally:
        if _tmp:
            shutil.rmtree(_tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
