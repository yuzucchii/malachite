#!/usr/bin/env python3
"""Fetch, sanitize and register provider logos (docs/specs/providers.md section 13). Maintainer tool, stdlib only.

For every provider of crates/mlc-protocol/data/providers/{base,extra}.json it tries
https://artificialanalysis.ai/img/logos/<name>.svg for candidate names, keeps sanitized hits in
crates/mlc-ui-theme/assets/providers/<stem>.svg, writes index.json ({slug: stem}) and regenerates
crates/mlc-ui-theme/src/provider_logos.rs. The app never downloads logos at run time.

Usage: script/fetch-provider-logos.py [--offline]   (--offline only regenerates index/rs from the files on disk)
"""
import json, re, sys, time, urllib.request, urllib.error
import xml.etree.ElementTree as ET
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DATA = ROOT / "crates/mlc-protocol/data/providers"
OUT = ROOT / "crates/mlc-ui-theme/assets/providers"
RS = ROOT / "crates/mlc-ui-theme/src/provider_logos.rs"
BASE = "https://artificialanalysis.ai/img/logos/"
MAX_BYTES = 40 * 1024
SVG_NS = "http://www.w3.org/2000/svg"
ET.register_namespace("", SVG_NS)
ET.register_namespace("xlink", "http://www.w3.org/1999/xlink")
# Marks that are Phosphor glyphs (package L2) or keep a hand-made mark: never fetched.
SKIP = {"xai", "openai", "google-ai-studio", "google-vertex", "meta", "amazon-bedrock", "amazon-nova", "anthropic"}
ALIASES = {
    "z-ai": ["zai"], "x-ai": ["xai"], "moonshotai": ["moonshot", "kimi"], "google-ai-studio": ["google"],
    "amazon-bedrock": ["amazon"], "azure": ["microsoft", "azure"], "voyageai": ["voyage"],
    "thinkingmachines": ["thinking-machines"], "black-forest-labs": ["bfl", "blackforestlabs"],
    "together": ["togetherai", "together-ai"], "inception": ["inceptionlabs"], "seed": ["bytedance", "bytedance-seed"],
    "arcee-ai": ["arcee"], "liquid": ["liquid-ai"], "primeintellect": ["prime-intellect"],
    "siliconflow": ["silicon-flow"], "inflection": ["inflection-ai"], "sakana": ["sakana-ai"],
}
# Wordmarks only: illegible at 16-28 px, so these providers get the monogram.
WORDMARKS = {"thinkingmachines"}
# Logos drawn as a coloured tile with the mark knocked out of it: as a one-colour mask the tile paints a solid block,
# so the first shape (the tile) is dropped and only the mark stays.
TILE_STEMS = {"zai", "xiaomi"}
FORBIDDEN_TAGS = {"script", "foreignobject", "iframe", "image", "audio", "video", "embed", "object", "use_external"}


def local(tag):
    return tag.rsplit("}", 1)[-1].lower() if isinstance(tag, str) else ""


def candidates(slug, name):
    out = []
    def add(c):
        c = c.strip().lower()
        if c and re.fullmatch(r"[a-z0-9._-]+", c) and c not in out:
            out.append(c)
    add(slug)
    for a in ALIASES.get(slug, []):
        add(a)
    add(slug.replace("-", ""))
    add(re.sub(r"[^a-z0-9]", "", name.lower()))
    add(re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-"))
    return out


def bad_ref(value):
    return not value.startswith("#")


def sanitize(raw):
    """Return sanitized svg bytes, or raise ValueError."""
    if len(raw) > MAX_BYTES:
        raise ValueError("too large")
    text = raw.decode("utf-8", "strict")
    if re.search(r"<!(DOCTYPE|ENTITY)", text, re.I):
        raise ValueError("doctype/entity")
    root = ET.fromstring(text)
    if local(root.tag) != "svg":
        raise ValueError("not an svg root")
    ET.register_namespace("", SVG_NS)
    ET.register_namespace("xlink", "http://www.w3.org/1999/xlink")

    def clean(el):
        for child in list(el):
            t = local(child.tag)
            if t in FORBIDDEN_TAGS:
                el.remove(child)
                continue
            if t == "style":
                css = child.text or ""
                if re.search(r"@import", css, re.I) or any(bad_ref(u.strip("'\" ")) for u in re.findall(r"url\(([^)]*)\)", css, re.I)):
                    el.remove(child)
                    continue
            clean(child)
        for k in list(el.attrib):
            kl = local(k)
            v = el.attrib[k]
            if kl.startswith("on") or (kl == "href" and bad_ref(v.strip())):
                del el.attrib[k]
            else:
                if re.search(r"@import|javascript:", v, re.I) or any(bad_ref(u.strip("'\" ")) for u in re.findall(r"url\(([^)]*)\)", v, re.I)):
                    del el.attrib[k]
    clean(root)

    def nums(s):
        return [float(x) for x in re.findall(r"-?\d*\.?\d+(?:e-?\d+)?", s or "")]
    if "viewBox" not in root.attrib:
        w, h = nums(root.get("width")), nums(root.get("height"))
        if not (w and h and w[0] > 0 and h[0] > 0):
            raise ValueError("no viewBox and no width/height")
        root.set("viewBox", f"0 0 {w[0]:g} {h[0]:g}")
    vb = nums(root.get("viewBox"))
    if len(vb) != 4 or vb[2] <= 0 or vb[3] <= 0:
        raise ValueError("bad viewBox")

    # A full-viewBox background would paint as a solid block when drawn as a one-colour mask.
    def covers(el):
        t = local(el.tag)
        if t == "rect":
            x, y = nums(el.get("x") or "0") or [0], nums(el.get("y") or "0") or [0]
            w, h = nums(el.get("width")), nums(el.get("height"))
            if el.get("width", "").endswith("%"):
                return True
            return bool(w and h) and x[0] <= vb[0] + 0.5 and y[0] <= vb[1] + 0.5 and w[0] >= vb[2] - 1 and h[0] >= vb[3] - 1
        if t == "path":
            d = el.get("d", "")
            # Only a plain axis-aligned box (M/H/V/L/Z, absolute or relative) can be a background.
            if re.search(r"[cCsSqQtTaA]", d) or len(re.findall(r"[MmZz]", d)) > 2:
                return False
            x = y = 0.0; xs = []; ys = []
            for cmd, args in re.findall(r"([MmLlHhVvZz])([^A-Za-z]*)", d):
                a = nums(args)
                if cmd in "Mm" or cmd in "Ll":
                    for i in range(0, len(a) - 1, 2):
                        x, y = (a[i], a[i+1]) if cmd.isupper() else (x + a[i], y + a[i+1])
                        xs.append(x); ys.append(y)
                elif cmd in "Hh":
                    for v in a: x = v if cmd == "H" else x + v; xs.append(x); ys.append(y)
                elif cmd in "Vv":
                    for v in a: y = v if cmd == "V" else y + v; xs.append(x); ys.append(y)
            if len(xs) >= 3 and len(set(round(v, 1) for v in xs)) <= 2 and len(set(round(v, 1) for v in ys)) <= 2:
                return min(xs) <= vb[0] + 0.5 and min(ys) <= vb[1] + 0.5 and max(xs) >= vb[0] + vb[2] - 1 and max(ys) >= vb[1] + vb[3] - 1
        return False
    def strip_bg(el):
        for child in list(el):
            if covers(child):
                el.remove(child)
            else:
                strip_bg(child)
    strip_bg(root)

    shapes = {"path", "circle", "ellipse", "rect", "polygon", "polyline", "line", "text"}
    if not any(local(e.tag) in shapes for e in root.iter()):
        raise ValueError("no drawing content")
    return ET.tostring(root, encoding="unicode").encode()


def drop_tile(path):
    """Remove the first drawn shape (the tile) of `path`, once (marked with `data-no-tile`)."""
    root = ET.fromstring(path.read_bytes())
    if root.get("data-no-tile"):
        path.write_bytes(ET.tostring(root, encoding="unicode").encode())
        return
    shapes = {"path", "circle", "ellipse", "rect", "polygon", "polyline"}
    parents = {child: parent for parent in root.iter() for child in parent}
    for el in root.iter():
        if local(el.tag) in shapes and local(parents[el].tag) not in {"defs", "clippath", "mask"}:
            parents[el].remove(el)
            root.set("data-no-tile", "1")
            path.write_bytes(ET.tostring(root, encoding="unicode").encode())
            return


def apply_tiles():
    for stem in sorted(TILE_STEMS):
        f = OUT / f"{stem}.svg"
        if f.exists():
            drop_tile(f)


def fetch(name):
    req = urllib.request.Request(BASE + name + ".svg", headers={"User-Agent": "malachite-logos/1"})
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            ctype = r.headers.get("Content-Type", "")
            body = r.read(MAX_BYTES + 1)
            return body if r.status == 200 and "svg" in ctype else None
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return None
        print(f"  http {e.code} for {name}", file=sys.stderr)
        return None
    except Exception as e:
        print(f"  error for {name}: {e}", file=sys.stderr)
        return None


def providers():
    out = []
    for f in ("base", "extra"):
        for p in json.loads((DATA / f"{f}.json").read_text()):
            if p["slug"] in ("brave-search", "firecrawl"):
                continue
            out.append((p["slug"], p["name"], p.get("aliases") or []))
    return out


def write_rs(index):
    stems = sorted(set(index.values()))
    lines = [
        "//! Vendored provider logos (docs/specs/providers.md section 13). **Generated by `script/fetch-provider-logos.py`;",
        "//! do not edit by hand.**",
        "//!",
        "//! `LOGOS` lists `(file stem, svg bytes)` of `assets/providers/<stem>.svg`; `logo_path` maps a provider's mark key",
        "//! (the catalog slug) to the asset path the `Assets` source serves (`providers/<stem>.svg`). The SVGs come from",
        "//! `https://artificialanalysis.ai/img/logos/<name>.svg`, are sanitized (no scripts, no external references, size",
        "//! capped) and embedded: the app never downloads logos at run time.",
        "",
        "/// `(file stem, bytes)` of every vendored logo, sorted by stem.",
        "pub const LOGOS: &[(&str, &[u8])] = &[",
    ]
    for s in stems:
        lines.append(f'    ("{s}", include_bytes!("../assets/providers/{s}.svg")),')
    lines += ["];", "", "/// Mark key (catalog slug) to file stem, sorted by key.", "const KEYS: &[(&str, &str)] = &["]
    for k in sorted(index):
        lines.append(f'    ("{k}", "{index[k]}"),')
    lines += [
        "];", "",
        "/// The asset path of the logo for a mark key (`z-ai` -> `providers/zai.svg`), if one was vendored.",
        "pub fn logo_path(mark_key: &str) -> Option<&'static str> {",
        "    let i = KEYS.binary_search_by(|(k, _)| (*k).cmp(mark_key)).ok()?;",
        "    let stem = KEYS.get(i)?.1;",
        "    LOGOS.iter().find(|(s, _)| *s == stem).and_then(|(s, _)| path_of(s))",
        "}", "",
        "fn path_of(stem: &str) -> Option<&'static str> {",
        "    match stem {",
    ]
    for s in stems:
        lines.append(f'        "{s}" => Some("providers/{s}.svg"),')
    lines += [
        "        _ => None,", "    }", "}", "",
        "#[cfg(test)]", "mod tests {", "    use super::*;", "",
        "    #[test]", "    fn every_logo_is_an_svg_and_known_keys_resolve() {",
        "        for (stem, bytes) in LOGOS {",
        '            let text = std::str::from_utf8(bytes).unwrap_or_else(|_| panic!("{stem} is not utf-8"));',
        '            assert!(text.trim_start().starts_with("<svg"), "{stem} has no svg root");',
        "        }",
        "        for (key, stem) in KEYS {",
        "            let path = logo_path(key).unwrap_or_else(|| panic!(\"{key} does not resolve\"));",
        '            assert_eq!(path, format!("providers/{stem}.svg"));',
        "            assert!(LOGOS.iter().any(|(s, _)| *s == *stem));",
        "        }",
        '        assert!(logo_path("z-ai").is_some());',
        '        assert!(logo_path("xai").is_none() && logo_path("").is_none());',
        "    }", "}", "",
    ]
    RS.write_text("\n".join(lines))


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    index, misses, nologo = {}, set(), []
    stem_of = {}
    if "--offline" in sys.argv:
        index = {k: v for k, v in json.loads((OUT / "index.json").read_text()).items() if k not in WORDMARKS}
        (OUT / "index.json").write_text(json.dumps(dict(sorted(index.items())), indent=1) + "\n")
        for f in OUT.glob("*.svg"):
            if f.stem not in set(index.values()):
                f.unlink()
        apply_tiles()
        write_rs(index)
        return
    for slug, name, aliases in providers():
        if slug in SKIP or slug in WORDMARKS:
            continue
        names = candidates(slug, name)
        for a in aliases:
            if isinstance(a, str):
                names += [c for c in candidates(a, a) if c not in names]
        hit = None
        for c in names:
            if c in stem_of:
                hit = c
                break
            if c in misses:
                continue
            time.sleep(0.4)
            body = fetch(c)
            if body is None:
                misses.add(c)
                continue
            try:
                (OUT / f"{c}.svg").write_bytes(sanitize(body))
            except (ValueError, ET.ParseError, UnicodeDecodeError) as e:
                print(f"  rejected {c}: {e}", file=sys.stderr)
                misses.add(c)
                continue
            stem_of[c] = True
            hit = c
            break
        if hit:
            index[slug] = hit
            print(f"{slug} -> {hit}")
        else:
            nologo.append(slug)
    # Drop stale files not referenced any more.
    for f in OUT.glob("*.svg"):
        if f.stem not in set(index.values()):
            f.unlink()
    (OUT / "index.json").write_text(json.dumps(dict(sorted(index.items())), indent=1) + "\n")
    apply_tiles()
    write_rs(index)
    print(f"{len(index)} hits / {len(index) + len(nologo)} providers; no logo: {', '.join(nologo)}")


if __name__ == "__main__":
    main()
