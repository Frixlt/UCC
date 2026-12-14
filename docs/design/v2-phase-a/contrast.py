"""Run python3 contrast.py next to tokens.json. No third-party packages."""
import json
import re
from pathlib import Path
from itertools import product

base = Path(__file__).parent
tokens = json.loads((base / "tokens.json").read_text(encoding="utf-8"))
settings = tokens["appearance"]


def val(token):
    return token["$value"]


def rgb(token):
    value = val(token)
    assert value["colorSpace"] == "srgb"
    channels = tuple(round(c * 255) for c in value["components"])
    assert bytes(channels).hex() == value["hex"][1:].lower()
    return channels


def blend(top, bottom, alpha):
    return tuple(a * alpha + b * (1-alpha) for a, b in zip(top, bottom))


def luminance(color):
    def linear(c):
        return c / 12.92 if c <= .04045 else ((c+.055)/1.055)**2.4
    return sum(k * linear(c/255) for c, k in zip(color, (.2126, .7152, .0722)))


def steps(group):
    lo, hi, step = (val(settings[group][k]) for k in ("min", "max", "step"))
    return [lo + step*i for i in range(round((hi-lo)/step)+1)]


def backgrounds(t, paper, hc):
    alpha = {k: val(v) for k,v in t["alpha"].items()}
    assert alpha["editor"] == alpha["badge"] == 1
    if hc:
        assert all(v == 1 for v in alpha.values())
    assert all(val(v) == 1 for v in settings["opaqueFallback"].values())
    surface = {k: rgb(v) for k,v in t["surface"].items()}
    yield "editor/badge", surface["2"]
    yield "OSD", blend(surface["2"], paper, alpha["osd"])
    for tint in settings["tint"].values():
        def tinted(k):
            return blend(rgb(t["accent"]["default"]), surface[k], 0 if hc else val(tint))
        for name, key in [("sidebar","sidebar"), ("window","0")]:
            for a in ([1] if hc else steps(name)):
                bg = blend(tinted(key), paper, a)
                # A local underlay below shell text only, never opacity on text itself.
                yield f"{name} {a:.0%}", blend(tinted(key), paper, max(a, alpha["textFloor"]))
                if name == "window":
                    for density in settings["density"].values():
                        card = min(1, a + val(density))
                        yield f"card {card:.0%} over {a:.0%}", blend(surface["1"], bg, card)
        yield "opaque", surface["1"]


def audit(theme, color):
    t = tokens[theme]
    hc = theme.startswith("hc")
    limit = 7 if hc else 4.5
    pairs = []
    def test(name, fg, bg, minimum=limit):
        a,b = sorted((luminance(fg), luminance(bg)))
        pairs.append(((b+.05)/(a+.05), minimum, name))
    for label, bg in backgrounds(t, (color,)*3, hc):
        for group in ("text","status","badge","chart","accent","border"):
            for name, ink in t[group].items():
                if name in ("on","glass","subtle"):
                    continue
                assert val(ink)["alpha"] == 1
                test(f"{group}.{name} / {label}", rgb(ink), bg,
                     3 if group in ("chart","border") and not hc else limit)
    for name in ("default","hover"):
        test("accent.on / "+name, rgb(t["accent"]["on"]), rgb(t["accent"][name]))
    for minimum in sorted(set(p[1] for p in pairs)):
        results = [p for p in pairs if p[1] == minimum]
        ratio, _, label = min(results)
        print(f"{theme:8} #{color:02X}{color:02X}{color:02X} >= {minimum:3}   "
              f"min {ratio:.3f}   {label}   ({len(results)})")
    return [p for p in pairs if p[0] < p[1]]


if __name__ == "__main__":
    html = base / "UCC-Phase-A.html"
    if html.exists():
        match = re.search(r"^const palettes=(.+);$", html.read_text(encoding="utf-8"), re.M)
        assert match, "Missing embedded palette"
        embedded = json.loads(match[1])
        for mode in ("dark", "light", "hcDark", "hcLight"):
            expected = {group+"."+key: val(token)["hex"]
                        for group, values in tokens[mode].items() if group != "alpha"
                        for key, token in values.items()}
            assert embedded[mode] == expected, "HTML palette mismatch in "+mode
        print("Embedded palettes match tokens.json")
    failures = []
    for theme, color in product(("dark","light","hcDark","hcLight"), (255,0)):
        failures.extend(audit(theme,color))
    if failures:
        raise SystemExit(f"{len(failures)} failures. Worst {min(failures)}")
    print("PASS")
