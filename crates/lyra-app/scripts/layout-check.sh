#!/usr/bin/env bash
# Machine-checkable responsive layout audit across window sizes, scales, and scenes.
# Runs Lyra headless with `--chrome --settle --tree` and fails on chrome overlaps,
# overflow, interactive collisions, crushed/unwrapped text, insufficient scroll clearance,
# or sidebar/inspector collisions.
#
# Usage: crates/lyra-app/scripts/layout-check.sh [--quick]
set -euo pipefail

BIN="${LYRA_BIN:-${CARGO_TARGET_DIR:-target}/debug/lyra}"
if [ ! -x "$BIN" ]; then
  echo "layout-check: binary not found or not executable: $BIN" >&2
  exit 2
fi

QUICK="${1:-}"

exec python3 - "$BIN" "$QUICK" <<'PYEOF'
import concurrent.futures
import json
import os
import subprocess
import sys
import tempfile

BIN = sys.argv[1]
QUICK = sys.argv[2] == "--quick"

ALL_SCENES = [
    "home",
    "home-playing",
    "radio",
    "radio-playing",
    "radio-live",
    "search",
    "search-results",
    "album",
    "playlist",
    "playlist-long",
    "artist",
    "library-recent",
    "library-albums",
    "library-songs",
    "library-playlists",
    "settings",
    "settings-code",
    "now-playing",
    "now-playing-queue",
    "queue-drawer",
    "lyrics-drawer",
    "sidebar-collapsed",
    "sidebar-overlay",
    "caption-kde",
    "caption-kde-queue",
    "caption-gnome-lyrics",
]

SIZES = (
    [(560, 520), (640, 600), (640, 900), (760, 1000), (960, 1040), (1440, 900)]
    if QUICK
    else [
        (560, 520),
        (640, 600),
        (640, 900),
        (760, 1000),
        (763, 929),
        (900, 700),
        (960, 1040),
        (980, 640),
        (1024, 768),
        (1280, 720),
        (1280, 800),
        (1280, 1400),
        (1440, 900),
        (1920, 1040),
        (2560, 1400),
    ]
)

SCALE_SCENES = [
    "home-playing",
    "album",
    "playlist-long",
    "artist",
    "settings-code",
    "now-playing",
    "queue-drawer",
    "sidebar-collapsed",
    "sidebar-overlay",
]
SCALE_SIZES = [(640, 900), (960, 1040), (1440, 900)]
EXTRA_SCALES = ["1.25", "1.5", "2.0"]


def available_scenes():
    out = subprocess.check_output([BIN, "--list-scenes"], text=True)
    return {line.split()[0] for line in out.splitlines() if line.strip()}


def intersects(a, b, eps=0.5):
    return (
        a[0] + eps < b[0] + b[2]
        and b[0] + eps < a[0] + a[2]
        and a[1] + eps < b[1] + b[3]
        and b[1] + eps < a[1] + a[3]
    )


def is_ancestor(p1, p2):
    return p2.startswith(p1 + "/") or p1.startswith(p2 + "/")


def check_one(job):
    scene, w, h, scale = job
    issues = []
    with tempfile.NamedTemporaryFile(suffix=".json", delete=False) as tf:
        tree_path = tf.name
    try:
        cmd = [
            BIN,
            "--scene",
            scene,
            "--size",
            f"{w}x{h}",
            "--scale",
            scale,
            "--settle",
            "--chrome",
            "--tree",
            tree_path,
        ]
        proc = subprocess.run(cmd, capture_output=True, text=True)
        if proc.returncode != 0:
            issues.append(f"exit {proc.returncode}: {proc.stderr.strip()[:160]}")
            return job, issues

        combined = proc.stderr + "\n" + proc.stdout
        for line in combined.splitlines():
            if "overlaps the traffic lights" in line:
                issues.append(f"chrome-overlap: {line.strip()}")

        with open(tree_path) as f:
            d = json.load(f)
    finally:
        try:
            os.unlink(tree_path)
        except OSError:
            pass

    elems = d.get("elements", [])
    by_path = {e["path"]: e for e in elems if "path" in e}

    for warn in d.get("warnings", []):
        if "fs-backdrop" in warn:
            continue
        issues.append(f"rune-warning: {warn}")

    sidebar = by_path.get("root/sidebar")
    sidebar_hidden = (
        sidebar is None
        or sidebar.get("opacity", 1.0) < 0.05
        or sidebar["rect"][0] + sidebar["rect"][2] <= 0.5
    )
    scrim = by_path.get("root/sidebar-scrim")
    sidebar_is_overlay = scrim is not None and not scrim.get("inert")

    def is_hidden(e):
        if e.get("inert") or e.get("layerOpacity", 1.0) < 0.05 or e.get("opacity", 1.0) < 0.05:
            return True
        p = e.get("path", "")
        if sidebar_hidden and (p == "root/sidebar" or p.startswith("root/sidebar/")):
            return True
        return False

    def inside_scroll_x(path):
        return "/strip-scroll/" in path or "/strip/" in path

    def inside_scroll_y(path):
        return any(
            k in path
            for k in (
                "/scroll/",
                "/sidebar-scroll/",
                "/drawer-scroll/",
                "/fs-queue/",
                "/fs-lyrics/",
            )
        )

    for e in elems:
        if is_hidden(e):
            continue
        r = e.get("rect", [0.0, 0.0, 0.0, 0.0])
        p = e.get("path", "")
        if r[2] <= 0.0 or r[3] <= 0.0:
            continue
        txt = e.get("text")

        # 1. Elements outside window horizontally (except horizontal shelves & fs-backdrop)
        if not inside_scroll_x(p) and "fs-backdrop" not in p:
            if r[0] < -1.0 or r[0] + r[2] > w + 1.0:
                issues.append(
                    f"horiz-overflow: {p} rect={[round(x, 1) for x in r]} text={txt!r}"
                )

        # 2. Non-scrollable elements outside window vertically
        if not inside_scroll_y(p) and "fs-backdrop" not in p:
            if r[1] < -1.0 or r[1] + r[3] > h + 1.0:
                issues.append(
                    f"vert-overflow: {p} rect={[round(x, 1) for x in r]} text={txt!r}"
                )

        # 3. Text cut/overflow or crushed to almost nothing
        if txt and len(txt.strip()) >= 2:
            ts = e.get("textSize")
            sc = e.get("scale", 1.0) or 1.0
            eff_box_w = r[2] / sc if sc > 0 else r[2]
            if e.get("textCut") and not e.get("truncate"):
                issues.append(
                    f"text-cut: {p} box_w={r[2]:.1f} textSize={ts} text={txt!r}"
                )
            if (
                ts
                and ts[0] > eff_box_w + 2.5
                and not e.get("truncate")
                and not inside_scroll_x(p)
            ):
                issues.append(
                    f"text-overflow: {p} box_w={eff_box_w:.1f} text_w={ts[0]:.1f} text={txt!r}"
                )
            if (
                ts
                and ts[0] > eff_box_w + 2.0
                and r[2] < 36.0
                and len(txt.strip()) >= 5
                and not inside_scroll_x(p)
            ):
                issues.append(
                    f"text-crushed: {p} w={r[2]:.1f} text_w={ts[0]:.1f} text={txt!r}"
                )

    # 4. Player capsule internal overlap check
    player_elems = [
        e for e in elems if not is_hidden(e) and e.get("path", "").startswith("root/player/")
    ]
    for k1, k2 in [("bar-now", "bar-centre"), ("bar-centre", "bar-right"), ("bar-now", "bar-right")]:
        e1 = by_path.get(f"root/player/{k1}")
        e2 = by_path.get(f"root/player/{k2}")
        if e1 and e2 and intersects(e1["rect"], e2["rect"]):
            issues.append(f"player-overlap: {k1} {e1['rect']} vs {k2} {e2['rect']}")
    p_leaves = [
        e
        for e in player_elems
        if (e.get("role") in ("button", "slider", "status") or e.get("text"))
        and e["rect"][2] > 0
        and e["rect"][3] > 0
    ]
    for i in range(len(p_leaves)):
        for j in range(i + 1, len(p_leaves)):
            a, b = p_leaves[i], p_leaves[j]
            if is_ancestor(a["path"], b["path"]):
                continue
            if intersects(a["rect"], b["rect"]):
                issues.append(
                    f"player-child-overlap: {a['path']} {a['rect']} vs {b['path']} {b['rect']}"
                )

    # 5. Content interactive/text overlap check (within visible viewport, respecting clipped scroll containers)
    def scroll_scope(path):
        for marker in ("/fs-queue/", "/fs-lyrics/", "/drawer-scroll/", "/sidebar-scroll/", "/scroll/"):
            idx = path.find(marker)
            if idx != -1:
                return path[: idx + len(marker)]
        return ""

    content_leaves = [
        e
        for e in elems
        if not is_hidden(e)
        and not e.get("path", "").startswith("root/sidebar")
        and not e.get("path", "").startswith("root/player")
        and not e.get("path", "").startswith("root/inspector")
        and not e.get("path", "").startswith("root/top-controls")
        and "fs-backdrop" not in e.get("path", "")
        and "/lyric-col/" not in e.get("path", "")
        and (
            e.get("text")
            or e.get("role") in ("button", "switch", "slider", "radio", "segment", "textbox")
        )
        and e["rect"][2] > 0
        and e["rect"][3] > 0
        and not inside_scroll_x(e["path"])
        and e["rect"][1] < h
        and e["rect"][1] + e["rect"][3] > 0
    ]
    for i in range(len(content_leaves)):
        a = content_leaves[i]
        sa = scroll_scope(a["path"])
        for j in range(i + 1, len(content_leaves)):
            b = content_leaves[j]
            if is_ancestor(a["path"], b["path"]):
                continue
            sb = scroll_scope(b["path"])
            # Skip elements clipped inside a scroll container vs elements outside it;
            # container-level overlap is checked separately below.
            if sa != sb:
                continue
            if intersects(a["rect"], b["rect"], eps=1.0):
                issues.append(
                    f"content-overlap: {a['path']} ({a.get('text')!r}) {[round(x, 1) for x in a['rect']]} "
                    f"vs {b['path']} ({b.get('text')!r}) {[round(x, 1) for x in b['rect']]}"
                )

    # Fullscreen top-level sections must not overlap each other
    fs_sections = [
        e
        for e in elems
        if not is_hidden(e)
        and e.get("key") in ("fs-top", "fs-left", "fs-controls", "fs-lyrics", "fs-queue")
    ]
    for i in range(len(fs_sections)):
        for j in range(i + 1, len(fs_sections)):
            a, b = fs_sections[i], fs_sections[j]
            if is_ancestor(a["path"], b["path"]):
                continue
            if intersects(a["rect"], b["rect"], eps=1.0):
                issues.append(
                    f"fs-overlap: {a['key']} {[round(x, 1) for x in a['rect']]} "
                    f"overlaps {b['key']} {[round(x, 1) for x in b['rect']]}"
                )

    # 6. Scroll area bottom clearance above floating player capsule
    player = by_path.get("root/player")
    scroll_body = next(
        (e for e in elems if e.get("key") == "scroll-body" and not is_hidden(e)), None
    )
    if player and scroll_body:
        sb_path = scroll_body["path"] + "/"
        max_child_bottom = 0.0
        for e in elems:
            if e.get("path", "").startswith(sb_path) and not is_hidden(e):
                b = e["rect"][1] + e["rect"][3]
                if b > max_child_bottom:
                    max_child_bottom = b
        sb_bottom = scroll_body["rect"][1] + scroll_body["rect"][3]
        needed_clear = h - player["rect"][1]
        if sb_bottom > h and (sb_bottom - max_child_bottom) < needed_clear - 1.0:
            issues.append(
                f"bottom-clearance: pad={sb_bottom - max_child_bottom:.1f} < needed={needed_clear:.1f}"
            )

    # 7. Docked sidebar vs content inset + sidebar vs inspector spacing
    inspector = next(
        (e for e in elems if e.get("key", "").startswith("inspector-") and not is_hidden(e)),
        None,
    )
    if not sidebar_hidden and not sidebar_is_overlay and scroll_body:
        sb_right = sidebar["rect"][0] + sidebar["rect"][2]
        sb_path = scroll_body["path"] + "/"
        for e in elems:
            if (
                e.get("path", "").startswith(sb_path)
                and not is_hidden(e)
                and (e.get("text") or e.get("role") == "button")
                and not inside_scroll_x(e["path"])
            ):
                if e["rect"][0] < sb_right - 1.0:
                    issues.append(
                        f"under-sidebar: {e['path']} x={e['rect'][0]:.1f} < sidebar_right={sb_right:.1f}"
                    )
                    break

    if not sidebar_hidden and inspector:
        if intersects(sidebar["rect"], inspector["rect"]):
            issues.append(
                f"sidebar-inspector-overlap: sidebar {sidebar['rect']} vs inspector {inspector['rect']}"
            )
        elif not sidebar_is_overlay:
            gap = inspector["rect"][0] - (sidebar["rect"][0] + sidebar["rect"][2])
            if gap < 220.0:
                issues.append(
                    f"crushed-middle: only {gap:.1f}px between sidebar ({sidebar['rect'][2]:.0f}) "
                    f"and inspector ({inspector['rect'][2]:.0f}) at w={w}"
                )

    # 8. Lyra's own window buttons (KDE) clear of the top bar's and the inspector's controls
    caption = by_path.get("root/breeze-caption")
    if caption and not is_hidden(caption):
        for e in elems:
            p = e.get("path", "")
            if is_hidden(e) or p.startswith("root/breeze-caption"):
                continue
            if not (p.startswith("root/inspector") or p.startswith("root/top-controls")):
                continue
            if not (e.get("text") or e.get("role") == "button"):
                continue
            if intersects(caption["rect"], e["rect"]):
                issues.append(
                    f"caption-overlap: {p} ({e.get('text')!r}) {[round(x, 1) for x in e['rect']]} "
                    f"vs window buttons {[round(x, 1) for x in caption['rect']]}"
                )

    return job, issues


avail = available_scenes()
scenes = [s for s in ALL_SCENES if s in avail]
jobs = [(sc, w, h, "1") for sc in scenes for (w, h) in SIZES]
if not QUICK:
    for sc in SCALE_SCENES:
        if sc in avail:
            for w, h in SCALE_SIZES:
                for scale in EXTRA_SCALES:
                    jobs.append((sc, w, h, scale))

failures = []
with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
    for job, issues in pool.map(check_one, jobs):
        if issues:
            failures.append((job, issues))

if failures:
    print(f"FAIL: {len(failures)} / {len(jobs)} checks failed:")
    for (sc, w, h, scale), issues in failures:
        sc_tag = "" if scale == "1" else f"@{scale}x"
        for msg in issues[:5]:
            print(f"  [{sc} {w}x{h}{sc_tag}] {msg}")
        if len(issues) > 5:
            print(f"  [{sc} {w}x{h}{sc_tag}] ... and {len(issues) - 5} more")
    sys.exit(1)

print(
    f"PASS: {len(jobs)} layout checks passed "
    f"({len(scenes)} scenes, {len(SIZES)} sizes, scales 1"
    + ("" if QUICK else "/1.25/1.5/2.0")
    + ", --chrome enabled)"
)
PYEOF
