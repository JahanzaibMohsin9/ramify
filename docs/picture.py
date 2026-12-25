"""Draws docs/picture.svg from the journal of a real run: python docs/picture.py"""
import json
from pathlib import Path

here = Path(__file__).parent
events = [json.loads(line) for line in open(here / "../results/virtax/first.jsonl", encoding="utf8")]
of = lambda kind: [e for e in events if e["event"] == kind]
root = of("started")[0]["root"]
branches = {e["branch"]: e for e in of("branch")}
points = {}                                     # branch -> its group points, in order
for e in of("point"):
    points.setdefault(e["branch"], []).append(e["id"])
walked = of("walked")
broken = [b for b, e in branches.items() if e["outcome"] == "broken"]
path = of("finding")[0]["path"]
assert [w["id"] for w in walked] == path and all(w["unsure"] == 0 for w in walked)

BACK, INK, SOFT, LINE, BAD, GOOD = "#0d1117", "#e6edf3", "#9da7b3", "#4a535e", "#ff6b6b", "#3fb950"
out = []
def text(x, y, words, size=17, fill=INK, weight=400, anchor="start"):
    words = words.replace("&", "&amp;").replace("<", "&lt;")
    out.append(f'<text x="{x:g}" y="{y:g}" font-size="{size}" fill="{fill}" font-weight="{weight}" text-anchor="{anchor}">{words}</text>')
def line(d, fill, width=2):
    out.append(f'<path d="{d}" fill="none" stroke="{fill}" stroke-width="{width}"/>')
def dot(x, y, r, fill):
    out.append(f'<circle cx="{x:g}" cy="{y:g}" r="{r}" fill="{fill}"/>')

text(40, 52, "Virtax's own control nodes, forked while they run", 28, weight=600)
text(40, 82, f"{len(branches)} futures of one running cluster, each broken differently. {len(broken)} of them leave a node behind.", 18, SOFT)

# On the left: the tree of futures
at, row = {root: (62, 128)}, 0
later = []
def grow(point):
    global row
    for b in sorted(b for b, e in branches.items() if e["from"] == point):
        row += 1
        x, y = at[point]
        y1, bad = 128 + row * 23, b in broken
        ends = [x + 52 * (i + 1) for i in range(len(points[b]))]
        for i, p in enumerate(points[b]):
            at[p] = (ends[i], y1)
        fill = BAD if bad else LINE
        (later if bad else out).append(f'<path d="M{x:g} {y:g}V{y1 - 7}q0 7 7 7H{ends[-1]:g}" fill="none" stroke="{fill}" stroke-width="{3 if bad else 2}"/>')
        for i in ends:
            (later if bad else out).append(f'<circle cx="{i:g}" cy="{y1}" r="{5 if bad else 3.5}" fill="{fill}"/>')
        later.append(f'<text x="{ends[-1] + 14:g}" y="{y1 + 6}" font-size="17" font-weight="600" fill="{BAD if bad else GOOD}">{"✗ future " + str(b) if bad else "✓"}</text>')
        for p in points[b]:
            grow(p)
grow(root)
out += later
dot(*at[root], 8, INK)
text(80, 134, "the running cluster", 16, SOFT)

# On the right: the walk back
left, step, base, high = 700, 128, 408, 200
line("M600 118V500", "#262d36", 1)
text(640, 134, f"When was future {of('finding')[0]['branch']} doomed?", 22, weight=600)
text(640, 160, "Each moment on its way, forked 12 times and left alone:", 16, SOFT)
for share in (0, 50, 100):
    y = base - high * share / 100
    line(f"M{left - 12} {y:g}H{left + 3 * step + 62}", "#262d36", 1)
    text(left - 20, y + 5, f"{share}%", 14, SOFT, anchor="end")
faults = ["power cut", "nothing", "partition"]
for i, w in enumerate(walked):
    x, h = left + i * step, high * w["broken"] / w["tries"]
    if h:
        out.append(f'<path d="M{x} {base}V{base - h + 4:g}q0 -4 4 -4H{x + 46}q4 0 4 4V{base}Z" fill="{BAD}"/>')
    else:
        out.append(f'<rect x="{x}" y="{base - 3}" width="50" height="3" fill="{GOOD}"/>')
    text(x + 25, base - h - 10, f'{w["broken"]} of {w["tries"]}', 17, weight=600, anchor="middle")
    if i:
        first = i == 1
        text(x - (step - 50) / 2, base + 30, faults[i - 1], 16, BAD if first else SOFT, 600 if first else 400, "middle")
text(640, base + 72, "The power cut did it, not the partition that came after.", 19, weight=600)
text(40, 528, "Nobody had reported it. The Virtax team confirmed it, and fixed it in 0.1.19.", 18, GOOD, 600)
text(1160, 528, "a real run: results/virtax/first.jsonl", 14, SOFT, anchor="end")

alt = "15 futures of a running cluster, two of them broken, and the walk back: 0 of 12 forks broke before the power cut, 12 of 12 after it"
(here / "picture.svg").write_text(
    f'<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="556" viewBox="0 0 1200 556" role="img" aria-label="{alt}" '
    'font-family="-apple-system, Segoe UI, Noto Sans, Helvetica, Arial, sans-serif">\n'
    f'<rect width="1200" height="556" rx="14" fill="{BACK}"/>\n' + "\n".join(out) + "\n</svg>\n", encoding="utf8", newline="\n")
