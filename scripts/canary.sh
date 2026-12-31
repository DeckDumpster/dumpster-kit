#!/usr/bin/env bash
#
# Consumer canary: build one consumer and run its tier-1 tests (`cargo test`, no containers)
# against the kit crates of THIS checkout.
#
#   scripts/canary.sh <name> <consumer-checkout>
#
# The work happens in a copy of the consumer, whose kit requirements are set to this checkout's
# version. What the consumer itself asks for decides whether a failure to compile or test blocks:
#   accepts the checkout's version   GREEN or RED
#   does not (every kit crate or some)   "NOT ASKED FOR: PASSES" or "... FAILS", exit 0
# Never getting that far, or a kit crate that did not come from the checkout, is RED in both.
#
# KIT_URL is the git URL the consumer's Cargo.toml names for the kit.
# The log's first line names the consumer revision tested; the last line is the verdict.
set -euo pipefail

name="${1:?usage: canary.sh <name> <consumer-checkout>}"
consumer="$(cd "${2:?usage: canary.sh <name> <consumer-checkout>}" && pwd -P)"
kit="$(cd "$(dirname "$0")/.." && pwd -P)"
KIT_URL="${KIT_URL:-https://github.com/DeckDumpster/dumpster-kit}"

rev="$(git -C "$consumer" rev-parse HEAD)"
kit_rev="$(git -C "$kit" rev-parse HEAD 2>/dev/null || echo unknown)"
echo "canary: consumer=$name consumer_rev=$rev kit_rev=$kit_rev"
revs="(consumer_rev=$rev kit_rev=$kit_rev)"

tmp="$(mktemp -d)"
done_=""
# Anything that ends the run before a verdict is RED.
trap '[ -n "$done_" ] || echo "canary: $name RED: the consumer was not built against this checkout $revs"; rm -rf "$tmp"' EXIT

patch="$(cargo metadata --manifest-path "$kit/Cargo.toml" --no-deps --format-version 1 |
  tee "$tmp/kit.json" |
  python3 -I -c '
import json, os, sys
for p in json.load(sys.stdin)["packages"]:
    print("%s = { path = \"%s\" }" % (p["name"], os.path.dirname(p["manifest_path"])))
')"

# The kit's manifests name registry = "tailnet" for their internal dependencies; the consumer's
# cargo config does not define it, so supply the index from the kit's own config. Path-patched
# crates never query it.
index="$(sed -n 's/^index = "\(.*\)"/\1/p' "$kit/.cargo/config.toml" | head -1)"
[ -n "$index" ] || { echo "canary: no tailnet index in $kit/.cargo/config.toml" >&2; exit 1; }

# Above the copy rather than on the command line: a consumer's tests run cargo themselves, and that
# cargo has to resolve the same kit.
mkdir "$tmp/.cargo"
# A consumer may name the kit by git URL or through the tailnet registry (pokedumpster, dumpstar):
# patch both, so the canary tests THIS checkout rather than the last published release.
printf '[registries.tailnet]\nindex = "%s"\n\n[patch."%s"]\n%s\n\n[patch.tailnet]\n%s\n' "$index" "$KIT_URL" "$patch" "$patch" >"$tmp/.cargo/config.toml"

copy="$tmp/consumer"
mkdir "$copy"
# Left out of the copy: what the consumer's git ignores, and this work directory, which is inside the
# checkout when TMPDIR is (a builder's is) and would otherwise be copied into itself without end.
git -C "$consumer" ls-files -z --others --ignored --exclude-standard --directory |
  while IFS= read -r -d '' path; do printf './%s\n' "${path%/}"; done >"$tmp/left-out"
work="$(cd "$tmp" && pwd -P)"
[[ $work != "$consumer"/* ]] || printf './%s\n' "${work#"$consumer"/}" >>"$tmp/left-out"
tar -C "$consumer" --anchored --no-wildcards --exclude-from="$tmp/left-out" -cf - . | tar -C "$copy" -xf -
cd "$copy"

# Note which kit requirements refuse the checkout's version, then set them all to it: a requirement
# or a lock file left on a published release would otherwise win over the patch.
cargo metadata --no-deps --format-version 1 >"$tmp/asked.json"
python3 -I - "$tmp" "$index" "$KIT_URL" <<'PY'
import json, os, re, subprocess, sys
tmp, index, url = sys.argv[1:]
load = lambda f: json.load(open(os.path.join(tmp, f)))
versions = {p["name"]: p["version"] for p in load("kit.json")["packages"]}
asked = load("asked.json")

def accepts(req, version):
    """Cargo's own answer, from a throwaway crate that asks `req` of a path crate at `version`."""
    d = os.path.join(tmp, "probe")
    for path, text in (
        ("Cargo.toml", '[package]\nname = "probe"\nversion = "0.0.0"\n[dependencies]\n'
                       f'dep = {{ path = "dep", version = "{req}" }}\n[workspace]\n'),
        ("src/lib.rs", ""),
        ("dep/Cargo.toml", f'[package]\nname = "dep"\nversion = "{version}"\n'),
        ("dep/src/lib.rs", ""),
    ):
        os.makedirs(os.path.dirname(os.path.join(d, path)), exist_ok=True)
        open(os.path.join(d, path), "w").write(text)
    r = subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=d, capture_output=True, text=True)
    if r.returncode and "failed to select a version" not in r.stderr:
        sys.exit("canary: cannot compare versions:\n" + r.stderr)
    return r.returncode == 0

keys, refused = {}, set()
for p in asked["packages"]:
    for d in p["dependencies"]:
        v = versions.get(d["name"])
        if v is None:
            continue
        keys[d.get("rename") or d["name"]] = v
        if not accepts(d["req"], v):
            refused.add(f'{d["name"]} {d["req"]} (checkout {v})')

def pin(path):
    table, out = "", []
    for line in open(path).read().split("\n"):
        if m := re.match(r"\s*\[+\s*(.*?)\s*\]+", line):
            table = m.group(1).replace('"', "")
        elif re.search(r"(^|\.)(dev-|build-)?dependencies$", table):
            if m := re.match(r'(\s*"?([\w-]+)"?(\.version)?\s*=\s*)(.*)$', line):
                head, key, dotted, rest = m.groups()
                if key in keys:
                    if rest.startswith('"'):
                        rest = re.sub(r'^"[^"]*"', f'"={keys[key]}"', rest)
                    else:
                        rest = re.sub(r'(\bversion\s*=\s*)"[^"]*"', rf'\g<1>"={keys[key]}"', rest)
                    line = head + rest
        elif (m := re.search(r"(^|\.)(dev-|build-)?dependencies\.([\w-]+)$", table)) and m.group(3) in keys:
            line = re.sub(r'^(\s*version\s*=\s*)"[^"]*"', rf'\g<1>"={keys[m.group(3)]}"', line)
        out.append(line)
    open(path, "w").write("\n".join(out))

for path in {os.path.join(asked["workspace_root"], "Cargo.toml"), *(p["manifest_path"] for p in asked["packages"])}:
    pin(path)
# Forget what the lock file holds for the kit: it keeps a crate named with no version on the old one.
lock = os.path.join(asked["workspace_root"], "Cargo.lock")
if os.path.exists(lock):
    head, *blocks = open(lock).read().split("[[package]]\n")
    kept = [b for b in blocks if re.search(r'^name = "(.*)"$', b, re.M).group(1) not in versions]
    open(lock, "w").write("[[package]]\n".join([head, *kept]))
open(os.path.join(tmp, "refused"), "w").write(", ".join(sorted(refused)))
PY

# Resolve and download before building, so that neither failing is taken for the consumer's.
cargo fetch
cargo metadata --locked --format-version 1 >"$tmp/built.json"
python3 -I - "$tmp" "$index" "$KIT_URL" <<'PY'
import json, os, sys
tmp, index, url = sys.argv[1:]
load = lambda f: json.load(open(os.path.join(tmp, f)))
dirs = {p["name"]: os.path.dirname(p["manifest_path"]) for p in load("kit.json")["packages"]}
used, foreign = 0, 0
for p in load("built.json")["packages"]:
    source, here = p["source"], os.path.dirname(p["manifest_path"])
    if p["name"] not in dirs and not (source and (index in source or url in source)):
        continue
    used += 1
    ok = source is None and here == dirs.get(p["name"])
    foreign += not ok
    print(f'canary: {"kit" if ok else "NOT FROM THE CHECKOUT:"} {p["name"]} {p["version"]} from {source or here}')
if foreign:
    sys.exit("canary: a kit crate did not come from the checkout")
if not used:
    sys.exit("canary: the consumer uses no kit crate")
PY

refused="$(cat "$tmp/refused")"
passed=1
cargo test --locked || passed=""
done_=1
if [ -n "$refused" ]; then
  result="$([ -n "$passed" ] && echo PASSES || echo "FAILS (does not block)")"
  echo "canary: $name NOT ASKED FOR: $result against this kit; it asks for $refused $revs"
elif [ -n "$passed" ]; then
  echo "canary: $name GREEN $revs"
else
  echo "canary: $name RED $revs"
  exit 1
fi
