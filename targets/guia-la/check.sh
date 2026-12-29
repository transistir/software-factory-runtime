#!/bin/sh
# Checks the warm image the way the walk uses it: the profile's offline install and
# prepare, then the pinned test command, in a container set up like the sandbox (no network, read-only
# root, no capabilities, the worker's uid, tmpfs for /tmp and the home directory).
#
#   targets/guia-la/check.sh <guia-la checkout> [image]
#
# It works on a copy, so the checkout is left as it was. The gate needs the whole suite
# to pass on the base, so a failing test here means every walk on guia-la would be RED.
set -eu

checkout=$(cd "$1" && pwd)
image=${2:-factory/guia-la:warm}
here=$(cd "$(dirname "$0")" && pwd)
profile="$here/profile.toml"

command_of() {
    python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["commands"][sys.argv[2]])' "$profile" "$1"
}
install=$(command_of install)
prepare=$(command_of prepare)
test_cmd=$(command_of test)

work=$(mktemp -d)
# Under rootless Docker the files the worker made belong to a subordinate uid, which only a
# container can delete.
clean_up() {
    docker run --rm --network none --read-only --cap-drop ALL \
        --cap-add DAC_OVERRIDE --cap-add FOWNER --security-opt no-new-privileges --user 0:0 \
        --mount "type=bind,src=$work,dst=/work" --entrypoint /bin/sh "$image" \
        -c 'find /work -mindepth 1 -delete' || true
    rm -rf "$work" || echo "could not delete $work" >&2
}
trap clean_up EXIT
cp -a "$checkout/." "$work/"
rm -rf "$work/.git" "$work/node_modules"
# The verifier tree is a fresh repository with one commit, so tests that run git have
# a work tree; nothing from the factory's own Git directory is in it.
# No background maintenance: a detached `git maintenance` could still be writing lock
# files under .git when the chmod below walks the tree.
quiet_git() { git -C "$work" -c maintenance.auto=false -c gc.auto=0 "$@"; }
quiet_git -c init.defaultBranch=main init -q
quiet_git add -A
quiet_git -c user.name=factory -c user.email=factory@invalid commit -qm tree
# Writable for the worker whatever uid it maps to (under rootless Docker, uid 1000 in
# the container is a subordinate uid on the host), as open_to_worker does in the walk.
chmod -R a+rwX "$work"

# Mounts every dependency directory read-only, as the walk does while prepare runs.
frozen() {
    find "$work" -name node_modules -prune -type d | while read -r dir; do
        printf -- '--mount type=bind,src=%s,dst=/work%s,readonly ' "$dir" "${dir#"$work"}"
    done
}

# sandbox COMMAND [more docker arguments]
sandbox() {
    cmd=$1
    shift
    docker run --rm --network none --read-only --cap-drop ALL \
        --security-opt no-new-privileges \
        --tmpfs /tmp:rw,exec,nosuid,nodev,size=1g --tmpfs /home/worker:rw,exec,nosuid,nodev,size=1g \
        --user 1000:1000 --env HOME=/home/worker --env CI=1 \
        --mount "type=bind,src=$work,dst=/work" --workdir /work \
        "$@" --entrypoint /bin/sh "$image" -c "$cmd"
}

echo "== ripgrep, which OpenCode's search tools run"
sandbox "rg --version"

echo "== offline install: $install"
sandbox "$install"

echo "== search leaves the dependencies out"
# --no-ignore-vcs, because the copy here has a .git and the worker's checkout has none.
sandbox "rg --no-config --no-ignore-vcs --hidden --files . > /tmp/files && test -s /tmp/files && ! grep -q node_modules/ /tmp/files"

echo "== prepare: $prepare"
# shellcheck disable=SC2046 # one argument per word; mktemp paths have no spaces
sandbox "$prepare" $(frozen)

echo "== tests: $test_cmd"
# The JSON report names no failed setup hook: its tests are only skipped there. The runner's own
# output does, so the end of it is shown when the run failed and the report says nothing.
sandbox "$test_cmd --reporter=default --reporter=json --outputFile.json=/tmp/report.json >/tmp/output 2>&1; code=\$?; \
node -e '
const fs = require(\"fs\");
const report = \"/tmp/report.json\";
const r = fs.existsSync(report) ? require(report) : null;
const files = r ? r.testResults : [];
const failed = files.flatMap(f => f.assertionResults
  .filter(a => a.status === \"failed\")
  .map(a => f.name.replace(\"/work/\", \"\") + \" :: \" + a.fullName + \": \" + (a.failureMessages[0] || \"\").split(\"\\n\")[0]));
const broken = files.filter(f => f.status === \"failed\" && !f.assertionResults.length)
  .map(f => f.name.replace(\"/work/\", \"\") + \": does not load: \" + (f.message || \"\").split(\"\\n\")[0]);
for (const line of [...broken, ...failed]) console.log(\"FAIL \" + line);
if (\"'\$code'\" !== \"0\" && !broken.length && !failed.length) {
  const said = fs.readFileSync(\"/tmp/output\", \"utf8\")
    .replace(/\x1b\[[0-9;]*m/g, \"\").split(\"\\n\");
  const from = said.findIndex(line => /Failed Suites|Unhandled Error/.test(line));
  for (const line of said.slice(from < 0 ? -100 : from).slice(0, 200)) console.log(\"  \" + line);
  const missing = r ? \"its report names no failure\" : \"it wrote no report\";
  console.log(\"FAIL the runner ended with code '\$code', and \" + missing + \": see above\");
}
if (r) console.log(r.numTotalTests + \" tests, \" + r.numPassedTests + \" passed, \" + r.numFailedTests + \" failed, \" + broken.length + \" files did not load\");
'; exit \$code"
