#!/usr/bin/env python3
"""Fail CI when the Vite proxy misses a root registered by the admin router."""
import re
from pathlib import Path

root = Path(__file__).resolve().parent.parent
admin = (root / "src/admin.rs").read_text()
vite = (root / "web/vite.config.ts").read_text()
router = admin.split("fn router(", 1)[1].split("async fn readyz", 1)[0]
if re.search(r"\.nest(?:_service)?\s*\(", router):
    raise SystemExit("admin router uses nesting: update the proxy contract checker")
calls = re.findall(r"\.route\s*\(\s*([^,\n]+)", router)
if not calls or any(not re.fullmatch(r'"/[^\"]*"', arg.strip()) for arg in calls):
    raise SystemExit("admin routes must use literal paths; update the proxy contract checker")
literals = [arg.strip()[1:-1] for arg in calls]
if any(path.startswith("/{") for path in literals):
    raise SystemExit("admin router uses a dynamic root: update the proxy contract checker")
routes = {path[1:].split("/", 1)[0] for path in literals} - {"", "ui"}
match = re.search(r"const API_PATHS = \[(.*?)\];", vite, re.S)
if not match or not routes:
    raise SystemExit("could not find admin routes or Vite API_PATHS")
paths = set(re.findall(r'"([a-z][a-z0-9_-]*)"', re.sub(r"//[^\n]*", "", match.group(1))))
missing = routes - paths
if missing:
    raise SystemExit("Vite proxy is missing admin roots: " + ", ".join(sorted(missing)))
pattern = re.compile(r"^(?:/(?:" + "|".join(map(re.escape, paths)) + r"))(?:/|\?|$)")
for path in ("/ui", "/ui/", "/ui/assets/app.js", "/status-extra"):
    if pattern.search(path):
        raise SystemExit(f"Vite proxy must not capture {path}")
if '"http://127.0.0.1:18080"' not in vite or "ORBWEB_ADMIN" not in vite:
    raise SystemExit("Vite default target or ORBWEB_ADMIN override is missing")
print("Admin roots are covered by the Vite development proxy")
