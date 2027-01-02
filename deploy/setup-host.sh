#!/bin/sh
# Sets up a factory host: the factory, its forwarder and OpenCode, and, for each target
# you name, that target's warm image and run config. Run it from a checkout of
# factory-runtime on the host:
#
#   deploy/setup-host.sh                 # the host only
#   deploy/setup-host.sh guia-la         # the host, then targets/guia-la
#   deploy/setup-host.sh guia-la other   # several targets
#
# A target is a folder in targets/ (see targets/README.md). Nothing here knows any
# target's name: everything about a target comes from its folder. The script needs no
# token and changes nothing on GitHub. Run it again after pulling new commits; every
# step is safe to repeat.
#
# Settings (environment):
#   FACTORY_OPT   where the binaries go               (default /opt/factory)
#   FACTORY_VAR   ledger, runs/<target>, targets/<target> (default /var/lib/factory)
#   FACTORY_ALLOW_ROOTFUL=1   go on with a rootful Docker daemon (tests only; the
#                             control plane refuses it)
#   FACTORY_SKIP_IMAGE=1      skip building and checking the warm images
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
opencode_version=1.19.6

say() { printf '\n== %s\n' "$*"; }
need() { command -v "$1" >/dev/null 2>&1 || { echo "missing: $1 ($2)"; exit 1; }; }
# An absolute path, created if needed: the config the script writes must not depend on
# the directory it was run from.
absolute() {
    mkdir -p "$1" 2>/dev/null || { echo "cannot create $1; create it and give it to $(id -un), or set FACTORY_OPT and FACTORY_VAR" >&2; exit 1; }
    (cd "$1" && pwd)
}
# Prints one value from a TOML file: toml FILE KEY...
toml() {
    python3 -c 'import sys, tomllib
d = tomllib.load(open(sys.argv[1], "rb"))
for k in sys.argv[2:]: d = d[k]
print(d)' "$@"
}

# Check every target's folder before changing anything.
for name in "$@"; do
    case $name in */* | .* | "") echo "not a target name: $name"; exit 1 ;; esac
    for file in factory-run.example.toml profile.toml Dockerfile check.sh; do
        [ -f "$repo/targets/$name/$file" ] || { echo "targets/$name/$file is missing (see targets/README.md)"; exit 1; }
    done
done

say "Tools"
need git "to fetch targets"
need cargo "Rust 1.97 or newer, from rustup.rs"
need npm "Node 24, to fetch OpenCode"
need docker "rootless Docker: docs.docker.com/engine/security/rootless"
need python3 "3.11 or newer, to read TOML"
python3 -c 'import tomllib' 2>/dev/null || { echo "python3 is older than 3.11 (no tomllib)"; exit 1; }
if docker info --format '{{json .SecurityOptions}}' | grep -q rootless; then
    echo "Docker is rootless."
elif [ "${FACTORY_ALLOW_ROOTFUL:-}" = 1 ]; then
    echo "Docker is rootful; going on because FACTORY_ALLOW_ROOTFUL=1. factory run will refuse it."
else
    echo "Docker is not rootless, and factory run refuses a rootful daemon."
    echo "Set up rootless Docker (dockerd-rootless-setuptool.sh install), then run this again."
    exit 1
fi
opt=$(absolute "${FACTORY_OPT:-/opt/factory}")
var=$(absolute "${FACTORY_VAR:-/var/lib/factory}")
chmod 700 "$var"

say "Build the factory and the forwarder"
# Cargo reads a relative CARGO_TARGET_DIR from the directory it runs in, the repository,
# so resolve it there and pass it explicitly.
target=${CARGO_TARGET_DIR:-target}
case $target in /*) ;; *) target="$repo/$target" ;; esac
(cd "$repo" && cargo build --release --locked --target-dir "$target" -p factory-cli -p factory-sandbox)
install -m 755 "$target/release/factory" "$opt/factory"
install -m 755 "$target/release/factory-forwarder" "$opt/factory-forwarder"

say "OpenCode $opencode_version"
if [ -x "$opt/opencode" ] && "$opt/opencode" --version 2>/dev/null | grep -q "$opencode_version"; then
    echo "already in $opt/opencode"
else
    tmp=$(mktemp -d)
    (cd "$tmp" && npm pack --silent "opencode-linux-x64@$opencode_version" >/dev/null && tar -xzf ./*.tgz)
    install -m 755 "$tmp/package/bin/opencode" "$opt/opencode"
    rm -rf "$tmp"
    "$opt/opencode" --version
fi

for name in "$@"; do
    dir="$repo/targets/$name"
    example="$dir/factory-run.example.toml"
    url=$(toml "$example" target_url)
    image=$(toml "$example" image)
    branch=$(toml "$dir/profile.toml" base_branch)
    src="$var/targets/$name"

    if [ "${FACTORY_SKIP_IMAGE:-}" = 1 ]; then
        say "$name: warm image skipped (FACTORY_SKIP_IMAGE=1)"
    else
        say "$name: $url at its current $branch"
        if [ -d "$src/.git" ]; then
            git -C "$src" fetch -q --depth 1 origin "$branch"
            git -C "$src" reset -q --hard FETCH_HEAD
        else
            absolute "$var/targets" >/dev/null
            git clone -q --depth 1 --branch "$branch" "$url" "$src"
        fi
        git -C "$src" log --oneline -1

        say "$name: build $image"
        docker build -q -t "$image" -f "$dir/Dockerfile" "$src"

        say "$name: check the image (offline install and the whole suite, in the sandbox's setup)"
        "$dir/check.sh" "$src" "$image"
    fi

    say "$name: config"
    # Runs are named by issue number only, so each target gets its own run directory:
    # issue 1 of one target must not find issue 1 of another already there.
    runs=$(absolute "$var/runs/$name")
    config="$dir/factory-run.toml"
    if [ -f "$config" ]; then
        echo "keeping $config"
    else
        sed -e "s#^ledger = .*#ledger = \"$var/ledger.db\"#" \
            -e "s#^run_dir = .*#run_dir = \"$runs\"#" \
            -e "s#^opencode = \"[^\"]*\"#opencode = \"$opt/opencode\"#" \
            -e "s#^forwarder = \"[^\"]*\"#forwarder = \"$opt/factory-forwarder\"#" \
            "$example" > "$config"
        echo "wrote $config; set fork_url and fork_owner to your fork, and check [observed]"
    fi
done

if [ $# -eq 0 ]; then
    echo
    echo "The host is ready. Name a target to set it up too, for example: deploy/setup-host.sh guia-la"
    exit 0
fi

cat <<NEXT

Done. What is left is yours, for each target (targets/README.md has the list):
  1. Put the keys in this shell's environment: OPENROUTER_API_KEY (OPENCODE_GO_API_KEY only
     for --builder strong), and for GitHub either FACTORY_GITHUB_APP_ID and
     FACTORY_GITHUB_APP_KEY_FILE, or FACTORY_GITHUB_TOKEN and FACTORY_FORK_TOKEN.
     deploy/keys.sh saves them encrypted, so that you type them once.
  2. $opt/factory confirm targets/<name>/factory-run.toml fork --by <your login>
     $opt/factory confirm targets/<name>/factory-run.toml systems --by <your login> --systems <its connected systems>
  3. $opt/factory smoke targets/<name>/factory-run.toml, which must print Passed.
  4. Label one small issue in the target with the config's label yourself.
  5. $opt/factory run targets/<name>/factory-run.toml
NEXT
