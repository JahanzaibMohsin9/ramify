"""Draws docs/cut.svg, how ramify-tap cuts through two servers: python docs/cut.py"""
from pathlib import Path

BACK, CARD, INK, SOFT, LINE = "#0d1117", "#161b22", "#e6edf3", "#9da7b3", "#30363d"
OLD, NEW, KERNEL = "#79c0ff", "#f0b429", "#3fb950"          # before the cut, after it, and our programs
MONO = "ui-monospace,Consolas,monospace"
out = []


def text(x, y, words, size=16, fill=INK, weight=400, anchor="start", mono=False):
    words = words.replace("&", "&amp;").replace("<", "&lt;")
    face = f' font-family="{MONO}"' if mono else ""
    out.append(f'<text x="{x:g}" y="{y:g}" font-size="{size}" fill="{fill}" font-weight="{weight}" text-anchor="{anchor}"{face}>{words}</text>')


def box(x, y, w, h, fill=CARD, stroke=LINE, width=1.5, dash=""):
    out.append(f'<rect x="{x:g}" y="{y:g}" width="{w:g}" height="{h:g}" rx="8" fill="{fill}" stroke="{stroke}" stroke-width="{width}"{f" stroke-dasharray={chr(34)}{dash}{chr(34)}" if dash else ""}/>')


def line(d, stroke, width=2.5, dash="", end=""):
    out.append(f'<path d="{d}" fill="none" stroke="{stroke}" stroke-width="{width}"{f" stroke-dasharray={chr(34)}{dash}{chr(34)}" if dash else ""}{f" marker-end={chr(34)}url(#{end}){chr(34)}" if end else ""}/>')


def step(x, y, number):
    out.append(f'<circle cx="{x}" cy="{y}" r="13" fill="{KERNEL}"/>')
    text(x, y + 5.5, str(number), 15, BACK, 700, "middle")


def packet(x, y, fill, words):
    out.append(f'<rect x="{x}" y="{y}" width="58" height="22" rx="4" fill="{fill}"/>')
    text(x + 29, y + 16, words, 13, BACK, 700, "middle")


text(40, 50, "One consistent cut through machines on two servers, while they run", 27, weight=600)
text(40, 79, "Nothing in the machines, nothing changed in Virtax. Green is ours: eBPF programs in the servers' kernels.", 17, SOFT)

# The servers
for x, name in ((40, "server 1"), (640, "server 2")):
    box(x, 104, 520, 330, "none", LINE, 1.5, "6 5")
    text(x + 18, 130, name, 15, SOFT, 600)
box(64, 146, 230, 74)
text(84, 176, "db", 19, weight=600)
text(84, 201, "captured first, runs on", 15, SOFT)
box(906, 146, 230, 74)
text(926, 176, "standby", 19, weight=600)
text(926, 201, "captured a second later", 15, SOFT)

# The way of a packet
line("M179 220V262", SOFT)
line("M1021 306V228", SOFT, end="soft")
for x, first, second in ((64, "vhost-net", "ioctl VHOST_NET_SET_BACKEND"), (906, "vhost-net, tap", "ptr_ring of each queue")):
    box(x, 264, 230, 60)
    text(x + 16, 288, first, 16, weight=600)
    text(x + 16, 311, second, 12.5, SOFT, mono=True)
line("M179 324V384H300", SOFT, end="soft")
box(306, 354, 230, 60)
text(322, 378, "Virtax's own tunnel", 16, weight=600)
text(322, 401, "Geneve, as it comes", 14, SOFT)
line("M536 384H656", SOFT, end="soft")
box(664, 354, 216, 60)
text(680, 378, "what comes out of it", 16, weight=600)
text(680, 401, "virtax-net-tun", 13, SOFT, mono=True)
line("M880 384H1021V332", SOFT, end="soft")
packet(571, 344, OLD, "before")
packet(571, 402, NEW, "after")
step(64, 264, 1)
step(306, 354, 2)
step(664, 354, 3)
step(906, 264, 4)

# What they do
rows = [
    (1, "db changes sides", "When its monitor takes the queues away to capture it, nothing of it is being sent. The return of that call flips its side."),
    (2, "Each packet carries the side", "in the inner hardware address, which Virtax overwrites at the end. No checksum changes, and no machine ever sees it."),
    (3, "The side is read", "“before”, and standby is captured: under way, so it goes into every copy.  “after”, and it is not: held until it is."),
    (4, "What was really read?", "The rings of the tap are walked in the kernel: a packet that still lies in one was delivered, but the machine never saw it."),
]
for at, (number, head, words) in enumerate(rows):
    y = 474 + at * 38
    step(54, y - 5, number)
    text(80, y, head, 16.5, weight=600)
    text(310, y, words, 15.2, SOFT)

arrow = f'<marker id="soft" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="7" markerHeight="7" orient="auto"><path d="M0 0L8 4L0 8z" fill="{SOFT}"/></marker>'
Path(__file__).with_name("cut.svg").write_text(
    f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1200 620" font-family="Inter,Segoe UI,Helvetica,Arial,sans-serif" role="img" '
    f'aria-label="A packet from db on server 1 goes through Virtax\'s own tunnel to standby on server 2. Programs in the kernels mark it as sent before or after db was captured.">'
    f'<defs>{arrow}</defs><rect width="1200" height="620" rx="12" fill="{BACK}"/>{"".join(out)}</svg>\n', encoding="utf8", newline="\n")
