"""Tabulate CMP1_OUT lines: python3 -I tabulate.py FILE [part1|diff|switches|stops|all]."""
import collections, json, re, sys

rows = [json.loads(line) for line in open(sys.argv[1])]
part = sys.argv[2] if len(sys.argv) > 2 else "all"
OFF = "None/None"

def off(r):
    return r["switches"].startswith(OFF)

def group(why):
    return re.sub(r"\d+", "#", why)

def name(r):
    l = r["label"]
    if l is None:
        return f"{r['test']} (direct world, {r['switches']})"
    return f"{r['test']} {l['kind']} seed {l['seed']} depth {l['depth']} events {l['history']}"

def size(r):
    l = r["label"]
    return ((l["depth"] if l else 10**6), r["exchanges"])

def summary(sel, title):
    ex = sum(r["exchanges"] for r in sel)
    both = bref = rref = acc = 0
    for r in sel:
        b, ref = r["b"], r["reference"]
        if b and ref and b[0] == ref[0]:
            both += 1
        elif b and (not ref or b[0] < ref[0]):
            bref += 1
        elif ref:
            rref += 1
    print(f"## {title}: {len(sel)} histories, {ex} exchanges; "
          f"B refuses first in {bref}, the reference first in {rref}, same exchange {both}")

def groups(sel, which):
    g = collections.defaultdict(list)
    for r in sel:
        b, ref = r["b"], r["reference"]
        if which == "b" and b and (not ref or b[0] < ref[0]):
            g[group(b[1])].append(r)
        if which == "ref" and ref and (not b or ref[0] < b[0]):
            g[group(ref[1])].append(r)
        if which == "both" and b and ref and b[0] == ref[0]:
            g[group(b[1]) + "  ||  " + group(ref[1])].append(r)
    for k, v in sorted(g.items(), key=lambda kv: -len(kv[1])):
        v.sort(key=size)
        s = v[0]
        hit = s["reference" if which == "ref" else "b"]
        tests = collections.Counter(r["test"].split("::")[-1] for r in v)
        print(f"- {len(v)} histories | {k}")
        print(f"    by test: {dict(tests)}")
        print(f"    smallest: {name(s)}")
        print(f"    exchange {hit[0]} of {s['exchanges']}: {hit[2][:700]}")
        if which == "both":
            print(f"    B: {s['b'][1]}\n    reference: {s['reference'][1][:300]}")

if part in ("part1", "all"):
    sel = [r for r in rows if off(r)]
    summary(sel, "every switch off (all default-walk tests)")
    inex = collections.Counter(x for r in sel for x in r["inexpressible"])
    print("inexpressible door results:", dict(inex))
    print("stopped exchanges:", sum(r["stops"] for r in sel), "restarts:", sum(r["restarts"] for r in sel),
          "requests:", sum(r["requests"] for r in sel), "other-writer changes:", sum(r["others"] for r in sel))
    groups(sel, "b"); groups(sel, "ref"); groups(sel, "both")

if part in ("diff", "all"):
    for sw in sorted({r["switches"] for r in rows}):
        sel = [r for r in rows if r["switches"] == sw]
        if any(r["b"] or r["reference"] for r in sel) or sw.startswith(OFF):
            summary(sel, sw)
            if not sw.startswith(OFF):
                groups(sel, "b"); groups(sel, "ref"); groups(sel, "both")

if part in ("switches", "all"):
    print("## server switches (rejects_mutations: first history the reference refuses)")
    by = collections.defaultdict(list)
    for r in rows:
        if r["test"].endswith("rejects_mutations") and r["switches"].startswith("None/") and not off(r):
            by[r["switches"]].append(r)
    for sw, sel in sorted(by.items()):
        caught = [r for r in sel if r["result"]]
        earlier_b = [r for r in sel if not r["result"] and r["b"]]
        if not caught:
            print(f"| {sw} | reference never | B in {len(earlier_b)} earlier |"); continue
        c = caught[0]; ref = c["reference"]; b = c["b"]
        at = ref[0] if ref else None
        if b is None:
            rel = "never"
        elif at is None:
            rel = f"B at exchange {b[0]} (reference finding not at a door)"
        else:
            rel = "same" if b[0] == at else ("earlier" if b[0] < at else "later")
        print(f"| {sw} | {name(c)} | ref door exchange {at} of {c['exchanges']}: {(ref[1] if ref else c['result'])[:160]} "
              f"| B: {rel} {b and b[0]} {b and b[1][:120]} | B refused {len(earlier_b)} earlier histories of {len(sel)-1} |")
        if b and at and b[0] != at:
            print(f"      B's exchange: {b[2][:400]}")

if part in ("stops", "all"):
    print("## exchange after each stop")
    agg = collections.defaultdict(collections.Counter)
    ex = {}
    for r in rows:
        if not off(r):
            continue
        for turn, desc, bv, rv in r["follows"]:
            key = (turn, group(bv or "unjudged")[:90], group(rv or "unjudged")[:90])
            agg[turn][key[1:]] += 1
            if key not in ex or size(r) < size(ex[key][0]):
                ex[key] = (r, desc)
    for turn, c in sorted(agg.items()):
        for (bv, rv), n in c.most_common():
            r, desc = ex[(turn, bv, rv)]
            print(f"- {turn}: {n} | B {bv} | reference {rv}\n    {name(r)}\n    next: {desc[:300]}")
