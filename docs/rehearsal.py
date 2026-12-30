"""Draws docs/rehearsal.svg from a run of scripts/rehearse: python3 docs/rehearsal.py results/live/across/rehearsal-1.json"""
import json, sys

run = json.load(open(sys.argv[1], encoding="utf8"))
results, told = run["results"], run["told"]
when = lambda words: run["begun"] + next(at for at, said in told if words in said)
first, seconds = when("  direct:  alter") - 4, 25


def each_second(name, begin, count):
    """The transactions a second that were last seen in each second"""
    seen = [[tps for at, tps, *_ in run["seen"][name] if begin + i <= at < begin + i + 1] for i in range(count)]
    return [tps[-1] if tps else None for tps in seen]


W, X, WIDE = 1040, 250, 26
most = max(tps or 0 for name in ("original", "direct", "careful") for tps in each_second(name, first, seconds))
out = [
    f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} 480" font-family="system-ui, sans-serif" font-size="16">',
    "<title>Transactions a second in the original and in two copies of it</title>",
    f'<rect width="{W}" height="480" rx="10" fill="#fcfcfb"/>',
]


def text(x, y, words, more=""):
    out.append(f'<text x="{x}" y="{y}" fill="#0b0b0b" {more}>{words}</text>')


def bars(y, name, begin, count, colour):
    for i, tps in enumerate(each_second(name, begin, count)):
        if tps is None:
            continue
        high, fill = (max(2, 64 * tps / most), colour) if tps else (4, "#d03b3b")
        about = f"second {i + 1}: {tps:.0f} transactions a second"
        out.append(f'<rect x="{X + i * WIDE}" y="{y - high:.1f}" width="{WIDE - 3}" height="{high:.1f}" rx="2" fill="{fill}"><title>{about}</title></rect>')
    out.append(f'<path d="M{X} {y + .5}H{X + count * WIDE}" stroke="#c3c2b7"/>')


def mark(y, at, words):
    x = X + at * WIDE
    out.append(f'<path d="M{x:.1f} {y - 78}V{y}" stroke="#0b0b0b" stroke-dasharray="4 4"/>')
    text(f"{x + 6:.1f}", y - 68, words, 'font-size="14"')


muted = 'fill-opacity=".62" font-size="14"'
text(24, 36, "One change, tried on two copies of the same second", 'font-size="20" font-weight="600"')
text(24, 60, "Transactions a second, a bar for each second. The change: <tspan font-family=\"monospace\">alter table pgbench_accounts add column note text</tspan>", muted)
R = X + seconds * WIDE + 14
text(24, 128, "The original", 'font-weight="600"'), text(24, 149, "nobody touches it", muted)
bars(150, "original", first, seconds, "#898781")
direct, careful = results["direct"], results["careful"]
text(24, 238, "Copy 1", 'font-weight="600"'), text(24, 259, "just makes the change", muted)
bars(260, "direct", first, seconds, "#2a78d6"), mark(260, 4, "the change")
stopped = [i for i, tps in enumerate(each_second("direct", first, seconds)) if tps == 0]
if stopped:
    middle = X + (stopped[0] + stopped[-1] + 1) / 2 * WIDE
    text(f"{middle:.0f}", 238, f'nobody gets in for {direct["stood_still_s"]} s', 'text-anchor="middle" font-weight="600" font-size="19"')
text(24, 348, "Copy 2", 'font-weight="600"'), text(24, 369, "asks who is in the way", muted)
bars(370, "careful", first, seconds, "#2a78d6"), mark(370, when("  careful: ends") - first, "")
text(R, 348, f'{careful["took_ms"]:.0f} ms', 'font-weight="600"'), text(R, 368, "after ending it", muted)
process, who, state = careful["found"][0].split("way: ")[1].split(" | ")[:3]
text(24, 418, f'In the way, in the copy and in the original: process {process}, "{who}", {state}.', 'font-weight="600"')
text(24, 444, f'Then the original: {results["applied"]["took_ms"]:.0f} ms, {results["original"]["failed"]} failed transactions, '
     f'{results["original"]["stood_still_s"]} seconds without one, from the first capture to the end.')
out.append("</svg>")
open("docs/rehearsal.svg", "w", encoding="utf8").write("\n".join(out) + "\n")
