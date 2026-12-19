#!/usr/bin/env python3
"""Regenerate Malachite's provider and model snapshots from OpenRouter's public catalog.

Both endpoints are public and need no key; the requests are anonymous (a User-Agent and nothing else):

  GET https://openrouter.ai/api/v1/providers  -> crates/mlc-protocol/data/providers/base.json
  GET https://openrouter.ai/api/v1/models     -> crates/mlc-providers/data/openrouter-models.json

The snapshots are what a build ships and what the daemon falls back to offline. At run time the daemon refreshes
the models file itself (docs/specs/providers.md section 4); this script is only for maintainers. The model rows are
made exactly the way crates/mlc-providers/src/catalog.rs makes them (a test there compares the two on a fixture).

    python3 script/gen-catalog.py                 # fetch and write both snapshots
    python3 script/gen-catalog.py --models-only   # fetch and write only the models snapshot
    python3 script/gen-catalog.py --check         # fetch, compare, exit 1 when the snapshots are stale
    python3 script/gen-catalog.py --convert FILE  # print the rows of a saved /api/v1/models answer (no network)
"""
import json
import math
import sys
import time
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BASE = ROOT / "crates/mlc-protocol/data/providers/base.json"
MODELS = ROOT / "crates/mlc-providers/data/openrouter-models.json"
UA = "malachite-catalog/1"
MODELS_URL = "https://openrouter.ai/api/v1/models"
PROVIDERS_URL = "https://openrouter.ai/api/v1/providers"

# The entries of supported_parameters a row keeps, in this order (catalog.rs KEPT_PARAMS).
KEPT_PARAMS = ["tools", "tool_choice", "parallel_tool_calls", "structured_outputs", "response_format",
               "web_search_options", "reasoning", "strict_tool_schemas"]
# A list needing more pages than this is not the catalog; fewer rows than MIN_MODELS is an error page.
MAX_PAGES = 20
MIN_MODELS = 50


def get_json(url):
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept": "application/json"})
    with urllib.request.urlopen(req, timeout=60) as r:
        return json.load(r)


def get_all(url):
    """Every row of a list. After the first page come the pages links.next names (same site and path only), or,
    without a link, ?offset=<rows so far> while total_count says more rows exist. A list that ends before
    total_count is an error, never a shorter snapshot."""
    first = urllib.parse.urlsplit(url)
    rows, fetched = [], set()
    for _ in range(MAX_PAGES):
        fetched.add(url)
        doc = get_json(url)
        data = doc.get("data") if isinstance(doc, dict) else None
        if not isinstance(data, list):
            sys.exit(f"{url}: the answer has no list")
        rows.extend(data)
        total = doc.get("total_count")
        total = total if isinstance(total, int) and not isinstance(total, bool) and total >= 0 else None
        links = doc.get("links")
        link = links.get("next") if isinstance(links, dict) else None
        if link is not None and (not isinstance(link, str) or len(link) > 2048):
            sys.exit(f"{url}: the next-page link is not usable")
        if data and link and link.strip():
            url = urllib.parse.urljoin(url, link.strip())
            u = urllib.parse.urlsplit(url)
            if (u.scheme, u.netloc, u.path.rstrip("/")) != (first.scheme, first.netloc, first.path):
                sys.exit(f"the next-page link leaves the list: {url}")
        elif data and total is not None and len(rows) < total:
            url = urllib.parse.urlunsplit(first._replace(query=urllib.parse.urlencode({"offset": len(rows)})))
        else:
            if total is not None and len(rows) < total:
                sys.exit(f"the list ended after {len(rows)} of {total} rows")
            return rows
        if url in fetched:
            sys.exit("the list's pages go round in a circle")
    sys.exit("the list has more pages than expected")


def per_million(v):
    """Per-token decimal string to per million tokens. Unknown, malformed and negative values (-1 marks a router
    with no fixed price) are None."""
    try:
        f = float(v)
    except (TypeError, ValueError):
        return None
    if not math.isfinite(f) or f < 0:
        return None
    return round(f * 1_000_000, 6)


def extra_prices(pr):
    """Every price key besides the three per-million ones, per unit; -1 when not a finite non-negative number."""
    kept = {"prompt", "completion", "input_cache_read"}
    out = {}
    for k, v in sorted(pr.items()):
        if k in kept or v is None:
            continue
        try:
            f = float(v)
        except (TypeError, ValueError):
            f = -1.0
        out[k] = f if math.isfinite(f) and f >= 0 else -1.0
    return out


def provider_rows(data):
    rows = []
    for p in sorted(data, key=lambda p: p["slug"]):
        if p["slug"] == "fake-provider" or p["name"] == "FakeProvider":
            continue
        rows.append({
            "slug": p["slug"],
            "name": p["name"],
            "headquarters": p.get("headquarters"),
            "datacenters": p.get("datacenters") or [],
            "privacy_policy_url": p.get("privacy_policy_url"),
            "terms_of_service_url": p.get("terms_of_service_url"),
            "status_page_url": p.get("status_page_url"),
        })
    return rows


def model_rows(data):
    out, seen = [], set()
    for m in data:
        if not isinstance(m, dict) or not isinstance(m.get("id"), str) or m["id"] in seen:
            continue
        seen.add(m["id"])
        sp = set(p for p in (m.get("supported_parameters") or []) if isinstance(p, str))
        arch = m.get("architecture") or {}
        top = m.get("top_provider") or {}
        pr = m.get("pricing") or {}
        r = m.get("reasoning") if isinstance(m.get("reasoning"), dict) else {}
        row = {
            "id": m["id"],
            "name": m.get("name") or m["id"],
            "vendor": m["id"].split("/")[0].lstrip("~"),
            "context": m.get("context_length") or top.get("context_length") or 0,
            "max_out": top.get("max_completion_tokens") or None,
            "in": arch.get("input_modalities") or ["text"],
            "out": arch.get("output_modalities") or ["text"],
            "tools": "tools" in sp,
        }
        params = [p for p in KEPT_PARAMS if p in sp]
        if params:
            row["params"] = params
        row.update({
            "reasoning": {
                "supported": "reasoning" in sp or bool(r),
                "mandatory": bool(r.get("mandatory", False)),
                "default_enabled": r.get("default_enabled"),
                "efforts": [e for e in (r.get("supported_efforts") or [])],
                "default_effort": r.get("default_effort"),
                "max_tokens": bool(r.get("supports_max_tokens", False)),
            },
            "price": {
                "input": per_million(pr.get("prompt")),
                "output": per_million(pr.get("completion")),
                "cache_read": per_million(pr.get("input_cache_read")),
            },
            "open": bool(m.get("is_open_weight")),
            "created": m.get("created"),
            "expires": m.get("expiration_date"),
        })
        extra = extra_prices(pr)
        if extra:
            row["price"]["extra"] = extra
        out.append(row)
    out.sort(key=lambda r: r["id"])
    return out


def main():
    args = sys.argv[1:]
    if "--convert" in args:
        i = args.index("--convert")
        if i + 1 >= len(args):
            sys.exit("--convert needs the file of a saved /api/v1/models answer")
        doc = json.loads(Path(args[i + 1]).read_text())
        json.dump({"models": model_rows(doc.get("data") or [])}, sys.stdout, ensure_ascii=False)
        print()
        return
    check = "--check" in args
    models_only = "--models-only" in args
    models = model_rows(get_all(MODELS_URL))
    if len(models) < MIN_MODELS:
        sys.exit(f"only {len(models)} models: not the catalog, nothing written")
    models_doc = {"snapshot_ms": int(time.time() * 1000), "source": MODELS_URL, "models": models}
    models_text = json.dumps(models_doc, separators=(",", ":"), ensure_ascii=False) + "\n"
    base_text = None
    if not models_only:
        providers = provider_rows(get_json(PROVIDERS_URL)["data"])
        base_text = json.dumps(providers, indent=1, ensure_ascii=False) + "\n"
    if check:
        same = base_text is None or (BASE.exists() and BASE.read_text() == base_text)
        old = json.loads(MODELS.read_text())["models"] if MODELS.exists() else None
        same = same and old == models
        print("snapshots are up to date" if same else "snapshots are STALE")
        sys.exit(0 if same else 1)
    if base_text is not None:
        BASE.parent.mkdir(parents=True, exist_ok=True)
        BASE.write_text(base_text)
        print(f"{len(providers)} providers -> {BASE.relative_to(ROOT)}")
    MODELS.parent.mkdir(parents=True, exist_ok=True)
    MODELS.write_text(models_text)
    print(f"{len(models)} models    -> {MODELS.relative_to(ROOT)} ({len(models_text) // 1024} KiB)")


if __name__ == "__main__":
    main()
