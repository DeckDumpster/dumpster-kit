#!/usr/bin/env bash
# Acceptance for scripts/canary.sh, against a throwaway kit, consumers and registry (no network
# beyond localhost): a kit change that breaks a consumer's tests is RED when the consumer asks for
# the kit's version and reported without blocking when it does not, a sound one passes, a kit crate
# from anywhere else is RED, and the log names the consumer revision and what was built. Run it via `testenv`/CI, never against a real consumer.
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
t="$(mktemp -d)"
trap 'rm -rf "$t"' EXIT
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t

kit="$t/kit"
mkdir -p "$kit/scripts" "$kit/crates/fixture-kit/src"
cp "$here/scripts/canary.sh" "$kit/scripts/"
mkdir -p "$kit/.cargo" "$kit/crates/fixture-base/src"
cp "$here/.cargo/config.toml" "$kit/.cargo/"
printf '[workspace]\nresolver = "2"\nmembers = ["crates/fixture-kit", "crates/fixture-base"]\n' >"$kit/Cargo.toml"
# fixture-kit names its sibling through the tailnet registry, as the real kit crates do; the consumer
# has no such registry configured, so the canary must supply it.
printf '[package]\nname = "fixture-kit"\nversion = "0.1.0"\nedition = "2024"\n[dependencies]\nfixture-base = { path = "../fixture-base", version = "0.1.0", registry = "tailnet" }\n' >"$kit/crates/fixture-kit/Cargo.toml"
printf '[package]\nname = "fixture-base"\nversion = "0.1.0"\nedition = "2024"\n' >"$kit/crates/fixture-base/Cargo.toml"
printf 'pub fn base() {}\n' >"$kit/crates/fixture-base/src/lib.rs"
printf 'pub fn answer() -> u32 {\n    42\n}\n' >"$kit/crates/fixture-kit/src/lib.rs"
git -C "$kit" init -q -b main
git -C "$kit" add -A && git -C "$kit" commit -qm base

con="$t/consumer"
mkdir -p "$con/src"
printf '[package]\nname = "consumer"\nversion = "0.1.0"\nedition = "2024"\n[dependencies]\nfixture-kit = { git = "file://%s", rev = "%s" }\n' \
  "$kit" "$(git -C "$kit" rev-parse HEAD)" >"$con/Cargo.toml"
printf '#[cfg(test)]\nmod t {\n    #[test]\n    fn answer() {\n        assert_eq!(fixture_kit::answer(), 42);\n    }\n}\n' >"$con/src/lib.rs"
git -C "$con" init -q -b main
git -C "$con" add -A && git -C "$con" commit -qm base
export KIT_URL="file://$kit" CARGO_TARGET_DIR="$t/target"

fail() { echo "FAIL: $*"; exit 1; }

# breaking PR: must be RED
sed -i 's/42/41/' "$kit/crates/fixture-kit/src/lib.rs"
git -C "$kit" commit -qam breaking
if "$kit/scripts/canary.sh" consumer "$con" >"$t/red.log" 2>&1; then fail "breaking kit change was green"; fi
grep -q "consumer_rev=$(git -C "$con" rev-parse HEAD)" "$t/red.log" || fail "log lacks consumer rev"
grep -q "RED" "$t/red.log" || fail "log lacks RED verdict"

# harmless PR: must be GREEN
git -C "$kit" revert --no-edit HEAD >/dev/null
printf 'pub fn other() {}\n' >>"$kit/crates/fixture-kit/src/lib.rs"
git -C "$kit" commit -qam harmless
"$kit/scripts/canary.sh" consumer "$con" >"$t/green.log" 2>&1 || { cat "$t/green.log"; fail "harmless kit change was red"; }
grep -q "GREEN" "$t/green.log" || fail "log lacks GREEN verdict"

# A builder's checkout: TMPDIR inside it, ignored (.runtime, by its own .gitignore) or not (scratch),
# and uncommitted work. The consumer's test looks at the copy it runs in.
dirty="$t/dirty"
cp -r "$con" "$dirty"
printf 'target\n' >"$dirty/.gitignore"
echo old >"$dirty/edited.txt"
echo gone >"$dirty/gone.txt"
cat >>"$dirty/src/lib.rs" <<'RS'
#[cfg(test)]
mod copy {
    #[test]
    fn holds_the_consumers_files() {
        let exists = |p: &str| std::path::Path::new(p).exists();
        assert_eq!(std::fs::read_to_string("edited.txt").unwrap(), "new\n");
        assert!(exists("new.txt"));
        assert!(!exists("gone.txt"));
        assert!(!exists("target/ignored"));
        assert!(!exists(".runtime/ignored"));
        for tmp in [".runtime/session-tmp", "scratch"] {
            assert!(std::fs::read_dir(tmp).map_or(true, |mut d| d.next().is_none()), "{tmp}");
        }
    }
}
RS
git -C "$dirty" add -A && git -C "$dirty" commit -qm dirty
echo new >"$dirty/edited.txt"
echo new >"$dirty/new.txt"
rm "$dirty/gone.txt"
mkdir -p "$dirty/target" "$dirty/.runtime/session-tmp" "$dirty/scratch"
echo '*' >"$dirty/.runtime/.gitignore"
touch "$dirty/target/ignored" "$dirty/.runtime/ignored"
for tmp in .runtime/session-tmp scratch; do
  # The time limit only stops a copy that never ends.
  TMPDIR="$dirty/$tmp" timeout 600 "$kit/scripts/canary.sh" consumer "$dirty" >"$t/dirty.log" 2>&1 ||
    { status=$?; tail -20 "$t/dirty.log" | cut -c1-300; fail "TMPDIR in $tmp: exit $status"; }
  grep -q "GREEN" "$t/dirty.log" || fail "TMPDIR in $tmp: log lacks GREEN verdict"
done

# A consumer like the real ones: it names fixture-base through the registry, asks "0.1", and its
# lock file holds the published 0.1.0. It also names fixture-kit by git URL with no version.
reg="$t/registry"
mkdir -p "$reg/fi/xt" "$reg/dl" "$t/pkg/fixture-base-0.1.0/src"
cp "$kit/crates/fixture-base/Cargo.toml" "$t/pkg/fixture-base-0.1.0/"
cp "$kit/crates/fixture-base/src/lib.rs" "$t/pkg/fixture-base-0.1.0/src/"
tar -C "$t/pkg" -czf "$reg/dl/fixture-base" fixture-base-0.1.0
printf '{"name":"fixture-base","vers":"0.1.0","deps":[],"cksum":"%s","features":{},"yanked":false}\n' \
  "$(sha256sum "$reg/dl/fixture-base" | cut -d' ' -f1)" >"$reg/fi/xt/fixture-base"
exec 3< <(exec python3 -I -u -m http.server 0 --bind 127.0.0.1 --directory "$reg" 2>/dev/null)
server=$!
trap 'kill "$server"; rm -rf "$t"' EXIT
read -r banner <&3
url="http://127.0.0.1:$(sed 's/.* port \([0-9]*\).*/\1/' <<<"$banner")"
printf '{"dl":"%s/dl/{crate}"}\n' "$url" >"$reg/config.json"
printf '[registries.tailnet]\nindex = "sparse+%s/"\n' "$url" >"$kit/.cargo/config.toml"
export CARGO_HOME="$t/cargo-home" no_proxy=127.0.0.1

locked="$t/locked"
mkdir -p "$locked/src" "$locked/.cargo"
cp "$kit/.cargo/config.toml" "$locked/.cargo/"
cp "$con/Cargo.toml" "$locked/"
printf 'fixture-base = { version = "0.1", registry = "tailnet" }\n' >>"$locked/Cargo.toml"
printf '#[cfg(test)]\nmod t {\n    #[test]\n    fn base() {\n        fixture_base::base();\n        fixture_kit::answer();\n    }\n    // As dumpstar does: cargo run by a test resolves the same kit.\n    #[test]\n    fn metadata() {\n        let cargo = std::process::Command::new(env!("CARGO")).args(["metadata", "--format-version", "1"]).output();\n        assert!(cargo.unwrap().status.success());\n    }\n}\n' >"$locked/src/lib.rs"
(cd "$locked" && cargo generate-lockfile -q)
git -C "$locked" init -q -b main
git -C "$locked" add -A && git -C "$locked" commit -qm base

set_version() { sed -i "s/^version = \".*\"/version = \"$1\"/; s/version = \"[0-9.]*\", registry/version = \"$1\", registry/" "$kit"/crates/*/Cargo.toml; }
rename_base() { printf 'pub fn renamed() {}\n' >"$kit/crates/fixture-base/src/lib.rs"; }
sound_base() { printf 'pub fn base() {}\n' >"$kit/crates/fixture-base/src/lib.rs"; }
canary() { # <consumer> <expected exit> <last line's verdict>
  local status=0
  "$kit/scripts/canary.sh" consumer "$1" >"$t/run.log" 2>&1 || status=$?
  [ "$status" = "$2" ] && tail -1 "$t/run.log" | grep -qF "canary: consumer $3" ||
    { cat "$t/run.log"; fail "wanted exit $2 and '$3', got exit $status"; }
}

# The requirement accepts the checkout's version, published or newer than the lock: failures block.
for v in 0.1.0 0.1.99; do
  set_version "$v"
  sound_base; canary "$locked" 0 GREEN
  grep -qF "canary: kit fixture-base $v from $kit/crates/fixture-base" "$t/run.log" || fail "log lacks the kit built"
  rename_base; canary "$locked" 1 RED
done

# It does not: the result is reported, never as GREEN, and does not block.
set_version 0.2.0
sound_base; canary "$locked" 0 "NOT ASKED FOR: PASSES"
grep -qF "canary: kit fixture-base 0.2.0 from $kit/crates/fixture-base" "$t/run.log" || fail "log lacks the kit built"
rename_base; canary "$locked" 0 "NOT ASKED FOR: FAILS"
git -C "$locked" diff --quiet || fail "the consumer checkout was changed"

# A kit crate from somewhere the canary does not patch is RED, whatever the version.
sound_base
other="$t/other"
cp -r "$t/pkg/fixture-base-0.1.0" "$other"
git -C "$other" init -q -b main
git -C "$other" add -A && git -C "$other" commit -qm base
sed -i "s|^fixture-base = .*|fixture-base = { git = \"file://$other\" }|" "$locked/Cargo.toml"
for v in 0.1.0 0.2.0; do
  set_version "$v"
  canary "$locked" 1 RED
  grep -qF "NOT FROM THE CHECKOUT: fixture-base" "$t/run.log" || fail "log does not name the foreign crate"
done
echo "canary-test: ok"
