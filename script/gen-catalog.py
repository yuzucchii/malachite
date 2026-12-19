#!/usr/bin/env python3
"""Regenerate Malachite's provider and model snapshots from OpenRouter's public catalog.

Both endpoints are public and need no key; the requests are anonymous (a User-Agent and nothing else):

  GET https://openrouter.ai/api/v1/providers  -> crates/mlc-protocol/data/providers/base.json
  GET https://openrouter.ai/api/v1/models     -> crates/mlc-providers/data/openrouter-models.json

The snapshots are what a build ships and what the daemon falls back to offline. At run time the daemon refreshes
the models file itself (docs/specs/providers.md section 4); this script is only for maintainers.

    python3 script/gen-catalog.py            # fetch and write
    python3 script/gen-catalog.py --check    # fetch, compare, exit 1 when the snapshots are stale
"""
import json
import sys
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BASE = ROOT / "crates/mlc-protocol/data/providers/base.json"
MODELS = ROOT / "crates/mlc-providers/data/openrouter-models.json"
UA = "malachite-catalog/1"


def get(url):
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept": "application/json"})
    with urllib.request.urlopen(req, timeout=60) as r:
        return json.load(r)["data"]


def per_million(v):
    try:
        return round(float(v) * 1_000_000, 6)
    except (TypeError, ValueError):
        return None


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
        out[k] = f if f == f and f not in (float("inf"), float("-inf")) and f >= 0 else -1.0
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
    out = []
    for m in data:
        sp = set(m.get("supported_parameters") or [])
        arch = m.get("architecture") or {}
        top = m.get("top_provider") or {}
        pr = m.get("pricing") or {}
        r = m.get("reasoning") or {}
        row = {
            "id": m["id"],
            "name": m.get("name") or m["id"],
            "vendor": m["id"].split("/")[0].lstrip("~"),
            "context": m.get("context_length") or top.get("context_length") or 0,
            "max_out": top.get("max_completion_tokens"),
            "in": arch.get("input_modalities") or ["text"],
            "out": arch.get("output_modalities") or ["text"],
            "tools": "tools" in sp,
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
        }
        extra = extra_prices(pr)
        if extra:
            row["price"]["extra"] = extra
        out.append(row)
    out.sort(key=lambda r: r["id"])
    return out


def main():
    check = "--check" in sys.argv
    providers = provider_rows(get("https://openrouter.ai/api/v1/providers"))
    models = model_rows(get("https://openrouter.ai/api/v1/models"))
    base_text = json.dumps(providers, indent=1, ensure_ascii=False) + "\n"
    models_doc = {"snapshot_ms": int(time.time() * 1000), "source": "https://openrouter.ai/api/v1/models", "models": models}
    models_text = json.dumps(models_doc, separators=(",", ":"), ensure_ascii=False) + "\n"
    if check:
        same = BASE.exists() and BASE.read_text() == base_text
        old = json.loads(MODELS.read_text())["models"] if MODELS.exists() else None
        same = same and old == models
        print("snapshots are up to date" if same else "snapshots are STALE")
        sys.exit(0 if same else 1)
    BASE.parent.mkdir(parents=True, exist_ok=True)
    MODELS.parent.mkdir(parents=True, exist_ok=True)
    BASE.write_text(base_text)
    MODELS.write_text(models_text)
    print(f"{len(providers)} providers -> {BASE.relative_to(ROOT)}")
    print(f"{len(models)} models    -> {MODELS.relative_to(ROOT)} ({len(models_text) // 1024} KiB)")


if __name__ == "__main__":
    main()
