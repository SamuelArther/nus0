#!/usr/bin/env python3
"""Keeps status.json up to date: the one place this emulator's status and test scores live.

The fROM0 website (https://samuelarther.github.io/fROM0/) reads status.json from GitHub, so
whenever a full test run changes a score, update it here IN THE SAME COMMIT.

Each suite keeps its counts apart, so nothing missing can ever look like a pass:
    expected  how many tests the suite has
    executed  how many actually ran (= pass + fail + skip)
    pass      ran and matched
    fail      ran and didn't match
    skip      ran, but the test itself is proven wrong vs real hardware (proof next to the skip)
    missing   didn't run because its input (ROM, BIOS, test data) wasn't there. NEVER a pass.
plus the commit that was tested, the date, the exact command, and where it ran (local / ci).

    python tools/status.py show
    python tools/status.py set "AccuracyCoin" --pass 147 --fail 0 --command "npm test"
    python tools/status.py set "Test ROMs" --pass 142 --fail 0 --skip 22 --missing 0 \\
        --command "cargo test --release --test test_roms" --note "22 proven skips"
        (--expected defaults to pass+fail+skip+missing; --commit defaults to this checkout's
         HEAD, so run it right after the full suite on the commit you tested; --where local|ci)
    python tools/status.py remove "Old suite"
    python tools/status.py status beta                  beta | wip | planned
    python tools/status.py check                        is the file valid, does the version match?

Dates are always written out (YYYY-MM-DD), never "today". Only use numbers from a real run.
"""
import datetime, json, os, re, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PATH = os.path.join(ROOT, "status.json")
STATUSES = ("beta", "wip", "planned")
KEYS = ("name", "console", "status", "version", "updated", "suites")
SUITE_KEYS = ("name", "expected", "executed", "pass", "fail", "skip", "missing",
              "commit", "date", "command", "where", "note")
COUNTS = ("expected", "executed", "pass", "fail", "skip", "missing")


def project_version():
    """The version in Cargo.toml (Rust) or package.json (Sprite0)."""
    cargo = os.path.join(ROOT, "Cargo.toml")
    if os.path.exists(cargo):
        package = open(cargo, encoding="utf-8").read().split("[package]", 1)[-1].split("\n[", 1)[0]
        m = re.search(r'^version\s*=\s*"([^"]+)"', package, re.M)
        return m.group(1) if m else None
    pkg = os.path.join(ROOT, "package.json")
    if os.path.exists(pkg):
        return json.load(open(pkg, encoding="utf-8")).get("version")
    return None


def head():
    try:
        return subprocess.run(["git", "-C", ROOT, "rev-parse", "--short", "HEAD"],
                              capture_output=True, text=True, check=True).stdout.strip()
    except Exception:
        return None


def today():
    return datetime.date.today().isoformat()


def load():
    return json.load(open(PATH, encoding="utf-8"))


def save(s):
    s["updated"] = today()
    v = project_version()
    if v:
        s["version"] = v
    s = {k: s[k] for k in KEYS if k in s}
    s["suites"] = [{k: t.get(k) for k in SUITE_KEYS} for t in s["suites"]]
    with open(PATH, "w", encoding="utf-8", newline="\n") as f:
        json.dump(s, f, indent=2, ensure_ascii=False)
        f.write("\n")


def problems(s):
    out = [f"missing {k}" for k in KEYS if k not in s]
    if s.get("status") not in STATUSES:
        out.append(f"status must be one of {STATUSES}")
    if not re.fullmatch(r"0\.\d+\.\d+", str(s.get("version", ""))):
        out.append("version must be 0.x.y (nothing is 1.0 until it's completely done)")
    if project_version() and s.get("version") != project_version():
        out.append(f"version {s.get('version')} doesn't match the project's {project_version()}")
    if not re.fullmatch(r"\d{4}-\d\d-\d\d", str(s.get("updated", ""))):
        out.append("updated must be a date like 2026-12-09")
    for t in s.get("suites", []):
        n = t.get("name")
        for k in SUITE_KEYS:
            if k not in t:
                out.append(f"suite {n}: missing {k}")
        if not all(isinstance(t.get(k), int) and t[k] >= 0 for k in COUNTS):
            out.append(f"suite {n}: {', '.join(COUNTS)} must be whole numbers")
            continue
        if t["executed"] != t["pass"] + t["fail"] + t["skip"]:
            out.append(f"suite {n}: executed must be pass + fail + skip")
        if t["expected"] != t["executed"] + t["missing"]:
            out.append(f"suite {n}: expected must be executed + missing")
        if t.get("date") is not None and not re.fullmatch(r"\d{4}-\d\d-\d\d", str(t["date"])):
            out.append(f"suite {n}: date must be like 2026-12-09")
        if t.get("where") not in ("local", "ci"):
            out.append(f"suite {n}: where must be local or ci")
    return out


def show(s):
    print(f"{s['name']} ({s['console']}) {s['status']} {s['version']}, updated {s['updated']}")
    for t in s["suites"]:
        bits = [f"{t['pass']}/{t['expected']} pass", f"{t['fail']} fail"]
        if t["skip"]:
            bits.append(f"{t['skip']} skip (proven)")
        if t["missing"]:
            bits.append(f"{t['missing']} MISSING")
        at = f" at {t['commit']}" if t.get("commit") else ""
        print(f"  {t['name']}: {', '.join(bits)} [{t['where']}{at}, {t['date']}]")


def main(a):
    if not a or a[0] in ("-h", "--help", "help"):
        print(__doc__)
        return 0
    s = load()
    cmd = a[0]
    if cmd == "show":
        show(s)
    elif cmd == "check":
        p = problems(s)
        for x in p:
            print("status.json:", x)
        if not p:
            print("status.json is fine")
        return 1 if p else 0
    elif cmd == "status":
        if len(a) < 2 or a[1] not in STATUSES:
            print("usage: status beta|wip|planned")
            return 2
        s["status"] = a[1]
        save(s)
    elif cmd == "set":
        if len(a) < 2 or len(a[2:]) % 2:
            print('usage: set "Suite name" --pass N --fail N [--skip N] [--missing N] [--expected N] '
                  '--command "..." [--commit HASH] [--where local|ci] [--note TEXT]')
            return 2
        name = a[1]
        o = dict(zip(a[2::2], a[3::2]))
        unknown = [k for k in o if k.lstrip("-") not in SUITE_KEYS]
        if unknown or "--pass" not in o or "--fail" not in o or "--command" not in o:
            print("need --pass, --fail and --command; unknown options:", unknown)
            return 2
        t = {c: int(o.get("--" + c, 0)) for c in ("pass", "fail", "skip", "missing")}
        t["executed"] = t["pass"] + t["fail"] + t["skip"]
        t["expected"] = int(o.get("--expected", t["executed"] + t["missing"]))
        old = next((x for x in s["suites"] if x["name"] == name), None)
        t.update(name=name, commit=o.get("--commit", head()), date=today(), command=o["--command"],
                 where=o.get("--where", "local"), note=o.get("--note", (old or {}).get("note", "")))
        if old is None:
            s["suites"].append(t)
        else:
            old.clear()
            old.update(t)
        save(s)
        p = problems(load())
        show(load())
        for x in p:
            print("status.json:", x)
        return 1 if p else 0
    elif cmd == "remove":
        s["suites"] = [t for t in s["suites"] if t["name"] != a[1]]
        save(s)
    else:
        print("unknown command:", cmd)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
